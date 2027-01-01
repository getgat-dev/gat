//! An ordered listing is published only after the whole read succeeds. Keep
//! only the requested prefix and borrow plain ranges directly from a lock
//! when it is already in memory.

use super::{DesiredQuery, DesiredRefresh, ObservedDesired, StateStoreError, ValidatedLock};
use crate::{LockStore, RepositoryLayout};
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

    /// Read a listing from the live lock's mirror. `None` asks the caller to
    /// read the lock itself, either because the mirror cannot vouch for the
    /// rows or because reading the complete lock is cheaper than scanning
    /// it through SQLite.
    ///
    /// # Errors
    /// Propagates mirror read errors and interruptions from `advance`.
    pub fn from_mirror<E: From<StateStoreError>>(
        layout: &RepositoryLayout,
        selection: &Selection,
        limit: Option<usize>,
        mut advance: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Option<Self>, E> {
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
                && let Some(lock) = catalog.verified_lock(layout)
                && store.is_unchanged()
            {
                return Self::from_lock(lock, selection, limit, advance).map(Some);
            }
            return Ok(None);
        }

        let mut prefix = Prefix::default();
        store.with_desired_rows(DesiredQuery::for_selection(selection), |mut rows| {
            while selection.has_globs() || limit != Some(prefix.total) {
                if rows
                    .map_next(|row| prefix.push(row.as_borrowed(), limit))?
                    .is_none()
                {
                    return Ok::<_, E>(());
                }
                advance(prefix.total)?;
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
                }
                .into());
            }
            prefix.total = total;
            advance(prefix.total)
        })?;
        Ok(store.is_unchanged().then(|| prefix.finish()))
    }

    /// Select from a fully validated lock. The exact lexical range is known
    /// before iteration for every selection without globs.
    ///
    /// # Errors
    /// Propagates an interruption from `advance`.
    pub fn from_lock<E>(
        lock: ValidatedLock,
        selection: &Selection,
        limit: Option<usize>,
        mut advance: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Self, E> {
        let count = lock.selected_len(selection);
        if limit.is_none()
            && let Some(total) = count
        {
            advance(total)?;
            let selection = (total != lock.len()).then(|| selection.clone());
            return Ok(Self {
                total,
                rows: Rows::Lock { lock, selection },
            });
        }

        let mut prefix = Prefix::default();
        let selected = (!selection.is_unrestricted()).then_some(selection);
        let scan = count.and(limit).unwrap_or(usize::MAX);
        for entry in lock.ordered_entries(selected).take(scan) {
            prefix.push(entry, limit);
            advance(prefix.total)?;
        }
        if let Some(total) = count
            && total > prefix.total
        {
            prefix.total = total;
            advance(total)?;
        }
        Ok(prefix.finish())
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
    fn verified_lock(&self, layout: &RepositoryLayout) -> Option<ValidatedLock> {
        let shards = self
            .catalog
            .keys()
            .map(|&id| {
                let (proof, hash) = self.checkout_candidate(id)?;
                Some((id, proof, hash))
            })
            .collect::<Option<_>>()?;
        LockStore::verified_lock(layout.root_path(), shards, self.identity())
    }

    /// A complete scan can borrow the decoded paths instead of copying each
    /// one out of SQLite. Reading shards also costs file opens and a merge.
    /// Do that only for a single level (at most 256 files) with enough data
    /// per file to benefit from parallel decoding.
    fn prefers_full_read(&self) -> bool {
        const MIN_SHARD_BYTES: u64 = 16 * 1024;
        self.shard_levels().is_flat()
            || (self.shard_levels().get() == 1
                && self
                    .catalog
                    .values()
                    .all(|shard| shard.proof.is_some_and(|stat| stat.size >= MIN_SHARD_BYTES))
                && rayon::current_num_threads() > 1)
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
