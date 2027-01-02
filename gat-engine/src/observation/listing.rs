//! A listing belongs to one successful observation. No row escapes while a
//! concurrent change could still invalidate it.

use super::{Result, changed, is_current, read_between_mounts, until_settled};
use crate::{PinnedConfig, Repository, TrackedEntries};
use gat_core::progress::ProgressHandle;
use gat_core::selection::Selection;

impl Repository {
    /// Count all matches and retain up to `limit` rows. `config` is the
    /// configuration that chose the selection, if any did.
    ///
    /// # Errors
    /// Fails on cancellation or if the repository cannot be observed.
    pub fn current_entries(
        &self,
        selection: &Selection,
        config: Option<&PinnedConfig>,
        limit: Option<usize>,
        progress: &ProgressHandle,
    ) -> Result<TrackedEntries> {
        // A retry can revisit the same prefix. Only advance progress once.
        let mut reported = 0;
        let mut advance = |position: usize| {
            if position > reported {
                progress.inc((position - reported) as u64);
                reported = position;
            }
        };
        let entries = until_settled(self, || {
            read_between_mounts(self, || self.read_entries(selection, limit, &mut advance))
        })?;
        if let Some(config) = config
            && !is_current(self, config)?
        {
            return Err(changed());
        }
        self.check_cancelled()?;
        Ok(entries)
    }

    fn read_entries(
        &self,
        selection: &Selection,
        limit: Option<usize>,
        advance: &mut impl FnMut(usize),
    ) -> Result<TrackedEntries> {
        TrackedEntries::read(
            self.layout(),
            selection,
            limit,
            || self.cancellation.is_cancelled(),
            advance,
        )?
        .ok_or_else(|| crate::RepositoryError::Cancelled.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RepoSnapshotErrorKind;
    use gat_core::lexical_path::{GatPath, GatSubpath};
    use gat_core::lock::{Entry, Lock, LockShardId, LockShardLevels, test_probes};
    use gat_core::oid::Oid;
    use gat_io::ObservedDesired;

    fn listing(count: usize) -> Lock {
        Lock {
            entries: (0..count)
                .map(|i| Entry {
                    path: GatPath::parse_canonical(&format!("dir/{i:05}")).unwrap(),
                    oid: Oid::from_bytes([i.to_le_bytes()[0]; 32]),
                })
                .collect(),
        }
    }

    fn directory() -> Selection {
        Selection::from_scope_patterns(GatSubpath::normalize("dir").unwrap(), vec![], vec![])
    }

    #[test]
    fn listings_retain_only_the_ordered_prefix_across_read_plans() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let lock = listing(1100);
        let mut stored = lock.clone();
        stored.entries.push(Entry {
            path: GatPath::parse_canonical("other").unwrap(),
            oid: Oid::from_bytes([1; 32]),
        });
        repo.publish_lock_fixture(&stored).unwrap();
        let check = |limit, expected_mirror_rows| {
            let before = test_probes::owned_entries();
            let reads = gat_io::state_test_support::snapshot().candidate_rows;
            let found = repo
                .current_entries(&directory(), None, limit, &ProgressHandle::default())
                .unwrap();
            assert_eq!(found.total(), lock.entries.len());
            assert!(
                found.entries().eq(lock
                    .entries
                    .iter()
                    .take(limit.unwrap_or(usize::MAX))
                    .map(Entry::as_borrowed))
            );
            assert_eq!(test_probes::owned_entries(), before);
            assert_eq!(
                gat_io::state_test_support::snapshot().candidate_rows - reads,
                expected_mirror_rows
            );
        };
        // Only the unlimited report should read the nearly complete lock.
        check(None, 0);
        check(Some(0), 0);
        check(Some(20), 20);
        check(Some(lock.entries.len() + 1), lock.entries.len());

        // With a substantial unrelated subtree the index wins even for
        // an unlimited report.
        stored.entries.extend((0..1100).map(|i| Entry {
            path: GatPath::parse_canonical(&format!("outside/{i:05}")).unwrap(),
            oid: Oid::from_bytes([2; 32]),
        }));
        repo.publish_lock_fixture(&stored).unwrap();
        check(None, lock.entries.len());
    }

    #[test]
    fn a_complete_flat_subtree_skips_the_index_and_a_glob_still_filters_it() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let lock = listing(100);
        repo.publish_lock_fixture(&lock).unwrap();

        let reads = gat_io::state_test_support::snapshot().candidate_rows;
        let found = repo
            .current_entries(&directory(), None, None, &ProgressHandle::default())
            .unwrap();
        assert_eq!(gat_io::state_test_support::snapshot().candidate_rows, reads);
        assert!(
            found
                .entries()
                .eq(lock.entries.iter().map(Entry::as_borrowed))
        );

        let filter = Selection::from_scope_patterns(
            GatSubpath::normalize("dir").unwrap(),
            vec![gat_core::globs::GatGlobPattern::parse("*7").unwrap()],
            vec![],
        );
        let check = || {
            let found = repo
                .current_entries(&filter, None, Some(2), &ProgressHandle::default())
                .unwrap();
            assert_eq!(found.total(), 10);
            assert!(
                found
                    .entries()
                    .map(|row| row.path.as_str())
                    .eq(["dir/00007", "dir/00017"])
            );
        };
        check();
        crate::test_support::reset_state_database(&repo);
        check();
    }

    fn publish_dense_shards(repo: &Repository) -> (Lock, LockShardId) {
        let levels = LockShardLevels::new(1).unwrap();
        // Fill just two shards so both are substantial without a huge fixture.
        let ids = ["dir/first", "dir/last"]
            .map(|name| LockShardId::for_path(&GatPath::parse_canonical(name).unwrap(), levels));
        assert_ne!(ids[0], ids[1]);
        let lock = Lock {
            entries: (0..)
                .map(|n| GatPath::parse_canonical(&format!("dir/{n:08}")).unwrap())
                .filter(|path| ids.contains(&LockShardId::for_path(path, levels)))
                .take(640)
                .map(|path| Entry {
                    path,
                    oid: Oid::from_bytes([7; 32]),
                })
                .collect(),
        };
        gat_io::StateStore::publish_repository_for_test(repo.layout(), &lock, levels).unwrap();
        let first = LockShardId::for_path(&lock.entries[0].path, levels);
        (lock, first)
    }

    fn replace_preserving_stat(path: &std::path::Path, old: &str, new: &str) {
        assert_eq!(old.len(), new.len());
        let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
        let contents = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, contents.replacen(old, new, 1)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    #[test]
    fn a_full_sharded_listing_uses_the_same_order_on_one_or_many_threads() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let (mut lock, shard) = publish_dense_shards(&repo);
        let check = |lock: &Lock, threads, passes| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| {
                    let reads = || gat_io::state_test_support::snapshot().candidate_rows;
                    let before = reads();
                    let scans = gat_io::lock_test_support::shard_stat_passes;
                    let prior_scans = scans();
                    let found = repo
                        .current_entries(&directory(), None, None, &ProgressHandle::default())
                        .unwrap();
                    assert_eq!(found.total(), lock.entries.len());
                    assert!(
                        found
                            .entries()
                            .eq(lock.entries.iter().map(Entry::as_borrowed))
                    );
                    assert_eq!(
                        reads() - before,
                        if threads == 1 { found.total() } else { 0 }
                    );
                    assert_eq!(scans() - prior_scans, passes);
                });
        };
        check(&lock, 1, 1);
        check(&lock, 2, 1);

        // Matching metadata alone cannot certify checkout bytes. Change
        // one shard without changing its size or timestamp. The direct read
        // must independently validate both files before publishing any row.
        let first = &mut lock.entries[0];
        let old = first.oid;
        first.oid = Oid::from_bytes([8; 32]);
        replace_preserving_stat(
            &tmp.path().join(shard.to_string()),
            &old.to_hex(),
            &first.oid.to_hex(),
        );
        assert!(ObservedDesired::from_mirror(repo.layout()).is_some());
        // A catalog probe, followed by the before and after generation checks.
        check(&lock, 2, 3);
    }

    #[test]
    fn a_digest_miss_rechecks_shard_placement_outside_the_listing_scope() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let (lock, shard) = publish_dense_shards(&repo);
        // Keep the first row in order, but move it outside dir/ and into
        // another shard's range without changing the catalog's stat proof.
        let misplaced = (0..256)
            .map(|n| GatPath::parse_canonical(&format!("aaa/{n:08}")).unwrap())
            .find(|path| LockShardId::for_path(path, shard.levels()) != shard)
            .unwrap();
        replace_preserving_stat(
            &tmp.path().join(shard.to_string()),
            lock.entries[0].path.as_str(),
            misplaced.as_str(),
        );
        assert!(ObservedDesired::from_mirror(repo.layout()).is_some());
        let error = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap()
            .install(|| {
                repo.read_entries(&directory(), None, &mut |_| {
                    panic!("invalid listing advanced")
                })
            })
            .unwrap_err();
        assert_eq!(
            error.kind(),
            &RepoSnapshotErrorKind::Lock(crate::LockFailureKind::Invalid {
                shard: None,
                reason: Box::new(shard.validate_path(misplaced.as_borrowed()).unwrap_err()),
            })
        );
    }

    #[test]
    fn a_direct_listing_lends_only_the_requested_range_on_each_iteration() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = listing(64);
        lock.entries.push(Entry {
            path: GatPath::parse_canonical("dir.txt").unwrap(),
            oid: Oid::from_bytes([8; 32]),
        });
        let levels = LockShardLevels::new(1).unwrap();
        gat_io::StateStore::publish_repository_for_test(repo.layout(), &lock, levels).unwrap();
        crate::test_support::reset_state_database(&repo);
        let found = repo
            .current_entries(&directory(), None, None, &ProgressHandle::default())
            .unwrap();
        assert_eq!(found.total(), 64);
        for _ in 0..2 {
            assert!(
                found
                    .entries()
                    .eq(lock.entries[..64].iter().map(Entry::as_borrowed))
            );
        }
    }

    #[test]
    fn cancellation_discards_the_mirror_prefix_without_reading_the_lock() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        repo.publish_lock_fixture(&listing(10)).unwrap();
        let parses = gat_io::lock_test_support::file_validation_parses();
        let error = repo
            .read_entries(&directory(), Some(2), &mut |position| {
                assert_eq!(position, 1);
                repo.cancellation.cancel();
            })
            .unwrap_err();
        assert_eq!(error.kind(), &RepoSnapshotErrorKind::Cancelled);
        assert_eq!(gat_io::lock_test_support::file_validation_parses(), parses);
    }

    #[test]
    fn a_rewritten_mirror_discards_even_the_first_buffered_row() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        repo.publish_lock_fixture(&listing(2)).unwrap();
        assert!(ObservedDesired::from_mirror(repo.layout()).is_some());
        let mut after = listing(3);
        after.entries[0].oid = Oid::from_bytes([42; 32]);
        let mut replaced = false;
        let found = repo
            .read_entries(&directory(), Some(1), &mut |_| {
                if !replaced {
                    repo.publish_lock_fixture(&after).unwrap();
                    replaced = true;
                }
            })
            .unwrap();
        assert!(replaced);
        assert_eq!(found.total(), 3);
        assert!(found.entries().eq([after.entries[0].as_borrowed()]));
    }
}
