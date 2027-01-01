//! History-aware remote-presence status orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer::{TransferRequest, TransferSetupError, validate_remote_override};
use super::transfer_routes::TransferRoutes;
use gat_core::config::Config;
use gat_core::lexical_path::GatPath;
use gat_core::lock::LockEntry;
use gat_core::name::{RemoteName, RouteName};
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
    with_progress,
};
use gat_core::selection::Selection;
use gat_engine::{
    CopyRequest, ObjectDemand, ObservedOperation, PresenceEntries, RemoteCopy, RemoteId,
    RemotePresenceError, Repository, visit_history_entries,
};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingRemoteObject {
    pub oid: Oid,
    pub representative_path: GatPath,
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
    /// Missing copies by input index.
    missing: Vec<(usize, RemoteCopy)>,
    mount_only: HashSet<(RemoteId, Oid)>,
}

impl PendingCopies {
    // A later path may still change the mount requirement for a missing
    // object, never for a present one.
    fn record(&mut self) -> impl FnMut(usize, RemoteCopy, bool) {
        |index, copy, present| {
            if present {
                self.mount_only.remove(&(copy.remote.id(), copy.oid));
            } else {
                self.missing.push((index, copy));
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteStatusError {
    #[error(transparent)]
    Setup(TransferSetupError),
    #[error(transparent)]
    Presence(#[from] RemotePresenceError),
}

impl<E> From<E> for RemoteStatusError
where
    TransferSetupError: From<E>,
{
    fn from(error: E) -> Self {
        Self::Setup(error.into())
    }
}

pub fn remote_status(
    repo: &Repository,
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<RemoteStatusOutcome, RemoteStatusError> {
    let (observed, scope) = with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::LoadingState),
        |_| ObservedOperation::observe(repo, request.history.as_ref(), resolve(&request)),
    )?;
    check(observed, &request, scope, progress)
}

/// Run the same observation and presence check under explicit execution limits.
#[cfg(feature = "test-support")]
pub fn remote_status_with_limits(
    repo: &Repository,
    limits: gat_engine::ExecutionLimits,
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<RemoteStatusOutcome, RemoteStatusError> {
    let (observed, scope) = ObservedOperation::observe_with_limits(
        repo,
        limits,
        request.history.as_ref(),
        resolve(&request),
    )?;
    check(observed, &request, scope, progress)
}

fn resolve(
    request: &TransferRequest,
) -> impl Fn(&Config) -> Result<(Selection, super::SelectionScope), RemoteStatusError> {
    move |config| {
        let ResolvedSelection { selection, scope } =
            selection::resolve(&request.selection, config)?;
        Ok((selection.into_owned(), scope))
    }
}

fn check(
    mut observed: ObservedOperation<'_>,
    request: &TransferRequest,
    scope: super::SelectionScope,
    progress: &dyn ProgressReporter,
) -> Result<RemoteStatusOutcome, RemoteStatusError> {
    let operation = observed.operation();
    let repo = operation.repo();
    let unit = request.progress_unit(ProgressUnit::Entries);
    let checking = progress.begin(ProgressSpec::items(
        ProgressOperation::RemoteStatus,
        unit,
        None,
    ));
    let task = checking.handle();

    if let Some(name) = &request.remote {
        validate_remote_override(operation, name)?;
    }
    task.set_activity(ProgressActivity::selection_or_state(
        request.history.is_some(),
    ));

    let (check, selection, entries) = observed.presence_check(task);
    let routing = check.routing();
    // Taken while admitting; absent once a failed check ended the walk.
    let mut check = Some(check);
    let mut checked = 0;
    let mut pending = PendingCopies::default();
    // Release the per-object routing table before building the missing-copy report.
    let walked = {
        let mut routes = TransferRoutes::new(routing, request.remote.as_ref());
        let mut push_scope = selection::PushScope::new(selection, routing.policy);
        let mut demand = match entries {
            PresenceEntries::History(_) => ObjectDemand::new(None, selection),
            PresenceEntries::Current(_) => ObjectDemand::unindexed(),
        };
        let mut visit = |object: LockEntry<'_>| -> Result<(), RemoteStatusError> {
            let entry = object.as_borrowed();
            let remote = routes.resolve::<RemoteStatusError>(entry.path)?;
            // Keep the first path and route for display, but any eligible path
            // lets a broad push satisfy the same destination and object.
            let key = (remote.id(), entry.oid);
            let excluded = push_scope.excluded_by(entry.path).is_some();
            let request = demand.route(object, remote, |prior| {
                routes
                    .resolve::<RemoteStatusError>(prior)
                    .map(|route| Some(route.id()))
            })?;
            if matches!(request, CopyRequest::First(_)) {
                checked += 1;
                if excluded {
                    pending.mount_only.insert(key);
                }
            } else if !excluded {
                pending.mount_only.remove(&key);
            }
            let admitting = check.take().expect("a failed check ends the walk");
            check = Some(admitting.check(request, &mut pending.record())?);
            Ok(())
        };
        match entries {
            PresenceEntries::History(history) => {
                visit_history_entries(repo, history, selection, |entry| visit(entry.into()))
            }
            PresenceEntries::Current(mut rows) => rows
                .try_for_each(|entry| visit(entry.into()))
                .map(|()| false),
        }
    };
    // A failed check ended the walk with its failure. Otherwise drain
    // started checks even when the walk failed: an earlier object's check
    // failure takes precedence over a later walk failure.
    // Progress ends on every path once the pipeline drained.
    let finished = check
        .map(|check| check.finish(&mut pending.record()))
        .transpose();
    checking.finish();
    finished?;
    let shallow = walked?;

    // Checks complete in any order; report them in selection order.
    pending.missing.sort_unstable_by_key(|(index, _)| *index);
    let mut missing = Vec::with_capacity(pending.missing.len());
    for (_, copy) in pending.missing {
        missing.push(MissingRemoteObject {
            requires_mount_scope: pending.mount_only.contains(&(copy.remote.id(), copy.oid)),
            oid: copy.oid,
            representative_path: copy.representative_path,
            remote_name: routing.remotes_catalog.remote_name(copy.remote.id()),
            route: routing
                .policy
                .route(&copy.remote)
                .map(|route| route.name.clone()),
        });
    }

    Ok(RemoteStatusOutcome {
        scope,
        checked,
        missing,
        shallow,
    })
}
