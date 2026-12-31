//! Bounded physical grouping underneath per-object semantic admission/results.

use super::PresenceProbeError;
use crate::remote_catalog::RemoteId;
use crate::remote_executor::{LocalTransferError, PresenceLease, RemoteExecutor};
use crate::transfer::spawned::Spawned;
use gat_core::oid::Oid;
use gat_io::RemoteClient;
use std::collections::BTreeMap;

/// A presence check's outcome for the entry at its input index.
pub(crate) type Probed = (usize, Result<bool, PresenceProbeError>);
type AdmittedPresence = (usize, Oid, PresenceLease);

/// Groups admitted entries per remote into physical probe batches of up to
/// that remote's batch limit, across scheduling rounds.
///
/// A streaming coordinator admits obligations one at a time, so flushing
/// partial groups every round would degrade batching to one worker per
/// entry. Instead a partial group waits while the same remote still has a
/// started probe, and starts as soon as it has none: probing stays
/// work-conserving without waiting for a batch to fill.
///
/// Invariant: a remote whose limit is 1 never buffers -- each entry is its
/// own group immediately -- so single-request remotes never wait for a
/// batch to fill.
#[derive(Default)]
pub(crate) struct PresenceGroups(BTreeMap<RemoteId, RemoteGroup>);

#[derive(Default)]
struct RemoteGroup {
    buffered: Vec<AdmittedPresence>,
    /// Started entries whose outcome has not been reported yet.
    started: usize,
}

impl PresenceGroups {
    /// Adds `entry` and returns the group it completes, if any: exactly when
    /// the remote's buffered entries reach `limit`. A returned group counts
    /// as started.
    pub(crate) fn push(
        &mut self,
        id: RemoteId,
        limit: usize,
        entry: AdmittedPresence,
    ) -> Option<Vec<AdmittedPresence>> {
        let group = self.0.entry(id).or_default();
        group.buffered.push(entry);
        (group.buffered.len() == limit).then(|| group.start())
    }

    /// Starts each partial group whose remote has no started entry left, in
    /// [`RemoteId`] order.
    pub(crate) fn start_idle(&mut self) -> impl Iterator<Item = (RemoteId, Vec<AdmittedPresence>)> {
        self.0.iter_mut().filter_map(|(id, group)| {
            (group.started == 0 && !group.buffered.is_empty()).then(|| (*id, group.start()))
        })
    }

    /// Records one reported outcome of a started entry for `id`.
    pub(crate) fn finished(&mut self, id: RemoteId) {
        let group = self
            .0
            .get_mut(&id)
            .expect("a started presence entry has a group");
        group.started -= 1;
        // start_idle scans this map every scheduling round. Keep it bounded
        // by admitted entries, even across a long walk of distinct remotes.
        if group.started == 0 && group.buffered.is_empty() {
            self.0.remove(&id);
        }
    }

    /// Releases the admission of buffered entries at or after `frontier`.
    pub(crate) fn retain_before(&mut self, frontier: usize) {
        self.0.retain(|_, group| {
            group.buffered.retain(|(index, _, _)| *index < frontier);
            group.started != 0 || !group.buffered.is_empty()
        });
    }

    #[cfg(test)]
    pub(crate) fn mark_started_for_test(&mut self, id: RemoteId) {
        self.0.entry(id).or_default().started += 1;
    }

    pub(crate) fn has_buffered(&self) -> bool {
        self.0.values().any(|group| !group.buffered.is_empty())
    }
}

impl RemoteGroup {
    fn start(&mut self) -> Vec<AdmittedPresence> {
        self.started += self.buffered.len();
        std::mem::take(&mut self.buffered)
    }
}

/// Spawns the checks of a started group. Every entry becomes one completion.
pub(crate) fn spawn_checks<C: From<Probed> + Send + 'static>(
    spawned: &mut Spawned<C>,
    executor: &RemoteExecutor,
    client: &RemoteClient,
    group: Vec<AdmittedPresence>,
) {
    let client = client.clone();
    if client.presence_batch_limit() > 1 {
        return spawn_file_checks(spawned, executor, group, move |oid| {
            client
                .prepare_file_presence(oid)
                .expect("only file remotes batch their checks")
                .check()
        });
    }
    for (index, oid, lease) in group {
        let (executor, client) = (executor.clone(), client.clone());
        spawned.spawn(async move {
            let _lease = lease;
            let result = match executor.cancellable(client.contains_object(&oid)).await {
                Ok(result) => result.map_err(PresenceProbeError::Remote),
                Err(()) => Err(PresenceProbeError::Cancelled),
            };
            C::from((index, result))
        });
    }
}

/// Runs a group's checks in order on one local worker. Each outcome is
/// reported at once, so a slow check holds back only the ones after it.
/// The worker owns the leases until the last check ends: neither an aborted
/// task nor an early outcome admits further checks beside it.
fn spawn_file_checks<C: From<Probed> + Send + 'static>(
    spawned: &mut Spawned<C>,
    executor: &RemoteExecutor,
    group: Vec<AdmittedPresence>,
    check: impl Fn(&Oid) -> std::io::Result<bool> + Send + 'static,
) {
    let executor = executor.clone();
    let indices: Vec<_> = group.iter().map(|(index, ..)| *index).collect();
    spawned.spawn_reporting(|reporter| async move {
        let cancellation = executor.cancellation();
        let worker = reporter.clone();
        let checked = executor
            .local_transfer(move || {
                let probe = |(index, oid, _): &AdmittedPresence| {
                    let result = if cancellation.is_cancelled() {
                        Err(PresenceProbeError::Cancelled)
                    } else {
                        check(oid).map_err(PresenceProbeError::File)
                    };
                    C::from((*index, result))
                };
                let (last, earlier) = group.split_last().expect("a started group has entries");
                for entry in earlier {
                    worker.report(probe(entry));
                }
                probe(last)
            })
            .await;
        match checked {
            Ok(completion) => completion,
            // Both mean that the worker never started: a started one runs to
            // its end, and its panic resumes here.
            Err(LocalTransferError::Cancelled | LocalTransferError::Task(_)) => {
                let cancelled =
                    |index: &usize| C::from((*index, Err(PresenceProbeError::Cancelled)));
                let (last, earlier) = indices.split_last().expect("a started group has entries");
                for index in earlier {
                    reporter.report(cancelled(index));
                }
                cancelled(last)
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_session::RemoteHandle;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `count` admitted entries for `handle`'s remote, at sparse indices.
    fn group(
        executor: &RemoteExecutor,
        handle: &RemoteHandle,
        count: usize,
    ) -> Vec<AdmittedPresence> {
        (0..count)
            .map(|slot| {
                let (_, oid, lease) = admitted(executor, handle.id(), slot);
                (slot * 3 + 1, oid, lease)
            })
            .collect()
    }

    async fn collect(spawned: &mut Spawned<Probed>) -> Vec<Probed> {
        let mut outcomes = Vec::new();
        while let Some(outcome) = spawned.next().await {
            outcomes.push(outcome);
        }
        outcomes
    }

    fn all_cancelled(outcomes: &[Probed]) -> bool {
        outcomes
            .iter()
            .all(|(_, result)| matches!(result, Err(PresenceProbeError::Cancelled)))
    }

    fn admitted(executor: &RemoteExecutor, id: RemoteId, index: usize) -> AdmittedPresence {
        (
            index,
            Oid::from_bytes([u8::try_from(index).unwrap(); 32]),
            executor.try_presence(id).unwrap(),
        )
    }

    fn indices(group: &[AdmittedPresence]) -> Vec<usize> {
        group.iter().map(|(index, _, _)| *index).collect()
    }

    #[test]
    fn a_single_request_remote_never_buffers() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let id = handles[0].id();
        let mut groups = PresenceGroups::default();
        for index in 0..3 {
            let group = groups.push(id, 1, admitted(&executor, id, index)).unwrap();
            assert_eq!(indices(&group), [index]);
        }
        assert!(!groups.has_buffered());
    }

    #[test]
    fn only_remotes_with_live_entries_participate_in_idle_scans() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["a", "b"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let (a, b) = (handles[0].id(), handles[1].id());
        let mut groups = PresenceGroups::default();
        for index in 0..2 {
            groups.push(a, 2, admitted(&executor, a, index));
        }
        groups.push(b, 2, admitted(&executor, b, 2));
        groups.finished(a);
        groups.retain_before(2);
        assert_eq!(groups.0.len(), 1);
        groups.finished(a);
        assert!(groups.0.is_empty());
        groups.push(a, 2, admitted(&executor, a, 3));
        assert_eq!(groups.start_idle().count(), 1);
        groups.finished(a);
        assert!(groups.0.is_empty());
    }

    #[test]
    fn a_batch_is_emitted_exactly_when_it_reaches_the_limit() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let id = handles[0].id();
        let mut groups = PresenceGroups::default();
        assert!(groups.push(id, 3, admitted(&executor, id, 0)).is_none());
        assert!(groups.push(id, 3, admitted(&executor, id, 1)).is_none());
        let full = groups.push(id, 3, admitted(&executor, id, 2)).unwrap();
        assert_eq!(indices(&full), [0, 1, 2]);
        assert!(groups.push(id, 3, admitted(&executor, id, 3)).is_none());
        assert!(groups.has_buffered());
    }

    #[test]
    fn a_partial_group_waits_until_its_remote_has_no_started_entry() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let id = handles[0].id();
        let mut groups = PresenceGroups::default();
        assert!(groups.push(id, 8, admitted(&executor, id, 0)).is_none());
        let first: Vec<_> = groups.start_idle().collect();
        assert_eq!(first.len(), 1);
        assert_eq!(indices(&first[0].1), [0]);
        // While entry 0 runs, later entries accumulate instead of starting.
        for index in 1..4 {
            assert!(groups.push(id, 8, admitted(&executor, id, index)).is_none());
            assert_eq!(groups.start_idle().count(), 0);
        }
        groups.finished(id);
        let next: Vec<_> = groups.start_idle().collect();
        assert_eq!(indices(&next[0].1), [1, 2, 3]);
        assert!(!groups.has_buffered());
    }

    #[test]
    fn pruning_releases_buffered_admission_at_and_after_the_frontier() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let id = handles[0].id();
        let mut groups = PresenceGroups::default();
        for index in 0..4 {
            assert!(groups.push(id, 8, admitted(&executor, id, index)).is_none());
        }
        groups.retain_before(2);
        let kept: Vec<_> = groups.start_idle().collect();
        assert_eq!(indices(&kept[0].1), [0, 1]);
        groups.retain_before(0);
        assert!(!groups.has_buffered());
    }

    #[test]
    fn idle_partial_groups_start_once_per_remote_in_remote_id_order() {
        let (_remotes, handles) =
            crate::remote_session::test_support::open_handles(&["a", "b", "c"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let mut ids: Vec<_> = handles.iter().map(RemoteHandle::id).collect();
        let mut groups = PresenceGroups::default();
        // Interleave pushes in reverse id order; leftovers still sort by id.
        for (index, id) in ids.iter().rev().cycle().take(5).enumerate() {
            assert!(
                groups
                    .push(*id, 8, admitted(&executor, *id, index))
                    .is_none()
            );
        }
        ids.sort();
        let leftovers: Vec<_> = groups
            .start_idle()
            .map(|(id, group)| (id, indices(&group)))
            .collect();
        assert_eq!(
            leftovers.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ids,
            "each remote is emitted once, in RemoteId order"
        );
        assert_eq!(
            leftovers
                .iter()
                .map(|(_, group)| group.len())
                .sum::<usize>(),
            5
        );
    }

    #[test]
    fn full_and_partial_batches_use_one_worker_and_keep_aligned_results() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let client = handles[0].client();
        for count in [1, 7, client.presence_batch_limit()] {
            let before = executor.local_submissions();
            let mut spawned = Spawned::default();
            let entries = group(&executor, &handles[0], count);
            spawn_checks(&mut spawned, &executor, client, entries);
            let outcomes = runtime.block_on(collect(&mut spawned));
            assert_eq!(outcomes.len(), count);
            for (slot, (index, result)) in outcomes.into_iter().enumerate() {
                assert_eq!(index, slot * 3 + 1);
                assert!(!result.unwrap());
            }
            assert_eq!(executor.local_submissions() - before, 1);
            assert!(executor.try_presence(handles[0].id()).is_some());
        }
    }

    #[test]
    fn reports_before_a_later_check_finishes_and_cancellation_skips_unstarted_entries() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let (started, running) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let mut spawned = Spawned::default();
        let entries = group(&executor, &handles[0], 128);
        spawn_file_checks(&mut spawned, &executor, entries, move |_| {
            if observed.fetch_add(1, Ordering::Relaxed) == 1 {
                started.send(()).unwrap();
                let _ = released.recv();
            }
            Ok(false)
        });
        assert!(matches!(
            runtime.block_on(spawned.next()),
            Some((1, Ok(false)))
        ));
        running.recv().unwrap();
        assert!(
            executor.try_presence(handles[0].id()).is_none(),
            "the worker owns every lease until the last check ends"
        );
        executor.cancellation().cancel();
        assert!(spawned.try_next().is_none(), "the started check drains");
        release.send(()).unwrap();
        let rest = runtime.block_on(collect(&mut spawned));
        assert_eq!(rest.len(), 127);
        assert!(matches!(rest[0], (4, Ok(false))));
        assert!(all_cancelled(&rest[1..]));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(executor.try_presence(handles[0].id()).is_some());
    }

    #[test]
    fn aborting_the_task_retains_the_running_workers_admission() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let (started, running) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let mut spawned = Spawned::<Probed>::default();
        let entries = group(&executor, &handles[0], 128);
        spawn_file_checks(&mut spawned, &executor, entries, move |_| {
            started.send(()).unwrap();
            let _ = released.recv();
            Ok(false)
        });
        running.recv().unwrap();
        drop(spawned);
        assert!(executor.try_presence(handles[0].id()).is_none());
        drop(release);
        drop(entered);
        // Runtime shutdown joins the blocking worker.
        drop(runtime);
        assert_eq!(running.iter().count(), 127);
        let _reusable = group(&executor, &handles[0], 128);
    }

    /// A panic in the blocking worker is a bug: it resumes in the
    /// coordinator instead of becoming a presence failure, and the group's
    /// leases are still released.
    #[test]
    fn a_worker_panic_resumes_in_the_coordinator_and_releases_leases() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let mut spawned = Spawned::default();
        let entries = group(&executor, &handles[0], 128);
        let failing = entries[2].1;
        spawn_file_checks(&mut spawned, &executor, entries, move |oid| {
            assert!(*oid != failing, "fixture-owned task failure");
            Ok(false)
        });
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(collect(&mut spawned))
        }))
        .unwrap_err();
        assert_eq!(
            panicked.downcast_ref::<&str>(),
            Some(&"fixture-owned task failure")
        );
        let _reusable = group(&executor, &handles[0], 128);
    }

    #[test]
    fn cancellation_before_admission_reports_each_entry_without_a_worker() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let mut spawned = Spawned::default();
        let entries = group(&executor, &handles[0], 7);
        executor.cancellation().cancel();
        spawn_file_checks(&mut spawned, &executor, entries, |_| {
            panic!("a cancelled check must not start")
        });
        let outcomes = runtime.block_on(collect(&mut spawned));
        let indices: Vec<_> = outcomes.iter().map(|(index, _)| *index).collect();
        assert_eq!(indices, [1, 4, 7, 10, 13, 16, 19]);
        assert!(all_cancelled(&outcomes));
        assert_eq!(executor.local_submissions(), 0);
    }

    #[test]
    fn two_remotes_share_local_capacity_and_cancel_queued_batches_without_work() {
        for cancel in [false, true] {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let (_remote, handles) =
                crate::remote_session::test_support::open_handles_on_current_runtime(&[
                    "first", "second",
                ]);
            let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
            // The local admission that transfers and network cache work share.
            let workers = executor.hold_local_workers();
            let calls = Arc::new(AtomicUsize::new(0));
            let mut spawned = Spawned::default();
            for handle in &handles {
                let calls = calls.clone();
                let entries = group(&executor, handle, 128);
                spawn_file_checks(&mut spawned, &executor, entries, move |_| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok(false)
                });
                assert!(executor.try_presence(handle.id()).is_none());
            }
            if cancel {
                executor.cancellation().cancel();
            } else {
                drop(workers);
            }
            let outcomes = runtime.block_on(collect(&mut spawned));
            assert_eq!(outcomes.len(), 256);
            let (submissions, checks) = if cancel {
                assert!(all_cancelled(&outcomes));
                (0, 0)
            } else {
                assert!(
                    outcomes
                        .iter()
                        .all(|(_, result)| matches!(result, Ok(false)))
                );
                (2, 256)
            };
            assert_eq!(executor.local_submissions(), submissions);
            assert_eq!(calls.load(Ordering::Relaxed), checks);
            for handle in &handles {
                // Every logical permit, not just one, is reusable.
                let _entries = group(&executor, handle, 128);
            }
        }
    }
}
