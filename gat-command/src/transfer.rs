//! The object selection shared by remote-facing commands.

use gat_core::history::HistorySelection;
use gat_core::name::RemoteName;
use gat_core::progress::ProgressUnit;
use gat_core::selection::Selection;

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
