//! Typed failures for reconciling Gat's managed `.gitignore` block.

use crate::repository::RepositoryError;
use crate::repository_access::{
    FilesystemFailureKind, LockFailureKind, StateFailureKind, classify_atomic_filesystem,
    classify_io, classify_lock_kind, classify_state,
};
use gat_core::config::ConfigScope;
use gat_io::GitIgnoreFileError;
use gat_io::LockError;
use gat_io::StateStoreError;

pub(crate) type Result<T> = std::result::Result<T, GitIgnoreError>;

/// Everything that can go wrong reconciling or removing Gat's managed
/// `.gitignore` block.
#[derive(Debug, thiserror::Error)]
pub enum GitIgnoreError {
    /// Maintenance could not read or parse `gat.lock`.
    #[error(transparent)]
    Lock(#[from] LockError),

    /// Reading/writing `gat.yaml` (any scope) failed.
    #[error(transparent)]
    Config(#[from] Box<RepositoryError>),

    /// The materialized/desired-state database failed to open, read, or
    /// write while walking desired paths or the `.gitignore` record.
    #[error(transparent)]
    StateStore(#[from] StateStoreError),

    /// Physical observation/publication of `.gitignore` failed.
    #[error(transparent)]
    Io(#[from] GitIgnoreFileError),
}

/// Semantic failure classes of reconciling the managed `.gitignore` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitIgnoreFailureKind {
    Lock(LockFailureKind),
    Configuration(Option<ConfigScope>, crate::ConfigAccessFailureKind),
    State(StateFailureKind),
    Filesystem(FilesystemFailureKind),
    UnsupportedFileType,
    Conflict,
}

impl GitIgnoreError {
    #[must_use]
    pub fn failure_kind(&self) -> GitIgnoreFailureKind {
        match self {
            Self::Lock(source) => GitIgnoreFailureKind::Lock(classify_lock_kind(source)),
            Self::Config(source) => GitIgnoreFailureKind::Configuration(
                source.config_scope(),
                source.config_failure_kind(),
            ),
            Self::StateStore(source) => GitIgnoreFailureKind::State(classify_state(source)),
            Self::Io(source) => match source {
                GitIgnoreFileError::Read { source, .. }
                | GitIgnoreFileError::Remove { source, .. } => {
                    GitIgnoreFailureKind::Filesystem(classify_io(source))
                }
                GitIgnoreFileError::NotRegularFile { .. } => {
                    GitIgnoreFailureKind::UnsupportedFileType
                }
                GitIgnoreFileError::Write(source) => {
                    GitIgnoreFailureKind::Filesystem(classify_atomic_filesystem(source))
                }
                GitIgnoreFileError::ConcurrentModification { .. } => GitIgnoreFailureKind::Conflict,
                GitIgnoreFileError::FileState(_) => {
                    GitIgnoreFailureKind::Filesystem(FilesystemFailureKind::Unavailable)
                }
            },
        }
    }
}
