//! History-aware remote-presence status orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer_routes::TransferRoutes;
use gat_core::history::HistorySelection;
use gat_core::lexical_path::GatPath;
use gat_core::name::{RemoteName, RouteName};
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
};
use gat_core::selection::Selection;
use gat_engine::{
    DesiredOperation, HistoryError, RemoteCatalogError, RemoteId, RemotePresenceError,
    RemotePresenceObligation, RemoteSessionError, Repository, ResolvedRemote, SelectedObject,
    StreamingWindow, UnknownRemoteOverrideError, visit_current_state_objects,
    visit_history_objects,
};

#[derive(Clone, Copy, Debug)]
pub struct RemoteStatusRequest<'a> {
    /// None uses configured defaults; Some replaces them completely.
    pub selection: Option<&'a Selection>,
    pub remote: Option<&'a RemoteName>,
    pub history: Option<&'a HistorySelection>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingRemoteObject {
    pub object: SelectedObject,
    pub remote_name: RemoteName,
    pub route: Option<RouteName>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteStatusOutcome {
    pub scope: super::SelectionScope,
    pub checked: usize,
    pub missing: Vec<MissingRemoteObject>,
    pub shallow: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("no remote configured for `{path}`")]
pub struct MissingRemoteConfigError {
    pub path: GatPath,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteStatusError {
    #[error(transparent)]
    Identity(#[from] gat_engine::RemoteIdentityError),
    #[error(transparent)]
    Repository(Box<gat_engine::RepositoryError>),
    #[error(transparent)]
    Acquisition(#[from] Box<gat_engine::RepoSnapshotError>),
    #[error(transparent)]
    DesiredState(#[from] gat_engine::RepositoryStateError),
    #[error(transparent)]
    History(#[from] HistoryError),
    #[error(transparent)]
    Lock(#[from] gat_core::lock::LockError),
    #[error(transparent)]
    RemoteCatalog(#[from] RemoteCatalogError),
    #[error(transparent)]
    RemoteSession(#[from] RemoteSessionError),
    #[error(transparent)]
    UnknownOverride(#[from] UnknownRemoteOverrideError),
    #[error(transparent)]
    MissingRemoteConfig(#[from] MissingRemoteConfigError),
    #[error(transparent)]
    Presence(#[from] RemotePresenceError),
}

impl From<gat_engine::RepoSnapshotError> for RemoteStatusError {
    fn from(error: gat_engine::RepoSnapshotError) -> Self {
        Self::Acquisition(Box::new(error))
    }
}

pub fn remote_status(
    repo: &Repository,
    request: RemoteStatusRequest<'_>,
    progress: &dyn ProgressReporter,
) -> Result<RemoteStatusOutcome, RemoteStatusError> {
    let mut desired = DesiredOperation::acquire(repo, progress)?;
    remote_status_with_desired_operation(&mut desired, request, progress)
}

#[doc(hidden)]
pub fn remote_status_with_desired_operation(
    desired: &mut DesiredOperation<'_>,
    request: RemoteStatusRequest<'_>,
    progress: &dyn ProgressReporter,
) -> Result<RemoteStatusOutcome, RemoteStatusError> {
    let (mut operation, desired_view) = desired.split_for_selection();
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection, operation.config())?;
    let repo = operation.repo();
    let checking = progress.begin(ProgressSpec::items(
        ProgressOperation::RemoteStatus,
        ProgressUnit::Entries,
        None,
    ));
    let task = checking.handle();

    if let Some(name) = request.remote {
        let id = operation.remotes_catalog().resolve(Some(name))?;
        operation.validate_remote(id)?;
    }

    let mut window: StreamingWindow<(RemoteId, Oid), StatusObligation> =
        StreamingWindow::new(operation.limits().transfer.window);
    let mut present = Vec::new();
    let mut missing = Vec::new();
    task.set_activity(ProgressActivity::selection_or_state(
        request.history.is_some(),
    ));

    let mut reporting = gat_engine::ProgressUpdates::new(task);
    let mut routes = TransferRoutes::new(request.remote);
    let mut run_window =
        |operation: &mut gat_engine::SelectionOperation<'_, '_>,
         batch: gat_engine::WindowBatch<'_, StatusObligation>| {
            run_status_window(operation, batch, &mut present, &mut missing, &mut reporting)
        };
    let mut visit = |object: SelectedObject| -> Result<(), RemoteStatusError> {
        let Some(remote) = routes.resolve(
            operation.policy(),
            operation.remotes_catalog(),
            &object.representative_path,
        )?
        else {
            return Err(MissingRemoteConfigError {
                path: object.representative_path,
            }
            .into());
        };
        let key = (remote.id(), object.oid);
        window.record(
            key,
            || StatusObligation { object, remote },
            |batch| run_window(&mut operation, batch),
        )
    };

    let shallow = if let Some(history) = request.history {
        visit_history_objects(repo, history, &selection, &mut visit)?
    } else {
        visit_current_state_objects(desired_view, &selection, &mut visit)?;
        false
    };

    let checked = window.unique_count();
    window.finish(|batch| run_window(&mut operation, batch))?;
    checking.finish();

    Ok(RemoteStatusOutcome {
        scope,
        checked,
        missing,
        shallow,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StatusObligation {
    object: SelectedObject,
    remote: ResolvedRemote,
}

impl RemotePresenceObligation for StatusObligation {
    fn oid(&self) -> Oid {
        self.object.oid
    }

    fn resolved_remote(&self) -> &ResolvedRemote {
        &self.remote
    }

    fn representative_path(&self) -> &GatPath {
        &self.object.representative_path
    }
}

fn run_status_window(
    operation: &mut gat_engine::SelectionOperation<'_, '_>,
    batch: gat_engine::WindowBatch<'_, StatusObligation>,
    present: &mut Vec<bool>,
    missing: &mut Vec<MissingRemoteObject>,
    reporting: &mut gat_engine::ProgressUpdates,
) -> Result<(), RemoteStatusError> {
    // Checks complete in executor order and report progress as they complete.
    // Walk the filled slots in obligation order for stable output.
    let obligations = batch.as_slice();
    present.clear();
    present.resize(obligations.len(), false);
    operation.check_remote_presence_streaming(
        obligations,
        |result| present[result.request_index] = result.present,
        reporting,
    )?;

    let catalog = operation.remotes_catalog();
    let policy = operation.policy();
    for (obligation, present) in batch.drain().zip(present.drain(..)) {
        if !present {
            let remote = obligation.remote;
            let object = obligation.object;
            missing.push(MissingRemoteObject {
                object,
                remote_name: catalog.remote_name(remote.id())?,
                route: policy.route_name(&remote)?.cloned(),
            });
        }
    }
    Ok(())
}

impl From<gat_engine::RepositoryError> for RemoteStatusError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}
