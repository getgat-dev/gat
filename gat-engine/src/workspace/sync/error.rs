//! Shared typed state, cache, and worktree failures used by reconciliation,
//! repository mutation, and comparison workflows. Expected per-path outcomes remain data in [`super::SyncOutcome`].

use gat_core::config::ConfigScope;
use gat_core::lexical_path::GatPath;
use gat_io::AtomicError;
use gat_io::CacheError;
use gat_io::DesiredRefreshError;
use gat_io::FileStateError;
use gat_io::LockError;
use gat_io::StateStoreError;
use gat_io::{WorktreeMutationError, WorktreePathError};

pub type Result<T> = std::result::Result<T, SyncError>;

use crate::gitignore::{GitIgnoreError, GitIgnoreFailureKind};
use crate::repository_access::{FilesystemFailureKind, LockFailureKind, StateFailureKind};
use crate::repository_access::{classify_cache_filesystem, classify_io, classify_state};

/// Semantic local-cache failure classes needed by root diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheFailureKind {
    PermissionDenied,
    ObjectMissing,
    StorageExhausted,
    Unavailable,
    /// Garbage collection or a purge owns the cache.
    InUse,
    Materialization(Vec<gat_core::config::MaterializationMode>),
}

/// Semantic working-tree path failure classes needed by root diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreePathFailureKind {
    /// The host reads the path as something other than a relative one.
    NotMaterializable,
    SymlinkAncestor,
    NestedRepository,
    InfrastructurePath,
    UnsupportedFileType,
    Filesystem(FilesystemFailureKind),
}

/// Semantic coherent-file-observation failure classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStateFailureKind {
    UnsupportedFileType,
    Conflict,
}

/// Semantic mutation-authority failure classes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MutationAuthorityFailureKind {
    Cancelled,
    Lock(LockFailureKind),
    RepositoryLocked,
    Filesystem(FilesystemFailureKind),
    Configuration(Option<ConfigScope>, crate::ConfigAccessFailureKind),
    /// The configuration was edited after the operation read it.
    ConfigurationChanged(ConfigScope),
    MountPending,
    Conflict,
}

/// Application-facing category for a reconciliation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncErrorKind {
    Filesystem(FilesystemFailureKind),
    Lock(LockFailureKind),
    State(StateFailureKind),
    Cache(CacheFailureKind),
    WorktreePath {
        kind: WorktreePathFailureKind,
        path: String,
    },
    FileState {
        kind: FileStateFailureKind,
        path: Option<String>,
    },
    WorktreeMutation {
        kind: FilesystemFailureKind,
        path: Option<String>,
    },
    GitIgnore(GitIgnoreFailureKind),
    MutationAuthority(MutationAuthorityFailureKind),
}

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Failure that prevents reconciliation from completing.
///
/// Physical lock, state, cache, and worktree errors remain available through
/// the technical source chain without exposing their variants or paths above
/// the engine boundary.
#[derive(Debug)]
pub struct SyncError {
    kind: SyncErrorKind,
    source: BoxedSource,
    completed: Option<Box<super::SyncOutcome>>,
}

impl SyncError {
    /// Records the work applied before this failure.
    pub(super) fn after(mut self, completed: super::SyncOutcome) -> Self {
        self.completed = Some(Box::new(completed));
        self
    }

    /// The work applied when the pass failed, including the earlier pass it
    /// continued. `None` for a failure outside the applying pass. Unresolved
    /// paths are incomplete.
    #[must_use]
    pub fn completed(&self) -> Option<&super::SyncOutcome> {
        self.completed.as_deref()
    }

    fn new(kind: SyncErrorKind, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            kind,
            source: Box::new(source),
            completed: None,
        }
    }

    #[must_use]
    pub const fn kind(&self) -> &SyncErrorKind {
        &self.kind
    }

    #[must_use]
    pub fn flush_failed(&self) -> bool {
        self.source
            .downcast_ref::<FlushFailureComposite>()
            .is_some()
    }

    pub(crate) fn flush_after_failure(primary: Self, flush_error: Self) -> Self {
        let kind = primary.kind.clone();
        Self::new(
            kind,
            FlushFailureComposite {
                primary: Box::new(primary),
                flush_error: Box::new(flush_error),
            },
        )
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stage = match self.kind {
            SyncErrorKind::WorktreePath { .. } => "validate a working-tree path",
            SyncErrorKind::Filesystem(_)
            | SyncErrorKind::FileState { .. }
            | SyncErrorKind::WorktreeMutation { .. } => "synchronize the working tree",
            SyncErrorKind::Lock(_) => "read or write gat.lock",
            SyncErrorKind::State(_) => "read or write local state",
            SyncErrorKind::Cache(_) => "access the local object cache",
            SyncErrorKind::GitIgnore(_) => "reconcile .gitignore",
            SyncErrorKind::MutationAuthority(_) => "confirm synchronization authority",
        };
        write!(formatter, "could not {stage}")
    }
}

impl std::error::Error for SyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

/// Retains both typed halves of a reconciliation failure whose recovery flush
/// also failed.
#[derive(Debug, thiserror::Error)]
#[error("a sync operation failed; a subsequent flush also failed")]
pub struct FlushFailureComposite {
    #[source]
    pub primary: Box<SyncError>,
    pub flush_error: Box<SyncError>,
}

fn classify_atomic(source: &AtomicError) -> MutationAuthorityFailureKind {
    use crate::repository_access::AtomicFailureKind;
    match crate::repository_access::classify_atomic(source) {
        AtomicFailureKind::Filesystem(kind) => MutationAuthorityFailureKind::Filesystem(kind),
        AtomicFailureKind::RepositoryLocked => MutationAuthorityFailureKind::RepositoryLocked,
    }
}

fn classify_access(
    kind: &crate::repository_access::RepositoryAccessFailureKind,
) -> MutationAuthorityFailureKind {
    use crate::repository_access::RepositoryAccessFailureKind;
    match kind {
        RepositoryAccessFailureKind::Lock(kind) => MutationAuthorityFailureKind::Lock(kind.clone()),
        RepositoryAccessFailureKind::Filesystem(kind) => {
            MutationAuthorityFailureKind::Filesystem(*kind)
        }
        RepositoryAccessFailureKind::RepositoryLocked => {
            MutationAuthorityFailureKind::RepositoryLocked
        }
    }
}

use crate::repository_access::classify_lock_kind as classify_lock;

fn classify_cache_operation(source: &CacheError) -> SyncErrorKind {
    match source {
        CacheError::FileState(source) => classify_file_state(source, None),
        CacheError::PathUnreadable { source, .. } => SyncErrorKind::WorktreeMutation {
            kind: classify_io(source),
            path: None,
        },
        source => SyncErrorKind::Cache(classify_cache(source)),
    }
}

fn classify_cache(source: &CacheError) -> CacheFailureKind {
    match source {
        CacheError::EntryUnreadable { source, .. }
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            CacheFailureKind::ObjectMissing
        }
        CacheError::InUse { .. } => CacheFailureKind::InUse,
        CacheError::MaterializationFailed { attempts, .. } => {
            // No other mode helps with a full volume or a missing object.
            attempts
                .iter()
                .map(|(_, attempt)| classify_cache(attempt))
                .find(|kind| {
                    matches!(
                        kind,
                        CacheFailureKind::StorageExhausted | CacheFailureKind::ObjectMissing
                    )
                })
                .unwrap_or_else(|| {
                    CacheFailureKind::Materialization(
                        attempts.iter().map(|(mode, _)| *mode).collect(),
                    )
                })
        }
        _ => match classify_cache_filesystem(source) {
            FilesystemFailureKind::PermissionDenied => CacheFailureKind::PermissionDenied,
            FilesystemFailureKind::StorageExhausted => CacheFailureKind::StorageExhausted,
            FilesystemFailureKind::Unavailable => CacheFailureKind::Unavailable,
        },
    }
}

fn classify_worktree_path(source: &WorktreePathError) -> (WorktreePathFailureKind, String) {
    match source {
        WorktreePathError::NotMaterializable { path } => {
            (WorktreePathFailureKind::NotMaterializable, path.clone())
        }
        WorktreePathError::SymlinkAncestor { path, .. } => {
            (WorktreePathFailureKind::SymlinkAncestor, path.clone())
        }
        WorktreePathError::NestedRepository { path } => {
            (WorktreePathFailureKind::NestedRepository, path.clone())
        }
        WorktreePathError::ForbiddenInfrastructurePath { path } => {
            (WorktreePathFailureKind::InfrastructurePath, path.clone())
        }
        WorktreePathError::UnsupportedLeafSymlink { path } => {
            (WorktreePathFailureKind::UnsupportedFileType, path.clone())
        }
        WorktreePathError::Io { path, source, .. } => (
            WorktreePathFailureKind::Filesystem(classify_io(source)),
            path.to_string(),
        ),
    }
}

fn classify_file_state(source: &FileStateError, path: Option<&GatPath>) -> SyncErrorKind {
    SyncErrorKind::FileState {
        kind: match source {
            FileStateError::NotRegularFile { .. } => FileStateFailureKind::UnsupportedFileType,
            FileStateError::Observed { .. } => FileStateFailureKind::Conflict,
        },
        path: path.map(ToString::to_string),
    }
}

fn classify_worktree_mutation(source: &WorktreeMutationError) -> SyncErrorKind {
    match source {
        WorktreeMutationError::Cancelled => {
            SyncErrorKind::MutationAuthority(MutationAuthorityFailureKind::Cancelled)
        }
        WorktreeMutationError::Path(source) => {
            let (kind, path) = classify_worktree_path(source);
            SyncErrorKind::WorktreePath { kind, path }
        }
        WorktreeMutationError::State(source) => SyncErrorKind::State(classify_state(source)),
        WorktreeMutationError::Cache(source) => classify_cache_operation(source),
        WorktreeMutationError::FileState(source) => classify_file_state(source, None),
        WorktreeMutationError::WorkingFileState { path, source } => {
            classify_file_state(source, Some(path))
        }
        WorktreeMutationError::Io { path, source, .. } => SyncErrorKind::WorktreeMutation {
            kind: classify_io(source),
            path: Some(path.to_string()),
        },
    }
}

fn classify_repository(
    source: &crate::repository::RepositoryError,
) -> MutationAuthorityFailureKind {
    use crate::repository::RepositoryError;

    match source {
        RepositoryError::Cancelled => MutationAuthorityFailureKind::Cancelled,
        RepositoryError::ConfigurationChanged { scope } => {
            MutationAuthorityFailureKind::ConfigurationChanged(*scope)
        }
        RepositoryError::PendingMount => MutationAuthorityFailureKind::MountPending,
        RepositoryError::SettingLock { source } => classify_atomic(source),
        RepositoryError::CurrentDirectory(source) => {
            MutationAuthorityFailureKind::Filesystem(classify_io(source))
        }
        _ => MutationAuthorityFailureKind::Configuration(
            source.config_scope(),
            source.config_failure_kind(),
        ),
    }
}

fn classify_mutation_authority(
    source: &crate::desired_revision::DesiredRevisionError,
) -> MutationAuthorityFailureKind {
    use crate::desired_revision::DesiredRevisionError;

    match source {
        DesiredRevisionError::Access(source) => classify_access(source.kind()),
        DesiredRevisionError::Configuration(source) => classify_repository(source),
        DesiredRevisionError::Stale(_) => MutationAuthorityFailureKind::Conflict,
    }
}

impl From<LockError> for SyncError {
    fn from(source: LockError) -> Self {
        let kind = match &source {
            // Name the row, as a path refused at publication is named.
            LockError::GitDirectoryPath { path } => SyncErrorKind::WorktreePath {
                kind: WorktreePathFailureKind::InfrastructurePath,
                path: path.clone(),
            },
            source => SyncErrorKind::Lock(classify_lock(source)),
        };
        Self::new(kind, source)
    }
}

impl From<DesiredRefreshError> for SyncError {
    fn from(source: DesiredRefreshError) -> Self {
        match source {
            DesiredRefreshError::Atomic(source) => source.into(),
            DesiredRefreshError::Lock(source) => source.into(),
            DesiredRefreshError::State(source) => source.into(),
        }
    }
}

impl From<StateStoreError> for SyncError {
    fn from(source: StateStoreError) -> Self {
        Self::new(SyncErrorKind::State(classify_state(&source)), source)
    }
}

impl From<AtomicError> for SyncError {
    fn from(source: AtomicError) -> Self {
        let kind = SyncErrorKind::MutationAuthority(classify_atomic(&source));
        Self::new(kind, source)
    }
}

impl From<CacheError> for SyncError {
    fn from(source: CacheError) -> Self {
        Self::new(classify_cache_operation(&source), source)
    }
}

impl From<WorktreePathError> for SyncError {
    fn from(source: WorktreePathError) -> Self {
        let (kind, path) = classify_worktree_path(&source);
        Self::new(SyncErrorKind::WorktreePath { kind, path }, source)
    }
}

impl From<FileStateError> for SyncError {
    fn from(source: FileStateError) -> Self {
        Self::new(classify_file_state(&source, None), source)
    }
}

impl From<WorktreeMutationError> for SyncError {
    fn from(source: WorktreeMutationError) -> Self {
        Self::new(classify_worktree_mutation(&source), source)
    }
}

impl From<GitIgnoreError> for SyncError {
    fn from(source: GitIgnoreError) -> Self {
        let kind = SyncErrorKind::GitIgnore(source.failure_kind());
        Self::new(kind, source)
    }
}

impl From<crate::desired_revision::DesiredRevisionError> for SyncError {
    fn from(source: crate::desired_revision::DesiredRevisionError) -> Self {
        let kind = SyncErrorKind::MutationAuthority(classify_mutation_authority(&source));
        Self::new(kind, source)
    }
}

impl From<crate::RepositoryError> for SyncError {
    fn from(source: crate::RepositoryError) -> Self {
        Self::new(
            SyncErrorKind::MutationAuthority(classify_repository(&source)),
            source,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn lock_path_is_hidden_but_typed_source_is_retained() {
        let marker = "private-lock-path-marker";
        let error = SyncError::from(LockError::Atomic(AtomicError::LockTimedOut {
            path: PathBuf::from(marker),
        }));

        assert_eq!(
            error.kind(),
            &SyncErrorKind::Lock(LockFailureKind::RepositoryLocked)
        );
        assert!(!error.to_string().contains(marker));
        assert!(
            error
                .source()
                .unwrap()
                .downcast_ref::<LockError>()
                .is_some()
        );
    }

    /// Each refusal needs a different remedy, so none stands in for another.
    #[test]
    fn a_refused_path_keeps_the_reason_it_was_refused() {
        let path = || "data/a.bin".to_string();
        for (source, expected) in [
            (
                WorktreePathError::NotMaterializable { path: path() },
                WorktreePathFailureKind::NotMaterializable,
            ),
            (
                WorktreePathError::SymlinkAncestor {
                    path: path(),
                    ancestor: PathBuf::from("private-root-marker/data"),
                    verb: "mutate",
                },
                WorktreePathFailureKind::SymlinkAncestor,
            ),
            (
                WorktreePathError::NestedRepository { path: path() },
                WorktreePathFailureKind::NestedRepository,
            ),
        ] {
            assert_eq!(
                SyncError::from(source).kind(),
                &SyncErrorKind::WorktreePath {
                    kind: expected,
                    path: path(),
                }
            );
        }
    }

    #[test]
    fn corrupt_state_detail_is_hidden_but_typed_source_is_retained() {
        let marker = "private-state-detail-marker";
        let error = SyncError::from(StateStoreError::InvalidRow {
            detail: marker.to_string(),
        });

        assert_eq!(
            error.kind(),
            &SyncErrorKind::State(StateFailureKind::Corrupt)
        );
        assert!(!error.to_string().contains(marker));
        assert!(
            error
                .source()
                .unwrap()
                .downcast_ref::<StateStoreError>()
                .is_some()
        );
    }

    #[test]
    fn gitignore_failure_retains_the_direct_typed_source() {
        let error = SyncError::from(GitIgnoreError::StateStore(StateStoreError::InvalidRow {
            detail: "private-state-detail-marker".into(),
        }));

        assert_eq!(
            error.kind(),
            &SyncErrorKind::GitIgnore(GitIgnoreFailureKind::State(StateFailureKind::Corrupt))
        );
        assert!(error.source().unwrap().is::<GitIgnoreError>());
    }

    #[test]
    fn flush_failure_retains_both_complete_sync_errors() {
        let error = SyncError::flush_after_failure(
            SyncError::from(StateStoreError::InvalidRow {
                detail: "primary".into(),
            }),
            SyncError::from(LockError::Atomic(AtomicError::LockTimedOut {
                path: PathBuf::from("flush"),
            })),
        );
        let composite = error
            .source()
            .unwrap()
            .downcast_ref::<FlushFailureComposite>()
            .expect("flush composite should remain the direct source");

        assert_eq!(
            composite.primary.kind(),
            &SyncErrorKind::State(StateFailureKind::Corrupt)
        );
        assert_eq!(
            composite.flush_error.kind(),
            &SyncErrorKind::Lock(LockFailureKind::RepositoryLocked)
        );
        assert!(error.flush_failed());
    }

    #[test]
    fn materialization_reports_a_cause_that_no_other_mode_can_avoid() {
        use gat_core::config::MaterializationMode::{Copy, Reflink};
        let io = std::io::Error::from;
        let unsupported = || CacheError::EntryUnreadable {
            path: "object".into(),
            source: io(std::io::ErrorKind::Unsupported),
        };
        let full = CacheError::CopyFailed {
            from: "object".into(),
            to: "file".into(),
            source: io(std::io::ErrorKind::StorageFull),
        };
        let missing = CacheError::EntryUnreadable {
            path: "object".into(),
            source: io(std::io::ErrorKind::NotFound),
        };
        for (last, expected) in [
            (full, CacheFailureKind::StorageExhausted),
            (missing, CacheFailureKind::ObjectMissing),
            (
                unsupported(),
                CacheFailureKind::Materialization(vec![Reflink, Copy]),
            ),
        ] {
            let error = SyncError::from(CacheError::MaterializationFailed {
                dest: "file".into(),
                attempts: vec![(Reflink, Box::new(unsupported())), (Copy, Box::new(last))],
            });
            assert_eq!(error.kind(), &SyncErrorKind::Cache(expected));
        }
    }

    #[test]
    fn a_cached_object_changing_during_verification_is_a_conflict() {
        let changed = CacheError::FileState(FileStateError::Observed {
            path: "object".into(),
        });
        assert_eq!(
            SyncError::from(changed).kind(),
            &SyncErrorKind::FileState {
                kind: FileStateFailureKind::Conflict,
                path: None,
            }
        );
    }

    #[test]
    fn an_unreadable_working_file_is_not_a_cache_failure() {
        let unreadable = CacheError::PathUnreadable {
            path: "private-path-marker".into(),
            source: std::io::ErrorKind::PermissionDenied.into(),
        };
        assert_eq!(
            SyncError::from(unreadable).kind(),
            &SyncErrorKind::WorktreeMutation {
                kind: FilesystemFailureKind::PermissionDenied,
                path: None,
            }
        );
    }
}
