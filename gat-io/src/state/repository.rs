//! Repository-bound desired/materialized-state sessions.
//!
//! This is the persistence boundary used by `gat-engine` repository
//! workflows. Callers provide semantic paths, entries, and the already
//! resolved target shard depth; this module owns the `SQLite` connection,
//! repository lock, live publication shape, touched-shard accounting,
//! publication evidence, and materialized proof rows.

use super::{
    CandidateBound, DesiredQuery, DesiredRefresh, DesiredRefreshError, DesiredStateWrite,
    StateStore, StateStoreError,
};
use crate::GatIgnore;
use crate::cache::client::{CacheReuse, VERIFY_WINDOW};
use crate::git::{AddExclusion, GitDiscovery, GitDiscoveryError, GitIgnoreVerification};
use crate::lock::{LockError, LockShardId, LockShardLevels, LockStore, LockWriteGuard};
use crate::repository_layout::RepositoryLayout;
use crate::worktree::{
    FileRemoval, RecoveryMode, ReplacementCheckpoint, WorktreeCheck, WorktreeMutationError,
    WorktreeSource, WorktreeStatusKind, WorktreeValidation,
};
use gat_core::globs::GatGlobPattern;
use gat_core::lexical_path::{GatPath, GatPathRef};
#[cfg(any(test, feature = "test-support"))]
use gat_core::lock::Lock;
use gat_core::lock::{CanonicalDesiredIdentity, Entry, EntryRef, LockEntry};
use gat_core::selection::DesiredScope;
use std::collections::BTreeSet;

mod add;

/// Failure while opening and refreshing an unlocked desired-state session.
#[derive(Debug, thiserror::Error)]
pub enum DesiredStateOpenError {
    #[error("could not open repository state")]
    Open(#[source] StateStoreError),
    #[error("could not refresh desired repository state")]
    Refresh(#[source] DesiredRefreshError),
}

/// Failure while acquiring a lock-stable repository mutation session.
#[derive(Debug, thiserror::Error)]
pub enum DesiredMutationOpenError {
    #[error("desired state changed during preparation")]
    Stale,
    #[error("could not acquire desired-state publication authority")]
    Acquire(#[source] LockError),
    #[error("could not open repository state")]
    Open(#[source] StateStoreError),
    #[error("could not refresh desired repository state")]
    Refresh(#[source] DesiredRefreshError),
}

/// What a failed mutation left in `gat.lock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockOutcome {
    /// The previous lock is in place, so the caller can undo its own changes.
    Unchanged,
    /// Some lock files can hold the new rows and others the old ones.
    Uncertain,
    /// The new lock is complete. Only Gat's record of it is missing, which
    /// the next refresh restores.
    Published,
}

/// Failure while publishing a semantic desired-state mutation.
#[derive(Debug, thiserror::Error)]
#[error("could not publish the desired state")]
pub struct DesiredPublicationError {
    pub lock: LockOutcome,
    #[source]
    pub cause: DesiredPublicationCause,
}

#[derive(Debug, thiserror::Error)]
pub enum DesiredPublicationCause {
    #[error(transparent)]
    State(#[from] StateStoreError),
    #[error(transparent)]
    Lock(#[from] LockError),
}

impl DesiredPublicationError {
    pub(super) fn new(lock: LockOutcome, cause: impl Into<DesiredPublicationCause>) -> Self {
        Self {
            lock,
            cause: cause.into(),
        }
    }
}

/// Everything before the first change to the lock files fails like this.
impl<E: Into<DesiredPublicationCause>> From<E> for DesiredPublicationError {
    fn from(cause: E) -> Self {
        Self::new(LockOutcome::Unchanged, cause)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl StateStore {
    /// Test-support seam: publish the complete `lock` at `shard_levels`
    /// through the production complete-publication path, so the desired
    /// mirror describes exactly the published lock files.
    ///
    /// # Errors
    ///
    /// Returns the state, lock, or repository-lock failure that prevented
    /// publication or mirroring.
    pub fn publish_repository_for_test(
        layout: &RepositoryLayout,
        lock: &Lock,
        shard_levels: LockShardLevels,
    ) -> Result<(), DesiredPublicationError> {
        let _guard =
            crate::atomic::RepoLock::acquire_repository(layout).map_err(LockError::from)?;
        let evidence = LockStore::publish_complete_with_evidence(layout, lock, shard_levels)?;
        Ok(Self::open(layout)?.apply_full_lock_evidence(evidence)?)
    }
}

/// Failure while preparing proof-bearing materialized entries.
#[derive(Debug, thiserror::Error)]
pub enum MaterializationPreparationError {
    #[error("repository state lookup failed")]
    State(#[from] StateStoreError),
    #[error("worktree identity preparation failed")]
    Worktree(#[from] WorktreeMutationError),
    #[error("could not ingest the selected file")]
    Ingest(#[source] WorktreeMutationError),
}

/// An entry paired with the private filesystem proof established for exactly
/// its content.
///
/// The semantic entry may be inspected by `gat-engine`; the proof cannot be
/// observed, separated, or manufactured outside `gat-io`.
pub struct PreparedMaterialization {
    entry: Entry,
    proof: Option<crate::file_state::StatProof>,
    preparation: Preparation,
}

/// Reconstructing an evicted object uses the ingest strategy but leaves
/// the desired ID unchanged. Only a new or edited entry needs publication.
enum Preparation {
    Reused,
    Recached,
    /// Matched the desired bytes while a sibling checked or staged the object.
    Shared,
    /// The file already occupied this path in the verified generation.
    Changed,
    New,
}

impl std::fmt::Debug for PreparedMaterialization {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedMaterialization")
            .field("entry", &self.entry)
            .finish_non_exhaustive()
    }
}

impl PreparedMaterialization {
    #[must_use]
    pub const fn entry(&self) -> &Entry {
        &self.entry
    }

    const fn new(entry: Entry, proof: Option<crate::file_state::StatProof>) -> Self {
        Self {
            entry,
            proof,
            preparation: Preparation::New,
        }
    }

    const fn matched(entry: Entry, proof: crate::file_state::StatProof, reuse: CacheReuse) -> Self {
        Self {
            entry,
            proof: Some(proof),
            preparation: match reuse {
                CacheReuse::Existing => Preparation::Reused,
                CacheReuse::Pending => Preparation::Shared,
            },
        }
    }

    pub(super) const fn unchanged_desired(&self) -> bool {
        !matches!(self.preparation, Preparation::Changed | Preparation::New)
    }

    pub(super) const fn proof(&self) -> Option<&crate::file_state::StatProof> {
        self.proof.as_ref()
    }
}

/// One desired-state generation. Its shard catalog and every row read
/// through this connection describe the same validated lock.
#[derive(Debug)]
pub struct PinnedDesired {
    store: StateStore,
    refresh: DesiredRefresh,
}

impl PinnedDesired {
    /// Pin the SQLite read snapshot before releasing the repository lock.
    /// Opening under the same lock keeps this connection's sidecars away from
    /// a database that maintenance is replacing.
    pub fn open(layout: &RepositoryLayout) -> Result<Self, DesiredStateOpenError> {
        let _lock = crate::atomic::RepoLock::acquire_repository(layout)
            .map_err(|source| DesiredStateOpenError::Refresh(source.into()))?;
        let mut store = StateStore::open(layout).map_err(DesiredStateOpenError::Open)?;
        let refresh = store
            .refresh_and_pin_desired_state(layout)
            .map_err(DesiredStateOpenError::Refresh)?;
        Ok(Self { store, refresh })
    }

    #[must_use]
    pub const fn store(&self) -> &StateStore {
        &self.store
    }

    #[must_use]
    pub const fn refresh(&self) -> &DesiredRefresh {
        &self.refresh
    }

    /// Keep the pinned reader after the catalog is no longer needed.
    #[must_use]
    pub fn into_store(self) -> StateStore {
        self.store
    }
}

/// An unlocked, refreshed desired/materialized-state view bound to one
/// repository for its full lifetime.
///
/// Add keeps this session alive across discovery and hashing, then consumes it
/// into [`DesiredMutationSession`] immediately before publication. That
/// transition retains the same `SQLite` connection and never refreshes twice.
pub struct DesiredStateSession<'repo> {
    layout: &'repo RepositoryLayout,
    store: StateStore,
    replacements: ReplacementCheckpoint,
    git: std::cell::OnceCell<GitDiscovery>,
    refresh: DesiredRefresh,
}

impl<'repo> DesiredStateSession<'repo> {
    pub fn open(layout: &'repo RepositoryLayout) -> Result<Self, DesiredStateOpenError> {
        let PinnedDesired { store, refresh } = PinnedDesired::open(layout)?;
        Ok(Self {
            layout,
            store,
            replacements: ReplacementCheckpoint::default(),
            git: std::cell::OnceCell::new(),
            refresh,
        })
    }

    fn git(&self) -> Result<&GitDiscovery, GitDiscoveryError> {
        if let Some(git) = self.git.get() {
            return Ok(git);
        }
        let git = GitDiscovery::open(self.layout)?;
        Ok(self.git.get_or_init(|| git))
    }

    /// Whether `path` is present in the plain-Git index.
    pub fn is_git_tracked(&self, path: &GatPath) -> Result<bool, GitDiscoveryError> {
        Ok(self.git()?.is_tracked(path))
    }

    /// Inspect explicit add inputs under the same storage policy as a walk.
    pub fn inspect_add_path(
        &self,
        cache: &crate::CacheRoot,
        path: &GatPath,
    ) -> Result<crate::WorktreeEntryKind, crate::WorktreePathError> {
        let kind = self.layout.worktree_client().inspect(path)?;
        if kind == crate::WorktreeEntryKind::File && cache.owns_path(self.layout.root_path(), path)
        {
            return Err(crate::WorktreePathError::ForbiddenInfrastructurePath {
                path: path.to_string(),
            });
        }
        Ok(kind)
    }

    /// Discover eligible files without reading state. The bounded preparation
    /// batch looks up only paths that survived selection and deduplication.
    pub fn visit_add_candidates<E: From<GitDiscoveryError>>(
        &self,
        dir: Option<&GatPath>,
        residual: Option<&GatGlobPattern>,
        gatignore: &GatIgnore,
        cache: &crate::CacheRoot,
        exclusions: &mut Vec<AddExclusion>,
        visit: impl FnMut(GatPath) -> Result<(), E>,
    ) -> Result<(), E> {
        self.git()?
            .visit_files(dir, residual, gatignore, cache, exclusions, visit)
    }

    pub fn into_mutation(
        self,
        target: LockShardLevels,
    ) -> Result<DesiredMutationSession<'repo>, DesiredMutationOpenError> {
        let identity = self.refresh.identity();
        let shape_lock = LockStore::acquire_matching_shape(self.layout, target)
            .map_err(DesiredMutationOpenError::Acquire)?;
        let current =
            crate::lock::current_desired_identity_with_prior(self.layout.root_path(), |id| {
                self.refresh
                    .catalog
                    .get(&id)
                    .map(|stored| (stored.identity, stored.proof))
            })
            .map_err(DesiredMutationOpenError::Acquire)?;
        // A checkout can restore the original lock after another command
        // refreshed the ledger. Check both generations under the publication
        // lock, reading the ledger only after dropping the pinned snapshot.
        let ledger = self
            .store
            .release_snapshot()
            .and_then(|()| self.store.desired_identity())
            .map_err(DesiredMutationOpenError::Open)?;
        if current != identity || ledger != identity {
            return Err(DesiredMutationOpenError::Stale);
        }
        Ok(DesiredMutationSession(LockedState {
            layout: self.layout,
            store: self.store,
            shape_lock,
            target,
        }))
    }
}

/// A refreshed state connection with the authority to publish `gat.lock`.
/// Holds the repository lock for its whole lifetime.
struct LockedState<'repo> {
    layout: &'repo RepositoryLayout,
    store: StateStore,
    shape_lock: LockWriteGuard,
    target: LockShardLevels,
}

impl<'repo> LockedState<'repo> {
    fn acquire(
        layout: &'repo RepositoryLayout,
        target: LockShardLevels,
    ) -> Result<Self, DesiredMutationOpenError> {
        let shape_lock = LockStore::acquire_matching_shape(layout, target)
            .map_err(DesiredMutationOpenError::Acquire)?;
        let mut store = StateStore::open(layout).map_err(DesiredMutationOpenError::Open)?;
        store
            .refresh_desired_state(layout)
            .map_err(DesiredMutationOpenError::Refresh)?;
        Ok(Self {
            layout,
            store,
            shape_lock,
            target,
        })
    }

    /// Stage rows, publish the shards `stage` reports as touched, then commit.
    /// Without a touched shard, the lock files stay as they are.
    ///
    /// The error says what became of the lock. Only the renames of several
    /// shards can fail halfway; their previous files are put back then.
    /// `after_publish` runs before the commit if anything was published.
    fn publish<T, E>(
        &mut self,
        stage: impl FnOnce(
            &DesiredStateWrite<'_>,
            LockShardLevels,
        ) -> Result<(T, BTreeSet<LockShardId>), E>,
        after_publish: impl FnOnce() -> Result<(), E>,
    ) -> Result<T, E>
    where
        E: From<StateStoreError> + From<DesiredPublicationError>,
    {
        let write = self.store.begin_desired_write()?;
        let (staged, touched) = stage(&write, self.target)?;
        if touched.is_empty() {
            write.commit()?;
            return Ok(staged);
        }
        let published = write.publish(self.layout, &self.shape_lock, self.target, &touched);
        if let Err(mut error) = published {
            // Dropping the transaction restores the previous rows.
            drop(write);
            if error.lock == LockOutcome::Uncertain && self.restore_shards(&touched) {
                error.lock = LockOutcome::Unchanged;
            }
            return Err(error.into());
        }
        after_publish()?;
        write
            .commit()
            .map_err(|error| DesiredPublicationError::new(LockOutcome::Published, error))?;
        Ok(staged)
    }

    /// Rewrite the files of `shards` from the committed rows. Returns whether
    /// all of them are back. The next refresh records their new stats.
    fn restore_shards(&mut self, shards: &BTreeSet<LockShardId>) -> bool {
        // An interrupted reshape has moved the complete lock aside instead.
        self.shape_lock.can_publish_incrementally()
            && self.store.begin_desired_write().is_ok_and(|write| {
                match write.publish(self.layout, &self.shape_lock, self.target, shards) {
                    Ok(()) => true,
                    Err(error) => error.lock == LockOutcome::Published,
                }
            })
    }
}

/// One lock-stable desired/materialized mutation session bound to one
/// repository.
///
/// Physical publication shape and receipts are private. The same refreshed
/// state connection is retained through desired publication, materialized
/// bookkeeping, and the desired-path walk for `.gitignore`.
pub struct DesiredMutationSession<'repo>(LockedState<'repo>);

/// A move bound to the session whose repository lock protects its source rows.
/// Publication consumes the plan; its paths and collisions cannot be replaced.
pub struct PreparedRepositoryMove<'session, 'repo> {
    session: &'session mut DesiredMutationSession<'repo>,
    movement: super::movement::RepositoryMoveRows,
    collisions: Vec<Entry>,
}

impl PreparedRepositoryMove<'_, '_> {
    pub fn source_paths(&self) -> impl Iterator<Item = &GatPath> {
        self.movement.source_paths()
    }
    #[must_use]
    pub fn collisions(&self) -> &[Entry] {
        &self.collisions
    }

    /// Move both state halves and publish the lock. The caller can roll back
    /// its rename only if the error reports [`LockOutcome::Unchanged`].
    pub fn publish(self) -> Result<(), DesiredPublicationError> {
        let Self {
            session, movement, ..
        } = self;
        session.publish_rows(|write, levels| movement.apply(write, levels))
    }
}

impl<'repo> DesiredMutationSession<'repo> {
    pub fn acquire(
        layout: &'repo RepositoryLayout,
        target: LockShardLevels,
    ) -> Result<Self, DesiredMutationOpenError> {
        LockedState::acquire(layout, target).map(Self)
    }

    pub fn desired_any_subtree(&self, path: &GatPath) -> Result<bool, StateStoreError> {
        self.0.store.desired_any(DesiredQuery::scope(path))
    }

    fn publish_rows(
        &mut self,
        stage: impl FnOnce(
            &DesiredStateWrite<'_>,
            LockShardLevels,
        ) -> Result<BTreeSet<LockShardId>, StateStoreError>,
    ) -> Result<(), DesiredPublicationError> {
        self.0
            .publish(|write, levels| Ok(((), stage(write, levels)?)), || Ok(()))
    }

    pub fn publish_upserts(
        &mut self,
        entries: Vec<PreparedMaterialization>,
    ) -> Result<(), DesiredPublicationError> {
        self.0.store.check_new_paths(
            entries
                .iter()
                .filter(|item| matches!(item.preparation, Preparation::New))
                .map(|item| &item.entry.path),
        )?;
        // Release the preparation window before rendering the new lock.
        self.publish_rows(move |write, levels| write.stage_add(&entries, levels))
    }

    /// Prepare a tracked move while retaining exclusive access to this session.
    /// No plan is returned for an untracked source.
    pub fn prepare_move<'session>(
        &'session mut self,
        src: &GatPath,
        dst: &GatPath,
    ) -> Result<Option<PreparedRepositoryMove<'session, 'repo>>, DesiredPublicationError> {
        let Some(movement) =
            super::movement::RepositoryMoveRows::read(&self.0.store.conn, src, dst)?
        else {
            return Ok(None);
        };
        let mut collisions = Vec::new();
        self.0
            .store
            .with_desired_rows(DesiredQuery::scope(dst), |rows| {
                rows.for_each(|entry| {
                    if !entry.as_borrowed().path.is_or_under(src) {
                        collisions.push(entry.into_owned());
                    }
                })
            })?;
        // A move replaces the entire destination and preserves the source
        // subtree's internal shape. An occupied destination or overlapping
        // source already proves no surviving file can be its parent.
        if collisions.is_empty() && !src.is_or_under(dst) && !dst.is_or_under(src) {
            self.0.store.check_new_paths(std::iter::once(dst))?;
        }
        Ok(Some(PreparedRepositoryMove {
            session: self,
            movement,
            collisions,
        }))
    }

    /// Visit the desired rows in any of `scopes`, once each in path order.
    pub fn visit_desired<'a>(
        &self,
        scopes: impl IntoIterator<Item = DesiredScope<'a>>,
        visit: impl FnMut(LockEntry<'_>),
    ) -> Result<(), StateStoreError> {
        let bounds = scopes.into_iter().map(|scope| match scope {
            DesiredScope::Any => CandidateBound::Any,
            DesiredScope::Subtree(path) => CandidateBound::Scope(path),
            DesiredScope::Prefix(prefix) => CandidateBound::prefix(prefix),
            DesiredScope::Exact(path) => CandidateBound::exact(path),
        });
        self.0
            .store
            .with_desired_rows(DesiredQuery::from_candidate_bounds(bounds), |rows| {
                rows.for_each(visit)
            })
    }

    /// Check whether the files of tracked `paths` can be deleted without losing
    /// local edits, keeping the given order. Reads only files that their
    /// recorded stats cannot prove, and never needs a cached object.
    pub fn check_removals(
        &self,
        cache: &crate::CacheClient,
        source: &WorktreeSource,
        paths: &[GatPath],
    ) -> Result<RemovalCheck, WorktreeMutationError> {
        let mut validation =
            WorktreeValidation::begin(cache, Some(&self.0.store), RecoveryMode::Preview, false)?;
        let mut checked = RemovalCheck::default();
        for window in paths.chunks(VERIFY_WINDOW) {
            let mut candidates = self.0.store.reuse_candidates(window)?;
            let rows: Vec<_> = window
                .iter()
                .filter_map(|path| candidates.remove_entry(path))
                .map(|(path, row)| (Entry { path, oid: row.oid }, row.prior))
                .collect();
            let checks: Vec<_> = rows
                .iter()
                .map(|(entry, prior)| WorktreeCheck::Untracked {
                    entry,
                    prior: prior.as_ref(),
                })
                .collect();
            let batch = validation.verify_files(source, &checks, || {});
            if let Some(error) = batch.state_error {
                return Err(error.into());
            }
            for ((entry, _), file) in rows.into_iter().zip(batch.files) {
                let file = file?;
                match file.kind() {
                    WorktreeStatusKind::Absent => {}
                    WorktreeStatusKind::Differs => checked.edited.push(entry.path),
                    WorktreeStatusKind::Matches
                    | WorktreeStatusKind::MatchesPendingCache
                    | WorktreeStatusKind::MatchesPrior => checked
                        .removable
                        .push(FileRemoval::checked(entry.path, file.guard())),
                }
            }
        }
        Ok(checked)
    }

    /// Stop tracking the exact paths and everything at or below each prefix.
    pub fn publish_removals(
        &mut self,
        exact: &[GatPath],
        prefixes: &[GatPath],
    ) -> Result<(), DesiredPublicationError> {
        self.publish_rows(|write, _| write.stage_removals(exact, prefixes))
    }

    pub fn forget_materialized(&mut self, paths: &[GatPath]) -> Result<(), StateStoreError> {
        self.0.store.remove_exact(paths)
    }

    /// The desired paths and `.gitignore` record of this session's state,
    /// reflecting every publication already made through it.
    pub const fn gitignore_state(&mut self) -> GitIgnoreState<'_> {
        self.0.store.gitignore_state()
    }
}

/// Which files can be deleted, as [`DesiredMutationSession::check_removals`]
/// found them. A path without a file is in neither list.
#[derive(Debug, Default)]
pub struct RemovalCheck {
    pub removable: Vec<FileRemoval>,
    /// Files whose content is neither the desired one nor the one Gat last
    /// placed there.
    pub edited: Vec<GatPath>,
}

/// What [`GitIgnoreState::prove`] found of the reconciliation on record.
pub enum GitIgnoreProof {
    /// It holds: the block of `count` rules is in place.
    Current { count: usize },
    /// It does not. Where the inputs are the recorded ones, `.gitignore`
    /// was read and found changed, and that read is where the next
    /// reconciliation can start from.
    Stale(Option<crate::git::GitIgnoreObservation>),
}

/// One state view's desired paths together with the record of the managed
/// block's last reconciliation. Sync's store and the
/// mutation sessions hand this out so the block is proven and recorded
/// through one path, without exposing their store or publication shape.
pub struct GitIgnoreState<'a> {
    store: &'a mut StateStore,
}

impl GitIgnoreState<'_> {
    /// See [`StateStore::desired_identity`].
    pub fn desired_identity(&self) -> Result<CanonicalDesiredIdentity, StateStoreError> {
        self.store.desired_identity()
    }

    /// Check, as cheaply as it can be told, whether the reconciliation on
    /// record still holds for the inputs `fingerprint` identifies: the
    /// record names them, and one stat of `.gitignore` matches the recorded
    /// proof or, failing that, one read finds the recorded block.
    pub fn prove<E>(
        &mut self,
        layout: &RepositoryLayout,
        fingerprint: [u8; 32],
    ) -> Result<GitIgnoreProof, E>
    where
        E: From<StateStoreError> + From<crate::git::GitIgnoreFileError>,
    {
        let Some(record) = self
            .store
            .gitignore_record()?
            .filter(|record| record.fingerprint == fingerprint)
        else {
            return Ok(GitIgnoreProof::Stale(None));
        };
        Ok(match crate::git::verify_gitignore(layout, &record)? {
            GitIgnoreVerification::Current(refreshed) => {
                if let Some(proof) = refreshed {
                    self.store.refresh_gitignore_proof(proof)?;
                }
                GitIgnoreProof::Current {
                    count: record.count,
                }
            }
            GitIgnoreVerification::Stale(observation) => GitIgnoreProof::Stale(Some(observation)),
        })
    }

    /// Save the input fingerprint, rule count and proof of the published block.
    pub fn record_gitignore_output(
        &mut self,
        fingerprint: [u8; 32],
        count: usize,
        update: crate::git::GitIgnoreUpdate,
    ) -> Result<(), StateStoreError> {
        self.store
            .record_gitignore_output(fingerprint, count, update)
    }

    /// How many paths `gat.lock` tracks.
    pub fn desired_count(&self) -> Result<u64, StateStoreError> {
        self.store.desired_total()
    }

    /// See [`StateStore::walk_desired_paths`].
    pub fn walk_desired_paths<E>(
        &self,
        visit: impl FnMut(GatPathRef<'_>) -> Result<super::DesiredWalk, E>,
    ) -> Result<(), E>
    where
        E: From<StateStoreError>,
    {
        self.store.walk_desired_paths(visit)
    }
}

impl StateStore {
    /// This store's desired paths and `.gitignore` record.
    pub const fn gitignore_state(&mut self) -> GitIgnoreState<'_> {
        GitIgnoreState { store: self }
    }
}

/// Result of replaying one mount transaction's staged desired rows.
///
/// `publication_may_have_landed` is deliberately independent of
/// `imported`: a durable lock-file publication can succeed before the
/// surrounding `SQLite` transaction fails to commit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MountReplayResult {
    pub imported: usize,
    pub publication_may_have_landed: bool,
}

/// One opaque, lock-stable mount state session.
///
/// The session owns the refreshed `SQLite` connection and physical shape lock
/// for its whole lifetime. Callers can ask semantic count/occupancy questions
/// and apply bounded subtree deletion or staged-row replay, but cannot observe
/// flat/sharded shape, `SQLite` cursors, publication evidence, or lock paths.
pub struct MountMutationSession<'repo>(LockedState<'repo>);

impl<'repo> MountMutationSession<'repo> {
    pub fn acquire(
        layout: &'repo RepositoryLayout,
        target: LockShardLevels,
    ) -> Result<Self, DesiredMutationOpenError> {
        LockedState::acquire(layout, target).map(Self)
    }

    pub fn desired_count_subtree(&self, path: &GatPath) -> Result<u64, StateStoreError> {
        self.0.store.desired_count(path)
    }

    /// Look for files that survive removal of the old mount and would
    /// conflict with the new one. Recovery can recognize rows it already
    /// published by inspecting the target in path order.
    pub fn has_mount_conflict<E>(
        &self,
        target: &GatPath,
        old_target: Option<&GatPath>,
        mut already_published: impl FnMut(EntryRef<'_>) -> Result<bool, E>,
    ) -> Result<bool, E>
    where
        E: From<StateStoreError>,
    {
        if let Some(old) = old_target
            && target.is_or_under(old)
        {
            // Only files above the old mount can survive as ancestors.
            return Ok(self.0.store.desired_any(DesiredQuery::ancestors(old))?);
        }
        if self.0.store.desired_any(DesiredQuery::ancestors(target))? {
            return Ok(true);
        }
        self.0
            .store
            .with_desired_rows(DesiredQuery::scope(target), |mut rows| {
                while let Some(allowed) = rows.map_next(|row| {
                    let entry = row.as_borrowed();
                    if old_target.is_some_and(|old| entry.path.is_or_under(old)) {
                        Ok(true)
                    } else {
                        already_published(entry)
                    }
                })? {
                    if !allowed? {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
    }

    /// Delete every desired row under `target` and return their number. The
    /// files stay Gat's: the next sync replaces or removes unedited ones.
    pub fn delete_subtree(&mut self, target: &GatPath) -> Result<usize, DesiredPublicationError> {
        self.0.publish(
            |write, _| {
                let mut touched = BTreeSet::new();
                let removed = write.stage_subtree_removal(target, &mut touched)?;
                Ok((removed, touched))
            },
            || Ok(()),
        )
    }

    /// Give up the files Gat placed under `target`, so that no later sync
    /// removes them.
    pub fn disown_subtree(&mut self, target: &GatPath) -> Result<(), StateStoreError> {
        self.0.store.clear_materialized_prefix(target)
    }

    /// Import bounded windows of entries. They share one transaction, and
    /// each affected shard is published once after the last window.
    ///
    /// `after_publish` runs before the transaction commits and
    /// `after_commit` after it, neither of them for an empty import.
    pub fn replay_windows<E>(
        &mut self,
        mut next_window: impl FnMut() -> Result<Option<Vec<Entry>>, E>,
        result: &mut MountReplayResult,
        after_publish: impl FnOnce() -> Result<(), E>,
        after_commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<StateStoreError> + From<DesiredPublicationError>,
    {
        let imported = self.0.publish(
            |write, levels| {
                let mut imported = 0;
                let mut touched = BTreeSet::new();
                while let Some(entries) = next_window()? {
                    write.stage_entries(&entries, levels, &mut touched)?;
                    imported += entries.len();
                }
                result.publication_may_have_landed = imported != 0;
                Ok((imported, touched))
            },
            after_publish,
        )?;
        if imported != 0 {
            result.imported += imported;
            after_commit()?;
        }
        Ok(())
    }

    /// The desired paths and `.gitignore` record of this session's state.
    pub const fn gitignore_state(&mut self) -> GitIgnoreState<'_> {
        self.0.store.gitignore_state()
    }
}

/// Loads the materialized ledger for integration tests without exposing its
/// `SQLite` rows or connection.
#[cfg(any(test, feature = "test-support"))]
pub fn load_materialized_for_test(layout: &RepositoryLayout) -> Result<Lock, StateStoreError> {
    StateStore::open(layout)?.load_all()
}

/// Seeds the materialized ledger for integration tests and benchmark fixtures
/// without exposing its `SQLite` rows, filesystem proofs, or advisory lock.
#[cfg(any(test, feature = "test-support"))]
pub fn record_materialized_for_test(
    layout: &RepositoryLayout,
    entries: &[Entry],
) -> Result<(), DesiredPublicationError> {
    if entries.is_empty() {
        return Ok(());
    }
    let _guard = crate::atomic::RepoLock::acquire_repository(layout).map_err(LockError::from)?;
    let rows = entries
        .iter()
        .cloned()
        .map(|entry| {
            let proof = crate::worktree::observe_regular_file(layout.root_path(), &entry.path);
            super::MaterializedRow::from_entry(entry, proof)
        })
        .collect::<Vec<_>>();
    StateStore::open(layout)?.upsert_rows(&rows)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CacheClient;
    use crate::lock;
    use crate::state::MaterializedRow;
    use crate::state::test_support;
    use gat_core::oid::Oid;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn repeated_publication_records_each_batch_with_its_lock() {
        let (_temp, layout) = layout();
        let mut session = DesiredMutationSession::acquire(&layout, LockShardLevels::FLAT).unwrap();
        for path in ["first", "second"] {
            session
                .publish_upserts(vec![PreparedMaterialization::new(
                    Entry {
                        path: gp(path),
                        oid: Oid::from_bytes([1; 32]),
                    },
                    None,
                )])
                .unwrap();
        }
        assert_eq!(session.0.store.load_all().unwrap().entries.len(), 2);
    }

    #[test]
    fn upserts_reject_parents_across_windows_and_preserve_both_state_halves() {
        let prepared = |path: &str| {
            PreparedMaterialization::new(
                Entry {
                    path: gp(path),
                    oid: Oid::from_bytes([1; 32]),
                },
                None,
            )
        };
        let conflict = |error| {
            matches!(
                error,
                DesiredPublicationError {
                    lock: LockOutcome::Unchanged,
                    cause: DesiredPublicationCause::Lock(LockError::Domain(
                        gat_core::lock::LockDomainError::DirectoryPrefixConflict { ancestor, descendant }
                    )),
                } if ancestor == "a" && descendant == "a/child"
            )
        };
        for levels in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
            let (_temp, layout) = layout();
            let mut session = DesiredStateSession::open(&layout)
                .unwrap()
                .into_mutation(levels)
                .unwrap();
            // These sibling names sort between the file and its child.
            let mut entries = vec![prepared("a/child")];
            entries.extend(
                (0..crate::state::desired::BULK_ADD_ROWS).map(|i| prepared(&format!("a-{i}"))),
            );
            entries.push(prepared("a"));
            assert!(conflict(session.publish_upserts(entries).unwrap_err()));
            assert!(!LockStore::repository_lock_present(&layout).unwrap());
            assert_eq!(
                session.0.store.load_desired_as_lock().unwrap(),
                Lock::default()
            );
            assert_eq!(session.0.store.load_all().unwrap(), Lock::default());

            session.publish_upserts(vec![prepared("a/child")]).unwrap();
            let original = LockStore::load_repository(&layout).unwrap();
            for count in [0, 512] {
                let mut entries = vec![prepared("a")];
                entries.extend((0..count).map(|i| prepared(&format!("a-{i}"))));
                assert!(conflict(session.publish_upserts(entries).unwrap_err()));
                assert_eq!(session.0.store.load_desired_as_lock().unwrap(), original);
                assert_eq!(session.0.store.load_all().unwrap(), original);
                assert_eq!(LockStore::load_repository(&layout).unwrap(), original);
            }
        }
    }

    #[test]
    fn a_move_can_replace_an_ancestor_of_its_source() {
        let (_temp, layout) = layout();
        let mut session = DesiredStateSession::open(&layout)
            .unwrap()
            .into_mutation(LockShardLevels::FLAT)
            .unwrap();
        let entry = |path| Entry {
            path: gp(path),
            oid: oid('a'),
        };
        session
            .publish_upserts(vec![PreparedMaterialization::new(entry("tree/file"), None)])
            .unwrap();
        let plan = session
            .prepare_move(&gp("tree/file"), &gp("tree"))
            .unwrap()
            .unwrap();
        assert!(plan.collisions().is_empty());
        plan.publish().unwrap();
        let expected = vec![entry("tree")];
        assert_eq!(
            session.0.store.load_desired_as_lock().unwrap().entries,
            expected
        );
        assert_eq!(session.0.store.load_all().unwrap().entries, expected);
        assert_eq!(
            LockStore::load_repository(&layout).unwrap().entries,
            expected
        );
    }

    fn ingest(
        temp: &tempfile::TempDir,
        layout: &RepositoryLayout,
        files: &[GatPath],
    ) -> Result<Vec<PreparedMaterialization>, MaterializationPreparationError> {
        let cache = CacheClient::open(temp.path().join("objects"));
        DesiredStateSession::open(layout)
            .unwrap()
            .prepare_materializations(
                &cache,
                files.to_vec(),
                |_| None,
                &|| false,
                &gat_core::progress::ProgressHandle::default(),
            )
    }

    #[test]
    fn ingest_returns_entries_in_input_order_and_records_every_proof() {
        let (temp, layout) = layout();
        let files = (0..64)
            .map(|i| {
                let path = format!("file-{i:02}");
                std::fs::write(temp.path().join(&path), format!("payload-{i}")).unwrap();
                gp(&path)
            })
            .collect::<Vec<_>>();

        let before = crate::cache::proof_test_support::snapshot();
        let entries = ingest(&temp, &layout, &files).unwrap();
        let after = crate::cache::proof_test_support::snapshot();

        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.entry().path.clone())
                .collect::<Vec<_>>(),
            files
        );
        assert_eq!(after.proof_mutation_rows - before.proof_mutation_rows, 64);
    }

    #[test]
    fn new_paths_with_the_same_content_publish_one_cache_object() {
        let (temp, layout) = layout();
        let paths = (0..64)
            .map(|index| {
                let path = format!("file-{index:02}");
                std::fs::write(temp.path().join(&path), b"shared").unwrap();
                gp(&path)
            })
            .collect::<Vec<_>>();

        let before = crate::cache::proof_test_support::snapshot();
        let entries = ingest(&temp, &layout, &paths).unwrap();
        let after = crate::cache::proof_test_support::snapshot();
        let oid = Oid::from_bytes(*blake3::hash(b"shared").as_bytes());
        assert_eq!(entries.len(), paths.len());
        for (prepared, path) in entries.iter().zip(paths) {
            assert_eq!(prepared.entry().oid, oid);
            assert_eq!(prepared.entry().path, path);
            assert!(!prepared.unchanged_desired());
            assert!(prepared.proof.is_some());
        }
        assert_eq!(after.proof_deltas - before.proof_deltas, 1);
        assert_eq!(after.proof_mutation_rows - before.proof_mutation_rows, 1);
    }

    fn stale_add_copy(
        tracked_source: bool,
    ) -> (tempfile::TempDir, RepositoryLayout, std::path::PathBuf) {
        let (temp, layout) = layout();
        let oid = Oid::from_bytes(*blake3::hash(b"old").as_bytes());
        let object = crate::cache::object::cache_path_oid(&temp.path().join("objects"), &oid);
        let mut lock = Lock {
            entries: vec![Entry {
                path: gp("edit"),
                oid,
            }],
        };
        if tracked_source {
            lock.entries.push(Entry {
                path: gp("source"),
                oid,
            });
        }
        StateStore::publish_repository_for_test(&layout, &lock, LockShardLevels::FLAT).unwrap();
        std::fs::write(temp.path().join("edit"), b"new").unwrap();
        std::fs::write(temp.path().join("source"), b"old").unwrap();
        // Model an edit that kept the exact stat of the previous checkout.
        record_materialized_for_test(&layout, &lock.entries).unwrap();
        assert!(edit_has_proof(&layout));
        (temp, layout, object)
    }

    fn edit_has_proof(layout: &RepositoryLayout) -> bool {
        StateStore::open(layout)
            .unwrap()
            .materialized_rows_for([&GatPath::parse_canonical("edit").unwrap()])
            .unwrap()[0]
            .proof()
            .is_some()
    }

    #[test]
    fn add_retires_disproved_stats_before_a_selected_copy_becomes_visible() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        for tracked_source in [false, true] {
            for source_first in [false, true] {
                let (temp, layout, object) = stale_add_copy(tracked_source);
                let objects = temp.path().join("objects");
                std::fs::write(temp.path().join("last"), b"probe").unwrap();
                let mut paths = [gp("edit"), gp("source"), gp("last")];
                if source_first {
                    paths.swap(0, 1);
                }
                pool.install(|| {
                    let cache = CacheClient::open(objects);
                    DesiredStateSession::open(&layout)
                        .unwrap()
                        .prepare_materializations(
                            &cache,
                            paths.into(),
                            |size| {
                                // The last file starts after both copies have run, while
                                // an independent reader can still inspect the ledger.
                                if size == 5 {
                                    assert!(!object.exists() || !edit_has_proof(&layout));
                                }
                                None
                            },
                            &|| false,
                            &gat_core::progress::ProgressHandle::default(),
                        )
                        .unwrap();
                });
                assert_eq!(std::fs::read(&object).unwrap(), b"old");
                assert!(!edit_has_proof(&layout));
            }
        }
    }

    #[test]
    fn add_drops_pending_objects_if_the_ledger_cannot_retire_a_proof() {
        let (temp, layout, object) = stale_add_copy(true);
        rusqlite::Connection::open(layout.materialized_db_path())
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_update BEFORE UPDATE OF materialized_proof ON state
                 BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
            )
            .unwrap();
        let error = ingest(&temp, &layout, &[gp("edit"), gp("source")]).unwrap_err();
        assert!(matches!(
            error,
            MaterializationPreparationError::Worktree(WorktreeMutationError::Cache(
                crate::CacheError::WorktreeState(_)
            ))
        ));
        assert!(edit_has_proof(&layout));
        assert!(!object.exists());
        assert_eq!(std::fs::read(temp.path().join("edit")).unwrap(), b"new");
    }

    #[test]
    fn add_keeps_a_refutation_if_staging_the_edit_fails() {
        let (temp, layout, object) = stale_add_copy(true);
        let file = temp.path().join("edit");
        let aside = temp.path().join("aside");
        let result = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                let cache = CacheClient::open(temp.path().join("objects"));
                let calls = AtomicUsize::new(0);
                DesiredStateSession::open(&layout)
                    .unwrap()
                    .prepare_materializations(
                        &cache,
                        vec![gp("source"), gp("edit")],
                        |_| {
                            if calls.fetch_add(1, Ordering::Relaxed) == 1 {
                                // The sibling has already disproved its metadata by hashing.
                                std::fs::rename(&file, &aside).unwrap();
                            }
                            None
                        },
                        &|| false,
                        &gat_core::progress::ProgressHandle::default(),
                    )
            });
        assert!(matches!(
            result,
            Err(MaterializationPreparationError::Ingest(_))
        ));
        std::fs::rename(aside, file).unwrap();
        assert!(!edit_has_proof(&layout));
        assert_eq!(std::fs::read(object).unwrap(), b"old");
    }

    #[test]
    fn a_later_reuse_failure_does_not_block_preparation_of_an_earlier_new_file() {
        let (temp, layout) = layout();
        let tracked = Entry {
            path: gp("tracked"),
            oid: Oid::from_bytes(*blake3::hash(b"old").as_bytes()),
        };
        let lock = Lock {
            entries: vec![tracked.clone()],
        };
        StateStore::publish_repository_for_test(&layout, &lock, LockShardLevels::FLAT).unwrap();
        std::fs::write(temp.path().join("fresh"), b"new").unwrap();
        std::fs::write(temp.path().join("tracked"), b"old").unwrap();
        let objects = temp.path().join("objects");
        let invalid = crate::cache::object::cache_path_oid(&objects, &tracked.oid);
        std::fs::create_dir_all(&invalid).unwrap();

        let error = ingest(&temp, &layout, &[gp("fresh"), tracked.path]).unwrap_err();
        assert!(matches!(
            error,
            MaterializationPreparationError::Worktree(WorktreeMutationError::Cache(
                crate::CacheError::EntryUnreadable { path, .. }
            ))
                if path == invalid
        ));
        let fresh = Oid::from_bytes(*blake3::hash(b"new").as_bytes());
        assert_eq!(
            CacheClient::open(objects).verify(&fresh).unwrap(),
            crate::ObjectVerification::Valid
        );
        assert_eq!(LockStore::load_repository(&layout).unwrap(), lock);
    }

    #[test]
    fn ingest_reports_the_lowest_index_failure_and_records_earlier_proofs() {
        let (temp, layout) = layout();
        let files = (0..200)
            .map(|i| {
                let path = format!("file-{i:03}");
                if i != 37 && i != 150 {
                    std::fs::write(temp.path().join(&path), format!("payload-{i}")).unwrap();
                }
                gp(&path)
            })
            .collect::<Vec<_>>();

        let before = crate::cache::proof_test_support::snapshot();
        let error = ingest(&temp, &layout, &files).unwrap_err();
        let after = crate::cache::proof_test_support::snapshot();

        let message = format!("{error:?}");
        assert!(message.contains("file-037"), "{message}");
        assert!(!message.contains("file-150"), "{message}");
        assert!(after.proof_mutation_rows - before.proof_mutation_rows >= 37);
    }

    #[test]
    fn mixed_add_records_matches_without_reindexing_and_rolls_back_as_one() {
        let (temp, layout) = layout();
        let files = [gp("new"), gp("tracked")];
        let original = Lock {
            entries: vec![Entry {
                path: files[1].clone(),
                oid: Oid::from_bytes(*blake3::hash(b"payload").as_bytes()),
            }],
        };
        let flat = LockShardLevels::FLAT;
        StateStore::publish_repository_for_test(&layout, &original, flat).unwrap();
        for path in &files {
            std::fs::write(temp.path().join(path.as_str()), b"payload").unwrap();
        }
        let first = ingest(&temp, &layout, &files).unwrap();
        let retry = ingest(&temp, &layout, &files).unwrap();
        let mut session = DesiredMutationSession::acquire(&layout, flat).unwrap();
        session
            .0.store
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER reject_reindex BEFORE UPDATE OF target_oid, desired_shard_id ON state
                 WHEN OLD.path = 'tracked'
                 BEGIN SELECT RAISE(ABORT, 'unexpected target assignment'); END;
                 CREATE TEMP TRIGGER reject_new BEFORE INSERT ON state
                 WHEN NEW.path = 'new'
                 BEGIN SELECT RAISE(ABORT, 'injected add failure'); END;",
            )
            .unwrap();
        assert!(session.publish_upserts(first).is_err());
        assert_eq!(LockStore::load_all(layout.root_path()).unwrap(), original);
        assert_eq!(session.0.store.load_desired_as_lock().unwrap(), original);
        assert!(session.0.store.load_all().unwrap().entries.is_empty());

        session
            .0
            .store
            .conn
            .execute_batch("DROP TRIGGER reject_new")
            .unwrap();
        session.publish_upserts(retry).unwrap();
        let published = LockStore::load_all(layout.root_path()).unwrap();
        assert_eq!(published.entries.len(), files.len());
        assert_eq!(session.0.store.load_all().unwrap(), published);
        assert_eq!(session.0.store.load_desired_as_lock().unwrap(), published);
    }

    #[test]
    fn failed_add_rolls_back_both_halves_before_publishing_the_lock() {
        let flat = LockShardLevels::FLAT;
        let sharded = LockShardLevels::new(1).unwrap();
        for (target, fresh) in [(flat, false), (sharded, false), (sharded, true)] {
            let (_temp, layout) = layout();
            let mut original = Lock::default();
            if !fresh {
                original.entries.push(Entry {
                    path: gp("old"),
                    oid: oid('a'),
                });
                StateStore::publish_repository_for_test(&layout, &original, flat).unwrap();
            }
            let mut session = DesiredMutationSession::acquire(&layout, target).unwrap();
            let entries = || {
                (0..8200)
                    .map(|i| {
                        PreparedMaterialization::new(
                            Entry {
                                path: gp(&format!("file-{i:05}")),
                                oid: oid('b'),
                            },
                            None,
                        )
                    })
                    .collect()
            };
            // The late failure occurs after an entire SQL batch succeeded.
            session
                .0
                .store
                .conn
                .execute_batch(
                    "CREATE TEMP TRIGGER reject_recording BEFORE INSERT ON state
                     WHEN NEW.path = 'file-08199' AND NEW.materialized_oid IS NOT NULL
                     BEGIN SELECT RAISE(ABORT, 'injected recording failure'); END;",
                )
                .unwrap();
            assert!(session.publish_upserts(entries()).is_err());
            assert_eq!(session.0.store.load_desired_as_lock().unwrap(), original);
            assert!(session.0.store.load_all().unwrap().entries.is_empty());
            if fresh {
                assert!(!LockStore::repository_lock_present(&layout).unwrap());
            } else {
                assert_eq!(LockStore::load_all(layout.root_path()).unwrap(), original);
            }

            session
                .0
                .store
                .conn
                .execute_batch("DROP TRIGGER reject_recording")
                .unwrap();
            session.publish_upserts(entries()).unwrap();
            assert_eq!(session.0.store.load_all().unwrap().entries.len(), 8200);
            let lock = LockStore::load_all(layout.root_path()).unwrap();
            assert_eq!(lock.entries.len(), 8200 + original.entries.len());
            let desired = session.0.store.load_desired_as_lock().unwrap();
            assert!(desired.entries.iter().eq(lock.ordered_entries().rows()));
        }
    }

    #[test]
    fn move_records_both_halves_and_rolls_back_failed_materialization() {
        for initial in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
            for target in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
                let (_temp, layout) = layout();
                let original = Lock {
                    entries: vec![
                        Entry {
                            path: gp("source/a"),
                            oid: oid('1'),
                        },
                        Entry {
                            path: gp("target/stale"),
                            oid: oid('3'),
                        },
                    ],
                };
                StateStore::publish_repository_for_test(&layout, &original, initial).unwrap();
                let proof = crate::file_state::StatProof::for_test(42, -7, 123);
                let mut rows = [
                    ("source/a", '2'),
                    ("source/untracked", '4'),
                    ("target/stale", '5'),
                    ("target/materialized-only", '6'),
                ]
                .map(|(path, value)| MaterializedRow {
                    path: gp(path),
                    oid: oid(value),
                    proof: Some(proof),
                });
                rows.sort_by(|a, b| a.path.cmp(&b.path));
                StateStore::open(&layout)
                    .unwrap()
                    .upsert_rows(&rows)
                    .unwrap();
                let src = gp("source");
                let dst = gp("target");
                let mut session = DesiredMutationSession::acquire(&layout, target).unwrap();
                assert!(
                    session
                        .prepare_move(&gp("source/untracked"), &dst)
                        .unwrap()
                        .is_none()
                );
                {
                    let prepared = session.prepare_move(&src, &dst).unwrap().unwrap();
                    assert_eq!(
                        prepared.source_paths().collect::<Vec<_>>(),
                        vec![&original.entries[0].path]
                    );
                    assert_eq!(prepared.collisions(), &original.entries[1..]);
                    // Dropping an unpublished plan leaves the source available for retry.
                }
                session
                    .0
                    .store
                    .conn
                    .execute_batch(
                        "CREATE TEMP TRIGGER reject_move BEFORE INSERT ON state
                     WHEN NEW.path = 'target/a' AND NEW.materialized_oid IS NOT NULL
                     BEGIN SELECT RAISE(ABORT, 'injected materialized move failure'); END;",
                    )
                    .unwrap();
                assert!(
                    session
                        .prepare_move(&src, &dst)
                        .unwrap()
                        .unwrap()
                        .publish()
                        .is_err()
                );
                let mut on_disk = LockStore::load_repository(&layout).unwrap();
                on_disk.entries.sort_by(|a, b| a.path.cmp(&b.path));
                assert_eq!(on_disk.entries, original.entries);
                assert_eq!(
                    session.0.store.load_desired_as_lock().unwrap().entries,
                    original.entries
                );
                let materialized = session.0.store.load_all_raw().unwrap();
                assert_eq!(materialized.len(), rows.len());
                for (actual, expected) in materialized.iter().zip(&rows) {
                    assert_eq!(
                        (&actual.path, actual.oid, actual.proof),
                        (&expected.path, expected.oid, expected.proof)
                    );
                }
                drop(session);

                let mut session = DesiredMutationSession::acquire(&layout, target).unwrap();
                session
                    .prepare_move(&src, &dst)
                    .unwrap()
                    .unwrap()
                    .publish()
                    .unwrap();
                let desired = LockStore::load_repository(&layout).unwrap();
                assert_eq!(
                    desired.entries,
                    vec![Entry {
                        path: gp("target/a"),
                        oid: oid('1')
                    }]
                );
                assert_eq!(
                    session.0.store.load_desired_as_lock().unwrap().entries,
                    desired.entries
                );
                let materialized = session.0.store.load_all_raw().unwrap();
                assert_eq!(
                    materialized
                        .iter()
                        .map(|row| (row.path.as_str(), row.oid))
                        .collect::<Vec<_>>(),
                    vec![
                        ("target/a", oid('2')),
                        ("target/materialized-only", oid('6')),
                        ("target/untracked", oid('4'))
                    ]
                );
                assert!(materialized.iter().all(|row| row.proof == Some(proof)));
            }
        }
    }

    #[derive(Debug, thiserror::Error)]
    enum PublishError {
        #[error(transparent)]
        State(#[from] StateStoreError),
        #[error(transparent)]
        Publication(#[from] DesiredPublicationError),
        #[error("injected after filesystem publication")]
        InjectedAfterPublish,
    }

    fn layout() -> (tempfile::TempDir, RepositoryLayout) {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        (temp, layout)
    }

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    fn oid(byte: char) -> Oid {
        Oid::from_hex(&byte.to_string().repeat(64)).unwrap()
    }

    #[test]
    fn reuse_partition_proves_desired_candidates_and_hashes_the_rest_in_input_order() {
        let (temp, layout) = layout();
        let content = b"tracked content";
        let oid = Oid::from_bytes(*blake3::hash(content).as_bytes());
        let lock = Lock {
            entries: ["known", "looked-up", "changed"]
                .map(|path| Entry {
                    path: gp(path),
                    oid,
                })
                .to_vec(),
        };
        StateStore::publish_repository_for_test(&layout, &lock, LockShardLevels::FLAT).unwrap();
        for path in ["known", "looked-up", "new"] {
            std::fs::write(temp.path().join(path), content).unwrap();
        }
        std::fs::write(temp.path().join("changed"), b"local edits").unwrap();
        let session = DesiredStateSession::open(&layout).unwrap();
        let cache = CacheClient::open(temp.path().join("objects"));
        cache.writer().ingest(&content[..]).unwrap();
        let prepared = session
            .prepare_materializations(
                &cache,
                vec![gp("looked-up"), gp("new"), gp("known"), gp("changed")],
                |_| None,
                &|| false,
                &gat_core::progress::ProgressHandle::default(),
            )
            .unwrap();
        let actual: Vec<_> = prepared
            .iter()
            .map(|entry| (entry.entry().path.as_str(), entry.unchanged_desired()))
            .collect();
        assert_eq!(
            actual,
            [
                ("looked-up", true),
                ("new", false),
                ("known", true),
                ("changed", false)
            ]
        );
    }

    #[test]
    fn mutation_sessions_walk_desired_paths_past_skipped_directories() {
        for depth in [0, 2] {
            let (_temp, layout) = layout();
            let target = LockShardLevels::new(depth).unwrap();
            let lock = Lock {
                entries: ["data/a", "data/sub/b", "data0/c", "keep"]
                    .into_iter()
                    .map(|path| Entry {
                        path: gp(path),
                        oid: oid('a'),
                    })
                    .collect(),
            };
            StateStore::publish_repository_for_test(&layout, &lock, target).unwrap();
            // Skips below `data` on meeting a path there.
            let walk = |state: GitIgnoreState<'_>| {
                let mut visited = Vec::new();
                state
                    .walk_desired_paths(|path| -> Result<_, StateStoreError> {
                        visited.push(path.as_str().to_string());
                        Ok(if path.starts_with("data/") {
                            crate::DesiredWalk::SkipBelow(gp("data"))
                        } else {
                            crate::DesiredWalk::Next
                        })
                    })
                    .unwrap();
                visited
            };
            let sought = ["data/a", "data0/c", "keep"];
            let mut session = DesiredMutationSession::acquire(&layout, target).unwrap();
            assert_eq!(walk(session.gitignore_state()), sought);
            drop(session);
            let mut session = MountMutationSession::acquire(&layout, target).unwrap();
            assert_eq!(walk(session.gitignore_state()), sought);
        }
    }

    #[test]
    fn reuse_reads_only_selected_paths_even_when_their_span_covers_the_whole_lock() {
        let temp = test_support_git::empty_git_repo();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let entries = ["a", "m1", "m3", "z"]
            .map(|name| Entry {
                path: gp(name),
                oid: oid('a'),
            })
            .to_vec();
        StateStore::publish_repository_for_test(&layout, &Lock { entries }, LockShardLevels::FLAT)
            .unwrap();
        for name in ["a", "m1", "m2", "m3", "z"] {
            std::fs::write(temp.path().join(name), b"x").unwrap();
        }
        let session = DesiredStateSession::open(&layout).unwrap();
        for (pattern, expected, stored) in [
            ("m*", vec![gp("m1"), gp("m2"), gp("m3")], 2),
            ("*3", vec![gp("m3")], 1),
            ("*2", vec![gp("m2")], 0),
            ("[az]", vec![gp("a"), gp("z")], 2),
        ] {
            let glob = GatGlobPattern::parse(pattern).unwrap();
            let before = test_support::snapshot();
            let candidates = discover(
                &session,
                Some(&glob),
                &GatIgnore::default(),
                &mut Vec::new(),
            );
            assert_eq!(candidates, expected);
            assert_eq!(test_support::snapshot(), before);
            session.store.reuse_candidates(&candidates).unwrap();
            let after = test_support::snapshot();
            assert_eq!(after.statements - before.statements, 1, "{pattern}");
            assert_eq!(
                after.candidate_rows - before.candidate_rows,
                stored,
                "{pattern}"
            );
        }
    }

    fn discover(
        session: &DesiredStateSession<'_>,
        glob: Option<&GatGlobPattern>,
        ignore: &GatIgnore,
        exclusions: &mut Vec<AddExclusion>,
    ) -> Vec<GatPath> {
        let mut files = Vec::new();
        session
            .visit_add_candidates::<GitDiscoveryError>(
                None,
                glob,
                ignore,
                &session.layout.resolve_cache_root(None),
                exclusions,
                |path| {
                    files.push(path);
                    Ok(())
                },
            )
            .unwrap();
        files
    }

    #[test]
    fn ignored_directory_summaries_do_not_query_each_desired_subtree() {
        let temp = test_support_git::empty_git_repo();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        std::fs::write(temp.path().join(".gatignore"), "data/d*/\n").unwrap();
        let entries = (0..10)
            .map(|index| {
                let directory = format!("data/d{index:02}");
                std::fs::create_dir_all(temp.path().join(&directory)).unwrap();
                std::fs::write(
                    temp.path().join(format!("{directory}/kept.txt")),
                    b"tracked",
                )
                .unwrap();
                std::fs::write(temp.path().join(format!("{directory}/new.bin")), b"unseen")
                    .unwrap();
                Entry {
                    path: gp(&format!("{directory}/kept.txt")),
                    oid: oid('a'),
                }
            })
            .collect();
        StateStore::publish_repository_for_test(&layout, &Lock { entries }, LockShardLevels::FLAT)
            .unwrap();
        let session = DesiredStateSession::open(&layout).unwrap();
        let ignore = GatIgnore::load(&layout).unwrap();
        let glob = GatGlobPattern::parse("**/*.bin").unwrap();
        let mut exclusions = Vec::new();
        let before = test_support::snapshot();
        let candidates = discover(&session, Some(&glob), &ignore, &mut exclusions);
        let after = test_support::snapshot();
        assert!(candidates.is_empty());
        assert_eq!(after, before, "an empty walk needs no desired-state query");
        let ignored = exclusions
            .iter()
            .find(|item| item.reason == crate::AddExclusionReason::GatIgnore)
            .unwrap();
        assert_eq!(ignored.files, 0, "pruned files must stay unvisited");
        assert_eq!(ignored.directories, 10);
    }

    #[test]
    fn git_ignore_rules_do_not_hide_files_from_an_add() {
        let temp = test_support_git::empty_git_repo();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        std::fs::write(temp.path().join(".gitignore"), "/data/\n*.bin\n").unwrap();
        std::fs::write(temp.path().join(".git/info/exclude"), "/more/\n").unwrap();
        for path in ["data/a.bin", "more/b.txt", "c.bin"] {
            let full = temp.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, b"x").unwrap();
        }
        let session = DesiredStateSession::open(&layout).unwrap();
        let mut exclusions = Vec::new();

        let candidates = discover(&session, None, &GatIgnore::default(), &mut exclusions);

        let paths: Vec<_> = candidates.iter().map(GatPath::as_str).collect();
        assert_eq!(paths, ["c.bin", "data/a.bin", "more/b.txt"]);
        // `.gitignore` itself is never a candidate, and no news.
        assert!(exclusions.is_empty());
    }

    #[test]
    fn root_removal_streams_without_retaining_a_full_lock() {
        for depth in [0, 2] {
            let (_temp, layout) = layout();
            let target = LockShardLevels::new(depth).unwrap();
            let lock = Lock {
                entries: (0..129)
                    .map(|i| Entry {
                        path: gp(&format!("data/{i:03}.bin")),
                        oid: oid('a'),
                    })
                    .collect(),
            };
            StateStore::publish_repository_for_test(&layout, &lock, target).unwrap();
            let mut mutation = DesiredMutationSession::acquire(&layout, target).unwrap();
            let mut paths = Vec::new();
            mutation
                .visit_desired([DesiredScope::Any], |entry| {
                    assert!(matches!(entry, LockEntry::Borrowed(_)));
                    paths.push(entry.into_owned().path);
                })
                .unwrap();
            assert_eq!(paths.len(), 129);
            mutation.publish_removals(&paths, &[]).unwrap();
            assert!(
                LockStore::load_all(layout.root_path())
                    .unwrap()
                    .entries
                    .is_empty()
            );
        }
    }

    /// Publish `entries` in one shape and open a mutation that calls for another.
    fn published_mutation<'repo>(
        layout: &'repo RepositoryLayout,
        entries: &[Entry],
        (current, target): (u8, u8),
    ) -> DesiredMutationSession<'repo> {
        let lock = Lock {
            entries: entries.to_vec(),
        };
        let levels = |depth| LockShardLevels::new(depth).unwrap();
        StateStore::publish_repository_for_test(layout, &lock, levels(current)).unwrap();
        DesiredMutationSession::acquire(layout, levels(target)).unwrap()
    }

    fn published_entries(session: &DesiredMutationSession<'_>) -> Vec<Entry> {
        let mut published = LockStore::load_all(session.0.layout.root_path())
            .unwrap()
            .entries;
        published.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            session.0.store.load_desired_as_lock().unwrap().entries,
            published
        );
        published
    }

    const SHAPES: [(u8, u8); 4] = [(0, 0), (2, 2), (0, 2), (2, 0)];

    fn entries<const N: usize>(rows: [(&str, char); N]) -> [Entry; N] {
        rows.map(|(path, content)| Entry {
            path: gp(path),
            oid: oid(content),
        })
    }

    #[test]
    fn a_removal_combines_exact_paths_and_prefixes_in_every_shape() {
        for shape in SHAPES {
            let (_temp, layout) = layout();
            let rows = entries([
                ("exact", 'a'),
                ("keep", 'b'),
                ("tree/a", 'c'),
                ("tree/b", 'd'),
            ]);
            let mut session = published_mutation(&layout, &rows, shape);
            session
                .publish_removals(&[gp("exact")], &[gp("tree")])
                .unwrap();
            assert_eq!(published_entries(&session), [rows[1].clone()], "{shape:?}");
            assert_eq!(
                LockStore::current_repository_shard_levels(&layout).unwrap(),
                Some(LockShardLevels::new(shape.1).unwrap())
            );
        }
    }

    #[test]
    fn a_failed_state_write_leaves_the_lock_intact_in_every_shape() {
        for shape in SHAPES {
            let (_temp, layout) = layout();
            let rows = entries([("keep", 'a'), ("removed", 'b')]);
            let mut session = published_mutation(&layout, &rows, shape);
            session
                .0
                .store
                .conn
                .execute_batch(
                    "CREATE TEMP TRIGGER reject_removal BEFORE DELETE ON state
                     BEGIN SELECT RAISE(ABORT, 'rejected'); END;",
                )
                .unwrap();
            assert!(matches!(
                session.publish_removals(&[gp("removed")], &[]),
                Err(DesiredPublicationError {
                    lock: LockOutcome::Unchanged,
                    cause: DesiredPublicationCause::State(_),
                })
            ));
            assert_eq!(published_entries(&session), rows, "{shape:?}");
        }
    }

    /// Entries at one shard level: `[kept, moved]` in one shard, and a new
    /// name for `moved` whose shard is published after it.
    fn move_across_shards() -> ([Entry; 2], GatPath, LockShardId) {
        let levels = LockShardLevels::new(1).unwrap();
        let shard = |path: &GatPath| LockShardId::for_path(path, levels);
        let names = |prefix: &'static str| (0..).map(move |n| gp(&format!("{prefix}{n}")));
        let moved = gp("moved");
        let kept = names("kept")
            .find(|path| shard(path) == shard(&moved))
            .unwrap();
        let target = names("target")
            .find(|path| shard(path) > shard(&moved))
            .unwrap();
        let entries = [kept, moved].map(|path| Entry {
            path,
            oid: oid('a'),
        });
        let destination = shard(&target);
        (entries, target, destination)
    }

    /// Publish shards in order on this thread, where faults are armed.
    fn in_shard_order<T: Send>(run: impl FnOnce() -> T + Send) -> T {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(run)
    }

    #[test]
    fn a_failure_between_shard_renames_puts_the_previous_files_back() {
        in_shard_order(|| {
            let (_temp, layout) = layout();
            let (rows, target, destination) = move_across_shards();
            let mut session = published_mutation(&layout, &rows, (1, 1));
            let _fault = gat_core::fault::armed(&format!("publishing {destination}"));
            let plan = session.prepare_move(&rows[1].path, &target).unwrap();
            let error = plan.unwrap().publish().unwrap_err();
            assert_eq!(error.lock, LockOutcome::Unchanged, "{error:?}");
            let mut expected = rows.to_vec();
            expected.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            assert_eq!(published_entries(&session), expected);
            assert!(
                !layout
                    .root_path()
                    .join(destination.canonical().as_str())
                    .exists()
            );

            // The files put back are as good as the ones they replace.
            let plan = session.prepare_move(&rows[1].path, &target).unwrap();
            plan.unwrap().publish().unwrap();
            assert!(
                published_entries(&session)
                    .iter()
                    .any(|entry| entry.path == target)
            );
        });
    }

    #[test]
    fn a_failed_commit_after_publication_reports_the_published_lock() {
        for shape in SHAPES {
            let (_temp, layout) = layout();
            let rows = entries([("keep", 'a'), ("removed", 'b')]);
            let mut session = published_mutation(&layout, &rows, shape);
            // Deferred constraints are checked by the commit.
            session
                .0
                .store
                .conn
                .execute_batch(
                    "CREATE TEMP TABLE parent (id INTEGER PRIMARY KEY);
                     CREATE TEMP TABLE child (id REFERENCES parent DEFERRABLE INITIALLY DEFERRED);
                     CREATE TEMP TRIGGER reject_commit AFTER DELETE ON main.state
                     BEGIN INSERT INTO child VALUES (1); END;",
                )
                .unwrap();
            let error = session.publish_removals(&[gp("removed")], &[]).unwrap_err();
            assert_eq!(error.lock, LockOutcome::Published, "{shape:?}: {error:?}");
            assert_eq!(
                LockStore::load_all(layout.root_path()).unwrap().entries,
                [rows[0].clone()]
            );
            drop(session);
            // The next refresh derives the rows from the published lock.
            let levels = LockShardLevels::new(shape.1).unwrap();
            let session = DesiredMutationSession::acquire(&layout, levels).unwrap();
            assert_eq!(published_entries(&session), [rows[0].clone()]);
        }
    }

    #[test]
    fn a_flat_move_streams_every_row_once_from_the_ledger() {
        let (_temp, layout) = layout();
        let rows = entries([("keep", 'a'), ("source/a", 'b'), ("target/stale", 'c')]);
        let mut session = published_mutation(&layout, &rows, (0, 0));
        let plan = session
            .prepare_move(&gp("source"), &gp("target"))
            .unwrap()
            .unwrap();
        assert_eq!(plan.collisions(), [rows[2].clone()]);
        lock::flat_publish_test_support::reset_flat_shard_publish_counters();
        let owned = gat_core::lock::test_probes::owned_entries();
        plan.publish().unwrap();
        assert_eq!(gat_core::lock::test_probes::owned_entries(), owned);
        assert_eq!(
            lock::flat_publish_test_support::flat_shard_publish_calls(),
            1
        );
        assert_eq!(
            lock::flat_publish_test_support::max_retained_flat_publish_rows(),
            1
        );
    }

    #[test]
    fn a_move_replaces_the_destination_and_keeps_overlapping_rows_in_every_shape() {
        for shape in SHAPES {
            for (src, dst, expected) in [
                ("tree", "new", ["new/a", "new/sub/b", "outside"].as_slice()),
                (
                    "tree",
                    "tree/sub",
                    &["outside", "tree/sub/a", "tree/sub/sub/b"],
                ),
                ("tree/sub", "tree", &["outside", "tree/b"]),
                ("tree/a", "outside", &["outside", "tree/sub/b"]),
                ("tree", "tree", &["outside", "tree/a", "tree/sub/b"]),
            ] {
                let (_temp, layout) = layout();
                let rows = entries([("outside", 'a'), ("tree/a", 'b'), ("tree/sub/b", 'c')]);
                let mut session = published_mutation(&layout, &rows, shape);
                let plan = session.prepare_move(&gp(src), &gp(dst)).unwrap().unwrap();
                plan.publish().unwrap();
                let published = published_entries(&session);
                let paths: Vec<_> = published.iter().map(|entry| entry.path.as_str()).collect();
                assert_eq!(paths, expected, "{shape:?}: {src} -> {dst}");
                for entry in &published {
                    let source = if entry.path.is_or_under(&gp(dst)) {
                        entry.path.with_replaced_prefix(&gp(dst), &gp(src))
                    } else {
                        entry.path.clone()
                    };
                    let original = rows.iter().find(|row| row.path == source).unwrap();
                    assert_eq!(entry.oid, original.oid);
                }
            }
        }
    }

    #[test]
    fn a_move_of_an_untracked_source_has_no_plan() {
        let (_temp, layout) = layout();
        let rows = entries([("tree/a", 'a')]);
        let mut session = published_mutation(&layout, &rows, (0, 0));
        assert!(
            session
                .prepare_move(&gp("missing"), &gp("tree"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn mount_session_deletes_a_subtree_and_repeats_idempotently() {
        for depth in [0, 1, 2] {
            let (_temp, layout) = layout();
            let target_shape = LockShardLevels::new(depth).unwrap();
            let mut entries = (0..23)
                .map(|index| Entry {
                    path: gp(&format!("mounted/file-{index:02}.bin")),
                    oid: oid('a'),
                })
                .collect::<Vec<_>>();
            let neighbor = Entry {
                path: gp("mounted-neighbor/file.bin"),
                oid: oid('b'),
            };
            entries.push(neighbor.clone());
            StateStore::publish_repository_for_test(
                &layout,
                &Lock {
                    entries: entries.clone(),
                },
                target_shape,
            )
            .unwrap();
            record_materialized_for_test(&layout, &entries).unwrap();

            let mut session = MountMutationSession::acquire(&layout, target_shape).unwrap();
            assert_eq!(session.desired_count_subtree(&gp("mounted")).unwrap(), 23);
            assert_eq!(session.delete_subtree(&gp("mounted")).unwrap(), 23);
            assert_eq!(session.desired_count_subtree(&gp("mounted")).unwrap(), 0);
            assert_eq!(session.delete_subtree(&gp("mounted")).unwrap(), 0);
            // The files are still there to replace.
            assert_eq!(
                load_materialized_for_test(&layout).unwrap().entries.len(),
                entries.len()
            );
            session.disown_subtree(&gp("mounted")).unwrap();
            assert_eq!(
                load_materialized_for_test(&layout).unwrap().entries,
                vec![neighbor.clone()]
            );
            assert_eq!(
                LockStore::load_all(layout.root_path()).unwrap().entries,
                vec![neighbor]
            );
        }
    }

    #[test]
    fn mount_session_disowns_files_without_desired_rows() {
        let (_temp, layout) = layout();
        let target_shape = LockShardLevels::new(0).unwrap();
        let entries = vec![Entry {
            path: gp("mounted/stale.bin"),
            oid: oid('a'),
        }];
        record_materialized_for_test(&layout, &entries).unwrap();

        let mut session = MountMutationSession::acquire(&layout, target_shape).unwrap();
        session.disown_subtree(&gp("mounted")).unwrap();
        assert!(
            load_materialized_for_test(&layout)
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn mount_session_replays_bounded_windows_in_one_commit() {
        for depth in [0, 1, 2] {
            let (_temp, layout) = layout();
            let target_shape = LockShardLevels::new(depth).unwrap();
            let mut session = MountMutationSession::acquire(&layout, target_shape).unwrap();
            let mut windows = (0..4)
                .map(|window| {
                    (0..3)
                        .map(|row| Entry {
                            path: gp(&format!("mounted/{window}-{row}.bin")),
                            oid: oid('b'),
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<std::collections::VecDeque<_>>();
            let expected: Vec<_> = windows.iter().flatten().cloned().collect();
            let mut result = MountReplayResult::default();
            let mut publications = 0usize;
            session
                .replay_windows::<PublishError>(
                    || Ok(windows.pop_front()),
                    &mut result,
                    || Ok(()),
                    || {
                        publications += 1;
                        Ok(())
                    },
                )
                .unwrap();

            assert!(windows.is_empty());
            assert_eq!(result.imported, 12);
            assert!(result.publication_may_have_landed);
            assert_eq!(publications, 1);
            assert_eq!(session.desired_count_subtree(&gp("mounted")).unwrap(), 12);
            let mut published = LockStore::load_all(layout.root_path()).unwrap().entries;
            published.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            assert_eq!(published, expected);
            assert_eq!(
                session.0.store.load_desired_as_lock().unwrap().entries,
                expected
            );
        }
    }

    #[test]
    fn mount_replay_publishes_a_shared_shard_only_once_across_input_windows() {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                let (_temp, layout) = layout();
                let levels = LockShardLevels::new(1).unwrap();
                let shard = LockShardId::for_path(&gp("mounted/seed"), levels);
                let entries: Vec<_> = (0..)
                    .map(|index| gp(&format!("mounted/{index:06}.bin")))
                    .filter(|path| LockShardId::for_path(path, levels) == shard)
                    .take(12)
                    .map(|path| Entry {
                        path,
                        oid: oid('b'),
                    })
                    .collect();
                let mut windows = entries.chunks(3);
                let mut session = MountMutationSession::acquire(&layout, levels).unwrap();
                let before = lock::test_support::render_entries_calls();
                let mut result = MountReplayResult::default();
                session
                    .replay_windows::<PublishError>(
                        || Ok(windows.next().map(<[Entry]>::to_vec)),
                        &mut result,
                        || Ok(()),
                        || Ok(()),
                    )
                    .unwrap();
                assert_eq!(result.imported, entries.len());
                assert_eq!(lock::test_support::render_entries_calls() - before, 1);
                assert_eq!(
                    LockStore::load_all(layout.root_path()).unwrap().entries,
                    entries
                );
            });
    }

    #[test]
    fn mount_deletion_recovers_after_a_shard_fails_to_publish() {
        let (_temp, layout) = layout();
        let levels = LockShardLevels::new(1).unwrap();
        let mut entries = ["mounted/first", "mounted/second"].map(|path| Entry {
            path: gp(path),
            oid: oid('c'),
        });
        entries.sort_by_key(|entry| LockShardId::for_path(&entry.path, levels));
        let shards = entries
            .each_ref()
            .map(|entry| LockShardId::for_path(&entry.path, levels));
        assert_ne!(shards[0], shards[1]);
        StateStore::publish_repository_for_test(
            &layout,
            &Lock {
                entries: entries.to_vec(),
            },
            levels,
        )
        .unwrap();
        record_materialized_for_test(&layout, &entries).unwrap();
        let mut session = MountMutationSession::acquire(&layout, levels).unwrap();
        let blocked = layout.root_path().join(shards[1].canonical().as_str());
        let original = std::fs::read(&blocked).unwrap();
        std::fs::remove_file(&blocked).unwrap();
        std::fs::create_dir(&blocked).unwrap();
        // The obstruction also keeps the previous files from being put back.
        assert_eq!(
            session.delete_subtree(&gp("mounted")).unwrap_err().lock,
            LockOutcome::Uncertain
        );
        assert_eq!(session.desired_count_subtree(&gp("mounted")).unwrap(), 2);
        assert_eq!(
            load_materialized_for_test(&layout).unwrap().entries.len(),
            2
        );
        assert!(
            !layout
                .root_path()
                .join(shards[0].canonical().as_str(),)
                .exists()
        );
        drop(session);
        std::fs::remove_dir(&blocked).unwrap();
        std::fs::write(&blocked, original).unwrap();
        let mut session = MountMutationSession::acquire(&layout, levels).unwrap();
        assert_eq!(session.delete_subtree(&gp("mounted")).unwrap(), 1);
        session.disown_subtree(&gp("mounted")).unwrap();
        assert!(
            LockStore::load_all(layout.root_path())
                .unwrap()
                .entries
                .is_empty()
        );
        assert!(
            load_materialized_for_test(&layout)
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn mount_replay_recovers_after_an_obstructed_shard() {
        let (_temp, layout) = layout();
        let levels = LockShardLevels::new(1).unwrap();
        let mut entries = ["mounted/first", "mounted/second"].map(|path| Entry {
            path: gp(path),
            oid: oid('c'),
        });
        entries.sort_by_key(|entry| LockShardId::for_path(&entry.path, levels));
        let shards = entries
            .each_ref()
            .map(|entry| LockShardId::for_path(&entry.path, levels));
        assert_ne!(shards[0], shards[1]);
        let mut session = MountMutationSession::acquire(&layout, levels).unwrap();
        let blocked = layout.root_path().join(shards[1].canonical().as_str());
        std::fs::create_dir_all(&blocked).unwrap();
        let mut windows = entries.chunks(1);
        let mut result = MountReplayResult::default();
        assert!(
            session
                .replay_windows::<PublishError>(
                    || Ok(windows.next().map(<[Entry]>::to_vec)),
                    &mut result,
                    || Ok(()),
                    || Ok(()),
                )
                .is_err()
        );
        assert!(result.publication_may_have_landed);
        assert_eq!(result.imported, 0);
        assert_eq!(session.desired_count_subtree(&gp("mounted")).unwrap(), 0);
        // The obstruction is found while staging, before any shard lands.
        assert!(
            !layout
                .root_path()
                .join(shards[0].canonical().as_str())
                .exists()
        );
        drop(session);
        std::fs::remove_dir(blocked).unwrap();

        let mut session = MountMutationSession::acquire(&layout, levels).unwrap();
        let mut windows = entries.chunks(1);
        let mut result = MountReplayResult::default();
        session
            .replay_windows::<PublishError>(
                || Ok(windows.next().map(<[Entry]>::to_vec)),
                &mut result,
                || Ok(()),
                || Ok(()),
            )
            .unwrap();
        assert_eq!(result.imported, entries.len());
        let mut published = LockStore::load_all(layout.root_path()).unwrap().entries;
        published.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(published, entries);
        assert_eq!(
            session.0.store.load_desired_as_lock().unwrap().entries,
            entries
        );
    }

    #[test]
    fn mount_session_retains_publication_evidence_when_commit_fails() {
        for depth in [0, 1] {
            let (_temp, layout) = layout();
            let target_shape = LockShardLevels::new(depth).unwrap();
            let mut session = MountMutationSession::acquire(&layout, target_shape).unwrap();
            let mut windows = Some(vec![Entry {
                path: gp("mounted/published.bin"),
                oid: oid('c'),
            }]);
            let mut result = MountReplayResult::default();
            let outcome = session.replay_windows::<PublishError>(
                || Ok(windows.take()),
                &mut result,
                || Err(PublishError::InjectedAfterPublish),
                || Ok(()),
            );

            assert!(matches!(outcome, Err(PublishError::InjectedAfterPublish)));
            assert_eq!(result.imported, 0);
            assert!(result.publication_may_have_landed);
            assert!(
                LockStore::load_all(layout.root_path())
                    .unwrap()
                    .entries
                    .iter()
                    .any(|entry| entry.path == gp("mounted/published.bin"))
            );
            assert_eq!(session.desired_count_subtree(&gp("mounted")).unwrap(), 0);
        }
    }

    #[test]
    fn complete_publication_holds_the_repository_lock_through_mirror_update() {
        let (_temp, layout) = layout();
        let lock = Lock {
            entries: vec![Entry {
                path: gp("a.bin"),
                oid: oid('a'),
            }],
        };

        let (holder_acquired_tx, holder_acquired_rx) = std::sync::mpsc::channel::<()>();
        let (release_holder_tx, release_holder_rx) = std::sync::mpsc::channel::<()>();
        let (publish_done_tx, publish_done_rx) = std::sync::mpsc::channel::<()>();
        let (acquire_attempted_tx, acquire_attempted_rx) = std::sync::mpsc::channel::<()>();

        let layout_ref = &layout;
        let lock_ref = &lock;
        std::thread::scope(|scope| {
            let publisher = scope.spawn(move || {
                holder_acquired_rx.recv().unwrap();
                StateStore::publish_repository_for_test(
                    layout_ref,
                    lock_ref,
                    LockShardLevels::new(0).unwrap(),
                )
                .unwrap();
                publish_done_tx.send(()).unwrap();
            });

            crate::atomic::test_support::with_acquire_attempt_hook(
                publisher.thread().id(),
                acquire_attempted_tx,
                || {
                    let holder = scope.spawn(move || {
                        let guard =
                            crate::atomic::RepoLock::acquire_repository(layout_ref).unwrap();
                        holder_acquired_tx.send(()).unwrap();
                        release_holder_rx.recv().unwrap();
                        drop(guard);
                    });

                    acquire_attempted_rx
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("publication must reach the repository lock boundary");
                    assert!(publish_done_rx.try_recv().is_err());
                    release_holder_tx.send(()).unwrap();
                    publish_done_rx.recv().unwrap();
                    holder.join().unwrap();
                },
            );
            publisher.join().unwrap();
        });

        assert_eq!(LockStore::load_all(layout.root_path()).unwrap(), lock);
    }

    /// Maintenance replaces the database under the repository lock. A
    /// connection opened before that leaves its WAL beside the replacement.
    #[test]
    fn pinning_opens_the_database_only_under_the_repository_lock() {
        let (_temp, layout) = layout();
        let database = layout.root_path().join(".gat/state/state.sqlite3");
        let (attempted_tx, attempted_rx) = std::sync::mpsc::channel();
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let layout = &layout;
            let reader = scope.spawn(move || {
                start_rx.recv().unwrap();
                PinnedDesired::open(layout).map(drop)
            });
            crate::atomic::test_support::with_acquire_attempt_hook(
                reader.thread().id(),
                attempted_tx,
                || {
                    let lock = crate::atomic::RepoLock::acquire_repository(layout).unwrap();
                    start_tx.send(()).unwrap();
                    attempted_rx
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("pinning must reach the repository lock");
                    assert!(!database.exists());
                    drop(lock);
                    reader.join().unwrap().unwrap();
                },
            );
        });
        assert!(database.exists());
    }

    #[test]
    fn add_rejects_an_intervening_refresh_even_if_the_lock_was_restored() {
        for levels in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
            let (temp, layout) = layout();
            let original = Lock {
                entries: vec![Entry {
                    path: gp("tracked"),
                    oid: Oid::from_bytes(*blake3::hash(b"original").as_bytes()),
                }],
            };
            StateStore::publish_repository_for_test(&layout, &original, levels).unwrap();
            std::fs::write(temp.path().join("tracked"), b"original").unwrap();
            std::fs::write(temp.path().join("new"), b"added").unwrap();
            let session = DesiredStateSession::open(&layout).unwrap();
            let entries = session
                .prepare_materializations(
                    &CacheClient::open(temp.path().join("objects")),
                    vec![gp("tracked"), gp("new")],
                    |_| None,
                    &|| false,
                    &gat_core::progress::ProgressHandle::default(),
                )
                .unwrap();
            assert!(matches!(entries[0].preparation, Preparation::Recached));

            // Another command refreshed the ledger between two Git checkouts.
            let mut other = original.clone();
            other.entries[0].oid = oid('b');
            StateStore::publish_repository_for_test(&layout, &other, levels).unwrap();
            lock::test_support::write_lock_externally(&layout, &original, levels).unwrap();
            assert!(matches!(
                session.into_mutation(levels),
                Err(DesiredMutationOpenError::Stale)
            ));
            assert_eq!(LockStore::load_all(temp.path()).unwrap(), original);
        }
    }

    #[test]
    fn sparse_upsert_queries_and_touches_only_the_affected_shards() {
        let (_temp, layout) = layout();
        let lock = Lock {
            entries: (0..200)
                .map(|i| Entry {
                    path: gp(&format!("file-{i:04}.bin")),
                    oid: oid('a'),
                })
                .collect(),
        };
        let target = LockShardLevels::new(4).unwrap();
        StateStore::publish_repository_for_test(&layout, &lock, target).unwrap();

        let state = DesiredStateSession::open(&layout).unwrap();
        let touched_paths = ["file-0000.bin", "file-0001.bin"];
        let touched_shards = touched_paths
            .iter()
            .map(|path| LockShardId::for_path(&gp(path), target).to_string())
            .collect::<BTreeSet<_>>();
        let mut untouched_before = Vec::new();
        for entry in std::fs::read_dir(layout.root_path().join("gat.lock")).unwrap() {
            let entry = entry.unwrap();
            let shard_id = format!("gat.lock/{}", entry.file_name().to_string_lossy());
            if !touched_shards.contains(&shard_id) {
                untouched_before
                    .push((entry.path(), entry.metadata().unwrap().modified().unwrap()));
            }
        }
        assert!(untouched_before.len() > 50);

        let entries = touched_paths
            .iter()
            .map(|path| {
                PreparedMaterialization::new(
                    Entry {
                        path: gp(path),
                        oid: oid('b'),
                    },
                    None,
                )
            })
            .collect();
        let before = test_support::shard_identities_call_counts();
        let mut mutation = state.into_mutation(target).unwrap();
        mutation.publish_upserts(entries).unwrap();
        let after = test_support::shard_identities_call_counts();

        assert_eq!(after.0 - before.0, 1);
        // Revision validation reuses the captured catalog, never unrelated shard rows.
        assert_eq!(after.1 - before.1, 0);
        for (path, modified) in untouched_before {
            assert_eq!(
                std::fs::metadata(path).unwrap().modified().unwrap(),
                modified
            );
        }
    }

    #[test]
    fn flat_complete_publication_renders_hashes_and_publishes_once() {
        let (_temp, layout) = layout();
        let lock = Lock {
            entries: (0..16)
                .map(|i| Entry {
                    path: gp(&format!("file-{i}.bin")),
                    oid: oid('a'),
                })
                .collect(),
        };
        let target = LockShardLevels::new(0).unwrap();
        StateStore::publish_repository_for_test(&layout, &lock, target).unwrap();

        let render_before = lock::test_support::render_entries_calls();
        let hash_before = lock::identity_test_support::hash_shard_bytes_call_count();
        let (scoped_before, full_before) = test_support::shard_identities_call_counts();
        StateStore::publish_repository_for_test(&layout, &lock, target).unwrap();

        assert_eq!(
            lock::test_support::render_entries_calls() - render_before,
            1
        );
        assert_eq!(
            lock::identity_test_support::hash_shard_bytes_call_count() - hash_before,
            1
        );
        let (scoped_after, full_after) = test_support::shard_identities_call_counts();
        assert_eq!(scoped_after - scoped_before, 0);
        assert_eq!(full_after - full_before, 1);
    }

    #[test]
    fn sharded_complete_publication_buckets_renders_and_hashes_once() {
        let (_temp, layout) = layout();
        let lock = Lock {
            entries: (0..40)
                .map(|i| Entry {
                    path: gp(&format!("file-{i:04}.bin")),
                    oid: oid('a'),
                })
                .collect(),
        };
        let target = LockShardLevels::new(2).unwrap();
        StateStore::publish_repository_for_test(&layout, &lock, target).unwrap();
        let bucket_count = (0..40)
            .map(|i| LockShardId::for_path(&gp(&format!("file-{i:04}.bin")), target))
            .collect::<std::collections::HashSet<LockShardId>>()
            .len();
        assert!(bucket_count > 1);

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let (render_delta, hash_delta, scoped_delta, full_delta) = pool.install(|| {
            let render_before = lock::test_support::render_entries_calls();
            let hash_before = lock::identity_test_support::hash_shard_bytes_call_count();
            let (scoped_before, full_before) = test_support::shard_identities_call_counts();
            StateStore::publish_repository_for_test(&layout, &lock, target).unwrap();
            let (scoped_after, full_after) = test_support::shard_identities_call_counts();
            (
                lock::test_support::render_entries_calls() - render_before,
                lock::identity_test_support::hash_shard_bytes_call_count() - hash_before,
                scoped_after - scoped_before,
                full_after - full_before,
            )
        });

        assert_eq!(render_delta, bucket_count);
        assert_eq!(hash_delta, bucket_count);
        assert_eq!(scoped_delta, 0);
        assert_eq!(full_delta, 1);
    }

    #[test]
    fn recording_published_materialization_preserves_an_absent_proof() {
        let (_temp, layout) = layout();
        let target = LockShardLevels::new(0).unwrap();
        let state = DesiredStateSession::open(&layout).unwrap();
        let mut mutation = state.into_mutation(target).unwrap();
        mutation
            .publish_upserts(vec![PreparedMaterialization::new(
                Entry {
                    path: gp("a.bin"),
                    oid: oid('a'),
                },
                None,
            )])
            .unwrap();
        drop(mutation);

        let rows = StateStore::open(&layout)
            .unwrap()
            .materialized_rows_for(&[gp("a.bin")])
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].proof, None);
    }

    #[test]
    fn prepared_materialization_debug_does_not_expose_proof_state() {
        let prepared = PreparedMaterialization::new(
            Entry {
                path: gp("a.bin"),
                oid: oid('a'),
            },
            None,
        );

        let debug = format!("{prepared:?}");
        assert!(debug.contains("a.bin"));
        assert!(!debug.contains("proof"));
        assert!(!debug.contains("None"));
    }
}

#[cfg(test)]
mod add_snapshot_tests {
    use super::*;
    use gat_core::oid::Oid;

    #[test]
    fn multiple_add_windows_publish_one_large_shard_once() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        pool.install(|| {
            let tmp = tempfile::tempdir().unwrap();
            let layout = RepositoryLayout::at(tmp.path().to_path_buf());
            let target = LockShardLevels::new(1).unwrap();
            let seed = GatPath::parse_canonical("seed.bin").unwrap();
            let shard = crate::lock::LockShardId::for_path(&seed, target);
            let lock = Lock {
                entries: vec![Entry {
                    path: seed,
                    oid: Oid::from_bytes([1; 32]),
                }],
            };
            StateStore::publish_repository_for_test(&layout, &lock, target).unwrap();
            // One full 4096-row publication window plus a partial second
            // window must still render the shared shard only once.
            let entries: Vec<_> = (0..)
                .map(|index| format!("data/{index}.bin"))
                .map(|path| GatPath::from_canonical_string(path).unwrap())
                .filter(|path| LockShardId::for_path(path, target) == shard)
                .take(4097)
                .map(|path| {
                    PreparedMaterialization::new(
                        Entry {
                            path,
                            oid: Oid::from_bytes([2; 32]),
                        },
                        None,
                    )
                })
                .collect();
            let session = DesiredStateSession::open(&layout).unwrap();
            let mut mutation = session.into_mutation(target).unwrap();
            let before = crate::lock::test_support::render_entries_calls();
            mutation.publish_upserts(entries).unwrap();
            assert_eq!(
                crate::lock::test_support::render_entries_calls() - before,
                1
            );
            assert_eq!(LockStore::load_all(tmp.path()).unwrap().entries.len(), 4098);
        });
    }

    #[test]
    fn add_rejects_a_stale_preparation_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(tmp.path().to_path_buf());
        let session = DesiredStateSession::open(&layout).unwrap();
        let lock = Lock {
            entries: vec![Entry {
                path: GatPath::parse_canonical("other.bin").unwrap(),
                oid: Oid::from_bytes([7; 32]),
            }],
        };
        StateStore::publish_repository_for_test(&layout, &lock, LockShardLevels::FLAT).unwrap();
        assert!(matches!(
            session.into_mutation(LockShardLevels::FLAT),
            Err(DesiredMutationOpenError::Stale)
        ));
        assert_eq!(LockStore::load_all(tmp.path()).unwrap(), lock);
    }
}
