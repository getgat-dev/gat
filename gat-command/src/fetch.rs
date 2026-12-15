//! Streaming current- and history-aware fetch orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer::TransferRequest;
use super::transfer_routes::TransferRoutes;
use gat_core::history::HistorySelection;
use gat_core::lexical_path::GatPath;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
};
use gat_core::selection::Selection;
use gat_engine::{
    DesiredOperation, DownloadFailure, Downloader, HistoryError, Operation, ProgressUpdates,
    ReceiveObject, RemoteCatalogError, RemoteSessionError, Repository, SelectedObject,
    UnknownRemoteOverrideError, visit_current_state_objects, visit_history_objects,
};
use std::collections::HashSet;
use std::num::NonZeroUsize;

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
        downloaded: NonZeroUsize,
        #[source]
        source: Box<Self>,
    },
}

impl From<DownloadFailure> for FetchError {
    fn from(error: DownloadFailure) -> Self {
        Self::Download(error.source).after_downloads(error.downloaded)
    }
}

impl FetchError {
    fn after_downloads(self, count: usize) -> Self {
        match NonZeroUsize::new(count) {
            Some(downloaded) => Self::Partial {
                downloaded,
                source: Box::new(self),
            },
            None => self,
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
    let fetched = fetch_selected(
        desired,
        &selection,
        request.remote.as_ref(),
        history.map_or(FetchStates::Current, FetchStates::History),
        progress,
    )?;
    Ok(FetchOutcome {
        scope,
        fetched: fetched.fetched,
        shallow: fetched.shallow,
    })
}

/// The desired states whose objects a fetch walks.
#[derive(Clone, Copy)]
pub(crate) enum FetchStates<'a> {
    Current,
    History(&'a HistorySelection),
    CurrentAndHistory(&'a HistorySelection),
}

pub(crate) struct Fetched {
    pub fetched: usize,
    pub shallow: bool,
}

/// Fetches the objects `states` require within an already resolved
/// `selection`.
pub(crate) fn fetch_selected(
    desired: &mut DesiredOperation<'_>,
    selection: &Selection,
    remote: Option<&RemoteName>,
    states: FetchStates<'_>,
    progress: &dyn ProgressReporter,
) -> Result<Fetched, FetchError> {
    let (mut transfers, desired_view) = desired.split_for_selection();
    let repo = transfers.operation().repo();
    let (current, history) = match states {
        FetchStates::Current => (true, None),
        FetchStates::History(history) => (false, Some(history)),
        FetchStates::CurrentAndHistory(history) => (true, Some(history)),
    };
    let fetching = progress.begin(ProgressSpec::items(
        ProgressOperation::Fetching,
        ProgressUnit::Objects,
        None,
    ));
    let task = fetching.handle();
    task.set_activity(ProgressActivity::selection_or_state(history.is_some()));

    // The downloader borrows the operation; scope it so the borrow ends
    // before the final remote validation.
    let (result, saw_any) = {
        let mut downloads =
            Downloads::new(transfers.downloader(ProgressUpdates::new(task)), remote);
        let mut walk = || -> Result<bool, FetchError> {
            if current {
                visit_current_state_objects(desired_view, selection, |object| {
                    downloads.record(object)
                })?;
            }
            history.map_or(Ok(false), |history| {
                visit_history_objects(repo, history, selection, |object| downloads.record(object))
            })
        };
        let walked = walk();
        let saw_any = !downloads.seen.is_empty();
        (downloads.finish(walked), saw_any)
    };
    fetching.finish();
    let (fetched, shallow) = result?;

    if !saw_any && let Some(name) = remote {
        validate_remote_override(transfers.operation(), name)?;
    }

    Ok(Fetched { fetched, shallow })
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

/// Fetches exactly `objects` through an operation the caller already holds:
/// deduplicated by OID, routed by each object's first path (or `remote`), and
/// downloaded only where the cache lacks a valid copy. No remote is opened
/// when every object is already cached. Objects received before a failure
/// stay cached.
pub(crate) fn fetch_objects(
    operation: &mut Operation<'_>,
    objects: &[(GatPath, Oid)],
    remote: Option<&RemoteName>,
    progress: &dyn ProgressReporter,
) -> Result<usize, FetchError> {
    let fetching = progress.begin(ProgressSpec::items(
        ProgressOperation::Fetching,
        ProgressUnit::Objects,
        // Several paths can request one object. The unique total is not
        // known until the walk below finishes deduplicating by OID.
        None,
    ));
    let mut downloads = Downloads::new(
        operation.downloader(ProgressUpdates::new(fetching.handle())),
        remote,
    );
    let walked = objects.iter().try_for_each(|(path, oid)| {
        downloads.record(SelectedObject {
            oid: *oid,
            representative_path: path.clone(),
        })
    });
    let result = downloads.finish(walked);
    fetching.finish();
    result.map(|(count, ())| count)
}

/// Routes and globally deduplicates streamed objects into one downloader.
struct Downloads<'op, 'a> {
    /// Taken while admitting; absent once a failed download ended the walk.
    downloader: Option<Downloader<'op>>,
    routing: gat_engine::Routing<'op>,
    routes: TransferRoutes<'a>,
    seen: HashSet<Oid>,
}

impl<'op, 'a> Downloads<'op, 'a> {
    fn new(downloader: Downloader<'op>, remote: Option<&'a RemoteName>) -> Self {
        Self {
            routing: downloader.routing(),
            downloader: Some(downloader),
            routes: TransferRoutes::new(remote),
            seen: HashSet::new(),
        }
    }

    /// Drain admitted work even when a later path fails to resolve. An earlier
    /// download failure takes precedence. If admission consumed the downloader,
    /// its error already carries the completed count.
    fn finish<T>(self, walked: Result<T, FetchError>) -> Result<(usize, T), FetchError> {
        let count = self
            .downloader
            .map(Downloader::finish)
            .transpose()?
            .map_or(0, |done| done.downloaded);
        let value = walked.map_err(|error| error.after_downloads(count))?;
        Ok((count, value))
    }

    fn record(&mut self, object: SelectedObject) -> Result<(), FetchError> {
        if !self.seen.insert(object.oid) {
            return Ok(());
        }
        let remote = self.routes.resolve::<FetchError>(
            self.routing.policy,
            self.routing.remotes_catalog,
            &object.representative_path,
        )?;
        let downloader = self
            .downloader
            .take()
            .expect("a failed download ends the walk");
        self.downloader = Some(downloader.download(ReceiveObject::new(
            object.oid,
            object.representative_path,
            remote,
        ))?);
        Ok(())
    }
}

impl From<gat_engine::RepositoryError> for FetchError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}
