//! The desired state as a reader without the repository lock sees it.
//!
//! Commands that change nothing must not create or write anything below
//! `.gat`, so they cannot refresh the mirror. They use it as it is while it
//! describes the live `gat.lock`, and read the lock itself otherwise.

mod listing;
pub use listing::TrackedEntries;

use super::{DesiredQuery, DesiredRefresh, StateStore, StateStoreError};
use crate::lock::{LockError, LockStore, ValidatedLock};
use crate::repository_layout::RepositoryLayout;
use gat_core::lock::{CanonicalDesiredIdentity, LockEntry, LockShardId};
use gat_core::selection::Selection;

/// One generation of the live lock with its shard catalog.
#[derive(Debug)]
pub struct ObservedDesired {
    catalog: DesiredRefresh,
    rows: Rows,
}

#[derive(Debug)]
enum Rows {
    Mirror(StateStore),
    Lock(ValidatedLock),
}

impl ObservedDesired {
    /// Use the mirror if the stat of every live lock file still matches it.
    /// Otherwise read and validate the lock once. A mirror that cannot be
    /// read costs only that read.
    ///
    /// # Errors
    /// Returns an error if the lock is invalid or keeps changing.
    pub fn observe(layout: &RepositoryLayout) -> Result<Self, LockError> {
        match Self::from_mirror(layout) {
            Some(observed) => Ok(observed),
            None => Self::read(layout),
        }
    }

    /// Read and validate the live lock without consulting the mirror.
    ///
    /// # Errors
    /// Returns an error if the lock is invalid or keeps changing.
    pub fn read(layout: &RepositoryLayout) -> Result<Self, LockError> {
        let (evidence, lock) = LockStore::observe_unlocked(layout.root_path())?;
        Ok(Self {
            catalog: DesiredRefresh::from_evidence(&evidence)?,
            rows: Rows::Lock(lock),
        })
    }

    /// As [`Self::read`], keeping only the identity and the rows.
    ///
    /// # Errors
    /// Returns an error if the lock is invalid or keeps changing.
    pub fn read_lock(
        layout: &RepositoryLayout,
    ) -> Result<(CanonicalDesiredIdentity, ValidatedLock), LockError> {
        let (evidence, lock) = LockStore::observe_unlocked(layout.root_path())?;
        Ok((DesiredRefresh::from_evidence(&evidence)?.identity(), lock))
    }

    /// The mirror, if it describes the live lock. Every file matching one
    /// committed catalog makes the observation a
    /// single generation, even if a writer replaced some files meanwhile.
    #[must_use]
    pub fn from_mirror(layout: &RepositoryLayout) -> Option<Self> {
        let (store, catalog) = Self::open_mirror(layout)?;
        Some(Self {
            catalog,
            rows: Rows::Mirror(store),
        })
    }

    fn open_mirror(layout: &RepositoryLayout) -> Option<(StateStore, DesiredRefresh)> {
        let store = StateStore::open_pinned_if_exists(layout).ok()??;
        let catalog = store.stored_catalog().ok()?;
        LockStore::matches_proofs(layout.root_path(), catalog.catalog.len(), |id| {
            catalog.catalog.get(&id)?.proof
        })
        .ok()?
        .then_some((store, catalog))
    }

    #[must_use]
    pub const fn catalog(&self) -> &DesiredRefresh {
        &self.catalog
    }

    #[must_use]
    pub const fn identity(&self) -> CanonicalDesiredIdentity {
        self.catalog.identity()
    }

    /// Whether every row lent so far belongs to this generation. Check this
    /// before acting on them: another process can rewrite the mirror while an
    /// unlocked reader walks it.
    #[must_use]
    pub fn is_intact(&self) -> bool {
        match &self.rows {
            Rows::Mirror(store) => store.is_unchanged(),
            Rows::Lock(_) => true,
        }
    }

    /// Lend the rows of one shard of the catalog in path order.
    pub(crate) fn visit_shard(
        &self,
        id: LockShardId,
        mut visit: impl FnMut(LockEntry<'_>),
    ) -> Result<(), StateStoreError> {
        match &self.rows {
            Rows::Mirror(store) => store.visit_desired_shard(id, visit),
            Rows::Lock(lock) => {
                lock.shard_entries(id).for_each(|row| visit(row.into()));
                Ok(())
            }
        }
    }

    /// Lend the selected rows in path order.
    ///
    /// # Errors
    /// Returns the first error from `visit`, or a failure to read the mirror.
    pub fn visit_entries<E: From<StateStoreError>>(
        &self,
        selection: &Selection,
        mut visit: impl FnMut(LockEntry<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        match &self.rows {
            Rows::Mirror(store) => store
                .with_desired_rows(DesiredQuery::for_selection(selection), |rows| {
                    rows.try_for_each(visit)
                }),
            Rows::Lock(lock) => {
                let selection = (!selection.is_unrestricted()).then_some(selection);
                lock.ordered_entries(selection)
                    .try_for_each(|row| visit(row.into()))
            }
        }
    }
}
