//! Repository-bound Git history services.
//!
//! Selection and result values remain semantic, while repository opening,
//! revision resolution, traversal, and object reads stay in `gat-io`.

use std::path::{Path, PathBuf};

use gat_core::git::GitTimestamp;
use gat_core::history::HistorySelection;
use gat_core::lock::validated::ValidatedLockFile;

use crate::repository::Repository;

pub use gat_io::{GitHistoryErrorKind as HistoryErrorKind, HistoryCoverage};

/// Engine-owned history failure retaining the I/O error as its source.
/// Storage-layer conversion stays inside the engine's history operations.
///
/// ```compile_fail
/// fn forward(value: gat_io::GitHistoryError) -> gat_engine::HistoryError {
///     value.into()
/// }
/// ```
#[derive(Debug, thiserror::Error)]
#[error("history access failed")]
pub struct HistoryError(#[source] gat_io::GitHistoryError);

impl HistoryError {
    /// Returns the semantic failure stage.
    #[must_use]
    pub const fn kind(&self) -> HistoryErrorKind {
        self.0.kind()
    }

    /// Returns the repository root for open failures.
    #[must_use]
    pub fn root(&self) -> Option<&Path> {
        self.0.root()
    }

    /// Returns the revision, date, operation, or snapshot label.
    #[must_use]
    pub fn subject(&self) -> &str {
        self.0.subject()
    }

    /// Returns safe structural detail for invalid lock snapshots.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        self.0.detail()
    }
}

/// Parses a CLI date through Git's date grammar into a semantic timestamp.
pub fn parse_cli_date(input: &str) -> Result<GitTimestamp, HistoryError> {
    gat_io::parse_cli_date(input).map_err(HistoryError)
}

// Convert storage failures at this boundary while preserving callback errors
// unchanged.
struct HistoryCallbackError<E>(E);

impl<E: From<HistoryError>> From<gat_io::GitHistoryError> for HistoryCallbackError<E> {
    fn from(error: gat_io::GitHistoryError) -> Self {
        Self(E::from(HistoryError(error)))
    }
}

impl<E: From<gat_core::lock::LockDomainError>> From<gat_core::lock::LockDomainError>
    for HistoryCallbackError<E>
{
    fn from(error: gat_core::lock::LockDomainError) -> Self {
        Self(E::from(error))
    }
}

impl Repository {
    fn history_reader(&self) -> Result<gat_io::GitReader, HistoryError> {
        gat_io::GitReader::open(self.layout())
            .map_err(|error| HistoryError(gat_io::GitHistoryError::from(error)))
    }

    pub(crate) fn other_worktrees(&self) -> Result<Vec<PathBuf>, HistoryError> {
        self.history_reader()?
            .other_worktrees()
            .map_err(HistoryError)
    }

    /// Lend each distinct lock file or shard once, after complete validation.
    /// Callers can read paths or only object IDs while the blob is resident.
    pub fn visit_history_lock_files<E>(
        &self,
        selection: &HistorySelection,
        mut visit: impl FnMut(&ValidatedLockFile<'_>) -> Result<(), E>,
    ) -> Result<HistoryCoverage, E>
    where
        E: From<HistoryError> + From<gat_core::lock::LockDomainError>,
    {
        let reader = self.history_reader().map_err(E::from)?;
        reader
            .visit_history_lock_files::<HistoryCallbackError<E>>(selection, |file| {
                visit(file).map_err(HistoryCallbackError)
            })
            .map_err(|HistoryCallbackError(error)| error)
    }
}
