use super::ReceiveError;
use super::receive::{ReceiveObject, WorkerError, receive};
use crate::operation::Operation;
use crate::path_policy::ResolvedRemote;
use crate::remote_executor::RemoteJob;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::CachePublication;
use std::collections::BTreeMap;
use std::sync::Arc;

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
/// one job and one result per object, alongside the caller's own list.
///
/// Failures are values rather than a fail-fast return so a bad object or
/// remote never prevents later repair candidates from being attempted.
pub fn repair(
    operation: &mut Operation<'_>,
    objects: &[RepairObject],
    progress: &mut crate::ProgressUpdates,
) -> Vec<RepairResult> {
    if objects.is_empty() {
        return Vec::new();
    }
    let services = operation.transfer_services();
    let cache_writer = services.cache_root.writer();
    let mut remotes = BTreeMap::new();
    let mut jobs = Vec::new();
    // Every object resolves to a job or an immediate error, in input order.
    let mut results: Vec<Result<(), ReceiveError>> = Vec::with_capacity(objects.len());
    for (index, repair) in objects.iter().enumerate() {
        let object = &repair.object;
        let opened = services
            .validate_remote(&object.remote)
            .map_err(ReceiveError::Identity)
            .and_then(|()| {
                remotes
                    .entry(object.remote.id())
                    .or_insert_with(|| {
                        services
                            .remotes
                            .open_handle(
                                services.remotes_catalog,
                                object.remote.id(),
                                Some(progress.task()),
                            )
                            .map_err(Arc::new)
                    })
                    .clone()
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
            Ok(handle) => {
                jobs.push(RemoteJob::new(handle, index));
                results.push(Ok(()));
            }
            Err(error) => {
                progress.inc(repair.entries);
                results.push(Err(error));
            }
        }
    }
    drop(remotes);

    progress.set_activity(gat_core::progress::ProgressActivity::Working);
    let mut publications = Publications {
        cache_session: services.cache_session,
        cache_root: services.cache_root,
        pending: Vec::new(),
    };
    services.remote_executor.run_best_effort(
        &jobs,
        |handle, index| {
            let oid = objects[*index].object.oid;
            let client = handle.client().clone();
            let cache_writer = cache_writer.clone();
            async move { receive(services.remote_executor, client, cache_writer, oid).await }
        },
        || WorkerError::Cancelled,
        &mut progress
            .observe(|index, _: &Result<_, WorkerError>| objects[jobs[index].payload].entries),
        |index, result| {
            let position = jobs[index].payload;
            match result {
                Ok(publication) => publications.push(publication),
                Err(source) => {
                    results[position] = Err(ReceiveError::from_worker(
                        services.remotes_catalog,
                        services.policy,
                        &objects[position].object,
                        source,
                    ));
                }
            }
        },
    );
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
        if !self.pending.is_empty() {
            self.cache_session
                .record_publications(self.cache_root, &self.pending);
            self.pending.clear();
        }
    }
}

impl Drop for Publications<'_> {
    fn drop(&mut self) {
        self.persist();
    }
}
