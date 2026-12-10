//! Bounded current- and history-aware push orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer_routes::TransferRoutes;
use gat_core::history::HistorySelection;
use gat_core::lexical_path::GatPath;
use gat_core::name::{MountName, RemoteName};
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
};
use gat_core::selection::Selection;
use gat_engine::{
    DesiredOperation, HistoryError, ProgressUpdates, PublishError, PublishObject, PublishStatus,
    RemoteCatalogError, RemoteId, RemotePresenceError, RemoteSessionError, Repository,
    SelectedObject, StreamingWindow, UnknownRemoteOverrideError, UploadError,
    visit_current_state_objects, visit_history_objects,
};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Debug)]
pub enum PushSource<'a> {
    Current,
    History(&'a HistorySelection),
}

#[derive(Clone, Copy, Debug)]
pub struct PushRequest<'a> {
    /// None uses configured defaults; Some replaces them completely.
    pub selection: Option<&'a Selection>,
    pub remote: Option<&'a RemoteName>,
    pub source: PushSource<'a>,
}

/// Why an object selected for push was not uploaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushSkipReason {
    MountOwned {
        owner_name: MountName,
        owner_target: GatPath,
    },
    CacheMissing,
    CacheCorrupt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushSkip {
    pub path: GatPath,
    pub reason: PushSkipReason,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushOutcome {
    pub scope: super::SelectionScope,
    /// Unique non-mount-owned objects selected for publication.
    pub total: usize,
    pub skipped: Vec<PushSkip>,
    pub shallow: bool,
    pub directory_sync_warnings: BTreeMap<std::sync::Arc<str>, gat_engine::DirectorySyncWarning>,
}

#[derive(Debug, thiserror::Error)]
pub enum PushError {
    #[error("push failed after directory sync warnings")]
    WithDirectorySyncWarnings {
        #[source]
        source: Box<Self>,
        warnings: BTreeMap<std::sync::Arc<str>, gat_engine::DirectorySyncWarning>,
    },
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
    MissingRemoteConfig(#[from] super::MissingRemoteConfigError),
    #[error(transparent)]
    Presence(#[from] RemotePresenceError),
    #[error(transparent)]
    Upload(#[from] UploadError),
}

impl From<gat_engine::RepoSnapshotError> for PushError {
    fn from(error: gat_engine::RepoSnapshotError) -> Self {
        Self::Acquisition(Box::new(error))
    }
}

impl From<PublishError> for PushError {
    fn from(error: PublishError) -> Self {
        match error {
            PublishError::Presence(source) => Self::Presence(source),
            PublishError::Upload(source) => Self::Upload(source),
        }
    }
}

pub fn push(
    repo: &Repository,
    request: PushRequest<'_>,
    progress: &dyn ProgressReporter,
) -> Result<PushOutcome, PushError> {
    let mut desired = DesiredOperation::acquire(repo, progress)?;
    push_with_desired_operation(&mut desired, request, progress)
}

#[doc(hidden)]
pub fn push_with_desired_operation(
    desired: &mut DesiredOperation<'_>,
    request: PushRequest<'_>,
    progress: &dyn ProgressReporter,
) -> Result<PushOutcome, PushError> {
    let (mut operation, desired_view) = desired.split_for_selection();
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection, operation.config())?;
    let mut skipped = Vec::new();
    let repo = operation.repo();
    let history_selected = matches!(request.source, PushSource::History(_));
    let allow_mount_owned = selection
        .scope_path()
        .is_some_and(|scope| operation.policy().owner_for_path(scope).is_some());
    let mut window: StreamingWindow<(RemoteId, Oid), PushObligation> =
        StreamingWindow::new(operation.limits().transfer.window);
    // A single destination makes the window's (remote, OID) count the exact
    // object count. Only routed pushes can need a second membership set.
    let can_route_to_multiple_remotes = request.remote.is_none()
        && !operation.config().routes.by_name.is_empty()
        && operation.config().remotes.by_name.len() > 1;
    let mut routed_oids = can_route_to_multiple_remotes.then(HashSet::new);
    let mut cache_skips = can_route_to_multiple_remotes.then(HashSet::new);
    let mut next_index = 0usize;

    let pushing = progress.begin(ProgressSpec::items(
        ProgressOperation::Pushing,
        ProgressUnit::Entries,
        None,
    ));
    let task = pushing.handle();
    task.set_activity(ProgressActivity::selection_or_state(history_selected));

    let mut publication = ProgressUpdates::new(task);
    let mut routes = TransferRoutes::new(request.remote);
    let mut run_window = |operation: &mut gat_engine::SelectionOperation<'_, '_>,
                          batch: gat_engine::WindowBatch<'_, PushObligation>,
                          skipped: &mut Vec<(usize, PushSkip)>| {
        run_push_window(
            operation,
            batch,
            skipped,
            &mut cache_skips,
            &mut publication,
        )
    };
    let mut visit = |object: SelectedObject| -> Result<(), PushError> {
        let path = object.representative_path;
        let oid = object.oid;
        let selected_index = next_index;
        next_index += 1;
        let policy = operation.policy();
        if !allow_mount_owned && let Some(owner) = policy.owner_for_path(&path) {
            skipped.push((
                selected_index,
                PushSkip {
                    path,
                    reason: PushSkipReason::MountOwned {
                        owner_name: owner.name.clone(),
                        owner_target: owner.target.clone(),
                    },
                },
            ));
            return Ok(());
        }

        let Some(remote) = routes.resolve(policy, operation.remotes_catalog(), &path)? else {
            return Err(super::MissingRemoteConfigError { path }.into());
        };

        let key = (remote.id(), oid);
        window.record(
            key,
            || {
                if let Some(oids) = &mut routed_oids {
                    oids.insert(oid);
                }
                PushObligation {
                    object: PublishObject::new(oid, path, remote),
                    selected_index,
                }
            },
            |batch| run_window(&mut operation, batch, &mut skipped),
        )
    };

    let visited = match request.source {
        PushSource::Current => {
            visit_current_state_objects(desired_view, &selection, &mut visit).map(|()| false)
        }
        PushSource::History(history) => {
            visit_history_objects(repo, history, &selection, &mut visit)
        }
    };
    let total = routed_oids.map_or_else(|| window.unique_count(), |oids| oids.len());
    let published = visited.and_then(|shallow| {
        window.finish(|batch| run_window(&mut operation, batch, &mut skipped))?;
        Ok(shallow)
    });
    let directory_sync_warnings = operation.directory_sync_warnings();
    let shallow = match published {
        Ok(shallow) => shallow,
        Err(source) if directory_sync_warnings.is_empty() => return Err(source),
        Err(source) => {
            return Err(PushError::WithDirectorySyncWarnings {
                source: Box::new(source),
                warnings: directory_sync_warnings,
            });
        }
    };

    if total == 0
        && let Some(name) = request.remote
    {
        let id = operation.remotes_catalog().resolve(Some(name))?;
        operation.validate_remote(id)?;
    }

    skipped.sort_unstable_by_key(|(index, _)| *index);
    Ok(PushOutcome {
        scope,
        total,
        shallow,
        skipped: skipped.into_iter().map(|(_, skip)| skip).collect(),
        directory_sync_warnings,
    })
}

struct PushObligation {
    object: PublishObject,
    selected_index: usize,
}

impl gat_engine::RemotePresenceObligation for PushObligation {
    fn oid(&self) -> Oid {
        self.object.oid
    }
    fn resolved_remote(&self) -> &gat_engine::ResolvedRemote {
        &self.object.remote
    }
    fn representative_path(&self) -> &GatPath {
        &self.object.representative_path
    }
}

fn run_push_window(
    operation: &mut gat_engine::SelectionOperation<'_, '_>,
    batch: gat_engine::WindowBatch<'_, PushObligation>,
    skipped: &mut Vec<(usize, PushSkip)>,
    cache_skips: &mut Option<HashSet<Oid>>,
    task: &mut ProgressUpdates,
) -> Result<(), PushError> {
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_push_window(batch.as_slice().len());

    let outcome = operation.publish_window(batch.as_slice(), task)?;
    debug_assert_eq!(batch.as_slice().len(), outcome.statuses.len());

    for (
        PushObligation {
            object,
            selected_index,
        },
        status,
    ) in batch.drain().zip(outcome.statuses)
    {
        let reason = match status {
            PublishStatus::AlreadyPresent | PublishStatus::Uploaded => None,
            PublishStatus::CacheMissing => Some(PushSkipReason::CacheMissing),
            PublishStatus::CacheCorrupt => Some(PushSkipReason::CacheCorrupt),
        };
        if let Some(reason) = reason
            && cache_skips
                .as_mut()
                .is_none_or(|seen| seen.insert(object.oid))
        {
            // Windows and their obligations retain selection order, so the
            // first skip is the same regardless of the window size.
            skipped.push((
                selected_index,
                PushSkip {
                    path: object.representative_path,
                    reason,
                },
            ));
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static PUSH_WINDOW_CALLS: Cell<usize> = const { Cell::new(0) };
        static PUSH_WINDOW_HIGH_WATER: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_push_window(size: usize) {
        PUSH_WINDOW_CALLS.with(|count| count.set(count.get() + 1));
        PUSH_WINDOW_HIGH_WATER.with(|high_water| high_water.set(high_water.get().max(size)));
    }

    pub fn push_window_calls() -> usize {
        PUSH_WINDOW_CALLS.with(Cell::get)
    }

    pub fn push_window_high_water() -> usize {
        PUSH_WINDOW_HIGH_WATER.with(Cell::get)
    }
}

impl From<gat_engine::RepositoryError> for PushError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}
