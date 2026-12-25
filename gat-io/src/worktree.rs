//! Repository worktree path resolution, inspection, and physical mutation.
//!
//! [`WorktreeValidation`] observes paths in checkout order. Its file status
//! carries the evidence needed to guard a later change to that path.
//! [`RecoverySources`] searches by object ID when a transfer or repair
//! needs verified bytes. Both use the same staged reads and retain evidence
//! that contradicts a recorded file identity, even if publication fails.
//! A cache publication alone never authorizes replacing a working file.

mod identity;
mod observations;
mod recovery;
mod verification;

use crate::cache::{self, CacheError};
use crate::file_state::{StatProof, observe_regular_file_no_follow};
use gat_core::config::MaterializationStrategy;
use gat_core::lexical_path::{GatPath, GatSubpath};
use gat_core::lock::Entry;
use gat_core::oid::Oid;
pub use identity::WorktreeCheckout;
pub(crate) use identity::{same_object, spelling_key, spelling_literal, spelling_prefix};
pub(crate) use observations::WorktreeProofs;
pub use recovery::{CacheRepairBatch, RecoveryEvidence, RecoverySources, WorktreeSource};
pub(crate) use recovery::{DisprovedStats, RecoveryBatch, ReplacementCheckpoint};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
pub(crate) use verification::{FileIdentity, FileReuse, check_regular_file};
pub use verification::{
    RecoveryMode, WorktreeBatch, WorktreeCheck, WorktreeFileStatus, WorktreeStatusKind,
    WorktreeValidation,
};

#[derive(Debug, thiserror::Error)]
pub enum WorktreePathError {
    #[error("path `{path}` cannot be materialized on this host")]
    NotMaterializable { path: String },
    #[error(
        "path `{path}` traverses symlinked ancestor `{}`; refusing to {verb} outside the repository", ancestor.display()
    )]
    SymlinkAncestor {
        path: String,
        ancestor: PathBuf,
        verb: &'static str,
    },
    #[error("`{path}` is inside a nested Git repository")]
    NestedRepository { path: String },
    #[error("`{path}` is gat/git infrastructure and can never be tracked")]
    ForbiddenInfrastructurePath { path: String },
    #[error("`{path}` is a symlink; gat does not track symlinks")]
    UnsupportedLeafSymlink { path: String },
    #[error("{operation} `{}` failed", path.display())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("internal error: {detail}")]
    Internal { detail: String },
}

type PathResult<T> = std::result::Result<T, WorktreePathError>;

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
                ensure_no_symlink_ancestors(self.root, &dest)?;
                parents.insert(parent.to_path_buf());
            }
        }
        Ok(())
    }

    pub fn reject_infrastructure(path: &GatPath) -> PathResult<()> {
        reject_infrastructure_path(path.as_str())
    }

    pub fn inspect_destination(&self, path: &GatPath) -> PathResult<DestinationKind> {
        inspect_move_destination(self.root, path)
    }

    pub fn move_path(&self, src: &GatPath, dst: &GatPath) -> Result<PendingMove, MovePathError> {
        move_path(self.root, src, dst)
    }

    /// Remove files concurrently, then prune empty touched ancestors. A file
    /// that is already gone is skipped exactly as by [`Self::remove`],
    /// leaving whatever replaced it untouched. All file removals finish
    /// before returning the first input-order error, if any; a failure skips
    /// pruning and may leave a partially removed worktree. `progress` counts
    /// each path once its removal was attempted.
    pub fn remove_and_prune(
        &self,
        paths: &[GatPath],
        progress: &gat_core::progress::ProgressHandle,
    ) -> Result<(), RemovePathError> {
        remove_and_prune(self.root, self.working_directory, paths, progress)
    }

    /// Read-only preview of the obstruction [`WorktreeCheckout::materialize`] would
    /// report for `path` in the current working tree. Symlinked ancestors are
    /// not obstructions; the publication itself rejects them.
    pub fn obstruction(&self, path: &GatPath) -> PathResult<Option<Obstruction>> {
        obstruction(self.root, path)
    }

    /// Read-only preview of whether removing exactly `removed` and pruning
    /// what that empties would clear the directory at `path`. Like
    /// [`Self::prune`], only a directory that contained a removed file is
    /// pruned, so an untouched empty directory stays in the way. With nothing
    /// removed, nothing can clear it, and the directory is not read.
    pub fn directory_clears(&self, path: &GatPath, removed: &[GatPath]) -> PathResult<bool> {
        if removed.is_empty() {
            return Ok(false);
        }
        let removed: HashSet<_> = removed.iter().map(GatPath::as_str).collect();
        let dest = resolve_worktree_path(self.root, path)?;
        directory_matches(&dest, path.as_str(), &mut |child, kind| {
            Ok(kind.is_dir() || removed.contains(child))
        })
    }

    /// Remove a managed file. A receipt is returned only when a file was
    /// unlinked. An absent file, a directory in its place, or a non-directory
    /// ancestor all mean the managed file is already gone; whatever occupies
    /// the location instead is left untouched.
    pub fn remove(&self, path: &GatPath) -> Result<Option<RemovalReceipt>, WorktreeMutationError> {
        let Some(dest) = removal_destination(self.root, path)? else {
            return Ok(None);
        };
        unlink_with_receipt(&dest, path)
    }

    /// Reuse physical-name lookups during one ordered checkout.
    #[must_use]
    pub const fn checkout(self) -> WorktreeCheckout<'root> {
        WorktreeCheckout::new(self.root)
    }

    pub fn prune(&self, removed: &[RemovalReceipt]) -> Result<(), PruneError> {
        prune_touched_ancestor_dirs(
            self.root,
            self.working_directory,
            removed.iter().map(|receipt| &receipt.path),
        )
    }
}

impl WorktreeCheckout<'_> {
    /// Publish content and update this checkout's view of hard-link names.
    pub fn materialize(
        &mut self,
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
    pub fn same_entry(&mut self, path: &GatPath, other: &GatPath) -> PathResult<bool> {
        let selected = confine_read(self.root, path)?;
        Ok(self.alias(&selected, other)?.is_some())
    }

    /// Resolve a conflicting removal or preview without touching the
    /// directory. Ordinary removals do this once, at publication.
    pub fn delegates_retirement(&mut self, path: &GatPath) -> Result<bool, WorktreeMutationError> {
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
    pub fn preview_retirements(&mut self, path: &GatPath) -> Result<usize, WorktreeMutationError> {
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
        let Some(old) = self.alias(&new, prior)? else {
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
            std::fs::rename(old, new).map_err(|source| WorktreeMutationError::Io {
                operation: "renaming",
                path: prior.to_string(),
                source,
            })?;
            #[cfg(unix)]
            self.update_link(old, identity::LinkChange::Renamed(new));
        }
        self.claim_parents(old, new);
        Ok(())
    }

    fn alias(&mut self, selected: &Path, other: &GatPath) -> PathResult<Option<PathBuf>> {
        let candidate = resolve_worktree_path(self.root, other)?;
        let same = self
            .same_physical_entry(selected, &candidate)
            .map_err(|source| WorktreePathError::Io {
                operation: "comparing directory entries for",
                path: selected.to_owned(),
                source,
            })?;
        Ok(same.then_some(candidate))
    }

    /// Retire the ledger name without unlinking an entry that is still
    /// desired under another spelling. Check the filesystem even when the
    /// paths differ only in case. A volume can support two such names.
    pub fn retire(
        &mut self,
        cache: &crate::CacheClient,
        path: &GatPath,
        guard: Option<WorktreeGuard>,
    ) -> Result<Retirement, WorktreeMutationError> {
        let Some(old) = removal_destination(self.root, path)? else {
            return Ok(Retirement::Retired(None));
        };
        let mut alias = None;
        if let Some(spellings) = self.spellings {
            // A trusted checkout skips validation. A missing file has
            // no physical owner to transfer, even under another spelling.
            if guard.is_none()
                && spellings.needs_owner_scan()
                && matches!(entry_kind(&old)?, EntryKind::Missing | EntryKind::Directory)
            {
                return Ok(Retirement::Retired(None));
            }
            for spelling in spellings.desired(path)? {
                if let Some(new) = self.alias(&old, &spelling)? {
                    if spellings.delegates(path, &spelling)? {
                        return Ok(Retirement::Delegated);
                    }
                    alias = Some((spelling, new));
                    break;
                }
            }
        }
        if guard.is_some_and(|guard| !guard.matches(&old, cache.objects_dir())) {
            // An earlier rematerialization may have replaced this very
            // entry under its new name. Retire only the old ledger row
            // when the entry is still desired. Never touch changed bytes.
            return Ok(if let Some((spelling, _)) = alias {
                Retirement::Renamed(crate::StateMutation::transfer_ownership(
                    path.clone(),
                    spelling,
                ))
            } else if matches!(entry_kind(&old)?, EntryKind::Missing | EntryKind::Directory) {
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

    fn matches(self, path: &Path, objects: &Path) -> bool {
        match self.0 {
            // An absent destination only authorizes atomic no-clobber publication.
            Destination::Vacant => false,
            Destination::Regular(prior) => {
                observe_regular_file_no_follow(path).is_some_and(|now| now.matches(&prior))
            }
            Destination::ManagedLink(oid) => std::fs::read_link(path)
                .is_ok_and(|link| managed_link_matches(&link, objects, &oid)),
        }
    }
}

/// Compare directory components lexically, without following a link. The
/// raw target must end at the object name since `Path` drops trailing
/// separators and `/.` even though both require a directory.
fn managed_link_matches(link: &Path, objects: &Path, oid: &Oid) -> bool {
    let target = cache::object::cache_path_oid(objects, oid);
    link == target
        && target.file_name().is_some_and(|name| {
            link.as_os_str()
                .as_encoded_bytes()
                .ends_with(name.as_encoded_bytes())
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    Vacant,
    Regular(StatProof),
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

/// Evidence that one worktree path was actually removed.
///
/// Its path is intentionally private and can only be consumed by
/// [`WorktreeClient::prune`].
pub struct RemovalReceipt {
    path: GatPath,
}

fn resolve_worktree_path(root: &Path, rel: &GatPath) -> PathResult<PathBuf> {
    // A lock or materialized row may predate the checks at selector entry.
    reject_infrastructure_path(rel.as_str())?;
    // GatPath has already excluded absolute paths, parent traversal and
    // noncanonical separators. Only Windows adds native drive-prefix syntax.
    if cfg!(windows)
        && Path::new(rel.as_str())
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(WorktreePathError::NotMaterializable {
            path: rel.to_string(),
        });
    }
    Ok(root.join(rel.as_str()))
}

fn ensure_no_symlink_ancestors(root: &Path, dest: &Path) -> PathResult<()> {
    check_ancestors(root, dest, Access::Mutate).map(|_| ())
}

/// What the confinement walk observed between the repository root and a leaf.
#[derive(Debug, PartialEq, Eq)]
enum Ancestry {
    /// Every ancestor exists and is a directory.
    Directories,
    /// Every existing ancestor is a directory and the rest are missing, so
    /// they can be created.
    Missing(PathBuf),
    /// An ancestor is a non-directory, so nothing can exist at the leaf.
    Obstructed(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Mutate,
    /// Explicit add selectors must stop at nested repository boundaries.
    Select,
}

/// Reject `dest` when a directory between `root` (exclusive) and `dest`
/// (exclusive) is a symlink. The root itself is where the repository lives,
/// however it was reached; the leaf is classified by each caller. The walk
/// stops at the first missing or non-directory ancestor, beneath which
/// nothing can exist.
fn check_ancestors(root: &Path, dest: &Path, access: Access) -> PathResult<Ancestry> {
    let rel = dest
        .strip_prefix(root)
        .map_err(|_| WorktreePathError::Internal {
            detail: format!("{} is not under {}", dest.display(), root.display()),
        })?;
    let mut ancestors = rel.components();
    ancestors.next_back();
    let mut ancestor = root.to_path_buf();
    for component in ancestors {
        ancestor.push(component);
        match entry_kind(&ancestor)? {
            EntryKind::Missing => return Ok(Ancestry::Missing(ancestor)),
            EntryKind::File | EntryKind::Other => return Ok(Ancestry::Obstructed(ancestor)),
            EntryKind::Symlink => {
                return Err(WorktreePathError::SymlinkAncestor {
                    path: rel.display().to_string(),
                    ancestor,
                    verb: match access {
                        Access::Read | Access::Select => "read",
                        Access::Mutate => "mutate",
                    },
                });
            }
            EntryKind::Directory => {}
        }
        if access == Access::Select {
            ancestor.push(".git");
            if entry_kind(&ancestor)? != EntryKind::Missing {
                return Err(WorktreePathError::NestedRepository {
                    path: rel.display().to_string(),
                });
            }
            ancestor.pop();
        }
    }
    Ok(Ancestry::Directories)
}

fn confine_mutation(root: &Path, path: &GatPath) -> PathResult<PathBuf> {
    let dest = resolve_worktree_path(root, path)?;
    ensure_no_symlink_ancestors(root, &dest)?;
    Ok(dest)
}

fn confine_read(root: &Path, path: &GatPath) -> PathResult<PathBuf> {
    let dest = resolve_worktree_path(root, path)?;
    check_ancestors(root, &dest, Access::Read)?;
    Ok(dest)
}

pub(crate) fn is_infrastructure_path(rel: &str) -> bool {
    // A lock created on a case-sensitive filesystem must also be safe
    // to materialize on a case-insensitive one.
    let mut components = rel.split('/');
    let root = components.next().unwrap_or_default();
    crate::repository_layout::RESERVED_ROOT_NAMES
        .iter()
        .any(|name| root.eq_ignore_ascii_case(name))
        || components.any(|name| name.eq_ignore_ascii_case(".git"))
}

fn reject_infrastructure_path(rel: &str) -> PathResult<()> {
    if is_infrastructure_path(rel) {
        return Err(WorktreePathError::ForbiddenInfrastructurePath {
            path: rel.to_string(),
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Missing,
    File,
    Directory,
    Symlink,
    Other,
}

fn inspect_literal_read_path(root: &Path, path: &GatPath) -> PathResult<EntryKind> {
    let full = resolve_worktree_path(root, path)?;
    if check_ancestors(root, &full, Access::Select)? != Ancestry::Directories {
        return Ok(EntryKind::Missing);
    }
    entry_kind(&full)
}

/// Inspect the entry itself, including dangling symlinks.
fn entry_kind(path: &Path) -> PathResult<EntryKind> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => Ok(EntryKind::Symlink),
        Ok(meta) if meta.is_file() => Ok(EntryKind::File),
        Ok(meta) if meta.is_dir() => Ok(EntryKind::Directory),
        Ok(_) => Ok(EntryKind::Other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(EntryKind::Missing),
        Err(source) => Err(WorktreePathError::Io {
            operation: "reading",
            path: path.to_owned(),
            source,
        }),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn observe_regular_file(root: &Path, path: &GatPath) -> Option<StatProof> {
    let full = resolve_worktree_path(root, path).ok()?;
    observe_regular_file_no_follow(&full)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestinationKind {
    Missing,
    Directory,
    Other,
}

fn inspect_move_destination(root: &Path, path: &GatPath) -> PathResult<DestinationKind> {
    let full = confine_mutation(root, path)?;
    Ok(match entry_kind(&full)? {
        EntryKind::Missing => DestinationKind::Missing,
        EntryKind::Directory => DestinationKind::Directory,
        EntryKind::File | EntryKind::Symlink | EntryKind::Other => DestinationKind::Other,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum MovePathError {
    #[error(transparent)]
    RestoreDestination(#[from] RestoreMoveDestinationError),
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error("creating parent directory for {path}")]
    CreateParent {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("moving {src} to {dst}")]
    Rename {
        src: String,
        dst: String,
        #[source]
        source: std::io::Error,
    },
}

/// A completed rename whose replaced destination is retained until commit.
/// Dropping an unresolved receipt preserves the backup for manual recovery.
#[must_use = "commit the move after publication or roll it back"]
pub struct PendingMove {
    root: PathBuf,
    src: GatPath,
    dst: GatPath,
    backup: Option<PathBuf>,
}

impl PendingMove {
    /// Finalize publication. Backup cleanup is best effort; failure leaves an
    /// extra recovery copy and never invalidates the published move.
    pub fn commit(self) {
        if let Some(backup) = self.backup {
            let _ = std::fs::remove_file(&backup);
            if let Some(parent) = backup.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }

    pub fn rollback(self) -> Result<(), RollbackMoveError> {
        let full_src = confine_mutation(&self.root, &self.src)?;
        let full_dst = confine_mutation(&self.root, &self.dst)?;
        std::fs::rename(&full_dst, full_src).map_err(|source| RollbackMoveError::Rename {
            src: self.src.to_string(),
            dst: self.dst.to_string(),
            source,
        })?;
        if let Some(backup) = self.backup {
            restore_move_destination(backup, &full_dst)?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("restoring the move destination from {}", backup.display())]
pub struct RestoreMoveDestinationError {
    pub backup: PathBuf,
    #[source]
    pub source: std::io::Error,
}

fn restore_move_destination(
    backup: PathBuf,
    destination: &Path,
) -> Result<(), RestoreMoveDestinationError> {
    std::fs::rename(&backup, destination).map_err(|source| RestoreMoveDestinationError {
        backup: backup.clone(),
        source,
    })?;
    let _ = std::fs::remove_dir(backup.parent().expect("backup directory"));
    Ok(())
}

fn move_path(root: &Path, src: &GatPath, dst: &GatPath) -> Result<PendingMove, MovePathError> {
    let full_src = confine_mutation(root, src)?;
    let full_dst = confine_mutation(root, dst)?;
    let parent = full_dst.parent().expect("repository-relative destination");
    std::fs::create_dir_all(parent).map_err(|source| MovePathError::CreateParent {
        path: dst.to_string(),
        source,
    })?;
    let mut pending = PendingMove {
        root: root.to_path_buf(),
        src: src.clone(),
        dst: dst.clone(),
        backup: None,
    };
    if src == dst {
        std::fs::symlink_metadata(&full_src).map_err(|source| MovePathError::Rename {
            src: src.to_string(),
            dst: dst.to_string(),
            source,
        })?;
        return Ok(pending);
    }
    let backup = match std::fs::symlink_metadata(&full_dst) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(MovePathError::Rename {
                src: src.to_string(),
                dst: dst.to_string(),
                source: std::io::Error::from(std::io::ErrorKind::IsADirectory),
            });
        }
        // Case-only renames on case-insensitive filesystems address the same
        // directory entry. Moving that entry aside would also remove the source.
        Ok(metadata)
            if !metadata.file_type().is_symlink()
                && std::fs::symlink_metadata(&full_src)
                    .is_ok_and(|m| !m.file_type().is_symlink())
                && std::fs::canonicalize(&full_src)
                    .ok()
                    .zip(std::fs::canonicalize(&full_dst).ok())
                    .is_some_and(|(src, dst)| src == dst) =>
        {
            None
        }
        Ok(_) => Some(
            tempfile::Builder::new()
                .prefix(".gat-move-")
                .tempdir_in(parent)
                .map_err(|source| WorktreePathError::Io {
                    operation: "preparing move backup",
                    path: full_dst.clone(),
                    source,
                })?,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(WorktreePathError::Io {
                operation: "inspecting move destination",
                path: full_dst,
                source,
            }
            .into());
        }
    };
    if let Some(directory) = backup {
        let backup = directory.path().join("destination");
        std::fs::rename(&full_dst, &backup).map_err(|source| WorktreePathError::Io {
            operation: "backing up move destination",
            path: full_dst.clone(),
            source,
        })?;
        // Persist before any subsequent fallible step: unwinding or rollback
        // failure must never delete the only remaining destination copy.
        let _ = directory.keep();
        pending.backup = Some(backup);
    }
    if let Err(source) = std::fs::rename(full_src, &full_dst) {
        if let Some(backup) = pending.backup.take() {
            restore_move_destination(backup, &full_dst)?;
        }
        return Err(MovePathError::Rename {
            src: src.to_string(),
            dst: dst.to_string(),
            source,
        });
    }
    Ok(pending)
}

#[derive(Debug, thiserror::Error)]
pub enum RollbackMoveError {
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error(transparent)]
    RestoreDestination(#[from] RestoreMoveDestinationError),
    #[error("moving {dst} back to {src}")]
    Rename {
        src: String,
        dst: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum RemovePathError {
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error("could not remove `{path}` from the working tree")]
    Delete {
        path: GatPath,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Prune(#[from] PruneError),
}

fn remove_and_prune(
    root: &Path,
    working_directory: Option<&GatPath>,
    paths: &[GatPath],
    progress: &gat_core::progress::ProgressHandle,
) -> Result<(), RemovePathError> {
    use rayon::prelude::*;

    // Complete physical work before pruning; retain input-order error selection.
    let results: Vec<_> = paths
        .par_iter()
        .map(|path| {
            let removed = remove_managed_file(root, path);
            progress.inc(1);
            removed.map(|removed| removed.then_some(path))
        })
        .collect();
    let mut deleted = Vec::new();
    for result in results {
        deleted.extend(result?);
    }
    prune_touched_ancestor_dirs(root, working_directory, deleted)?;
    Ok(())
}

/// An emptied directory, named by its repository-relative path, could not
/// be removed.
#[derive(Debug, thiserror::Error)]
#[error("could not remove directory `{path}`")]
pub struct PruneError {
    pub path: GatPath,
    #[source]
    pub source: std::io::Error,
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

/// Removes the now-empty ancestor directories of `deleted` paths, deepest
/// first, below `root`. A non-empty directory blocks its own ancestors, and
/// so does `working_directory`, which is never removed. The working
/// directory is matched without regard to letter case: on a case-insensitive
/// filesystem its spelling may differ from the tracked path's, and on a
/// case-sensitive one the worst outcome is an empty directory left behind.
fn prune_touched_ancestor_dirs<'path>(
    root: &Path,
    working_directory: Option<&GatPath>,
    deleted: impl IntoIterator<Item = &'path GatPath>,
) -> Result<(), PruneError> {
    let mut candidates = HashSet::new();
    for path in deleted {
        let mut current = path.as_str();
        while let Some(parent) = canonical_parent(current) {
            if !candidates.insert(parent) {
                break;
            }
            current = parent;
        }
    }
    let mut ordered: Vec<&str> = candidates.into_iter().collect();
    ordered.sort_by_cached_key(|dir| std::cmp::Reverse(dir.matches('/').count()));

    let kept = working_directory.map(|kept| kept.as_str().to_lowercase());
    let mut blocked = HashSet::new();
    for dir in ordered {
        if blocked.contains(dir)
            || kept
                .as_ref()
                .is_some_and(|kept| dir.chars().flat_map(char::to_lowercase).eq(kept.chars()))
        {
            blocked.extend(canonical_parent(dir));
            continue;
        }
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_remove_dir_attempt();
        match std::fs::remove_dir(root.join(dir)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotADirectory
                ) =>
            {
                blocked.extend(canonical_parent(dir));
            }
            Err(source) => {
                return Err(PruneError {
                    path: GatPath::parse_canonical(dir)
                        .expect("an ancestor of a canonical path is canonical"),
                    source,
                });
            }
        }
    }
    Ok(())
}

/// The parent of a canonical repository-relative path, or `None` at the
/// top level (whose parent is the repository root itself).
fn canonical_parent(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

pub(crate) fn stage_file(
    root: &Path,
    writer: &cache::CacheWriter,
    path: &GatPath,
    strategy: impl FnOnce(u64) -> Option<cache::IngestStrategy>,
    staging: cache::object::Staging,
    admit: impl FnOnce(u64) -> bool,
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
            .stage_file(&full, before.size, strategy(before.size), staging)
            .map(Some)
            .map_err(WorktreeMutationError::from)
    })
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
    #[error("could not {operation} `{path}`")]
    Io {
        operation: &'static str,
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Prune(#[from] PruneError),
}

/// Build privately beside the destination, then check the authorization
/// against the current leaf immediately before publication.
/// Failed strategies can clean up only staged files, never existing user data.
/// A non-directory ancestor is reported as an obstruction before anything is
/// staged; a directory at the destination is detected only when publishing
/// fails, keeping the common case free of an extra `lstat`.
fn materialize(
    checkout: &mut WorktreeCheckout<'_>,
    objects_dir: &Path,
    path: &GatPath,
    oid: &Oid,
    strategy: &MaterializationStrategy,
    guard: Option<WorktreeGuard>,
) -> Result<Result<Option<StatProof>, Blocked>, WorktreeMutationError> {
    let root = checkout.root;
    let dest = resolve_worktree_path(root, path)?;
    let ancestry = check_ancestors(root, &dest, Access::Mutate)?;
    if matches!(ancestry, Ancestry::Obstructed(_)) {
        return Ok(Err(Blocked::Obstruction(Obstruction::Ancestor)));
    }
    let parent = dest.parent().expect("repository-relative file path");
    if matches!(ancestry, Ancestry::Missing(_)) {
        std::fs::create_dir_all(parent).map_err(|source| WorktreeMutationError::Io {
            operation: "creating parent directory for",
            path: path.to_string(),
            source,
        })?;
    }
    let object = cache::object::cache_path_oid(objects_dir, oid);
    #[cfg(unix)]
    checkout.before_mutation(&dest);
    let staged = stage(parent, &object, strategy, path)?;
    let publish = match guard {
        Some(WorktreeGuard(Destination::Vacant)) => staged.persist_noclobber(&dest),
        Some(guard) if !guard.matches(&dest, objects_dir) => {
            return Ok(Err(Blocked::Changed));
        }
        _ => staged.persist(&dest),
    };
    match publish {
        Ok(()) => {
            let metadata = std::fs::symlink_metadata(&dest).ok();
            #[cfg(unix)]
            checkout.update_link(&dest, identity::LinkChange::Published(metadata.as_ref()));
            Ok(Ok(metadata
                .as_ref()
                .and_then(crate::file_state::stat_proof_from_metadata)))
        }
        // The failed persist hands back the staged path, which is removed when
        // dropped here.
        Err(_) if std::fs::symlink_metadata(&dest).is_ok_and(|metadata| metadata.is_dir()) => {
            Ok(Err(Blocked::Obstruction(Obstruction::Directory)))
        }
        Err(error)
            if guard.is_some() && error.error.kind() == std::io::ErrorKind::AlreadyExists =>
        {
            Ok(Err(Blocked::Changed))
        }
        Err(error) => Err(WorktreeMutationError::Io {
            operation: "publishing",
            path: path.to_string(),
            source: error.error,
        }),
    }
}

/// Create `object`'s representation under a fresh private name in `parent`.
/// The returned path removes the staged entry when dropped, so a failure
/// never leaves it behind. Strategies create their name exclusively: a name
/// that is already taken is left untouched and another one is tried.
fn stage(
    parent: &Path,
    object: &Path,
    strategy: &MaterializationStrategy,
    path: &GatPath,
) -> Result<tempfile::TempPath, WorktreeMutationError> {
    let mut failure = None;
    let staged = tempfile::Builder::new()
        .prefix(".gat-materialize-")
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
    match (staged, failure) {
        (Ok(staged), _) => Ok(staged.into_temp_path()),
        (Err(_), Some(error)) => Err(error.into()),
        (Err(source), None) => Err(WorktreeMutationError::Io {
            operation: "preparing materialization for",
            path: path.to_string(),
            source,
        }),
    }
}

/// What [`materialize`] would find in the way, without its symlink rejection.
fn obstruction(root: &Path, path: &GatPath) -> PathResult<Option<Obstruction>> {
    let dest = resolve_worktree_path(root, path)?;
    // The planner authorizes any retiring link. A preview must not inspect
    // the leaf through that link while it is still on disk.
    match check_ancestors(root, &dest, Access::Read) {
        Ok(Ancestry::Obstructed(_)) => Ok(Some(Obstruction::Ancestor)),
        Ok(Ancestry::Missing(_)) | Err(WorktreePathError::SymlinkAncestor { .. }) => Ok(None),
        Ok(Ancestry::Directories) => {
            Ok((entry_kind(&dest)? == EntryKind::Directory).then_some(Obstruction::Directory))
        }
        Err(error) => Err(error),
    }
}

/// Every directory must contain at least one authorized leaf. Never
/// follow symlinks or descend through an unauthorized directory.
fn directory_matches<E: From<WorktreePathError>>(
    dir: &Path,
    rel: &str,
    matches: &mut impl FnMut(&str, std::fs::FileType) -> Result<bool, E>,
) -> Result<bool, E> {
    let io_error = |path: &Path| {
        let path = path.to_path_buf();
        move |source| WorktreePathError::Io {
            operation: "reading",
            path,
            source,
        }
    };
    let mut touched = false;
    for entry in std::fs::read_dir(dir).map_err(io_error(dir))? {
        let entry = entry.map_err(io_error(dir))?;
        let name = entry.file_name();
        // An unrepresentable name can never be a managed file.
        let Some(name) = name.to_str() else {
            return Ok(false);
        };
        let child = format!("{rel}/{name}");
        let kind = entry.file_type().map_err(io_error(&entry.path()))?;
        if !matches(&child, kind)?
            || (kind.is_dir() && !directory_matches(&entry.path(), &child, matches)?)
        {
            return Ok(false);
        }
        touched = true;
    }
    Ok(touched)
}

/// A missing or obstructed parent already rules out a managed leaf.
/// Both bulk removal and guarded retirement use this confinement check.
fn removal_destination(root: &Path, path: &GatPath) -> PathResult<Option<PathBuf>> {
    let dest = resolve_worktree_path(root, path)?;
    let ancestry = check_ancestors(root, &dest, Access::Mutate)?;
    Ok((ancestry == Ancestry::Directories).then_some(dest))
}

fn remove_managed_file(root: &Path, path: &GatPath) -> Result<bool, RemovePathError> {
    let Some(dest) = removal_destination(root, path)? else {
        return Ok(false);
    };
    unlink(&dest).map_err(|source| RemovePathError::Delete {
        path: path.clone(),
        source,
    })
}

fn unlink_with_receipt(
    dest: &Path,
    path: &GatPath,
) -> Result<Option<RemovalReceipt>, WorktreeMutationError> {
    let removed = unlink(dest).map_err(|source| WorktreeMutationError::Io {
        operation: "removing",
        path: path.to_string(),
        source,
    })?;
    Ok(removed.then(|| RemovalReceipt { path: path.clone() }))
}

fn unlink(dest: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(dest) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        // Checked only after a failure, keeping the common removal one call.
        #[cfg(windows)]
        Err(_)
            if std::fs::symlink_metadata(dest).is_ok_and(|metadata| {
                use std::os::windows::fs::FileTypeExt;
                metadata.file_type().is_symlink_dir()
            }) =>
        {
            std::fs::remove_dir(dest).map(|()| true)
        }
        Err(_) if std::fs::symlink_metadata(dest).is_ok_and(|metadata| metadata.is_dir()) => {
            Ok(false)
        }
        Err(source) => Err(source),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::config::MaterializationMode;

    fn path(value: &str) -> GatPath {
        GatPath::parse_canonical(value).unwrap()
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn mutation_validation_reports_the_first_invalid_path_in_input_order() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = WorktreeClient::new(temp.path());
        #[cfg(windows)]
        let invalid = ["Z:/child/leaf", "A:/child/leaf"];
        #[cfg(unix)]
        let invalid = {
            for link in ["a", "z"] {
                std::os::unix::fs::symlink("missing", temp.path().join(link)).unwrap();
            }
            ["z/child/leaf", "a/child/leaf"]
        };

        worktree.validate_mutations(&[]).unwrap();
        for count in [16, 8192] {
            let mut paths: Vec<_> = (0..count).map(|i| path(&format!("file-{i}"))).collect();
            worktree.validate_mutations(&paths).unwrap();
            for [first, second] in [invalid, [invalid[1], invalid[0]]] {
                paths[count / 2 + 1] = path(first);
                paths[count - 1] = path(second);
                let error = worktree.validate_mutations(&paths).unwrap_err();
                #[cfg(windows)]
                assert!(
                    matches!(error, WorktreePathError::NotMaterializable { path } if path == first)
                );
                #[cfg(unix)]
                assert!(
                    matches!(error, WorktreePathError::SymlinkAncestor { path, .. } if path == first)
                );
            }
        }
    }

    fn cached_object(objects_dir: &Path, bytes: &[u8]) -> Oid {
        let oid = Oid::from_bytes(*blake3::hash(bytes).as_bytes());
        let object = cache::object::cache_path_oid(objects_dir, &oid);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(object, bytes).unwrap();
        oid
    }

    fn move_fixture() -> (tempfile::TempDir, GatPath, GatPath) {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("source"), b"source bytes").unwrap();
        std::fs::write(temp.path().join("destination"), b"destination bytes").unwrap();
        (
            temp,
            GatPath::parse_canonical("source").unwrap(),
            GatPath::parse_canonical("destination").unwrap(),
        )
    }

    #[test]
    fn move_receipt_restores_both_files_or_discards_backup_on_commit() {
        for commit in [false, true] {
            let (temp, src, dst) = move_fixture();
            let pending = move_path(temp.path(), &src, &dst).unwrap();
            let backup = pending.backup.clone().unwrap();
            assert_eq!(std::fs::read(&backup).unwrap(), b"destination bytes");
            assert_eq!(
                std::fs::read(temp.path().join("destination")).unwrap(),
                b"source bytes"
            );
            if commit {
                pending.commit();
                assert!(!temp.path().join("source").exists());
                assert_eq!(
                    std::fs::read(temp.path().join("destination")).unwrap(),
                    b"source bytes"
                );
            } else {
                pending.rollback().unwrap();
                assert_eq!(
                    std::fs::read(temp.path().join("source")).unwrap(),
                    b"source bytes"
                );
                assert_eq!(
                    std::fs::read(temp.path().join("destination")).unwrap(),
                    b"destination bytes"
                );
            }
            assert!(!backup.parent().unwrap().exists());
        }
    }

    #[test]
    #[cfg(windows)]
    fn case_only_move_does_not_back_up_its_own_source() {
        for commit in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::write(temp.path().join("Original"), b"payload").unwrap();
            let src = GatPath::parse_canonical("Original").unwrap();
            let dst = GatPath::parse_canonical("original").unwrap();
            let pending = move_path(temp.path(), &src, &dst).unwrap();
            assert!(pending.backup.is_none());
            if commit {
                pending.commit();
            } else {
                pending.rollback().unwrap();
            }
            let entries = std::fs::read_dir(temp.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            assert_eq!(
                entries,
                [std::ffi::OsString::from(if commit {
                    "original"
                } else {
                    "Original"
                })]
            );
            assert_eq!(
                std::fs::read(
                    temp.path()
                        .join(if commit { "original" } else { "Original" })
                )
                .unwrap(),
                b"payload"
            );
        }
    }

    #[test]
    fn failed_move_restores_destination_before_returning() {
        let (temp, src, dst) = move_fixture();
        std::fs::remove_file(temp.path().join("source")).unwrap();
        assert!(matches!(
            move_path(temp.path(), &src, &dst),
            Err(MovePathError::Rename { .. })
        ));
        assert_eq!(
            std::fs::read(temp.path().join("destination")).unwrap(),
            b"destination bytes"
        );
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_rollback_and_unresolved_receipt_preserve_backup() {
        for rollback in [false, true] {
            let (temp, src, dst) = move_fixture();
            let pending = move_path(temp.path(), &src, &dst).unwrap();
            let backup = pending.backup.clone().unwrap();
            if rollback {
                std::fs::create_dir(temp.path().join("source")).unwrap();
                assert!(matches!(
                    pending.rollback(),
                    Err(RollbackMoveError::Rename { .. })
                ));
            } else {
                drop(pending);
            }
            assert_eq!(std::fs::read(&backup).unwrap(), b"destination bytes");
            assert_eq!(
                std::fs::read(temp.path().join("destination")).unwrap(),
                b"source bytes"
            );
        }
    }

    #[test]
    fn failed_destination_restore_reports_the_retained_backup() {
        let temp = tempfile::tempdir().unwrap();
        let backup = temp.path().join("backup");
        let destination = temp.path().join("blocked");
        std::fs::write(&backup, b"original destination").unwrap();
        std::fs::create_dir(&destination).unwrap();
        let error = restore_move_destination(backup.clone(), &destination).unwrap_err();
        assert_eq!(error.backup, backup);
        assert_eq!(std::fs::read(&backup).unwrap(), b"original destination");
    }

    #[test]
    #[cfg(unix)]
    fn move_rollback_restores_dangling_destination_symlink_without_following_it() {
        let (temp, src, dst) = move_fixture();
        std::fs::remove_file(temp.path().join("destination")).unwrap();
        std::os::unix::fs::symlink("missing-target", temp.path().join("destination")).unwrap();
        move_path(temp.path(), &src, &dst)
            .unwrap()
            .rollback()
            .unwrap();
        assert_eq!(
            std::fs::read_link(temp.path().join("destination")).unwrap(),
            PathBuf::from("missing-target")
        );
        assert!(!temp.path().join("missing-target").exists());
        assert_eq!(
            std::fs::read(temp.path().join("source")).unwrap(),
            b"source bytes"
        );
    }

    #[test]
    fn resolves_normal_relative_path() {
        assert_eq!(
            resolve_worktree_path(Path::new("/repo"), &path("data/file.bin")).unwrap(),
            PathBuf::from("/repo/data/file.bin")
        );
    }

    #[cfg(unix)]
    #[test]
    fn selector_stops_at_a_nested_repository_before_inspecting_its_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("vendor");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join(".git"), "gitdir: ../modules/vendor").unwrap();
        std::os::unix::fs::symlink("..", nested.join("link")).unwrap();
        let client = WorktreeClient::new(root.path());
        assert!(matches!(
            client.inspect(&path("vendor/link/*.bin")),
            Err(WorktreePathError::NestedRepository { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_read_ancestor() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("outside")).unwrap();

        assert!(matches!(
            confine_read(root.path(), &path("outside/file")),
            Err(WorktreePathError::SymlinkAncestor { verb: "read", .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_repository_root_is_not_an_escaping_ancestor() {
        use std::os::unix::fs::symlink;

        let links = tempfile::tempdir().unwrap();
        let repository = tempfile::tempdir().unwrap();
        std::fs::create_dir(repository.path().join("data")).unwrap();
        let root = links.path().join("repository");
        symlink(repository.path(), &root).unwrap();

        assert_eq!(
            confine_mutation(&root, &path("data/file")).unwrap(),
            root.join("data/file")
        );
        symlink(links.path(), repository.path().join("data/linked")).unwrap();
        assert!(matches!(
            confine_mutation(&root, &path("data/linked/file")),
            Err(WorktreePathError::SymlinkAncestor { verb: "mutate", .. })
        ));
    }

    #[test]
    fn missing_ancestors_are_not_symlinks() {
        let root = tempfile::tempdir().unwrap();
        assert!(confine_mutation(root.path(), &path("new/nested/file")).is_ok());
    }

    #[test]
    fn git_metadata_is_reserved_at_any_depth_and_gat_names_only_at_the_root() {
        assert!(is_infrastructure_path(".git/info/exclude"));
        assert!(is_infrastructure_path(".gat/state/state.sqlite3"));
        assert!(is_infrastructure_path(".GiT/config"));
        assert!(is_infrastructure_path("GAT.LOCK/46.tsv"));
        assert!(is_infrastructure_path("vendor/.git/config"));
        assert!(!is_infrastructure_path("vendor/.gitignore"));
        assert!(!is_infrastructure_path("gat.lock.backup"));
    }

    #[test]
    fn capability_classifies_paths_and_consumes_removal_receipts() {
        let root = tempfile::tempdir().unwrap();
        let client = WorktreeClient::new(root.path());
        std::fs::create_dir_all(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("nested/file.bin"), b"payload").unwrap();

        assert_eq!(
            client.inspect(&path("nested/file.bin")).unwrap(),
            EntryKind::File
        );
        assert_eq!(
            client.inspect(&path("missing.bin")).unwrap(),
            EntryKind::Missing
        );

        let removed = client.remove(&path("nested/file.bin")).unwrap().unwrap();
        client.prune(&[removed]).unwrap();
        assert!(!root.path().join("nested").exists());
    }

    #[test]
    fn materialize_create_publishes_content_and_returns_a_stat_proof() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let oid = cached_object(cache.path(), b"payload");

        let proof = materialize(
            &mut WorktreeCheckout::new(root.path()),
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
                    &mut WorktreeCheckout::new(root.path()),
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
                    &mut WorktreeCheckout::new(root.path()),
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
                &mut WorktreeCheckout::new(root.path()),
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
                        &mut WorktreeCheckout::new(root.path()),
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

            assert!(staged.persist(&destination).is_err());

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
                &mut WorktreeCheckout::new(root.path()),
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

    #[test]
    fn a_non_directory_ancestor_is_an_obstruction_that_stays_intact() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), b"user data").unwrap();
        let oid = cached_object(cache.path(), b"new content");
        for nested in ["a/file.bin", "a/b/file.bin"] {
            assert!(matches!(
                materialize(
                    &mut WorktreeCheckout::new(root.path()),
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
        let client = WorktreeClient::new(root.path());
        for (candidate, expected) in [
            ("missing", None),
            ("missing/nested", None),
            ("file", None),
            ("directory/child/new", None),
            ("directory", Some(Obstruction::Directory)),
            ("directory/child", Some(Obstruction::Directory)),
            ("file/nested", Some(Obstruction::Ancestor)),
            ("file/nested/deeper", Some(Obstruction::Ancestor)),
        ] {
            assert_eq!(
                client.obstruction(&path(candidate)).unwrap(),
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
    fn removal_leaves_whatever_replaced_the_managed_file_in_place() {
        let root = tempfile::tempdir().unwrap();
        let client = WorktreeClient::new(root.path());
        std::fs::create_dir(root.path().join("directory")).unwrap();
        std::fs::write(root.path().join("directory/user"), b"user data").unwrap();
        std::fs::write(root.path().join("file"), b"user data").unwrap();

        for gone in ["directory", "file/nested", "missing"] {
            assert!(client.remove(&path(gone)).unwrap().is_none(), "{gone}");
        }
        assert_eq!(
            std::fs::read(root.path().join("directory/user")).unwrap(),
            b"user data"
        );
        assert_eq!(
            std::fs::read(root.path().join("file")).unwrap(),
            b"user data"
        );
        assert!(client.remove(&path("file")).unwrap().is_some());
        assert!(!root.path().join("file").exists());
    }

    #[test]
    fn batch_removal_leaves_whatever_replaced_a_managed_file_in_place() {
        let root = tempfile::tempdir().unwrap();
        let client = WorktreeClient::new(root.path());
        std::fs::create_dir_all(root.path().join("directory/nested")).unwrap();
        std::fs::write(root.path().join("directory/user"), b"user data").unwrap();
        std::fs::write(root.path().join("blocker"), b"user data").unwrap();
        std::fs::create_dir(root.path().join("vacated")).unwrap();
        std::fs::write(root.path().join("vacated/file"), b"managed").unwrap();

        client
            .remove_and_prune(
                &[
                    path("directory"),
                    path("directory/nested"),
                    path("blocker/nested"),
                    path("missing"),
                    path("vacated/file"),
                ],
                &gat_core::progress::ProgressHandle::default(),
            )
            .unwrap();

        assert_eq!(
            std::fs::read(root.path().join("directory/user")).unwrap(),
            b"user data"
        );
        assert!(root.path().join("directory/nested").is_dir());
        assert_eq!(
            std::fs::read(root.path().join("blocker")).unwrap(),
            b"user data"
        );
        assert!(!root.path().join("vacated").exists());
    }

    #[test]
    fn pruning_keeps_the_current_directory_and_removes_emptied_siblings() {
        let root = tempfile::tempdir().unwrap();
        let working_directory = GatSubpath::Path(path("data/here"));
        let client = WorktreeClient::new(root.path()).in_directory(&working_directory);
        for file in ["data/here/file", "data/here/nested/file", "data/gone/file"] {
            let file = root.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"managed").unwrap();
        }

        client
            .remove_and_prune(
                &[
                    path("data/here/file"),
                    path("data/here/nested/file"),
                    path("data/gone/file"),
                ],
                &gat_core::progress::ProgressHandle::default(),
            )
            .unwrap();

        assert!(root.path().join("data/here").is_dir());
        assert!(!root.path().join("data/here/nested").exists());
        assert!(!root.path().join("data/gone").exists());
    }

    /// A case-insensitive filesystem lets the invocation spell its directory
    /// differently from the tracked path.
    #[test]
    fn pruning_keeps_a_current_directory_spelled_in_another_case() {
        let root = tempfile::tempdir().unwrap();
        let working_directory = GatSubpath::Path(path("Data/Here"));
        let client = WorktreeClient::new(root.path()).in_directory(&working_directory);
        std::fs::create_dir_all(root.path().join("data/here")).unwrap();
        std::fs::write(root.path().join("data/here/file"), b"managed").unwrap();

        client
            .remove_and_prune(
                &[path("data/here/file")],
                &gat_core::progress::ProgressHandle::default(),
            )
            .unwrap();

        assert!(root.path().join("data/here").is_dir());
    }

    #[test]
    fn receipt_pruning_keeps_the_current_directory() {
        let root = tempfile::tempdir().unwrap();
        let working_directory = GatSubpath::Path(path("here"));
        let client = WorktreeClient::new(root.path()).in_directory(&working_directory);
        std::fs::create_dir_all(root.path().join("here/nested")).unwrap();
        std::fs::write(root.path().join("here/nested/file"), b"managed").unwrap();

        let removed = client.remove(&path("here/nested/file")).unwrap().unwrap();
        client.prune(&[removed]).unwrap();

        assert!(root.path().join("here").is_dir());
        assert!(!root.path().join("here/nested").exists());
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
                WorktreeValidation::trusted(&crate::CacheClient::open(cache.path().into()))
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
        let prior = crate::MaterializedRow::from_entry(entry.clone(), Some(proof));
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
