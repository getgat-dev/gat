use super::ReceiveError;
use super::receive::{ReceiveObject, WorkerError, start_receives};
use super::spawned::Spawned;
use crate::operation::Operation;
use crate::path_policy::ResolvedRemote;
use crate::remote_executor::TransferQueue;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::CachePublication;

/// One route-resolved object to repair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepairObject {
    object: ReceiveObject,
    /// Desired entries referencing the object, counted as progress.
    entries: u64,
}

impl RepairObject {
    #[must_use]
    pub const fn new(
        oid: Oid,
        representative_path: GatPath,
        remote: ResolvedRemote,
        entries: u64,
    ) -> Self {
        Self {
            object: ReceiveObject::new(oid, representative_path, remote),
            entries,
        }
    }
}

/// A terminal repair result paired with its object identity.
#[derive(Debug)]
pub struct RepairResult {
    pub oid: Oid,
    pub result: Result<(), ReceiveError>,
}

/// Attempts every object, already deduplicated by the caller, and returns
/// identified results in input order. The executor's transfer admission
/// bounds concurrent work, and received objects' proofs are persisted in
/// bounded batches as they arrive. What remains proportional to the input is
/// one queued remote client and one result per object, alongside the
/// caller's own list.
///
/// Failures are values rather than a fail-fast return so a bad object or
/// remote never prevents later repair candidates from being attempted.
/// After cancellation, queued objects never start and fail as cancelled,
/// while started ones run to completion.
///
/// # Panics
/// If an object is still queued once nothing runs, which would mean another
/// coordinator holds this operation's transfer admission.
pub fn repair(
    operation: &mut Operation<'_>,
    objects: &[RepairObject],
    progress: &mut crate::ProgressUpdates,
) -> Vec<RepairResult> {
    if objects.is_empty() {
        return Vec::new();
    }
    let mut services = operation.transfer_services();
    let executor = services.remote_executor;
    let mut queue = TransferQueue::default();
    // Every object resolves to a queued download or an immediate error.
    let mut results: Vec<Result<(), ReceiveError>> = Vec::with_capacity(objects.len());
    for (index, repair) in objects.iter().enumerate() {
        let object = &repair.object;
        let opened = services
            .validate_remote(&object.remote)
            .map_err(ReceiveError::Identity)
            .and_then(|()| {
                services
                    .open_remote(object.remote.id(), progress.task())
                    .map_err(|source| {
                        ReceiveError::remote_open(
                            services.remotes_catalog,
                            services.policy,
                            object,
                            source,
                        )
                    })
            });
        match opened {
            Ok(client) => {
                queue.push(object.remote.id(), index, client);
                results.push(Ok(()));
            }
            Err(error) => {
                progress.inc(repair.entries);
                results.push(Err(error));
            }
        }
    }

    progress.set_activity(gat_core::progress::ProgressActivity::Working);
    let cache_writer = services.cache_root.writer();
    let mut publications = Publications {
        cache_session: services.cache_session,
        cache_root: services.cache_root,
        pending: Vec::new(),
    };
    let mut collect = |index: usize, result: Result<CachePublication, WorkerError>| {
        match result {
            Ok(publication) => publications.push(publication),
            Err(source) => {
                results[index] = Err(ReceiveError::from_worker(
                    services.remotes_catalog,
                    services.policy,
                    &objects[index].object,
                    source,
                ));
            }
        }
        objects[index].entries
    };
    let mut spawned = Spawned::default();
    loop {
        let cancelled = start_receives(
            &mut queue,
            executor,
            usize::MAX,
            &cache_writer,
            |index| objects[index].object.oid,
            &mut spawned,
        );
        for index in cancelled {
            progress.inc(collect(index, Err(WorkerError::Cancelled)));
        }
        let Some((index, result)) =
            tokio::runtime::Handle::current().block_on(progress.wait(spawned.next()))
        else {
            break;
        };
        progress.inc(collect(index, result));
    }
    // Repair is its operation's only transfer coordinator and admission
    // never refuses work while nothing is held, so once nothing runs every
    // queued object was started or cancelled.
    assert!(queue.is_empty(), "an idle repair queues nothing");
    drop(publications);

    progress.flush();
    objects
        .iter()
        .zip(results)
        .map(|(repair, result)| RepairResult {
            oid: repair.object.oid,
            result,
        })
        .collect()
}

/// Collected proofs, persisted in bounded batches and whatever remains when
/// dropped, including while a panic unwinds. Persistence is best-effort, as
/// for downloads: the repaired objects are already durably cached.
struct Publications<'op> {
    cache_session: &'op mut crate::cache_session::CacheSession,
    cache_root: &'op gat_io::CacheRoot,
    pending: Vec<CachePublication>,
}

impl Publications<'_> {
    fn push(&mut self, publication: CachePublication) {
        self.pending.push(publication);
        if self.pending.len() >= gat_io::VERIFY_WINDOW {
            self.persist();
        }
    }

    fn persist(&mut self) {
        self.cache_session
            .record_publications(self.cache_root, &mut self.pending);
    }
}

impl Drop for Publications<'_> {
    fn drop(&mut self) {
        self.persist();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::fixtures::{remote_objects, repository, resolved};
    use gat_core::progress::{ActivityBackend, NoopProgress, ProgressActivity, ProgressTask};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Progress reporting that panics once `total` items were reported,
    /// which happens only after every object was received and collected.
    struct PanicOnceComplete {
        total: u64,
        reported: AtomicU64,
    }

    impl ActivityBackend for PanicOnceComplete {
        fn inc(&self, delta: u64) {
            let reported = self.reported.fetch_add(delta, Ordering::SeqCst) + delta;
            assert!(
                reported < self.total,
                "progress reporting fails after every object was received"
            );
        }

        fn set_activity(&self, _activity: &ProgressActivity) {}

        fn finish(&self) {}
    }

    fn proof_rows() -> usize {
        gat_io::cache_proof_test_support::snapshot().proof_mutation_rows
    }

    /// A panic unwinding through `repair` after objects were received still
    /// records their proofs: fewer than a batch were collected, so only the
    /// guard's drop can have persisted them.
    #[test]
    fn a_panic_unwinding_through_repair_still_records_received_proofs() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let remote = tempfile::tempdir().unwrap();
        let oids = remote_objects(remote.path(), (0..3).map(|index| format!("repair-{index}")));
        assert!(oids.len() < gat_io::VERIFY_WINDOW);
        let (_tmp, repo) =
            repository(&[("origin", gat_io::remote_file_url_for_test(remote.path()))]);
        let mut operation =
            crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
        let path = GatPath::parse_canonical("data").unwrap();
        let objects: Vec<_> = oids
            .iter()
            .map(|oid| RepairObject::new(*oid, path.clone(), resolved(&operation, "origin"), 1))
            .collect();
        let task = ProgressTask::from_backend(Arc::new(PanicOnceComplete {
            total: u64::try_from(objects.len()).unwrap(),
            reported: AtomicU64::new(0),
        }));
        let mut progress = crate::ProgressUpdates::new(task.handle());
        let rows = proof_rows();

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            repair(&mut operation, &objects, &mut progress)
        }));

        assert!(
            unwound.is_err(),
            "the progress panic unwinds through repair"
        );
        let presence = repo.resolved_cache_root().unwrap().presence();
        assert!(oids.iter().all(|oid| presence.contains(oid)));
        assert_eq!(proof_rows() - rows, oids.len());
    }

    /// After cancellation queued objects never start: each fails as
    /// cancelled, in input order, and still counts its entries as progress.
    #[test]
    fn cancellation_fails_queued_objects_without_receiving_them() {
        #[derive(Default)]
        struct Counter(AtomicU64);
        impl ActivityBackend for Counter {
            fn inc(&self, delta: u64) {
                self.0.fetch_add(delta, Ordering::SeqCst);
            }
            fn set_activity(&self, _activity: &ProgressActivity) {}
            fn finish(&self) {}
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let remote = tempfile::tempdir().unwrap();
        let oids = remote_objects(remote.path(), (0..3).map(|index| format!("queued-{index}")));
        let (_tmp, repo) =
            repository(&[("origin", gat_io::remote_file_url_for_test(remote.path()))]);
        let mut operation =
            crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
        let path = GatPath::parse_canonical("data").unwrap();
        let objects: Vec<_> = oids
            .iter()
            .zip(1..)
            .map(|(oid, entries)| {
                RepairObject::new(*oid, path.clone(), resolved(&operation, "origin"), entries)
            })
            .collect();
        let counter = Arc::new(Counter::default());
        let task = ProgressTask::from_backend(counter.clone());
        let mut progress = crate::ProgressUpdates::new(task.handle());
        operation.transfer_cancellation().cancel();

        let results = repair(&mut operation, &objects, &mut progress);

        assert_eq!(
            results.iter().map(|result| result.oid).collect::<Vec<_>>(),
            oids
        );
        assert!(
            results
                .iter()
                .all(|result| matches!(result.result, Err(ReceiveError::Cancelled)))
        );
        assert_eq!(counter.0.load(Ordering::SeqCst), 1 + 2 + 3);
        let presence = repo.resolved_cache_root().unwrap().presence();
        assert!(oids.iter().all(|oid| !presence.contains(oid)));
    }

    /// A persist that panics has already taken its proofs, so the guard's
    /// drop while that panic unwinds records nothing again; a second panic
    /// during unwinding would abort the process.
    #[test]
    fn a_panicking_persist_is_not_retried_by_the_guard() {
        use crate::cache_session::test_support::{panic_on_next_record, record_calls};
        let (_tmp, repo) = repository(&[]);
        let mut operation =
            crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
        let services = operation.transfer_services();
        let (_, publication) = services
            .cache_root
            .writer()
            .ingest(std::io::Cursor::new("repaired"))
            .unwrap();
        let calls = record_calls();
        panic_on_next_record();

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut publications = Publications {
                cache_session: services.cache_session,
                cache_root: services.cache_root,
                pending: vec![publication],
            };
            publications.persist();
        }));

        assert!(unwound.is_err());
        assert_eq!(record_calls() - calls, 1, "the guard did not persist again");
    }
}
