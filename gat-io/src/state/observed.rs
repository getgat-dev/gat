//! The desired state as a reader without the repository lock sees it.
//!
//! Commands that change nothing must not create or write anything below
//! `.gat`, so they cannot refresh the mirror. They use it as it is while it
//! describes the live `gat.lock`, and read the lock itself otherwise.

mod listing;
pub use listing::TrackedEntries;

use super::{DesiredQuery, DesiredRefresh, StateStore, StateStoreError};
use crate::file_state::StatProof;
use crate::lock::{LockError, LockStore, ValidatedLock};
use crate::repository_layout::RepositoryLayout;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{CanonicalDesiredIdentity, LockEntry, LockShardId, ShardContentIdentity};
use gat_core::selection::Selection;
use std::path::{Path, PathBuf};

/// One generation of the live lock with its shard catalog.
#[derive(Debug)]
pub struct ObservedDesired {
    catalog: DesiredRefresh,
    rows: Rows,
}

#[derive(Debug)]
enum Rows {
    Mirror { store: StateStore, root: PathBuf },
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
            rows: Rows::Mirror {
                store,
                root: layout.root_path().to_path_buf(),
            },
        })
    }

    fn open_mirror(layout: &RepositoryLayout) -> Option<(StateStore, DesiredRefresh)> {
        let store = StateStore::open_pinned_if_exists(layout).ok()??;
        let catalog = store.matching_catalog(layout)?;
        Some((store, catalog))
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
            Rows::Mirror { store, .. } => store.is_unchanged(),
            Rows::Lock(_) => true,
        }
    }

    /// When a full scan would read the flat file, a caller already holding
    /// those exact bytes can supply the rows without reopening the checkout.
    pub(crate) fn flat_scan_identity(&self) -> Option<ShardContentIdentity> {
        let Rows::Mirror { .. } = &self.rows else {
            return None;
        };
        let (_, identity) = self.catalog.checkout_candidate(LockShardId::flat())?;
        Some(identity)
    }

    /// Lend the rows of one shard of the catalog in path order.
    pub(crate) fn visit_shard(
        &self,
        id: LockShardId,
        mut visit: impl FnMut(LockEntry<'_>),
    ) -> Result<(), StateStoreError> {
        match &self.rows {
            Rows::Mirror { store, root } => {
                if let Some(file) = self.catalog.checkout_shard(root, id) {
                    file.entries().for_each(|row| visit(row.into()));
                    return Ok(());
                }
                store.visit_desired_shard(id, visit)
            }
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
            Rows::Mirror { store, root } => {
                if selection.is_unrestricted()
                    && let Some(file) = self.catalog.checkout_shard(root, LockShardId::flat())
                {
                    return file.entries().try_for_each(|row| visit(row.into()));
                }
                store.with_desired_rows(DesiredQuery::for_selection(selection), |rows| {
                    rows.try_for_each(visit)
                })
            }
            Rows::Lock(lock) => {
                let selection = (!selection.is_unrestricted()).then_some(selection);
                lock.ordered_entries(selection)
                    .try_for_each(|row| visit(row.into()))
            }
        }
    }
}

impl StateStore {
    /// A sync preview can stream this pinned ledger if the catalog matches
    /// and recovery can look up copies by OID. Older schemas would scan
    /// the selection once per missing object. Keep using their materialized
    /// rows, but read the desired lock and index copies in memory.
    /// Check [`Self::is_unchanged`] after the last read in either case.
    #[must_use]
    pub fn sync_preview_catalog(&self, layout: &RepositoryLayout) -> Option<DesiredRefresh> {
        if self.schema != super::Schema::Current {
            return None;
        }
        self.matching_catalog(layout)
    }

    fn matching_catalog(&self, layout: &RepositoryLayout) -> Option<DesiredRefresh> {
        let catalog = self.stored_catalog().ok()?;
        LockStore::matches_proofs(layout.root_path(), catalog.catalog.len(), |id| {
            catalog.catalog.get(&id)?.proof
        })
        .ok()?
        .then_some(catalog)
    }
}

impl DesiredRefresh {
    fn checkout_shard(&self, root: &Path, id: LockShardId) -> Option<ValidatedLockFile<'static>> {
        let (proof, identity) = self.checkout_candidate(id)?;
        LockStore::verified_shard(root, id, proof, identity)
    }

    /// Full scans can decode a validated file faster than walking the index.
    /// Skip tiny files and keep oversized inputs on the streaming cursor.
    /// A flat scan has no other shards competing for the read window.
    fn checkout_candidate(&self, id: LockShardId) -> Option<(StatProof, ShardContentIdentity)> {
        const MIN_BYTES: u64 = 8 * 1024;
        const MAX_SHARD_BYTES: u64 = 4 * 1024 * 1024;
        const MAX_FLAT_BYTES: u64 = 16 * 1024 * 1024;
        let shard = self.catalog.get(&id)?;
        let proof = shard.proof?;
        let max = if id.is_flat() {
            MAX_FLAT_BYTES
        } else {
            MAX_SHARD_BYTES
        };
        (MIN_BYTES..=max)
            .contains(&proof.size)
            .then_some((proof, shard.identity))
    }
}
