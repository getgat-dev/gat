//! An ordered listing is published only after the whole read succeeds. Keep
//! only the requested prefix and borrow the lock itself when it already holds
//! the whole answer.

use super::{DesiredQuery, ObservedDesired, StateStoreError, ValidatedLock};
use crate::{LockStore, RepositoryLayout};
use gat_core::lock::{EntryBuffer, EntryRef};
use gat_core::selection::Selection;
use rayon::iter::Either;

/// The beginning of a path-ordered selection and its exact, untruncated count.
#[derive(Debug)]
pub struct TrackedEntries {
    total: usize,
    rows: Rows,
}

#[derive(Debug)]
enum Rows {
    All(ValidatedLock),
    Selected(Vec<EntryBuffer>),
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
            Rows::All(lock) => Either::Left(lock.ordered_entries(None)),
            Rows::Selected(batches) => Either::Right(batches.iter().flat_map(EntryBuffer::entries)),
        }
    }

    /// Read a listing from the live lock's mirror. `None` asks the caller to
    /// read the lock itself, either because the mirror cannot vouch for the
    /// rows or because reading a whole flat file is cheaper than scanning it
    /// through SQLite.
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
            && catalog.shard_levels().is_flat()
            && let Some(scope) = scope
            && store.all_desired_below(scope)?
        {
            // This is only a cost decision. The direct read must still
            // apply the selection to its own independently validated rows.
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
        if limit.is_none() && count == Some(lock.len()) {
            let total = lock.len();
            advance(total)?;
            return Ok(Self {
                total,
                rows: Rows::All(lock),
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

/// Batches bound the data moved as the prefix grows and share one allocation
/// across many paths.
#[derive(Default)]
struct Prefix {
    total: usize,
    batches: Vec<EntryBuffer>,
}

impl Prefix {
    const BATCH_SIZE: usize = 1024;

    fn push(&mut self, entry: EntryRef<'_>, limit: Option<usize>) {
        self.total += 1;
        if limit.is_some_and(|limit| self.total > limit) {
            return;
        }
        let batch = match self.batches.last_mut() {
            Some(batch) if batch.len() < Self::BATCH_SIZE => batch,
            _ => self.batches.push_mut(EntryBuffer::new()),
        };
        batch.push(entry);
    }

    fn finish(self) -> TrackedEntries {
        TrackedEntries {
            total: self.total,
            rows: Rows::Selected(self.batches),
        }
    }
}
