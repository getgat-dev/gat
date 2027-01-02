//! Publish one ordered validation window. A retry can trust a stale stat as
//! soon as a missing object reappears. Drain staged objects only after making
//! contradictory observations durable, including ones from other workers.

use super::{
    Attempt, CandidateRead, Recovery, RecoveryMode, Result, VerificationResult, WorktreeBatch,
    WorktreeCheck, WorktreeFileStatus, WorktreeMutationError, WorktreeStatusKind,
};
use crate::cache::object::LocalPublications;
use crate::cache::{CacheClient, CachePublication};
use crate::worktree::DisprovedStats;
use crate::{MaterializedRow, StateStoreError};
use gat_core::oid::Oid;
use rayon::prelude::*;
use std::collections::VecDeque;
use std::path::Path;

pub(super) struct CompletedWindow {
    files: Vec<Result<WorktreeFileStatus>>,
    receipts: Vec<CachePublication>,
    state_error: Option<StateStoreError>,
}

impl CompletedWindow {
    /// Record every receipt together, once the workers have released their
    /// read view of the cache. Earlier groups can succeed before a failure.
    pub(super) fn record(self, cache: &CacheClient) -> WorktreeBatch {
        cache.record_publications(&self.receipts);
        WorktreeBatch {
            files: self.files,
            recovered: self.receipts.iter().map(CachePublication::oid).collect(),
            state_error: self.state_error,
        }
    }
}

/// Allocated only for a shared object that did not fit. Keeping the waiting
/// paths with their claim avoids another object index or a full window scan.
pub(super) struct WaitingObject {
    size: u64,
    paths: Vec<usize>,
}

impl WaitingObject {
    pub(super) const fn new(size: u64) -> Self {
        Self {
            size,
            paths: Vec::new(),
        }
    }
}

#[derive(Default)]
struct Publications {
    objects: LocalPublications,
    disproved: Vec<MaterializedRow>,
    waiting: VecDeque<(Oid, u64)>,
}

impl Publications {
    fn publish(
        &mut self,
        root: &Path,
        files: &mut [Result<WorktreeFileStatus>],
    ) -> std::result::Result<(), StateStoreError> {
        if !self.disproved.is_empty() {
            let layout = crate::RepositoryLayout::at(root.to_path_buf());
            DisprovedStats::commit(&layout, &self.disproved)?;
            self.disproved.clear();
        }
        self.objects
            .publish_pending(|index, error| files[index] = Err(error.into()));
        Ok(())
    }

    /// The worker owning a proven sibling may have failed. Retry that
    /// sibling now unless the whole object is waiting for capacity.
    fn retry(&mut self, recovery: &Recovery<'_>, oid: Oid, index: usize) -> bool {
        let mut claim = recovery.claim(&oid);
        let Some(group) = &mut claim.waiting else {
            return claim.attempt == Attempt::NeedMatch;
        };
        if group.paths.is_empty() {
            self.waiting.push_back((oid, group.size));
        }
        group.paths.push(index);
        false
    }

    /// All unfinished paths for an object must run in the same group.
    fn take_paths(&mut self, recovery: &Recovery<'_>, count: usize) -> impl Iterator<Item = usize> {
        self.waiting.drain(..count).flat_map(|(oid, _)| {
            recovery
                .claim(&oid)
                .waiting
                .take()
                .expect("queued recovery")
                .paths
        })
    }
}

impl Recovery<'_> {
    pub(super) fn resolve(
        &self,
        cache: &CacheClient,
        mode: RecoveryMode,
        results: &mut Vec<VerificationResult>,
        verify: impl Fn(usize) -> VerificationResult + Sync,
    ) -> CompletedWindow {
        let mut publications = Publications::default();
        let mut matches = cache.matches.borrow_mut();
        let mut retained =
            (mode == RecoveryMode::PrepareCheckout).then(|| cache.worktree_proofs.borrow_mut());

        let mut accept = |batch: &mut Publications, index: usize, result: VerificationResult| {
            let check = self.checks[index];
            let (mut status, mut read) = result?;
            while matches!(read, Some(CandidateRead::Alternate(_)))
                && let WorktreeCheck::Desired { entry, .. } = check
                && batch.retry(self, entry.oid, index)
            {
                (status, read) = verify(index)?;
            }
            if let Some(CandidateRead::Read(read)) = read {
                if let Some(proofs) = &mut retained {
                    check.remember(proofs, &self.source.root, &read);
                }
                batch.objects.push(index, read.publication);
            }
            if mode == RecoveryMode::Publish
                && status.kind() == WorktreeStatusKind::Matches
                && let WorktreeCheck::Desired { entry, .. } = check
            {
                matches.insert(&entry.oid);
            }
            if mode != RecoveryMode::Preview
                && let Some(row) = status.disproved_stat(check)
            {
                batch.disproved.push(row);
            }
            Ok(status)
        };
        let mut files: Vec<_> = results
            .drain(..)
            .enumerate()
            .map(|(index, result)| accept(&mut publications, index, result))
            .collect();
        let mut paths = Vec::new();
        let state_error = loop {
            if let Err(error) = publications.publish(&self.source.root, &mut files) {
                for index in publications.take_paths(self, publications.waiting.len()) {
                    files[index] = Err(WorktreeMutationError::Cancelled);
                }
                break Some(error);
            }
            if publications.waiting.is_empty() {
                break None;
            }
            let count = self
                .window
                .start_next(publications.waiting.iter().map(|(_, size)| *size));
            paths.clear();
            paths.extend(publications.take_paths(self, count));
            paths
                .par_iter()
                .copied()
                .map(&verify)
                .collect_into_vec(results);
            for (&index, result) in paths.iter().zip(results.drain(..)) {
                files[index] = accept(&mut publications, index, result);
            }
        };
        CompletedWindow {
            files,
            receipts: publications.objects.into_receipts(),
            state_error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::object;
    use crate::worktree::WorktreeValidation;
    use crate::{RepositoryLayout, StateStore};
    use gat_core::lexical_path::GatPath;
    use gat_core::lock::Entry;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn write(root: &Path, name: &str, data: &str) -> Entry {
        std::fs::write(root.join(name), data).unwrap();
        Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes(*blake3::hash(data.as_bytes()).as_bytes()),
        }
    }

    fn verify(
        layout: &RepositoryLayout,
        entries: &[Entry],
        prior: Option<&MaterializedRow>,
        limit: u64,
        workers: usize,
        on_match: impl Fn() + Sync,
    ) -> WorktreeBatch {
        let prior = prior.map(|row| (row.path(), row.identity()));
        let checks: Vec<_> = entries
            .iter()
            .map(|entry| WorktreeCheck::Desired {
                entry,
                prior: prior
                    .as_ref()
                    .filter(|(path, _)| *path == &entry.path)
                    .map(|(_, identity)| identity),
            })
            .collect();
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .unwrap()
            .install(|| {
                let cache = CacheClient::open(layout.root_path().join("objects"));
                let mut pass = WorktreeValidation::rebuild(&cache);
                pass.staging_limit = limit;
                pass.verify_files(&layout.worktree_client().source(), &checks, &on_match)
            })
    }

    fn record(layout: &RepositoryLayout, entry: &Entry) -> MaterializedRow {
        crate::state::record_materialized_for_test(layout, std::slice::from_ref(entry)).unwrap();
        StateStore::open(layout)
            .unwrap()
            .materialized_rows_for([&entry.path])
            .unwrap()
            .pop()
            .unwrap()
    }

    fn check_recovery(layout: &RepositoryLayout, entries: &[Entry], batch: &WorktreeBatch) {
        assert!(batch.state_error.is_none());
        assert_eq!(
            batch.files[1].as_ref().unwrap().kind(),
            WorktreeStatusKind::Differs
        );
        assert_eq!(
            batch.files[3].as_ref().unwrap().kind(),
            WorktreeStatusKind::Matches
        );
        let object = object::cache_path_oid(&layout.root_path().join("objects"), &entries[1].oid);
        assert_eq!(std::fs::read(object).unwrap(), b"two");
        assert!(
            StateStore::open(layout)
                .unwrap()
                .materialized_rows_for([&entries[1].path])
                .unwrap()[0]
                .proof()
                .is_none()
        );
    }

    #[test]
    fn shared_recovery_bounds_unpublished_bytes_and_reports_each_match_once() {
        let payloads = ["aaa", "bbbbb", "oversized", "ccc", "ddd", "ee"];
        for workers in [1, 4] {
            let tmp = tempfile::tempdir().unwrap();
            let layout = RepositoryLayout::at(tmp.path().to_owned());
            let objects = tmp.path().join("objects");
            let entries: Vec<_> = payloads
                .iter()
                .chain(&payloads)
                .enumerate()
                .map(|(i, bytes)| write(tmp.path(), &format!("file-{i}"), bytes))
                .collect();
            let credited = AtomicUsize::new(0);
            let batch = verify(&layout, &entries, None, 8, workers, || {
                credited.fetch_add(1, Ordering::Relaxed);
                // With one worker a match is reported after staging
                // and before the coordinator publishes the group.
                if workers == 1 {
                    let sizes = crate::cache::StagingWindow::retained_sizes(&objects);
                    assert!(!sizes.is_empty());
                    assert!(
                        sizes.iter().sum::<u64>() <= 8 || sizes.len() == 1,
                        "{sizes:?}"
                    );
                }
            });
            assert!(batch.state_error.is_none());
            assert_eq!(
                batch.recovered,
                entries.iter().map(|entry| entry.oid).collect()
            );
            assert_eq!(batch.files.len(), entries.len());
            let mut pending = 0;
            for (file, entry) in batch.files.iter().zip(&entries) {
                match file.as_ref().unwrap().kind() {
                    WorktreeStatusKind::Matches => {}
                    WorktreeStatusKind::MatchesPendingCache => pending += 1,
                    other => panic!("unexpected status {other:?}"),
                }
                let cached = object::cache_path_oid(&objects, &entry.oid);
                assert_eq!(
                    std::fs::read(cached).unwrap(),
                    std::fs::read(tmp.path().join(entry.path.as_str())).unwrap()
                );
            }
            assert_eq!(pending, payloads.len());
            assert_eq!(credited.load(Ordering::Relaxed) + pending, entries.len());
        }
    }

    #[test]
    fn a_failed_later_group_keeps_receipts_and_retries_the_rejected_source() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(tmp.path().to_owned());
        let entries = [("a", "one"), ("b", "two"), ("c", "one"), ("d", "two")]
            .map(|(name, bytes)| write(tmp.path(), name, bytes));
        std::fs::write(tmp.path().join("b"), b"bad").unwrap();
        let prior = record(&layout, &entries[1]);
        let _lock = crate::RepoLock::acquire_repository(&layout).unwrap();
        let db = rusqlite::Connection::open(layout.materialized_db_path()).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_update BEFORE UPDATE OF materialized_proof ON state
             WHEN OLD.path = 'b' BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
        )
        .unwrap();
        // The first pair fits. Once it publishes, the next pair discovers
        // a contradicted stat at b and needs d as an alternate source.
        let run = || verify(&layout, &entries, Some(&prior), 3, 1, || {});
        let failed = run();
        assert!(failed.state_error.is_some());
        assert_eq!(failed.recovered, HashSet::from([entries[0].oid]));
        let second = object::cache_path_oid(&tmp.path().join("objects"), &entries[1].oid);
        assert!(!second.exists());
        db.execute_batch("DROP TRIGGER reject_update").unwrap();
        let retry = run();
        assert_eq!(retry.recovered, HashSet::from([entries[1].oid]));
        check_recovery(&layout, &entries, &retry);
        assert_eq!(std::fs::read(tmp.path().join("b")).unwrap(), b"bad");
    }

    #[test]
    fn deferred_staging_preserves_a_refutation_and_rechecks_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(tmp.path().to_owned());
        let entries = [
            ("a", "one"),
            ("b", "two"),
            ("c", "one"),
            ("d", "two"),
            ("e", "end"),
        ]
        .map(|(name, bytes)| write(tmp.path(), name, bytes));
        let prior = record(
            &layout,
            &Entry {
                path: entries[1].path.clone(),
                oid: entries[0].oid,
            },
        );
        let _lock = crate::RepoLock::acquire_repository(&layout).unwrap();
        // The matching hash at b refutes its recorded prior version while
        // a holds the budget. Change b before the next group. Its new stat
        // alone can no longer disprove the original observation.
        let edit = tmp.path().join("b");
        let _change = crate::cache::race_test_hooks::install(tmp.path().join("e"), move |_| {
            std::fs::write(&edit, b"local edit").unwrap();
        });
        let batch = verify(&layout, &entries, Some(&prior), 3, 1, || {});
        check_recovery(&layout, &entries, &batch);
        assert_eq!(std::fs::read(tmp.path().join("b")).unwrap(), b"local edit");
    }
}
