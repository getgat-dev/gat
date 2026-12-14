//! Typed failures for reconciling Gat's managed `.gitignore` block.

use crate::repository::RepositoryError;
use gat_io::LockError;
use gat_io::StateStoreError;

pub(crate) type Result<T> = std::result::Result<T, GitIgnoreError>;

/// Everything that can go wrong reconciling or removing Gat's managed
/// `.gitignore` block.
#[derive(Debug, thiserror::Error)]
pub enum GitIgnoreError {
    /// `gat.lock` failed to load/parse (only [`super::sync`]'s
    /// full-lock path reads it directly; the store-backed paths go
    /// through [`GitIgnoreError::StateStore`] instead).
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
    Io(#[from] gat_io::GitIgnoreFileError),
}
