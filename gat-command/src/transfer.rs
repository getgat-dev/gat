//! The object selection shared by remote-facing commands.

use gat_core::history::HistorySelection;
use gat_core::name::RemoteName;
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
