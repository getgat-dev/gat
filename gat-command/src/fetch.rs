//! Streaming current- and history-aware fetch orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer::TransferRequest;
use super::transfer_routes::TransferRoutes;
use gat_core::history::HistorySelection;
use gat_core::lexical_path::GatPath;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressHandle, ProgressOperation, ProgressReporter, ProgressSpec,
    ProgressUnit,
};
use gat_core::selection::Selection;
use gat_engine::{
    DesiredOperation, DownloadFailure, Downloader, HistoryError, ObjectDemand, Operation,
    ReceiveObject, RemoteCatalogError, RemoteSessionError, Repository, UnknownRemoteOverrideError,
    visit_current_state_objects, visit_history_objects,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchOutcome {
    pub scope: super::SelectionScope,
    pub fetched: usize,
    pub shallow: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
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
    Download(#[from] gat_engine::ReceiveError),
    /// Objects reached the cache before a transfer, routing or history failure.
    #[error("{source}")]
    Partial {
        completed: gat_engine::DownloadOutcome,
        #[source]
        source: Box<Self>,
    },
}

impl From<Box<DownloadFailure>> for FetchError {
    fn from(error: Box<DownloadFailure>) -> Self {
        Self::Download(error.source).after_publications(error.completed)
    }
}

impl FetchError {
    fn after_publications(self, completed: gat_engine::DownloadOutcome) -> Self {
        if completed == gat_engine::DownloadOutcome::default() {
            self
        } else {
            Self::Partial {
                completed,
                source: Box::new(self),
            }
        }
    }

    /// Whether the failure lies with a remote or its configuration (opening,
    /// reading, or resolving a remote, or a remote serving bad bytes) rather
    /// than with local state such as the cache, lock, or repository. A Git
    /// hook may ignore remote failures and report the objects still missing;
    /// local failures and cancellation always propagate.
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
            Self::UnknownOverride(_) | Self::MissingRemoteConfig(_) => true,
            Self::Download(error) => error.is_remote(),
            Self::Partial { source, .. } => source.is_remote_failure(),
            Self::Repository(_)
            | Self::Acquisition(_)
            | Self::DesiredState(_)
            | Self::History(_)
            | Self::Lock(_) => false,
        }
    }
}

impl From<gat_engine::RepoSnapshotError> for FetchError {
    fn from(error: gat_engine::RepoSnapshotError) -> Self {
        Self::Acquisition(Box::new(error))
    }
}

pub fn fetch(
    repo: &Repository,
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<FetchOutcome, FetchError> {
    let mut desired = DesiredOperation::acquire(repo, progress)?;
    fetch_with_desired_operation(&mut desired, request, progress)
}

pub fn fetch_with_desired_operation(
    desired: &mut DesiredOperation<'_>,
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<FetchOutcome, FetchError> {
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection.as_ref(), desired.operation().config())?;
    let history = request.history.as_ref();
    let fetching = progress.begin(ProgressSpec::items(
        ProgressOperation::Fetching,
        if history.is_some() {
            ProgressUnit::Objects
        } else {
            ProgressUnit::Files
        },
        None,
    ));
    let fetched = fetch_selected(
        desired,
        &selection,
        request.remote.as_ref(),
        history.map_or(FetchStates::Current, FetchStates::History),
        fetching.handle(),
    )?;
    Ok(FetchOutcome {
        scope,
        fetched: fetched.objects.downloaded,
        shallow: fetched.shallow,
    })
}

/// The desired states whose objects a fetch walks.
#[derive(Clone, Copy)]
pub(crate) enum FetchStates<'a> {
    Current,
    History(&'a HistorySelection),
    Pull {
        history: Option<&'a HistorySelection>,
        policy: gat_engine::ReconciliationPolicy,
    },
}

pub(crate) struct Fetched {
    pub objects: gat_engine::DownloadOutcome,
    pub shallow: bool,
}

/// Fetches the objects `states` require within an already resolved
/// `selection`.
pub(crate) fn fetch_selected(
    desired: &mut DesiredOperation<'_>,
    selection: &Selection,
    remote: Option<&RemoteName>,
    states: FetchStates<'_>,
    task: ProgressHandle,
) -> Result<Fetched, FetchError> {
    let (mut transfers, desired_view) = desired.split_for_selection();
    let repo = transfers.operation().repo();
    let (current, history, checkout) = match states {
        FetchStates::Current => (true, None, None),
        FetchStates::History(history) => (false, Some(history), None),
        FetchStates::Pull { history, policy } => (true, history, Some(policy)),
    };
    task.set_activity(ProgressActivity::selection_or_state(history.is_some()));

    // The downloader borrows the operation; scope it so the borrow ends
    // before the final remote validation.
    let (result, saw_any) = {
        let mut downloader = transfers.downloader(task);
        if let Some(policy) = checkout {
            downloader = downloader.with_worktree_recovery(desired_view, selection, policy);
        }
        let mut downloads = Downloads::new(downloader, remote);
        let mut demand = ObjectDemand::new(current.then_some(desired_view), selection);
        let mut walk = || -> Result<bool, FetchError> {
            if current {
                visit_current_state_objects(desired_view, selection, |object| {
                    if demand.request(&object)? {
                        downloads.admit(
                            object.oid,
                            object.representative_path,
                            1,
                            checkout.is_some(),
                        )
                    } else {
                        downloads
                            .downloader
                            .as_mut()
                            .expect("a failed download ends the walk")
                            .share_path(object.oid);
                        Ok(())
                    }
                })?;
            }
            history.map_or(Ok(false), |history| {
                visit_history_objects(repo, history, selection, |object| {
                    // A pull counts current paths only. A history-only
                    // fetch has no checkout and counts distinct objects.
                    if demand.request_historical(object.oid)? {
                        downloads.admit(
                            object.oid,
                            object.representative_path,
                            u64::from(!current),
                            false,
                        )?;
                    }
                    Ok(())
                })
            })
        };
        let walked = walk();
        let saw_any = demand.objects() != 0;
        drop(demand);
        (downloads.finish(walked), saw_any)
    };
    let (outcome, shallow) = result?;

    if !saw_any && let Some(name) = remote {
        validate_remote_override(transfers.operation(), name)?;
    }

    Ok(Fetched {
        objects: outcome,
        shallow,
    })
}

/// Resolves and validates an explicit `--remote` override without opening it,
/// so an unknown or unusable name fails even when nothing is transferred.
pub(crate) fn validate_remote_override(
    operation: &Operation<'_>,
    name: &RemoteName,
) -> Result<(), FetchError> {
    let id = operation.remotes_catalog().resolve(Some(name))?;
    operation.validate_remote(id)?;
    Ok(())
}

/// Route a sync's outstanding objects through the same downloader as
/// standalone fetch. The pass retains the file credits on a partial fetch.
pub(crate) fn fetch_objects(
    operation: &mut Operation<'_>,
    pass: &mut gat_engine::SyncPass<'_>,
    remote: Option<&RemoteName>,
) -> Result<usize, FetchError> {
    pass.fetch_with(operation, |downloader, files| {
        let mut downloads = Downloads::new(downloader, remote);
        let walked = files
            .distinct_objects()
            .try_for_each(|(path, oid, count)| downloads.admit(oid, path.clone(), count, false));
        downloads
            .finish(walked)
            .map(|(outcome, ())| outcome.downloaded)
    })
}

/// Routes admitted objects into one downloader.
struct Downloads<'op, 'a> {
    /// Taken while admitting; absent once a failed download ended the walk.
    downloader: Option<Downloader<'op>>,
    routing: gat_engine::Routing<'op>,
    routes: TransferRoutes<'a>,
}

impl<'op, 'a> Downloads<'op, 'a> {
    const fn new(downloader: Downloader<'op>, remote: Option<&'a RemoteName>) -> Self {
        Self {
            routing: downloader.routing(),
            downloader: Some(downloader),
            routes: TransferRoutes::new(remote),
        }
    }

    /// Drain admitted work even when a later path fails to resolve. An earlier
    /// download failure takes precedence. If admission consumed the downloader,
    /// its error already carries the completed count.
    fn finish<T>(
        self,
        walked: Result<T, FetchError>,
    ) -> Result<(gat_engine::DownloadOutcome, T), FetchError> {
        let outcome = self
            .downloader
            .map(Downloader::finish)
            .transpose()?
            .unwrap_or_default();
        let value = walked.map_err(|error| error.after_publications(outcome))?;
        Ok((outcome, value))
    }

    fn admit(
        &mut self,
        oid: Oid,
        path: GatPath,
        entries: u64,
        recover: bool,
    ) -> Result<(), FetchError> {
        let remote = self.routes.resolve::<FetchError>(
            self.routing.policy,
            self.routing.remotes_catalog,
            &path,
        )?;
        let downloader = self
            .downloader
            .take()
            .expect("a failed download ends the walk");
        let mut object = ReceiveObject::new(oid, path, remote).for_paths(entries);
        if recover {
            object = object.with_worktree_recovery();
        }
        self.downloader = Some(downloader.download(object)?);
        Ok(())
    }
}

impl From<gat_engine::RepositoryError> for FetchError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}
