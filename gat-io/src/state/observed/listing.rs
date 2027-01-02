//! An ordered listing is published only after the whole read succeeds. Keep
//! only the requested prefix and borrow plain ranges directly from a lock
//! when it is already in memory.

use super::{DesiredQuery, DesiredRefresh, ObservedDesired, StateStoreError, ValidatedLock};
use crate::lock::LockListing;
use crate::{LockError, LockStore, RepositoryLayout};
use gat_core::lock::{CanonicalDesiredIdentity, EntryBuffer, EntryRef};
use gat_core::selection::Selection;
use rayon::iter::Either;

/// A small scope fits in one buffer. Longer listings grow in batches.
const BATCH_ROWS: usize = 1024;

/// The beginning of a path-ordered selection and its exact, untruncated count.
#[derive(Debug)]
pub struct TrackedEntries {
    total: usize,
    rows: Rows,
}

#[derive(Debug)]
enum Rows {
    Lock {
        lock: ValidatedLock,
        selection: Option<Selection>,
    },
    Buffered(Vec<EntryBuffer>),
}

impl Default for TrackedEntries {
    fn default() -> Self {
        Prefix::default().finish()
    }
}

impl TrackedEntries {
    /// Number of matches, including any beyond the requested limit.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.total
    }

    /// The retained matches, borrowed in repository order.
    pub fn entries(&self) -> impl Iterator<Item = EntryRef<'_>> {
        match &self.rows {
            Rows::Lock { lock, selection } => {
                Either::Left(lock.ordered_entries(selection.as_ref()))
            }
            Rows::Buffered(batches) => Either::Right(batches.iter().flat_map(EntryBuffer::entries)),
        }
    }

    /// Count all matches in one observation, keeping at most `limit` rows.
    /// A mirror read can be discarded. Progress positions can therefore
    /// repeat, but only a successful read returns entries. Cancellation
    /// returns `None`.
    ///
    /// # Errors
    /// Returns an error if the live lock is invalid or keeps changing.
    pub fn read(
        layout: &RepositoryLayout,
        selection: &Selection,
        limit: Option<usize>,
        is_cancelled: impl Fn() -> bool + Sync,
        mut advance: impl FnMut(usize),
    ) -> Result<Option<Self>, LockError> {
        if is_cancelled() {
            return Ok(None);
        }
        let mut report = |position| {
            advance(position);
            (!is_cancelled()).then_some(())
        };
        // Read the live lock if it is cheaper or the mirror is unreadable,
        // stale or changed while we scanned it.
        let entries = match Self::from_mirror(layout, selection, limit, &is_cancelled, &mut report)
        {
            Ok(Some(entries)) => Some(entries),
            _ if is_cancelled() => None,
            _ => match LockStore::read_listing(layout, selection, limit, &is_cancelled)? {
                Some(LockListing::Complete(lock)) => {
                    Self::from_lock(lock, selection, limit, report)
                }
                Some(LockListing::Selected { total, batches }) => report(total).map(|()| Self {
                    total,
                    rows: Rows::Buffered(batches),
                }),
                None => None,
            },
        };
        // An empty selection never reports a row.
        Ok(entries.filter(|_| !is_cancelled()))
    }

    fn from_mirror(
        layout: &RepositoryLayout,
        selection: &Selection,
        limit: Option<usize>,
        is_cancelled: impl Fn() -> bool + Sync,
        mut report: impl FnMut(usize) -> Option<()>,
    ) -> Result<Option<Self>, StateStoreError> {
        if limit.is_none() && selection.is_unrestricted() && !LockStore::is_directory(layout) {
            return Ok(None);
        }
        let Some((store, catalog)) = ObservedDesired::open_mirror(layout) else {
            return Ok(None);
        };
        let scope = selection.scope_path();
        if limit.is_none()
            && !selection.has_globs()
            && catalog.prefers_full_read()
            && match scope {
                None => true,
                Some(path) => store.prefers_lock_for_subtree(path)?,
            }
        {
            // A complete match can skip a second round of cross-file
            // validation. Fall back to an independent read on any miss.
            if !catalog.shard_levels().is_flat()
                && let Some(lock) = catalog.verified_lock(layout, is_cancelled)
                && store.is_unchanged()
            {
                return Ok(Self::from_lock(lock, selection, limit, report));
            }
            return Ok(None);
        }

        let mut prefix = Prefix::default();
        let complete =
            store.with_desired_rows(DesiredQuery::for_selection(selection), |mut rows| {
                while selection.has_globs() || limit != Some(prefix.total) {
                    if rows
                        .map_next(|row| prefix.push(row.as_borrowed(), limit))?
                        .is_none()
                    {
                        return Ok(true);
                    }
                    if report(prefix.total).is_none() {
                        return Ok(false);
                    }
                }
                // A plain scope has an exact indexed count. No need to decode
                // all remaining paths and OIDs just to report their number.
                let count = match scope {
                    Some(path) => store.desired_count(path)?,
                    None => store.desired_total()?,
                };
                let total = usize::try_from(count).map_err(|_| StateStoreError::InvalidRow {
                    detail: "desired row count exceeds address space".into(),
                })?;
                if total < prefix.total {
                    return Err(StateStoreError::InvalidRow {
                        detail: "desired row count is smaller than the listing prefix".into(),
                    });
                }
                prefix.total = total;
                Ok(report(prefix.total).is_some())
            })?;
        Ok((complete && store.is_unchanged()).then(|| prefix.finish()))
    }

    fn from_lock(
        lock: ValidatedLock,
        selection: &Selection,
        limit: Option<usize>,
        mut report: impl FnMut(usize) -> Option<()>,
    ) -> Option<Self> {
        let count = lock.selected_len(selection);
        if limit.is_none()
            && let Some(total) = count
        {
            report(total)?;
            let selection = (total != lock.len()).then(|| selection.clone());
            return Some(Self {
                total,
                rows: Rows::Lock { lock, selection },
            });
        }

        let mut prefix = Prefix::default();
        let selected = (!selection.is_unrestricted()).then_some(selection);
        let scan = count.and(limit).unwrap_or(usize::MAX);
        for entry in lock.ordered_entries(selected).take(scan) {
            prefix.push(entry, limit);
            report(prefix.total)?;
        }
        if let Some(total) = count
            && total > prefix.total
        {
            prefix.total = total;
            report(total)?;
        }
        Some(prefix.finish())
    }
}

impl ObservedDesired {
    /// Copy a small scope before a long-running operation releases the mirror.
    /// Bound the candidates examined, even if a glob rejects every path.
    /// A larger scope or an unreadable mirror calls for a direct lock read.
    #[must_use]
    pub fn scoped_snapshot(
        layout: &RepositoryLayout,
        selection: &Selection,
    ) -> Option<(CanonicalDesiredIdentity, EntryBuffer)> {
        // A union can buffer an entire page of literal include keys before
        // yielding the first one. Keep that plan within a batch too.
        if selection.include_globs().len() > BATCH_ROWS {
            return None;
        }
        let query = DesiredQuery::narrow_candidates(selection)?;
        let (store, catalog) = Self::open_mirror(layout)?;
        let mut batch = EntryBuffer::new();
        let complete = store
            .with_desired_rows(query, |mut rows| {
                for _ in 0..BATCH_ROWS {
                    let next = rows.map_next(|row| {
                        let entry = row.as_borrowed();
                        if !selection.has_globs() || selection.matches_str(entry.path.as_str()) {
                            batch.push(entry);
                        }
                    })?;
                    if next.is_none() {
                        return Ok::<_, StateStoreError>(true);
                    }
                }
                Ok(rows.map_next(|_| ())?.is_none())
            })
            .ok()?;
        (complete && store.is_unchanged()).then(|| (catalog.identity(), batch))
    }
}

impl DesiredRefresh {
    fn verified_lock(
        &self,
        layout: &RepositoryLayout,
        is_cancelled: impl Fn() -> bool + Sync,
    ) -> Option<ValidatedLock> {
        let shards = self
            .catalog
            .keys()
            .map(|&id| {
                let (proof, hash) = self.checkout_candidate(id)?;
                Some((id, proof, hash))
            })
            .collect::<Option<_>>()?;
        LockStore::verified_lock(layout.root_path(), shards, self.identity(), is_cancelled)
    }

    /// A complete scan can borrow the decoded paths instead of copying each
    /// one out of SQLite. Reading shards also costs file opens and a merge.
    /// Do that only for a single level (at most 256 files) with enough data
    /// to amortize each open.
    fn prefers_full_read(&self) -> bool {
        const MIN_SHARD_BYTES: u64 = 16 * 1024;
        if self.shard_levels().get() != 1 {
            return self.shard_levels().is_flat();
        }
        // With only one worker, stay on the index unless every shard
        // fits the window for reusing the catalog's validation.
        let parallel = rayon::current_num_threads() > 1;
        self.catalog.iter().all(|(&id, shard)| {
            shard.proof.is_some_and(|stat| stat.size >= MIN_SHARD_BYTES)
                && (parallel || self.checkout_candidate(id).is_some())
        })
    }
}

/// Batches bound the data moved as the prefix grows and share one allocation
/// across many paths.
#[derive(Default)]
struct Prefix {
    total: usize,
    batches: Vec<EntryBuffer>,
}

impl Prefix {
    fn push(&mut self, entry: EntryRef<'_>, limit: Option<usize>) {
        self.total += 1;
        if limit.is_some_and(|limit| self.total > limit) {
            return;
        }
        let batch = match self.batches.last_mut() {
            Some(batch) if batch.len() < BATCH_ROWS => batch,
            _ => self.batches.push_mut(EntryBuffer::new()),
        };
        batch.push(entry);
    }

    fn finish(self) -> TrackedEntries {
        TrackedEntries {
            total: self.total,
            rows: Rows::Buffered(self.batches),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StateStore, file_state::StatProof};
    use gat_core::lexical_path::{GatPath, GatSubpath};
    use gat_core::lock::{Entry, Lock, LockShardLevels};
    use gat_core::oid::Oid;

    fn indexed_shard() -> (tempfile::TempDir, RepositoryLayout) {
        let tmp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(tmp.path().to_owned());
        let lock = Lock {
            entries: vec![Entry {
                path: GatPath::parse_canonical("present").unwrap(),
                oid: Oid::from_bytes([1; 32]),
            }],
        };
        StateStore::publish_repository_for_test(&layout, &lock, LockShardLevels::new(1).unwrap())
            .unwrap();
        (tmp, layout)
    }

    #[test]
    fn a_mirror_read_can_be_cancelled_even_without_any_matching_row() {
        let (_tmp, layout) = indexed_shard();
        let scope = Selection::from_scope_patterns(
            GatSubpath::parse_canonical("absent").unwrap(),
            vec![],
            vec![],
        );
        let scans = crate::lock::test_support::shard_stat_passes;
        let before = scans();
        let result = TrackedEntries::read(
            &layout,
            &scope,
            None,
            || scans() > before,
            |_| panic!("empty lookup advanced"),
        )
        .unwrap();
        assert!(result.is_none());
        assert_eq!(scans(), before + 1);
    }

    #[test]
    fn a_single_worker_uses_the_index_for_shards_outside_the_verification_window() {
        let (_tmp, layout) = indexed_shard();
        let (_, mut catalog) = ObservedDesired::open_mirror(&layout).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        for (size, direct) in [
            (16 * 1024 - 1, false),
            (16 * 1024, true),
            (4 * 1024 * 1024, true),
            (4 * 1024 * 1024 + 1, false),
        ] {
            catalog.catalog.values_mut().next().unwrap().proof =
                Some(StatProof::for_test(size, 0, 0));
            assert_eq!(
                pool.install(|| catalog.prefers_full_read()),
                direct,
                "{size}"
            );
        }
    }
}
