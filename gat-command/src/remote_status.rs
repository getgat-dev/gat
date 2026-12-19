//! History-aware remote-presence status orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer::TransferRequest;
use super::transfer_routes::{MissingRemoteConfigError, TransferRoutes};
use gat_core::name::{RemoteName, RouteName};
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
};
use gat_engine::{
    DesiredOperation, HistoryError, ObjectDemand, PublishObject, RemoteCatalogError, RemoteId,
    RemotePresenceError, RemoteSessionError, Repository, SelectedObject,
    UnknownRemoteOverrideError, visit_current_state_objects, visit_history_objects,
};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingRemoteObject {
    pub object: SelectedObject,
    pub remote_name: RemoteName,
    pub route: Option<RouteName>,
    /// A push with this selection skips every path requiring this copy
    /// of the object at this destination, including the representative.
    pub requires_mount_scope: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteStatusOutcome {
    pub scope: super::SelectionScope,
    pub checked: usize,
    pub missing: Vec<MissingRemoteObject>,
    pub shallow: bool,
}

#[derive(Default)]
struct PendingCopies {
    missing: Vec<PublishObject>,
    mount_only: HashSet<(RemoteId, Oid)>,
}

impl PendingCopies {
    // Checks complete in selection order. A later path may still change
    // the mount requirement for a missing object, never for a present one.
    fn retire(&mut self) -> impl FnMut(PublishObject, bool) {
        |copy, present| {
            if present {
                self.mount_only.remove(&(copy.remote.id(), copy.oid));
            } else {
                self.missing.push(copy);
            }
        }
    }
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
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<RemoteStatusOutcome, RemoteStatusError> {
    let mut desired = DesiredOperation::acquire(repo, progress)?;
    remote_status_with_desired_operation(&mut desired, request, progress)
}

/// [`remote_status`] through a caller-acquired desired operation. The module
/// is private: only the test-support re-export makes this reachable outside
/// the crate.
///
/// # Panics
/// Only if a failed check admits another object.
pub fn remote_status_with_desired_operation(
    desired: &mut DesiredOperation<'_>,
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<RemoteStatusOutcome, RemoteStatusError> {
    let (mut transfers, desired_view) = desired.split_for_selection();
    let operation = transfers.operation();
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection.as_ref(), operation.config())?;
    let repo = operation.repo();
    let unit = request.progress_unit(ProgressUnit::Entries);
    let checking = progress.begin(ProgressSpec::items(
        ProgressOperation::RemoteStatus,
        unit,
        None,
    ));
    let task = checking.handle();

    if let Some(name) = &request.remote {
        let id = operation.remotes_catalog().resolve(Some(name))?;
        operation.validate_remote(id)?;
    }
    task.set_activity(ProgressActivity::selection_or_state(
        request.history.is_some(),
    ));

    let check = transfers.presence_check(task);
    let routing = check.routing();
    // Taken while admitting; absent once a failed check ended the walk.
    let mut check = Some(check);
    let mut routes = TransferRoutes::new(request.remote.as_ref());
    let mut push_scope = selection::PushScope::new(&selection, routing.policy);
    let mut demand = ObjectDemand::new(
        request.history.is_none().then_some(desired_view),
        &selection,
    );
    let mut checked = 0;
    let mut pending = PendingCopies::default();
    let mut visit = |object: SelectedObject| -> Result<(), RemoteStatusError> {
        let remote = routes.resolve::<RemoteStatusError>(
            routing.policy,
            routing.remotes_catalog,
            &object.representative_path,
        )?;
        // Keep the first path and route for display, but any eligible path
        // lets a broad push satisfy the same destination and object.
        let key = (remote.id(), object.oid);
        let excluded = push_scope
            .excluded_by(&object.representative_path)
            .is_some();
        if !demand.admit(&object, remote.id(), |prior| {
            routes
                .resolve::<RemoteStatusError>(routing.policy, routing.remotes_catalog, prior)
                .map(|route| Some(route.id()))
        })? {
            if !excluded {
                pending.mount_only.remove(&key);
            }
            if unit == ProgressUnit::Files {
                check
                    .as_mut()
                    .expect("a failed check ends the walk")
                    .share_path(object.oid, remote.id());
            }
            return Ok(());
        }
        checked += 1;
        if excluded {
            pending.mount_only.insert(key);
        }
        let admitting = check.take().expect("a failed check ends the walk");
        let copy = PublishObject::new(object.oid, object.representative_path, remote);
        check = Some(admitting.check(copy, &mut pending.retire())?);
        Ok(())
    };

    let walked = if let Some(history) = &request.history {
        visit_history_objects(repo, history, &selection, &mut visit)
    } else {
        visit_current_state_objects(desired_view, &selection, &mut visit).map(|()| false)
    };
    // A failed check ended the walk with its failure. Otherwise drain
    // started checks even when the walk failed: an earlier object's check
    // failure takes precedence over a later walk failure.
    // Progress ends on every path once the pipeline drained.
    let finished = check
        .map(|check| check.finish(&mut pending.retire()))
        .transpose();
    checking.finish();
    finished?;
    let shallow = walked?;

    let operation = transfers.operation();
    let catalog = operation.remotes_catalog();
    let policy = operation.policy();
    let missing = pending
        .missing
        .into_iter()
        .map(|copy| {
            Ok(MissingRemoteObject {
                requires_mount_scope: pending.mount_only.contains(&(copy.remote.id(), copy.oid)),
                object: SelectedObject {
                    oid: copy.oid,
                    representative_path: copy.representative_path,
                },
                remote_name: catalog.remote_name(copy.remote.id())?,
                route: policy.route_name(&copy.remote)?.cloned(),
            })
        })
        .collect::<Result<_, RemoteStatusError>>()?;

    Ok(RemoteStatusOutcome {
        scope,
        checked,
        missing,
        shallow,
    })
}

impl From<gat_engine::RepositoryError> for RemoteStatusError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}
