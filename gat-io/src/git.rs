//! Physical Git repository access.
//!
//! This module exposes semantic repository facts while keeping Gix
//! repositories and concrete Gix errors inside `gat-io`.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gat_core::git::{GitCommitId, GitRevisionSpec};
use gat_core::history::HistorySelection;
use gat_core::lock::validated::ValidatedLockFile;

use crate::RepositoryLayout;

mod clone_progress;
mod discovery;
mod gitignore;
mod history;
mod ignore_matcher;
mod integration;
mod location;
mod lock_snapshot;

pub use discovery::{
    AddExclusion, AddExclusionReason, GitDiscovery, GitDiscoveryError, GitDiscoveryErrorKind,
};
#[cfg(any(test, feature = "test-support"))]
pub use gitignore::test_support as gitignore_test_support;
pub use gitignore::{
    GitIgnoreFileError, GitIgnoreObservation, GitIgnoreUpdate, mutate_gitignore, read_gitignore,
};
pub(crate) use gitignore::{GitIgnoreVerification, verify_gitignore};
pub use history::{GitHistoryError, GitHistoryErrorKind, HistoryCoverage, parse_cli_date};
pub use ignore_matcher::GitIgnoreMatcher;
pub use integration::{
    GitHook, GitIntegration, GitIntegrationError, GitIntegrationErrorKind, GitIntegrationStatus,
    MergeAttributes,
};
pub use location::{
    CloneHistory, GitCloneError, GitCloneErrorKind, GitLocation, GitLocationError, GitLocationKind,
    GitProject, GitProjectError, PrepareGitRepositoryError, PreparedGitRepository, parse_location,
    prepare_git_repository,
};
#[cfg(any(test, feature = "test-support"))]
pub use lock_snapshot::test_support as lock_snapshot_test_support;
pub use lock_snapshot::{
    IndexLockError, IndexLockFiles, LockSnapshot, LockSnapshotError, SnapshotComparisonError,
    SnapshotShard,
};

/// Git's own `core.deltaBaseCacheLimit` default.
const DELTA_BASE_CACHE_BYTES: usize = 96 * 1024 * 1024;

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

#[derive(Debug, thiserror::Error)]
enum RootEntryError {
    #[error(transparent)]
    Decode(#[from] gix::Error),
    #[error("multiple entries named `{0}` in the Git root tree")]
    Duplicate(&'static str),
}

/// A missing lock or config has a valid default. Gix's `find_entry`
/// discards decoding errors, which could silently select that default.
fn find_unique_entry<'repo, 'tree>(
    tree: &'tree gix::Tree<'repo>,
    name: &'static str,
) -> Result<Option<gix::object::tree::EntryRef<'repo, 'tree>>, RootEntryError> {
    let mut found = None;
    for entry in tree.iter() {
        let entry = entry?;
        if entry.filename() == name {
            if found.is_some() {
                return Err(RootEntryError::Duplicate(name));
            }
            found = Some(entry);
        }
    }
    Ok(found)
}

/// Opaque, reusable access to one opened Git repository.
///
/// Gix repository, object, tree, blob, ref, and walk values never cross this
/// boundary. Cloned snapshots share the same opened repository.
pub struct GitReader {
    repo: Rc<gix::Repository>,
    root: PathBuf,
}

impl GitReader {
    /// Opens one repository for reuse across related Git reads.
    ///
    /// # Errors
    ///
    /// Returns [`GitOpenError`] when the layout root is not an openable Git
    /// repository.
    pub fn open(layout: &RepositoryLayout) -> Result<Self, GitOpenError> {
        Self::open_at_path(layout.root_path())
    }

    fn open_at_path(root: &Path) -> Result<Self, GitOpenError> {
        let mut repo = gix::open(root).map_err(|source| GitOpenError {
            path: root.to_path_buf(),
            source: Box::new(source),
        })?;
        // Successive lock versions are stored as delta chains; without a
        // delta-base cache every version read re-expands its whole chain.
        // Only this handle gets one. Handles made for worker threads read a
        // single version of each file, so they would only multiply its memory.
        let cache_bytes = delta_base_cache_bytes(&repo);
        if cache_bytes > 0 {
            repo.objects.set_pack_cache(move || {
                Box::new(gix::odb::pack::cache::lru::MemoryCappedHashmap::new(
                    cache_bytes,
                ))
            });
        }
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_repository_open();
        Ok(Self {
            repo: Rc::new(repo),
            root: root.to_path_buf(),
        })
    }

    /// Reads the staged `gat.lock` through this opened repository.
    ///
    /// # Errors
    ///
    /// Returns [`LockSnapshotError`] when the index cannot be read or its
    /// `gat.lock` entries do not form one valid lock shape.
    pub fn staged_lock_snapshot(&self) -> Result<LockSnapshot, LockSnapshotError> {
        LockSnapshot::staged_with(self)
    }

    /// The lock files recorded in the indexes of this repository's worktrees.
    #[must_use]
    pub fn index_lock_files(&self) -> IndexLockFiles<'_> {
        IndexLockFiles::new(self)
    }

    /// Reads `gat.lock` at one revision through this opened repository.
    ///
    /// # Errors
    ///
    /// Returns [`LockSnapshotError`] when the revision does not resolve to a
    /// commit or its `gat.lock` tree does not form one valid lock shape.
    pub fn lock_snapshot_at(
        &self,
        revision: &GitRevisionSpec,
    ) -> Result<LockSnapshot, LockSnapshotError> {
        lock_snapshot::TreeReader::new(self).at_rev(revision)
    }

    /// Resolve two revision manifests through one bounded object cache.
    /// Most directories of a wide lock are identical on both sides. Drop
    /// the cache before reading any potentially large lock blobs.
    pub fn lock_snapshots_at(
        &self,
        from: &GitRevisionSpec,
        to: &GitRevisionSpec,
    ) -> Result<(LockSnapshot, LockSnapshot), LockSnapshotError> {
        let mut trees = lock_snapshot::TreeReader::for_comparison(self);
        let before = trees.at_rev(from)?;
        let after = trees.at_rev(to)?;
        Ok((before, after))
    }

    /// The directories of the repository's other worktrees, main and linked.
    /// A registered worktree whose directory is gone is left out, unless it is
    /// locked: then only its directory is away.
    ///
    /// # Errors
    ///
    /// Returns [`GitHistoryError`] when a worktree registration cannot be read
    /// or the directory of a locked worktree is unavailable.
    pub fn other_worktrees(&self) -> Result<Vec<PathBuf>, GitHistoryError> {
        history::other_worktrees(&self.repo, &self.root)
    }

    /// Lend each validated lock file or shard reachable from the selected commits.
    ///
    /// Each distinct lock blob is read and certified once per call. History
    /// also covers older shard layouts, so only individual documents are
    /// validated here. Use [`LockSnapshot::read_lock`] to check the placement
    /// and consistency of all files at one revision.
    ///
    /// # Errors
    ///
    /// Returns the visitor's error, a [`GitHistoryError`] when history cannot
    /// be traversed, or a lock error when a historical lock is invalid.
    pub fn visit_history_lock_files<E>(
        &self,
        selection: &HistorySelection,
        visit: impl FnMut(&ValidatedLockFile<'_>) -> Result<(), E>,
    ) -> Result<HistoryCoverage, E>
    where
        E: From<GitHistoryError> + From<gat_core::lock::LockDomainError>,
    {
        history::visit_history_lock_files_with(&self.repo, selection, visit)
    }
}

/// Gix reads `core.deltaBaseCacheLimit` only in builds with a feature that
/// Gat does not enable, so apply the user's limit here.
fn delta_base_cache_bytes(repo: &gix::Repository) -> usize {
    repo.config_snapshot()
        .integer("core.deltaBaseCacheLimit")
        .and_then(|bytes| usize::try_from(bytes).ok())
        .unwrap_or(DELTA_BASE_CACHE_BYTES)
}

/// Failure to open a Git repository for structural path discovery.
#[derive(Debug, thiserror::Error)]
#[error("could not open the git repository at `{}`", path.display())]
pub struct GitOpenError {
    path: PathBuf,
    #[source]
    source: Box<gix::Error>,
}

impl GitOpenError {
    /// OS classification of repository discovery/configuration access.
    #[must_use]
    pub fn io_kind(&self) -> Option<std::io::ErrorKind> {
        self.source
            .downcast_any_ref::<std::io::Error>()
            .map(std::io::Error::kind)
    }

    /// The repository path that could not be opened.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Opens the repository at `root` for structural access.
///
/// Opening is isolated from system, user, application, and environment
/// configuration: callers need only the repository layout and its local
/// configuration.
fn open_isolated(root: &Path) -> Result<gix::Repository, GitOpenError> {
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_isolated_open();
    gix::open_opts(root, gix::open::Options::isolated()).map_err(|source| GitOpenError {
        path: root.to_path_buf(),
        source: Box::new(source),
    })
}

/// Semantic stage at which strict commit resolution failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveCommitErrorKind {
    ResolveRevision,
    UnsupportedHashKind,
}

/// Failure to resolve a revision to an exact commit identity.
#[derive(Debug)]
pub struct ResolveCommitError {
    kind: ResolveCommitErrorKind,
    revision: String,
    source: Option<BoxedSource>,
}

impl ResolveCommitError {
    /// The semantic stage that failed.
    #[must_use]
    pub const fn kind(&self) -> ResolveCommitErrorKind {
        self.kind
    }

    /// The unresolved revision expression.
    #[must_use]
    pub fn revision(&self) -> &str {
        &self.revision
    }
}

impl std::fmt::Display for ResolveCommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            ResolveCommitErrorKind::ResolveRevision => {
                write!(f, "could not resolve revision `{}`", self.revision)
            }
            ResolveCommitErrorKind::UnsupportedHashKind => {
                write!(f, "the resolved commit uses an unsupported hash kind")
            }
        }
    }
}

impl std::error::Error for ResolveCommitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// Maps a Gix object ID to Gat's semantic commit ID, or `None` for a hash
/// kind Gat does not support.
const fn semantic_commit_id(id: gix::ObjectId) -> Option<GitCommitId> {
    match id {
        gix::ObjectId::Sha1(bytes) => Some(GitCommitId::Sha1(bytes)),
        gix::ObjectId::Sha256(bytes) => Some(GitCommitId::Sha256(bytes)),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// Strictly resolves `revision` and peels it to a commit.
fn resolve_commit_object<'repo>(
    repo: &'repo gix::Repository,
    revision: &str,
) -> Result<gix::Commit<'repo>, BoxedSource> {
    repo.rev_parse_single(revision)
        .map_err(|source| Box::new(source) as BoxedSource)?
        .object()
        .map_err(|source| Box::new(source) as BoxedSource)?
        .peel_to_commit()
        .map_err(|source| Box::new(source) as BoxedSource)
}

/// Strictly resolves `revision` to a commit and its semantic ID.
fn resolve_commit<'repo>(
    repo: &'repo gix::Repository,
    revision: &str,
) -> Result<(GitCommitId, gix::Commit<'repo>), ResolveCommitError> {
    let error = |kind, source| ResolveCommitError {
        kind,
        revision: revision.to_owned(),
        source,
    };
    let commit = resolve_commit_object(repo, revision)
        .map_err(|source| error(ResolveCommitErrorKind::ResolveRevision, Some(source)))?;
    let id = semantic_commit_id(commit.id)
        .ok_or_else(|| error(ResolveCommitErrorKind::UnsupportedHashKind, None))?;
    Ok((id, commit))
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static REPOSITORY_OPENS: Cell<usize> = const { Cell::new(0) };
        static ISOLATED_OPENS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn record_repository_open() {
        REPOSITORY_OPENS.with(|counter| counter.set(counter.get() + 1));
    }

    pub fn repository_opens() -> usize {
        REPOSITORY_OPENS.with(Cell::get)
    }

    pub(crate) fn record_isolated_open() {
        ISOLATED_OPENS.with(|counter| counter.set(counter.get() + 1));
    }

    /// Structural opens (common-directory and local-configuration access).
    pub fn isolated_opens() -> usize {
        ISOLATED_OPENS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_or_duplicated_root_entries_are_not_treated_as_missing() {
        let tmp = test_support_git::empty_git_repo();
        let repo = gix::open(tmp.path()).unwrap();
        let id = gix::ObjectId::null(repo.object_hash());
        let tree = |bytes| gix::Tree::from_data(id, bytes, &repo);
        let mut bytes = b"100644 gat.lock\0".to_vec();
        bytes.extend_from_slice(id.as_slice());
        let duplicate = tree(bytes.repeat(2));
        assert!(matches!(
            find_unique_entry(&duplicate, "gat.lock"),
            Err(RootEntryError::Duplicate("gat.lock"))
        ));
        bytes.pop();
        assert!(matches!(
            find_unique_entry(&tree(bytes), "gat.lock"),
            Err(RootEntryError::Decode(_))
        ));
    }

    #[test]
    fn a_configured_delta_base_cache_limit_replaces_the_default() {
        let tmp = test_support_git::empty_git_repo();
        let bytes = || delta_base_cache_bytes(&gix::open(tmp.path()).unwrap());
        assert_eq!(bytes(), DELTA_BASE_CACHE_BYTES);
        for (configured, expected) in [("2k", 2048), ("0", 0)] {
            test_support_git::run_git(
                tmp.path(),
                &["config", "core.deltaBaseCacheLimit", configured],
            );
            assert_eq!(bytes(), expected);
            GitReader::open_at_path(tmp.path()).unwrap();
        }
    }

    #[test]
    fn resolve_commit_classifies_an_unborn_head_without_exposing_gix_types() {
        let tmp = test_support_git::empty_git_repo();
        let repo = gix::open(tmp.path()).unwrap();

        let err = resolve_commit(&repo, "HEAD").unwrap_err();

        assert_eq!(err.kind(), ResolveCommitErrorKind::ResolveRevision);
        assert_eq!(err.revision(), "HEAD");
    }

    #[test]
    fn git_integration_resolves_the_common_directory_once() {
        let tmp = test_support_git::empty_git_repo();
        let layout = RepositoryLayout::at(tmp.path().to_path_buf());
        let before = test_support::isolated_opens();

        let integration = GitIntegration::open(&layout).unwrap();
        assert_eq!(
            integration
                .read_hook(gat_core::git::ManagedHook::PostCheckout)
                .unwrap(),
            None
        );
        assert_eq!(
            integration
                .read_hook(gat_core::git::ManagedHook::PostMerge)
                .unwrap(),
            None
        );

        assert_eq!(test_support::isolated_opens() - before, 1);
    }

    #[test]
    fn initialized_probe_opens_the_repository_once_and_reads_the_recorded_flag() {
        let tmp = test_support_git::empty_git_repo();
        let layout = RepositoryLayout::at(tmp.path().to_path_buf());

        let before = test_support::isolated_opens();
        assert!(!GitIntegration::initialized_at(&layout).unwrap());
        assert_eq!(test_support::isolated_opens() - before, 1);

        GitIntegration::open(&layout)
            .unwrap()
            .record_initialized()
            .unwrap();
        let before = test_support::isolated_opens();
        assert!(GitIntegration::initialized_at(&layout).unwrap());
        assert_eq!(test_support::isolated_opens() - before, 1);
    }

    #[test]
    fn initialized_probe_treats_a_non_boolean_value_as_not_initialized() {
        let tmp = test_support_git::empty_git_repo();
        let layout = RepositoryLayout::at(tmp.path().to_path_buf());
        let config = tmp.path().join(".git/config");
        let mut contents = std::fs::read_to_string(&config).unwrap();
        contents.push_str("[gat]\n\tinitialized = not-a-boolean\n");
        std::fs::write(&config, contents).unwrap();

        assert!(!GitIntegration::initialized_at(&layout).unwrap());
    }
}
