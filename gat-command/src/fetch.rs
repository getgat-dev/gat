//! Bounded current- and history-aware fetch orchestration.

use super::selection::{self, ResolvedSelection};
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
    DesiredOperation, DownloadOutcome, EffectivePathPolicy, HistoryError, Operation,
    ProgressUpdates, ReceiveError, ReceiveObject, RemoteCatalog, RemoteCatalogError, RemoteId,
    RemoteSessionError, Repository, SelectedObject, SelectionOperation, StreamingWindow,
    UnknownRemoteOverrideError, visit_current_state_objects, visit_history_objects,
};
use std::num::NonZeroUsize;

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

    let mut downloads =
        WindowedDownloads::new(operation.limits().transfer.window, request.remote, task);
    let mut visit = |object: SelectedObject| -> Result<(), FetchError> {
        downloads.record(&mut operation, object)
    };

    if include_current {
        visit_current_state_objects(desired_view, &selection, &mut visit)?;
    }
    let shallow = if let Some(history) = history {
        visit_history_objects(repo, history, &selection, &mut visit)?
    } else {
        false
    };

    let saw_any = downloads.unique_count() > 0;
    let fetched = downloads.finish(&mut operation)?;
    fetching.finish();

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
    operation: &impl DownloadAccess,
    name: &RemoteName,
) -> Result<(), FetchError> {
    let id = operation.remotes_catalog().resolve(Some(name))?;
    operation.validate_remote(id)?;
    Ok(())
}

/// Fetches exactly `objects` through an operation the caller already holds:
/// deduplicated by OID, routed by each object's first path (or `remote`), and
/// downloaded only where the cache lacks a valid copy. No remote is opened
/// when every object is already cached. Windows completed before a failure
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
    let mut downloads = WindowedDownloads::new(
        operation.limits().transfer.window,
        remote,
        fetching.handle(),
    );
    let result = objects
        .iter()
        .try_for_each(|(path, oid)| {
            downloads.record(
                operation,
                SelectedObject {
                    oid: *oid,
                    representative_path: path.clone(),
                },
            )
        })
        .and_then(|()| downloads.finish(operation).map(drop));
    fetching.finish();
    result
}

/// Transfer access shared by a full operation and desired-state selection.
pub(crate) trait DownloadAccess {
    fn policy(&self) -> &EffectivePathPolicy;
    fn remotes_catalog(&self) -> &RemoteCatalog;
    fn validate_remote(&self, id: RemoteId) -> Result<(), RemoteSessionError>;
    fn download_window(
        &mut self,
        objects: &[ReceiveObject],
        progress: &mut ProgressUpdates,
    ) -> Result<DownloadOutcome, ReceiveError>;
}

impl DownloadAccess for Operation<'_> {
    fn policy(&self) -> &EffectivePathPolicy {
        Operation::policy(self)
    }
    fn remotes_catalog(&self) -> &RemoteCatalog {
        Operation::remotes_catalog(self)
    }
    fn validate_remote(&self, id: RemoteId) -> Result<(), RemoteSessionError> {
        Operation::validate_remote(self, id)
    }
    fn download_window(
        &mut self,
        objects: &[ReceiveObject],
        progress: &mut ProgressUpdates,
    ) -> Result<DownloadOutcome, ReceiveError> {
        Operation::download_window(self, objects, progress)
    }
}

impl DownloadAccess for SelectionOperation<'_, '_> {
    fn policy(&self) -> &EffectivePathPolicy {
        SelectionOperation::policy(self)
    }
    fn remotes_catalog(&self) -> &RemoteCatalog {
        SelectionOperation::remotes_catalog(self)
    }
    fn validate_remote(&self, id: RemoteId) -> Result<(), RemoteSessionError> {
        SelectionOperation::validate_remote(self, id)
    }
    fn download_window(
        &mut self,
        objects: &[ReceiveObject],
        progress: &mut ProgressUpdates,
    ) -> Result<DownloadOutcome, ReceiveError> {
        SelectionOperation::download_window(self, objects, progress)
    }
}

/// Streams objects into bounded, globally deduplicated download windows.
struct WindowedDownloads<'a> {
    window: StreamingWindow<Oid, SelectedObject>,
    routes: TransferRoutes<'a>,
    downloads: Vec<ReceiveObject>,
    progress: ProgressUpdates,
    fetched: usize,
}

impl<'a> WindowedDownloads<'a> {
    fn new(window: NonZeroUsize, remote: Option<&'a RemoteName>, task: ProgressHandle) -> Self {
        Self {
            window: StreamingWindow::new(window),
            routes: TransferRoutes::new(remote),
            downloads: Vec::new(),
            progress: ProgressUpdates::new(task),
            fetched: 0,
        }
    }

    fn record(
        &mut self,
        operation: &mut impl DownloadAccess,
        object: SelectedObject,
    ) -> Result<(), FetchError> {
        let Self {
            window,
            routes,
            downloads,
            progress,
            fetched,
        } = self;
        window.record(
            object.oid,
            || object,
            |batch| download_batch(operation, routes, downloads, progress, fetched, batch),
        )
    }

    fn unique_count(&self) -> usize {
        self.window.unique_count()
    }

    /// Downloads the final partial window and returns the total fetched.
    fn finish(self, operation: &mut impl DownloadAccess) -> Result<usize, FetchError> {
        let Self {
            window,
            mut routes,
            mut downloads,
            mut progress,
            mut fetched,
        } = self;
        window.finish(|batch| {
            download_batch(
                operation,
                &mut routes,
                &mut downloads,
                &mut progress,
                &mut fetched,
                batch,
            )
        })?;
        Ok(fetched)
    }
}

fn download_batch(
    operation: &mut impl DownloadAccess,
    routes: &mut TransferRoutes<'_>,
    downloads: &mut Vec<ReceiveObject>,
    progress: &mut ProgressUpdates,
    fetched: &mut usize,
    batch: gat_engine::WindowBatch<'_, SelectedObject>,
) -> Result<(), FetchError> {
    downloads.clear();
    downloads.reserve(batch.as_slice().len());
    for object in batch.drain() {
        let remote = routes.resolve::<FetchError>(
            operation.policy(),
            operation.remotes_catalog(),
            &object.representative_path,
        )?;
        downloads.push(ReceiveObject::new(
            object.oid,
            object.representative_path,
            remote,
        ));
    }
    *fetched += operation.download_window(downloads, progress)?.downloaded;
    Ok(())
}

impl From<gat_engine::RepositoryError> for FetchError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}
