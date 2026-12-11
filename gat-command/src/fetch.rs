//! Streaming current- and history-aware fetch orchestration.

use super::selection::{self, ResolvedSelection};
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
    DesiredOperation, Downloader, HistoryError, Operation, ProgressUpdates, ReceiveError,
    ReceiveObject, RemoteCatalog, RemoteCatalogError, RemoteId, RemoteSessionError, Repository,
    SelectedObject, SelectionOperation, UnknownRemoteOverrideError, visit_current_state_objects,
    visit_history_objects,
};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug)]
pub enum FetchSource<'a> {
    Current,
    History(&'a HistorySelection),
    CurrentAndHistory(Option<&'a HistorySelection>),
}

#[derive(Clone, Copy, Debug)]
pub struct FetchRequest<'a> {
    /// None uses configured defaults; Some replaces them completely.
    pub selection: Option<&'a Selection>,
    pub remote: Option<&'a RemoteName>,
    pub source: FetchSource<'a>,
}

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
    Download(#[from] ReceiveError),
}

impl FetchError {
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
            Self::Download(error) => match error {
                ReceiveError::RemoteOpen { .. }
                | ReceiveError::RemoteRead { .. }
                | ReceiveError::HashMismatch { .. } => true,
                ReceiveError::Identity(_)
                | ReceiveError::Cancelled
                | ReceiveError::Cache { .. }
                | ReceiveError::TaskFailed { .. } => false,
            },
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
    request: FetchRequest<'_>,
    progress: &dyn ProgressReporter,
) -> Result<FetchOutcome, FetchError> {
    let mut desired = DesiredOperation::acquire(repo, progress)?;
    fetch_with_desired_operation(&mut desired, request, progress)
}

pub fn fetch_with_desired_operation(
    desired: &mut DesiredOperation<'_>,
    request: FetchRequest<'_>,
    progress: &dyn ProgressReporter,
) -> Result<FetchOutcome, FetchError> {
    let (mut operation, desired_view) = desired.split_for_selection();
    let repo = operation.repo();
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection, operation.config())?;
    let (include_current, history) = match request.source {
        FetchSource::Current => (true, None),
        FetchSource::History(history) => (false, Some(history)),
        FetchSource::CurrentAndHistory(history) => (true, history),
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
    let (walked, downloader, saw_any) = {
        let mut downloads = Downloads::new(
            operation.downloader(ProgressUpdates::new(task)),
            request.remote,
        );
        let mut walk = || -> Result<bool, FetchError> {
            if include_current {
                visit_current_state_objects(desired_view, &selection, |object| {
                    downloads.record(object)
                })?;
            }
            history.map_or(Ok(false), |history| {
                visit_history_objects(repo, history, &selection, |object| downloads.record(object))
            })
        };
        let walked = walk();
        (walked, downloads.downloader, !downloads.seen.is_empty())
    };
    // A failed downloader ended the walk with its failure. Otherwise drain
    // started downloads even when the walk failed: an earlier object's
    // download failure takes precedence over a later walk failure.
    // Progress ends on every path once the pipeline drained.
    let finished = downloader.map(Downloader::finish).transpose();
    fetching.finish();
    let fetched = finished?.map_or(0, |outcome| outcome.downloaded);
    let shallow = walked?;

    if !saw_any && let Some(name) = request.remote {
        validate_remote_override(&operation, name)?;
    }

    Ok(FetchOutcome {
        scope,
        fetched,
        shallow,
    })
}

/// Resolves and validates an explicit `--remote` override without opening it,
/// so an unknown or unusable name fails even when nothing is transferred.
pub(crate) fn validate_remote_override(
    operation: &impl RemoteValidation,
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
) -> Result<(), FetchError> {
    let fetching = progress.begin(ProgressSpec::items(
        ProgressOperation::Fetching,
        ProgressUnit::Objects,
        Some(objects.len() as u64),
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
    // Progress ends on every path once the pipeline drained.
    let finished = downloads.downloader.map(Downloader::finish).transpose();
    fetching.finish();
    finished?;
    walked
}

/// Remote validation shared by a full operation and desired-state selection.
pub(crate) trait RemoteValidation {
    fn remotes_catalog(&self) -> &RemoteCatalog;
    fn validate_remote(&self, id: RemoteId) -> Result<(), RemoteSessionError>;
}

impl RemoteValidation for Operation<'_> {
    fn remotes_catalog(&self) -> &RemoteCatalog {
        Operation::remotes_catalog(self)
    }
    fn validate_remote(&self, id: RemoteId) -> Result<(), RemoteSessionError> {
        Operation::validate_remote(self, id)
    }
}

impl RemoteValidation for SelectionOperation<'_, '_> {
    fn remotes_catalog(&self) -> &RemoteCatalog {
        SelectionOperation::remotes_catalog(self)
    }
    fn validate_remote(&self, id: RemoteId) -> Result<(), RemoteSessionError> {
        SelectionOperation::validate_remote(self, id)
    }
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
