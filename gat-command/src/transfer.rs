//! The object selection shared by remote-facing commands, and the failures of
//! resolving it.

use gat_core::history::HistorySelection;
use gat_core::name::RemoteName;
use gat_core::progress::ProgressUnit;
use gat_core::selection::Selection;
use gat_engine::{
    Operation, RemoteCatalogError, RemoteIdentityError, RemoteSessionError,
    UnknownRemoteOverrideError,
};

/// Which objects `push`, `fetch`, `pull`, and remote status select, and
/// which remote serves them.
#[derive(Clone, Debug, Default)]
pub struct TransferRequest {
    /// None uses configured defaults; Some replaces them completely.
    pub selection: Option<Selection>,
    /// None routes each path; Some overrides routing with one remote.
    pub remote: Option<RemoteName>,
    /// None selects the current desired state. Some selects only that
    /// committed history, except that `pull` adds it to the current state.
    pub history: Option<HistorySelection>,
}

impl TransferRequest {
    /// Each current path is counted once. A history-only walk revisits
    /// paths across revisions, so use its distinct transfer unit instead.
    pub(crate) const fn progress_unit(&self, historical: ProgressUnit) -> ProgressUnit {
        if self.history.is_some() {
            historical
        } else {
            ProgressUnit::Files
        }
    }
}

/// Why a transfer command could not establish which objects to move between
/// the cache and which remote.
#[derive(Debug, thiserror::Error)]
pub enum TransferSetupError {
    #[error(transparent)]
    Repository(Box<gat_engine::RepositoryError>),
    #[error(transparent)]
    Acquisition(Box<gat_engine::RepoSnapshotError>),
    #[error(transparent)]
    DesiredState(#[from] gat_engine::RepositoryStateError),
    #[error(transparent)]
    History(#[from] gat_engine::HistoryError),
    #[error(transparent)]
    Lock(#[from] gat_core::lock::LockDomainError),
    #[error(transparent)]
    RemoteCatalog(#[from] RemoteCatalogError),
    #[error(transparent)]
    RemoteSession(#[from] RemoteSessionError),
    #[error(transparent)]
    MissingRemoteConfig(#[from] super::MissingRemoteConfigError),
}

impl TransferSetupError {
    /// Whether the failure lies with a remote or its configuration rather than
    /// with local state.
    #[must_use]
    pub const fn is_remote_failure(&self) -> bool {
        match self {
            Self::RemoteCatalog(error) => match error {
                RemoteCatalogError::UnknownDefault { .. }
                | RemoteCatalogError::NoRemoteConfigured
                | RemoteCatalogError::UnknownOverride(_) => true,
                RemoteCatalogError::Identity(_) => false,
            },
            Self::RemoteSession(error) => match error {
                RemoteSessionError::Open { .. } => true,
                RemoteSessionError::Identity(_) => false,
            },
            Self::MissingRemoteConfig(_) => true,
            Self::Repository(_)
            | Self::Acquisition(_)
            | Self::DesiredState(_)
            | Self::History(_)
            | Self::Lock(_) => false,
        }
    }
}

impl From<gat_engine::RepositoryError> for TransferSetupError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}

impl From<gat_engine::RepoSnapshotError> for TransferSetupError {
    fn from(error: gat_engine::RepoSnapshotError) -> Self {
        Self::Acquisition(Box::new(error))
    }
}

impl From<UnknownRemoteOverrideError> for TransferSetupError {
    fn from(error: UnknownRemoteOverrideError) -> Self {
        Self::RemoteCatalog(error.into())
    }
}

impl From<RemoteIdentityError> for TransferSetupError {
    fn from(error: RemoteIdentityError) -> Self {
        Self::RemoteCatalog(error.into())
    }
}

/// Resolves and validates an explicit `--remote` override without opening it,
/// so an unknown or unusable name fails even when nothing is transferred.
pub(crate) fn validate_remote_override(
    operation: &Operation<'_>,
    name: &RemoteName,
) -> Result<(), TransferSetupError> {
    let id = operation.remotes_catalog().resolve(Some(name))?;
    operation.validate_remote(id)?;
    Ok(())
}
