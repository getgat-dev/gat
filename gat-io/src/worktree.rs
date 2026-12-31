//! Repository worktree path resolution, inspection, and physical mutation.
//!
//! [`WorktreeValidation`] observes paths in checkout order. Its file status
//! carries the evidence needed to guard a later change to that path.
//! [`RecoverySources`] searches by object ID when a transfer or repair
//! needs verified bytes. Both use the same staged reads and retain evidence
//! that contradicts a recorded file identity, even if publication fails.
//! A cache publication alone never authorizes replacing a working file.

mod confine;
mod identity;
mod moves;
mod observations;
mod recovery;
mod removal;
mod verification;

use crate::cache::{self, CacheError};
use crate::file_state::{StatProof, observe_regular_file_no_follow};
use confine::{
    Access, Ancestry, PathResult, check_ancestors, confine_mutation, confine_read,
    ensure_no_symlink_ancestors, entry_kind, inspect_literal_read_path, reject_infrastructure_path,
    resolve_worktree_path,
};
pub use confine::{EntryKind, WorktreePathError};
pub(crate) use confine::{enters_git_directory, is_git_directory_name, is_infrastructure_path};
use gat_core::config::MaterializationStrategy;
use gat_core::lexical_path::{GatPath, GatSubpath};
use gat_core::lock::Entry;
use gat_core::oid::Oid;
pub use identity::WorktreeCheckout;
pub(crate) use identity::{same_object, spelling_key, spelling_literal, spelling_prefix};
use moves::move_path;
pub use moves::{MovePathError, PendingMove, RestoreMoveDestinationError, RollbackMoveError};
pub(crate) use observations::WorktreeProofs;
pub use recovery::{CacheRepairBatch, RecoveryEvidence, RecoverySources, WorktreeSource};
pub(crate) use recovery::{DisprovedStats, RecoveryBatch, ReplacementCheckpoint};
pub use removal::{FileRemoval, RemovalReceipt, RemovePathError};
use removal::{
    keeps_directory, prune_touched_ancestor_dirs, removal_destination, remove_and_prune,
    unlink_with_receipt,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
pub use verification::{
    FileIdentity, RecoveryMode, WorktreeBatch, WorktreeCheck, WorktreeFileStatus,
    WorktreeStatusKind, WorktreeValidation,
};
pub(crate) use verification::{FileReuse, check_regular_file};

/// Repository-bound access to working-tree inspection and mutation.
///
/// The capability borrows the repository root, so creating it performs no
/// allocation and physical paths never leave `gat-io`.
#[derive(Clone, Copy)]
pub struct WorktreeClient<'root> {
    root: &'root Path,
    /// The directory the invocation runs in, or `None` at the root. Pruning
    /// never removes it, as Git never removes the directory a command runs in.
    working_directory: Option<&'root GatPath>,
}

impl<'root> WorktreeClient<'root> {
    /// A capability for an invocation running at the root.
    pub(crate) const fn new(root: &'root Path) -> Self {
        Self {
            root,
            working_directory: None,
        }
    }

    /// This capability for an invocation running in `working_directory`,
    /// which pruning keeps.
    #[must_use]
    pub const fn in_directory(self, working_directory: &'root GatSubpath) -> Self {
        Self {
            working_directory: working_directory.as_path(),
            ..self
        }
    }

    /// Classify an explicit add selector without following a leaf symlink.
    ///
    /// # Errors
    ///
    /// Rejects reserved paths and selectors crossing a symlink or nested
    /// Git repository. Reports filesystem errors during inspection.
    pub fn inspect(&self, path: &GatPath) -> PathResult<EntryKind> {
        match inspect_literal_read_path(self.root, path) {
            // Literal names take precedence over glob selection. Windows cannot
            // contain * or ?, and reports ERROR_INVALID_NAME rather than NotFound.
            // Preserve other errors, including confinement and symlink failures.
            #[cfg(windows)]
            Err(WorktreePathError::Io { source, .. })
                if source.raw_os_error() == Some(123) && path.as_str().contains(['*', '?']) =>
            {
                Ok(EntryKind::Missing)
            }
            result => result,
        }
    }

    pub fn validate_mutation(&self, path: &GatPath) -> PathResult<()> {
        confine_mutation(self.root, path).map(|_| ())
    }

    /// Preflight paths in input order, checking shared parents once. This is
    /// not a mutation receipt: each physical mutation still checks its ancestors.
    pub fn validate_mutations(&self, paths: &[GatPath]) -> PathResult<()> {
        let mut parents = HashSet::new();
        for path in paths {
            let dest = resolve_worktree_path(self.root, path)?;
            if let Some(parent) = dest.parent()
                && !parents.contains(parent)
            {
                ensure_no_symlink_ancestors(self.root, path)?;
                parents.insert(parent.to_path_buf());
            }
        }
        Ok(())
    }

    pub fn reject_infrastructure(path: &GatPath) -> PathResult<()> {
        reject_infrastructure_path(path.as_str())
    }

    /// Rename `src` to `dst`. Only `replace` authorizes displacing a file
    /// already at `dst`, which the receipt then retains. A destination that
    /// merely respells the source, on a volume where both spellings name one
    /// entry, displaces nothing.
    ///
    /// The destination is checked just before an ordinary rename, which can
    /// replace a file another process creates in between.
    pub fn move_path(
        &self,
        src: &GatPath,
        dst: &GatPath,
        replace: bool,
    ) -> Result<PendingMove, MovePathError> {
        move_path(self.root, src, dst, replace)
    }

    /// Remove files concurrently, then prune empty touched ancestors. A file
    /// that is already gone (absent, replaced by a directory, or beneath a
    /// non-directory) is skipped, leaving whatever replaced it untouched. A
    /// directory that cannot be pruned stays behind. All file removals finish
    /// before returning the first input-order error, if any; a failure skips
    /// pruning and may leave a partially removed worktree. `progress` counts
    /// each path once its removal was attempted.
    pub fn remove_and_prune(
        &self,
        files: &[FileRemoval],
        progress: &gat_core::progress::ProgressHandle,
    ) -> Result<(), RemovePathError> {
        remove_and_prune(self.root, self.working_directory, files, progress)
    }

    /// Look for what would obstruct an ordered series of publications.
    #[must_use]
    pub const fn obstructions(self) -> ObstructionPreview<'root> {
        ObstructionPreview {
            root: self.root,
            missing: None,
        }
    }

    /// Read-only preview of whether removing exactly `removed` and pruning
    /// what that empties would clear the directory at `path`. Like
    /// [`Self::prune`], only a directory that contained a removed file is
    /// pruned, so an untouched empty directory stays in the way, as does the
    /// directory the invocation runs in. With nothing removed, nothing can
    /// clear it, and the directory is not read.
    pub fn directory_clears(&self, path: &GatPath, removed: &[GatPath]) -> PathResult<bool> {
        let kept = keeps_directory(self.working_directory);
        if removed.is_empty() || kept(path.as_str()) {
            return Ok(false);
        }
        let removed: HashSet<_> = removed.iter().map(GatPath::as_str).collect();
        let dest = resolve_worktree_path(self.root, path)?;
        directory_matches(&dest, path, &mut |child, kind| {
            Ok(if kind.is_dir() {
                !kept(child)
            } else {
                removed.contains(child)
            })
        })
    }

    /// Reuse physical-name lookups during one ordered checkout.
    #[must_use]
    pub const fn checkout(self) -> WorktreeCheckout<'root> {
        WorktreeCheckout::new(self.root)
    }

    /// Remove the directories these removals emptied. One that cannot be
    /// removed is harmless and stays behind.
    pub fn prune(&self, removed: &[RemovalReceipt]) {
        prune_touched_ancestor_dirs(
            self.root,
            self.working_directory,
            removed.iter().map(|receipt| &receipt.path),
        );
    }
}

impl WorktreeCheckout<'_> {
    /// Publish content and update this checkout's view of hard-link names.
    pub fn materialize(
        &self,
        cache: &crate::CacheClient,
        entry: &Entry,
        strategy: &MaterializationStrategy,
        guard: Option<WorktreeGuard>,
    ) -> Result<Materialization, WorktreeMutationError> {
        let published = materialize(
            self,
            cache.objects_dir(),
            &entry.path,
            &entry.oid,
            strategy,
            guard,
        )?;
        Ok(match published {
            Ok(proof) => Materialization::Published(crate::StateMutation::upsert(
                crate::MaterializedRow::from_entry(entry.clone(), proof),
            )),
            Err(Blocked::Obstruction(obstruction)) => Materialization::Obstructed(obstruction),
            Err(Blocked::Changed) => Materialization::Changed,
        })
    }

    /// Confirm two spellings name a single confined file, including on
    /// case-sensitive volumes with independently tracked hard links.
    pub fn same_entry(&self, path: &GatPath, other: &GatPath) -> PathResult<bool> {
        confine_read(self.root, path)?;
        Ok(self.alias(path, other)?.is_some())
    }

    /// Resolve a conflicting removal or preview without touching the
    /// directory. Ordinary removals do this once, at publication.
    pub fn delegates_retirement(&self, path: &GatPath) -> Result<bool, WorktreeMutationError> {
        let Some(spellings) = self.spellings else {
            return Ok(false);
        };
        for owner in spellings.desired(path)? {
            if self.same_entry(path, &owner)? && spellings.delegates(path, &owner)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Count the former spellings this claim would retire, leaving the
    /// working tree and ledger intact.
    pub fn preview_retirements(&self, path: &GatPath) -> Result<usize, WorktreeMutationError> {
        let mut count = 0;
        if let Some(spellings) = self.spellings {
            for name in spellings.retiring_candidates(path)? {
                if self.same_entry(path, &name)? && spellings.delegates(&name, path)? {
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    /// Adopt an existing entry under the spelling recorded by the lock.
    /// A later directory walk (for example, add) must find that same name.
    pub fn adopt_alias(
        &mut self,
        path: &GatPath,
        prior: &GatPath,
    ) -> Result<bool, WorktreeMutationError> {
        let Some(new) = removal_destination(self.root, path)? else {
            return Ok(false);
        };
        let Some(old) = self.alias(path, prior)? else {
            return Ok(false);
        };
        self.rename_alias(&old, &new, prior)?;
        Ok(true)
    }

    /// Both names denote the same physical entry. Only the leaf is
    /// authorized here. Directory changes need all siblings to agree.
    fn rename_alias(
        &mut self,
        old: &Path,
        new: &Path,
        prior: &GatPath,
    ) -> Result<(), WorktreeMutationError> {
        if old.file_name() != new.file_name() {
            #[cfg(unix)]
            self.before_mutation(old);
            crate::atomic::rename(old, new).map_err(|source| WorktreeMutationError::Io {
                operation: "renaming",
                path: prior.clone(),
                source,
            })?;
            #[cfg(unix)]
            self.update_link(old, identity::LinkChange::Renamed(new));
        }
        self.claim_parents(old, new);
        Ok(())
    }

    /// Retire the ledger name without unlinking an entry that is still
    /// desired under another spelling. Check the filesystem even when the
    /// paths differ only in case. A volume can support two such names.
    pub fn retire(
        &mut self,
        path: &GatPath,
        guard: Option<WorktreeGuard>,
    ) -> Result<Retirement, WorktreeMutationError> {
        let Some(old) = removal_destination(self.root, path)? else {
            return Ok(Retirement::Retired(None));
        };
        let mut alias = None;
        if let Some(spellings) = self.spellings {
            for spelling in spellings.desired(path)? {
                if let Some(new) = self.alias(path, &spelling)? {
                    if spellings.delegates(path, &spelling)? {
                        return Ok(Retirement::Delegated);
                    }
                    alias = Some((spelling, new));
                    break;
                }
            }
        }
        if guard.is_some_and(|guard| !guard.matches(&old)) {
            // An earlier rematerialization may have replaced this very
            // entry under its new name. Retire only the old ledger row
            // when the entry is still desired. Never touch changed bytes.
            return Ok(if let Some((spelling, _)) = alias {
                Retirement::Renamed(crate::StateMutation::transfer_ownership(
                    path.clone(),
                    spelling,
                ))
            } else if matches!(
                entry_kind(&old, path)?,
                EntryKind::Missing | EntryKind::Directory
            ) {
                Retirement::Retired(None)
            } else {
                Retirement::Changed
            });
        }
        if let Some((spelling, new)) = alias {
            self.rename_alias(&old, &new, path)?;
            return Ok(Retirement::Renamed(crate::StateMutation::renamed(
                path.clone(),
                spelling,
            )));
        }
        #[cfg(unix)]
        self.before_mutation(&old);
        let receipt = unlink_with_receipt(&old, path)?;
        #[cfg(unix)]
        if receipt.is_some() {
            self.update_link(&old, identity::LinkChange::Removed);
        }
        Ok(Retirement::Retired(receipt))
    }
}

/// The result of publishing one desired file.
#[must_use]
pub enum Materialization {
    /// The file was published; the mutation records it in materialized state.
    Published(crate::StateMutation),
    /// The working tree left in place what occupies the file's location.
    Obstructed(Obstruction),
    /// The destination changed after validation. The staged file was discarded.
    Changed,
}

/// A retired ledger name may have already disappeared or been renamed.
/// Only an unlink produces a receipt authorizing directory pruning.
#[must_use]
pub enum Retirement {
    Retired(Option<RemovalReceipt>),
    /// A selected owner claims this entry. On conflict the old name
    /// stays pending so a retry can still normalize the spelling.
    Delegated,
    /// Transfer ownership only if a newer publication has not claimed the name.
    Renamed(crate::StateMutation),
    Changed,
}

/// What was present when validation authorized a write. Only worktree
/// verification can construct this precondition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorktreeGuard(Destination);

impl WorktreeGuard {
    /// The validation pass saw a file at this exact path. A preview
    /// already knows that neither a directory nor a parent blocked it.
    /// Publication still checks the destination again before mutation.
    #[must_use]
    pub const fn observed_file(self) -> bool {
        matches!(
            self.0,
            Destination::Regular(_) | Destination::ManagedLink(_)
        )
    }

    fn matches(self, path: &Path) -> bool {
        match self.0 {
            // An absent destination only authorizes atomic no-clobber publication.
            Destination::Vacant => false,
            Destination::Regular(prior) => {
                observe_regular_file_no_follow(path).is_some_and(|now| now.matches(&prior))
            }
            Destination::ManagedLink(oid) => {
                std::fs::read_link(path).is_ok_and(|link| cache::object_at(&link) == Some(oid))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    Vacant,
    Regular(StatProof),
    /// A link to this object, in the current cache or a former location.
    ManagedLink(Oid),
}

#[derive(Debug)]
enum Blocked {
    Obstruction(Obstruction),
    Changed,
}

/// What prevents a file from being published at its location. Gat never
/// deletes either: it may be data gat does not manage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obstruction {
    /// A directory occupies the destination. Removing its contents and
    /// pruning it clears the obstruction.
    Directory,
    /// A non-directory occupies one of the destination's ancestors.
    Ancestor,
}

/// Name prefix of the staged files an interrupted publication can leave
/// beside their destination. The cache still holds their contents.
pub(crate) const STAGED_PREFIX: &str = ".gat-materialize-";
/// Name prefix of the directory in which a move backs up the file it
/// replaces. After an interruption it may hold the only copy.
const MOVE_BACKUP_PREFIX: &str = ".gat-move-";

/// Whether `name` is a file staged for publication.
pub(crate) fn is_staged_name(name: &str) -> bool {
    name.starts_with(STAGED_PREFIX)
}

/// Whether `name` is the backup directory of a move.
pub(crate) fn is_move_backup_name(name: &str) -> bool {
    name.starts_with(MOVE_BACKUP_PREFIX)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn observe_regular_file(root: &Path, path: &GatPath) -> Option<StatProof> {
    let full = resolve_worktree_path(root, path).ok()?;
    observe_regular_file_no_follow(&full)
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static REMOVE_DIR_ATTEMPTS: Cell<usize> = const { Cell::new(0) };
        static STATUS_PROBES: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_status_probes(count: usize) {
        STATUS_PROBES.with(|counter| counter.set(counter.get() + count));
    }

    /// Worktree paths this thread inspected for a file status: every stat
    /// or read a status check performs goes through one recorded probe.
    pub fn status_probes() -> usize {
        STATUS_PROBES.with(Cell::get)
    }

    pub fn record_remove_dir_attempt() {
        REMOVE_DIR_ATTEMPTS.with(|counter| counter.set(counter.get() + 1));
    }

    pub fn remove_dir_attempts() -> usize {
        REMOVE_DIR_ATTEMPTS.with(Cell::get)
    }

    pub fn reset_remove_dir_attempts() {
        REMOVE_DIR_ATTEMPTS.with(|counter| counter.set(0));
    }
}

pub(crate) fn stage_file(
    root: &Path,
    writer: &cache::CacheWriter,
    path: &GatPath,
    strategy: impl FnOnce(u64) -> Option<cache::IngestStrategy>,
    staging: cache::object::Staging,
    admit: impl FnOnce(u64) -> bool,
    is_cancelled: impl Fn() -> bool,
) -> Result<
    crate::file_state::CoherentObservation<Option<cache::object::HashedObject>>,
    WorktreeMutationError,
> {
    let full = confine_read(root, path)?;
    crate::file_state::coherent_observation(&full, |before| {
        if !admit(before.size) {
            return Ok(None);
        }
        writer
            .stage_file(
                &full,
                before.size,
                strategy(before.size),
                staging,
                is_cancelled,
            )?
            .ok_or(WorktreeMutationError::Cancelled)
            .map(Some)
    })
    .map_err(WorktreeMutationError::reading(path))
}

#[derive(Debug, thiserror::Error)]
pub enum WorktreeMutationError {
    #[error("worktree verification cancelled")]
    Cancelled,
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error(transparent)]
    State(#[from] crate::StateStoreError),
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error(transparent)]
    FileState(#[from] crate::file_state::FileStateError),
    /// As [`Self::FileState`], for the working file at `path`.
    #[error("could not observe `{path}`")]
    WorkingFileState {
        path: GatPath,
        #[source]
        source: crate::file_state::FileStateError,
    },
    #[error("{operation} `{path}` failed")]
    Io {
        operation: &'static str,
        path: GatPath,
        #[source]
        source: std::io::Error,
    },
}

impl WorktreeMutationError {
    /// Name the working file at `path` in a failure to read it. Any other
    /// failure concerns the cache or local state and stays as it is.
    fn reading(path: &GatPath) -> impl FnOnce(Self) -> Self {
        move |error| match error {
            Self::Cache(CacheError::PathUnreadable { source, .. }) => WorktreePathError::Io {
                operation: "reading",
                path: path.clone(),
                source,
            }
            .into(),
            Self::FileState(source) => Self::WorkingFileState {
                path: path.clone(),
                source,
            },
            error => error,
        }
    }
}

/// Build privately beside the destination, then publish. Failed strategies
/// can clean up only staged files, never existing user data. What obstructs
/// the destination is reported before the object is copied.
fn materialize(
    checkout: &WorktreeCheckout<'_>,
    objects_dir: &Path,
    path: &GatPath,
    oid: &Oid,
    strategy: &MaterializationStrategy,
    guard: Option<WorktreeGuard>,
) -> Result<Result<Option<StatProof>, Blocked>, WorktreeMutationError> {
    let root = checkout.root;
    let dest = resolve_worktree_path(root, path)?;
    let parent = dest.parent().expect("repository-relative file path");
    match check_ancestors(root, path, Access::Mutate)? {
        Ancestry::Obstructed(_) => return Ok(Err(Blocked::Obstruction(Obstruction::Ancestor))),
        Ancestry::Missing(_) => {
            std::fs::create_dir_all(parent).map_err(|source| WorktreeMutationError::Io {
                operation: "creating parent directory for",
                path: path.clone(),
                source,
            })?;
        }
        // Validation already saw a file where the guard names one.
        Ancestry::Directories => {
            if !guard.is_some_and(WorktreeGuard::observed_file)
                && entry_kind(&dest, path)? == EntryKind::Directory
            {
                return Ok(Err(Blocked::Obstruction(Obstruction::Directory)));
            }
        }
    }
    let object = cache::object::cache_path_oid(objects_dir, oid);
    #[cfg(unix)]
    checkout.before_mutation(&dest);
    let staged = stage(parent, &object, strategy, path)?;
    Ok(publish(staged, &dest, path, guard)?.map(|metadata| {
        #[cfg(unix)]
        checkout.update_link(&dest, identity::LinkChange::Published(&metadata));
        crate::file_state::stat_proof_from_metadata(&metadata)
    }))
}

/// Check the authorization against the current leaf immediately before
/// moving `staged` there. The returned metadata describes the staged file, so
/// it never vouches for what another process writes once the file is visible.
fn publish(
    staged: Staged,
    dest: &Path,
    path: &GatPath,
    guard: Option<WorktreeGuard>,
) -> Result<Result<std::fs::Metadata, Blocked>, WorktreeMutationError> {
    let Staged { file, metadata } = staged;
    let published = match guard {
        Some(WorktreeGuard(Destination::Vacant)) => {
            let file = tempfile::NamedTempFile::from_parts((), file);
            crate::atomic::persist_new(file, dest).map_err(|failed| failed.error)
        }
        Some(guard) if !guard.matches(dest) => return Ok(Err(Blocked::Changed)),
        _ => replace(file, dest),
    };
    match published {
        Ok(()) => Ok(Ok(metadata)),
        Err(_) if std::fs::symlink_metadata(dest).is_ok_and(|metadata| metadata.is_dir()) => {
            Ok(Err(Blocked::Obstruction(Obstruction::Directory)))
        }
        Err(error) if guard.is_some() && error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(Err(Blocked::Changed))
        }
        Err(source) => Err(WorktreeMutationError::Io {
            operation: "publishing",
            path: path.clone(),
            source,
        }),
    }
}

/// An object's representation under a private name beside its destination.
/// Publication changes neither the metadata a proof uses nor the inode.
struct Staged {
    /// Removes the staged entry when dropped.
    file: tempfile::TempPath,
    metadata: std::fs::Metadata,
}

/// Rename `staged` over `dest`. Dropping the guard afterwards removes the
/// staged name wherever it survives: after a failure, but also after a
/// success, because POSIX renames nothing when both names already link to the
/// same inode, as hard links to one cache object do.
#[allow(
    clippy::needless_pass_by_value,
    reason = "Consuming the guard removes the staged name"
)]
fn replace(staged: tempfile::TempPath, dest: &Path) -> std::io::Result<()> {
    crate::atomic::rename(&staged, dest)
}

/// Create `object`'s representation under a fresh private name in `parent`.
/// Strategies create their name exclusively: a name that is already taken is
/// left untouched and another one is tried.
fn stage(
    parent: &Path,
    object: &Path,
    strategy: &MaterializationStrategy,
    path: &GatPath,
) -> Result<Staged, WorktreeMutationError> {
    let mut failure = None;
    let staged = tempfile::Builder::new()
        .prefix(STAGED_PREFIX)
        .make_in(parent, |candidate| {
            match cache::object::materialize(object, candidate, strategy) {
                Ok(cache::object::Materialized::Created) => Ok(()),
                Ok(cache::object::Materialized::Occupied) => {
                    Err(std::io::ErrorKind::AlreadyExists.into())
                }
                // `make_in` retries only `AlreadyExists`, so any other error
                // ends the search and `failure` carries the typed cause out.
                Err(error) => {
                    failure = Some(error);
                    Err(std::io::Error::other("materialization failed"))
                }
            }
        });
    if let Some(error) = failure {
        return Err(error.into());
    }
    staged
        .and_then(|staged| {
            let file = staged.into_temp_path();
            let metadata = std::fs::symlink_metadata(&file)?;
            Ok(Staged { file, metadata })
        })
        .map_err(|source| WorktreeMutationError::Io {
            operation: "preparing materialization for",
            path: path.clone(),
            source,
        })
}

/// Read-only preview of the obstructions [`WorktreeCheckout::materialize`]
/// would report in the current working tree.
pub struct ObstructionPreview<'root> {
    root: &'root Path,
    /// The last directory found missing. A preview creates nothing, so no
    /// later path beneath it needs another look.
    missing: Option<PathBuf>,
}

impl ObstructionPreview<'_> {
    /// What is in the way at `path`. Symlinked ancestors are not
    /// obstructions; the publication itself rejects them.
    pub fn find(&mut self, path: &GatPath) -> PathResult<Option<Obstruction>> {
        let dest = resolve_worktree_path(self.root, path)?;
        if self
            .missing
            .as_ref()
            .is_some_and(|missing| dest.starts_with(missing))
        {
            return Ok(None);
        }
        // The planner authorizes any retiring link. A preview must not inspect
        // the leaf through that link while it is still on disk.
        match check_ancestors(self.root, path, Access::Read) {
            Ok(Ancestry::Obstructed(_)) => Ok(Some(Obstruction::Ancestor)),
            Ok(Ancestry::Missing(ancestor)) => {
                self.missing = Some(ancestor);
                Ok(None)
            }
            Err(WorktreePathError::SymlinkAncestor { .. }) => Ok(None),
            Ok(Ancestry::Directories) => Ok((entry_kind(&dest, path)? == EntryKind::Directory)
                .then_some(Obstruction::Directory)),
            Err(error) => Err(error),
        }
    }
}

/// Every directory must contain at least one authorized leaf. Never
/// follow symlinks or descend through an unauthorized directory.
fn directory_matches<E: From<WorktreePathError>>(
    dir: &Path,
    path: &GatPath,
    matches: &mut impl FnMut(&str, std::fs::FileType) -> Result<bool, E>,
) -> Result<bool, E> {
    let io_error = |path: &GatPath| {
        let path = path.clone();
        move |source| WorktreePathError::Io {
            operation: "reading",
            path,
            source,
        }
    };
    let mut touched = false;
    for entry in std::fs::read_dir(dir).map_err(io_error(path))? {
        let entry = entry.map_err(io_error(path))?;
        let name = entry.file_name();
        // An unrepresentable name can never be a managed file.
        let Some(child) = name
            .to_str()
            .and_then(|name| GatPath::parse_canonical(&format!("{path}/{name}")).ok())
        else {
            return Ok(false);
        };
        let kind = entry.file_type().map_err(io_error(&child))?;
        if !matches(child.as_str(), kind)?
            || (kind.is_dir() && !directory_matches(&entry.path(), &child, matches)?)
        {
            return Ok(false);
        }
        touched = true;
    }
    Ok(touched)
}

#[cfg(test)]
mod test_fixture {
    use super::GatPath;
    use std::path::Path;

    pub(super) fn path(value: &str) -> GatPath {
        GatPath::parse_canonical(value).unwrap()
    }

    pub(super) fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();
        names
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixture::{names, path};
    use super::*;
    use gat_core::config::MaterializationMode;

    fn cached_object(objects_dir: &Path, bytes: &[u8]) -> Oid {
        let oid = Oid::from_bytes(*blake3::hash(bytes).as_bytes());
        let object = cache::object::cache_path_oid(objects_dir, &oid);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(object, bytes).unwrap();
        oid
    }

    #[test]
    fn materialize_create_publishes_content_and_returns_a_stat_proof() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let oid = cached_object(cache.path(), b"payload");

        let proof = materialize(
            &WorktreeCheckout::new(root.path()),
            cache.path(),
            &path("nested/file.bin"),
            &oid,
            &MaterializationMode::Copy.into(),
            None,
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            std::fs::read(root.path().join("nested/file.bin")).unwrap(),
            b"payload"
        );
        assert!(proof.is_some());
    }

    #[test]
    fn materialization_preserves_user_backup_names_on_success_and_failure() {
        for modes in [
            vec![MaterializationMode::Copy],
            vec![MaterializationMode::Hardlink],
            vec![MaterializationMode::Reflink, MaterializationMode::Copy],
            vec![MaterializationMode::Copy, MaterializationMode::Hardlink],
        ] {
            let strategy = MaterializationStrategy::try_from(modes).unwrap();
            for available in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let cache = tempfile::tempdir().unwrap();
                let destination = root.path().join("file.bin");
                let sentinel = root.path().join("file.bin.gat-tmp");
                std::fs::write(&destination, b"local edit").unwrap();
                std::fs::write(&sentinel, b"unrelated user file").unwrap();
                let oid = if available {
                    cached_object(cache.path(), b"new content")
                } else {
                    Oid::from_bytes(*blake3::hash(b"missing").as_bytes())
                };
                let result = materialize(
                    &WorktreeCheckout::new(root.path()),
                    cache.path(),
                    &path("file.bin"),
                    &oid,
                    &strategy,
                    None,
                );
                if available {
                    assert!(result.unwrap().unwrap().is_some());
                    assert_eq!(std::fs::read(&destination).unwrap(), b"new content");
                } else {
                    assert!(matches!(result, Err(WorktreeMutationError::Cache(_))));
                    assert_eq!(std::fs::read(&destination).unwrap(), b"local edit");
                }
                assert_eq!(std::fs::read(&sentinel).unwrap(), b"unrelated user file");
                assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn materialization_preserves_destination_symlinks_on_failure_and_never_follows_them() {
        for dangling in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let cache = tempfile::tempdir().unwrap();
            let target = root.path().join("target");
            if !dangling {
                std::fs::write(&target, b"outside content").unwrap();
            }
            let destination = root.path().join("file.bin");
            std::os::unix::fs::symlink(&target, &destination).unwrap();
            let missing = Oid::from_bytes([0; 32]);
            assert!(
                materialize(
                    &WorktreeCheckout::new(root.path()),
                    cache.path(),
                    &path("file.bin"),
                    &missing,
                    &MaterializationMode::Copy.into(),
                    None,
                )
                .is_err()
            );
            assert_eq!(std::fs::read_link(&destination).unwrap(), target);
            let oid = cached_object(cache.path(), b"new content");
            materialize(
                &WorktreeCheckout::new(root.path()),
                cache.path(),
                &path("file.bin"),
                &oid,
                &MaterializationMode::Copy.into(),
                None,
            )
            .unwrap()
            .unwrap();
            assert!(
                !std::fs::symlink_metadata(&destination)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(&destination).unwrap(), b"new content");
            if dangling {
                assert!(!target.exists());
            } else {
                assert_eq!(std::fs::read(&target).unwrap(), b"outside content");
            }
            assert_eq!(
                std::fs::read_dir(root.path()).unwrap().count(),
                if dangling { 1 } else { 2 }
            );
        }
    }

    #[test]
    fn a_directory_destination_is_an_obstruction_that_stays_intact() {
        for (mode, populated) in [
            MaterializationMode::Copy,
            MaterializationMode::Hardlink,
            MaterializationMode::Symlink,
        ]
        .into_iter()
        .flat_map(|mode| [(mode, false), (mode, true)])
        {
            let root = tempfile::tempdir().unwrap();
            let cache = tempfile::tempdir().unwrap();
            let destination = root.path().join("file.bin");
            std::fs::create_dir(&destination).unwrap();
            if populated {
                std::fs::write(destination.join("child"), b"user data").unwrap();
            }
            let oid = cached_object(cache.path(), b"new content");
            assert!(
                matches!(
                    materialize(
                        &WorktreeCheckout::new(root.path()),
                        cache.path(),
                        &path("file.bin"),
                        &oid,
                        &mode.into(),
                        None,
                    ),
                    Ok(Err(Blocked::Obstruction(Obstruction::Directory)))
                ),
                "{mode}"
            );
            assert!(destination.is_dir());
            if populated {
                assert_eq!(
                    std::fs::read(destination.join("child")).unwrap(),
                    b"user data"
                );
            }
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_directory_destination_is_reported_without_reading_the_object() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("file.bin")).unwrap();
        for guard in [None, Some(WorktreeGuard(Destination::Vacant))] {
            let result = materialize(
                &WorktreeCheckout::new(root.path()),
                cache.path(),
                &path("file.bin"),
                &Oid::from_bytes([0; 32]),
                &MaterializationMode::Copy.into(),
                guard,
            );
            assert!(matches!(
                result,
                Ok(Err(Blocked::Obstruction(Obstruction::Directory)))
            ));
        }
    }

    /// Another process can rewrite the file as soon as it is visible. Such an
    /// edit must never inherit the proof of the published object.
    #[test]
    fn a_publication_proof_never_vouches_for_a_later_edit() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let oid = cached_object(cache.path(), b"payload");
        let object = cache::object::cache_path_oid(cache.path(), &oid);
        let destination = root.path().join("file.bin");
        let mode = MaterializationMode::Copy.into();
        let staged = stage(root.path(), &object, &mode, &path("file.bin")).unwrap();
        std::fs::write(&staged.file, b"a local edit").unwrap();

        let published = publish(staged, &destination, &path("file.bin"), None)
            .unwrap()
            .unwrap();

        let proof = crate::file_state::stat_proof_from_metadata(&published).unwrap();
        let edited = observe_regular_file_no_follow(&destination).unwrap();
        assert!(!edited.matches(&proof));
    }

    #[test]
    fn failed_publication_removes_staged_content_and_keeps_the_destination() {
        for mode in [
            MaterializationMode::Copy,
            MaterializationMode::Hardlink,
            MaterializationMode::Symlink,
        ] {
            let root = tempfile::tempdir().unwrap();
            let cache = tempfile::tempdir().unwrap();
            let oid = cached_object(cache.path(), b"new content");
            let object = cache::object::cache_path_oid(cache.path(), &oid);
            // A directory at the destination makes the publishing rename fail.
            let destination = root.path().join("file.bin");
            std::fs::create_dir(&destination).unwrap();
            std::fs::write(destination.join("child"), b"user data").unwrap();
            let staged = stage(root.path(), &object, &mode.into(), &path("file.bin")).unwrap();
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);

            assert!(replace(staged.file, &destination).is_err());

            assert_eq!(
                std::fs::read(destination.join("child")).unwrap(),
                b"user data"
            );
            let entries: Vec<_> = std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(entries, ["file.bin"], "{mode}");
            assert_eq!(std::fs::read(&object).unwrap(), b"new content");
        }
    }

    #[test]
    #[cfg(unix)]
    fn link_strategies_replace_an_existing_file_without_writing_through_it() {
        use std::os::unix::fs::MetadataExt;

        for mode in [MaterializationMode::Hardlink, MaterializationMode::Symlink] {
            let root = tempfile::tempdir().unwrap();
            let cache = tempfile::tempdir().unwrap();
            let oid = cached_object(cache.path(), b"new content");
            let object = cache::object::cache_path_oid(cache.path(), &oid);
            std::fs::create_dir(root.path().join("nested")).unwrap();
            let destination = root.path().join("nested/file.bin");
            std::fs::write(&destination, b"local edit").unwrap();

            materialize(
                &WorktreeCheckout::new(root.path()),
                cache.path(),
                &path("nested/file.bin"),
                &oid,
                &mode.into(),
                None,
            )
            .unwrap()
            .unwrap();

            match mode {
                MaterializationMode::Hardlink => assert_eq!(
                    std::fs::symlink_metadata(&destination).unwrap().ino(),
                    std::fs::metadata(&object).unwrap().ino()
                ),
                _ => assert_eq!(std::fs::read_link(&destination).unwrap(), object),
            }
            assert_eq!(std::fs::read(&object).unwrap(), b"new content");
            let entries: Vec<_> = std::fs::read_dir(root.path().join("nested"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(entries, ["file.bin"], "{mode}");
        }
    }

    /// Renaming one hard link over another of the same inode succeeds without
    /// removing either name.
    #[test]
    fn republishing_a_linked_file_leaves_no_staged_name_behind() {
        for mode in [
            MaterializationMode::Copy,
            MaterializationMode::Hardlink,
            #[cfg(unix)]
            MaterializationMode::Symlink,
        ] {
            let root = tempfile::tempdir().unwrap();
            let cache = tempfile::tempdir().unwrap();
            let oid = cached_object(cache.path(), b"payload");
            for _ in 0..3 {
                materialize(
                    &WorktreeCheckout::new(root.path()),
                    cache.path(),
                    &path("file.bin"),
                    &oid,
                    &mode.into(),
                    None,
                )
                .unwrap()
                .unwrap();
                assert_eq!(names(root.path()), ["file.bin"], "{mode}");
            }
            assert_eq!(
                std::fs::read(root.path().join("file.bin")).unwrap(),
                b"payload"
            );
        }
    }

    #[test]
    fn a_non_directory_ancestor_is_an_obstruction_that_stays_intact() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), b"user data").unwrap();
        let oid = cached_object(cache.path(), b"new content");
        for nested in ["a/file.bin", "a/b/file.bin"] {
            assert!(matches!(
                materialize(
                    &WorktreeCheckout::new(root.path()),
                    cache.path(),
                    &path(nested),
                    &oid,
                    &MaterializationMode::Copy.into(),
                    None,
                ),
                Ok(Err(Blocked::Obstruction(Obstruction::Ancestor)))
            ));
        }
        assert_eq!(std::fs::read(root.path().join("a")).unwrap(), b"user data");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn obstruction_preview_matches_what_materialization_reports() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("directory/child")).unwrap();
        std::fs::write(root.path().join("file"), b"user data").unwrap();
        let mut obstructions = WorktreeClient::new(root.path()).obstructions();
        for (candidate, expected) in [
            ("missing", None),
            ("missing/nested", None),
            ("missing/nested/deeper", None),
            ("missing-sibling", None),
            ("file", None),
            ("directory/child/new", None),
            ("directory", Some(Obstruction::Directory)),
            ("directory/child", Some(Obstruction::Directory)),
            ("file/nested", Some(Obstruction::Ancestor)),
            ("file/nested/deeper", Some(Obstruction::Ancestor)),
        ] {
            assert_eq!(
                obstructions.find(&path(candidate)).unwrap(),
                expected,
                "{candidate}"
            );
        }
    }

    #[test]
    fn a_directory_clears_only_when_removals_empty_every_touched_level() {
        let root = tempfile::tempdir().unwrap();
        let client = WorktreeClient::new(root.path());
        let paths = |values: &[&str]| values.iter().map(|value| path(value)).collect::<Vec<_>>();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join("a/one"), b"1").unwrap();
        std::fs::write(root.path().join("a/b/two"), b"2").unwrap();

        assert!(
            client
                .directory_clears(&path("a"), &paths(&["a/one", "a/b/two"]))
                .unwrap()
        );
        assert!(
            !client
                .directory_clears(&path("a"), &paths(&["a/one"]))
                .unwrap()
        );
        assert!(
            !client
                .directory_clears(&path("a"), &paths(&["a/b/two"]))
                .unwrap()
        );
        assert!(!client.directory_clears(&path("a"), &[]).unwrap());

        // Pruning reaches only directories that contained a removed file.
        std::fs::create_dir(root.path().join("a/untouched")).unwrap();
        assert!(
            !client
                .directory_clears(&path("a"), &paths(&["a/one", "a/b/two"]))
                .unwrap()
        );
        std::fs::remove_dir(root.path().join("a/untouched")).unwrap();
        std::fs::create_dir(root.path().join("empty")).unwrap();
        assert!(!client.directory_clears(&path("empty"), &[]).unwrap());
        assert!(root.path().join("a/one").exists());
    }

    #[test]
    fn status_reports_a_path_without_a_file_as_absent() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let oid = cached_object(cache.path(), b"payload");
        std::fs::create_dir(root.path().join("directory")).unwrap();
        std::fs::write(root.path().join("file"), b"payload").unwrap();
        for absent in ["missing", "directory", "file/nested", "file/nested/deeper"] {
            let entry = Entry {
                path: path(absent),
                oid,
            };
            let mut batch =
                WorktreeValidation::unscoped(&crate::CacheClient::open(cache.path().into()))
                    .verify_files(
                        &WorktreeClient::new(root.path()).source(),
                        &[WorktreeCheck::Desired {
                            entry: &entry,
                            prior: None,
                        }],
                        || {},
                    );
            let status = batch.files.pop().unwrap().unwrap();
            assert_eq!(status.kind(), WorktreeStatusKind::Absent, "{absent}");
        }
    }

    #[test]
    fn recovering_bytes_with_a_current_proof_needs_no_state_write() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let bytes = b"payload";
        let entry = Entry {
            path: path("existing.bin"),
            oid: Oid::from_bytes(*blake3::hash(bytes).as_bytes()),
        };
        let file = root.path().join(entry.path.as_str());
        std::fs::write(&file, bytes).unwrap();
        let proof = observe_regular_file_no_follow(&file).unwrap();
        let prior = FileIdentity {
            oid: entry.oid,
            proof: Some(proof),
        };
        let mut batch = WorktreeValidation::rebuild(&crate::CacheClient::open(cache.path().into()))
            .verify_files(
                &WorktreeClient::new(root.path()).source(),
                &[WorktreeCheck::Desired {
                    entry: &entry,
                    prior: Some(&prior),
                }],
                || {},
            );
        assert_eq!(batch.recovered, HashSet::from([entry.oid]));
        let status = batch.files.pop().unwrap().unwrap();
        assert_eq!(status.kind(), WorktreeStatusKind::Matches);
        assert!(status.into_state_change().is_none());
    }

    #[test]
    fn status_debug_output_does_not_expose_the_private_stat_proof() {
        let status = WorktreeFileStatus::new(WorktreeStatusKind::Matches, Destination::Vacant);
        let output = format!("{status:?}");

        assert!(output.contains("Matches"));
        assert!(!output.contains("proof"));
    }
}
