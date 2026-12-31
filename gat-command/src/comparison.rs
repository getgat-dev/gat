//! The failure shared by `gat status` and `gat diff`.

use gat_engine::{CompareError, CompareErrorKind};

/// Two versions of `gat.lock` could not be compared.
#[derive(Debug, thiserror::Error)]
pub enum ComparisonError {
    #[error(transparent)]
    Policy(#[from] gat_engine::PathPolicyError),
    #[error(transparent)]
    Snapshot(#[from] gat_engine::RepoSnapshotError),
    #[error(transparent)]
    Repository(#[from] gat_engine::RepositoryError),
    #[error(transparent)]
    Compare(#[from] CompareError),
}

impl ComparisonError {
    /// Whether `gat.lock` changed under the comparison, so that repeating it
    /// can succeed.
    pub(crate) fn is_changed(&self) -> bool {
        matches!(self, Self::Compare(error) if *error.kind() == CompareErrorKind::Changed)
    }
}
