//! A listing belongs to one successful observation. No row escapes while a
//! concurrent change could still invalidate it.

use super::{Result, changed, is_current, lock_error, read_between_mounts, until_settled};
use crate::{PinnedConfig, RepoSnapshotErrorKind, Repository, TrackedEntries};
use gat_core::progress::ProgressHandle;
use gat_core::selection::Selection;
use gat_io::LockStore;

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
        let mut advance = |position: usize| -> Result<()> {
            if position > reported {
                progress.inc((position - reported) as u64);
                reported = position;
            }
            self.check_cancelled()?;
            Ok(())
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
        advance: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<TrackedEntries> {
        match TrackedEntries::from_mirror(self.layout(), selection, limit, &mut *advance) {
            Ok(Some(list)) => return Ok(list),
            Err(error) if !matches!(error.kind(), RepoSnapshotErrorKind::State(_)) => {
                return Err(error);
            }
            Ok(None) | Err(_) => {}
        }
        self.check_cancelled()?;
        let lock = LockStore::read_repository(self.layout()).map_err(lock_error)?;
        TrackedEntries::from_lock(lock, selection, limit, advance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::{GatPath, GatSubpath};
    use gat_core::lock::{Entry, Lock, test_probes};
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
    fn listing_from_the_mirror_retains_only_the_requested_prefix_in_order() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let lock = listing(1100);
        let mut stored = lock.clone();
        stored.entries.push(Entry {
            path: GatPath::parse_canonical("other").unwrap(),
            oid: Oid::from_bytes([1; 32]),
        });
        repo.publish_lock_fixture(&stored).unwrap();
        for limit in [None, Some(0), Some(20), Some(lock.entries.len() + 1)] {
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
                limit.unwrap_or(usize::MAX).min(found.total())
            );
        }
    }

    #[test]
    fn a_complete_flat_subtree_borrows_the_lock_and_a_glob_still_filters_it() {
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
                Ok(())
            })
            .unwrap();
        assert!(replaced);
        assert_eq!(found.total(), 3);
        assert!(found.entries().eq([after.entries[0].as_borrowed()]));
    }
}
