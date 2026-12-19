//! Streaming current- and history-aware push orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer::TransferRequest;
use super::transfer_routes::TransferRoutes;
use gat_core::lexical_path::GatPath;
use gat_core::name::{MountName, RemoteName};
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
};
use gat_engine::{
    DesiredOperation, HistoryError, ObjectDemand, PublishError, PublishObject, PublishStatus,
    RemoteCatalogError, RemoteId, RemotePresenceError, RemoteSessionError, Repository,
    SelectedObject, UnknownRemoteOverrideError, UploadError, visit_current_state_objects,
    visit_history_objects,
};
use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroUsize;

/// A broad push excludes every lock entry owned by a mount, including
/// historical entries that refer to the same object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountExclusion {
    pub target: GatPath,
    pub entries: usize,
}

/// Why an object selected for publication could not be uploaded. Different
/// revisions of the same path can refer to distinct objects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushSkipReason {
    CacheMissing { oid: Oid },
    CacheCorrupt { oid: Oid },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushSkip {
    pub path: GatPath,
    pub reason: PushSkipReason,
}

/// One result per distinct object required at a single destination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PushCounts {
    pub uploaded: usize,
    pub already_present: usize,
    /// Copies this destination needs but could not receive from the cache.
    pub unpublished: usize,
}

/// Publication facts for a push that finished its selection walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushOutcome {
    pub scope: super::SelectionScope,
    /// Distinct objects selected for publication after mount exclusions.
    pub total: usize,
    /// One result per required (remote, object) pair, summed by destination.
    pub destinations: BTreeMap<RemoteName, PushCounts>,
    /// Intentional exclusions grouped by mount rather than retaining every path.
    pub excluded_mounts: BTreeMap<MountName, MountExclusion>,
    /// Cache problems by distinct object, using the first affected path in selection order.
    pub skipped: Vec<PushSkip>,
    pub shallow: bool,
}

impl PushOutcome {
    /// Mount exclusions are intentional. Every selected publication must succeed.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.destinations
            .values()
            .all(|counts| counts.unpublished == 0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PushError {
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
    #[error(transparent)]
    Recovery(#[from] gat_engine::SyncError),
    /// A failure stopped the push after these uploads completed. Each
    /// destination counts separately.
    #[error("{source}")]
    Partial {
        uploaded: NonZeroUsize,
        #[source]
        source: Box<Self>,
    },
}

impl PushError {
    fn after_uploads(self, count: usize) -> Self {
        match NonZeroUsize::new(count) {
            Some(uploaded) => Self::Partial {
                uploaded,
                source: Box::new(self),
            },
            None => self,
        }
    }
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
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<PushOutcome, PushError> {
    push_with_desired_operation(
        DesiredOperation::acquire(repo, progress)?,
        request,
        progress,
    )
}

pub fn push_with_desired_operation(
    mut desired: DesiredOperation<'_>,
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<PushOutcome, PushError> {
    let (mut transfers, desired_view) = desired.split_for_selection();
    let operation = transfers.operation();
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection.as_ref(), operation.config())?;
    let repo = operation.repo();
    let remote = request.remote.as_ref();
    let policy = operation.policy();
    // A cache skip can repeat only if the object needs multiple copies.
    let can_route_to_multiple_remotes = remote.is_none() && policy.may_route_to_multiple_remotes();

    let unit = if request.history.is_some() {
        ProgressUnit::Entries
    } else {
        ProgressUnit::Files
    };
    let pushing = progress.begin(ProgressSpec::items(ProgressOperation::Pushing, unit, None));
    let task = pushing.handle();
    task.set_activity(ProgressActivity::selection_or_state(
        request.history.is_some(),
    ));

    // The walk state borrows the operation; scope it so the borrow ends
    // before the final remote validation.
    let (walked, publisher, total, excluded_mounts, mut retired) = {
        let mut publisher = transfers.publisher(task);
        let routing = publisher.routing();
        if request.history.is_none() {
            let mut scope = selection::PushScope::new(&selection, routing.policy);
            publisher = publisher.with_worktree_recovery(desired_view, &selection, move |path| {
                scope.excluded_by(path).is_none()
            });
        }
        let mut walk = PushWalk {
            scope: selection::PushScope::new(&selection, routing.policy),
            routing,
            publisher: Some(publisher),
            routes: TransferRoutes::new(remote),
            excluded_mounts: BTreeMap::new(),
            unit,
            demand: ObjectDemand::new(
                request.history.is_none().then_some(desired_view),
                &selection,
            ),
            retired: Retired {
                skipped: Vec::new(),
                cache_skips: can_route_to_multiple_remotes.then(HashSet::new),
                destinations: BTreeMap::new(),
            },
        };
        let walked = match &request.history {
            None => visit_current_state_objects(desired_view, &selection, &mut |object| {
                walk.visit(object)
            })
            .map(|()| false),
            Some(history) => {
                visit_history_objects(repo, history, &selection, &mut |object| walk.visit(object))
            }
        };
        (
            walked,
            walk.publisher,
            walk.demand.objects(),
            walk.excluded_mounts,
            walk.retired,
        )
    };
    // A failed publisher ended the walk with its failure. Otherwise drain
    // started work even when the walk failed: an earlier object's
    // publication failure takes precedence over a later walk failure.
    // Progress ends on every path once the pipeline drained.
    let finished = publisher
        .map(|publisher| {
            publisher.finish(&mut |obligation, status| retired.record(obligation, status))
        })
        .transpose();
    pushing.finish();
    let after_uploads = |error: PushError| {
        let uploaded = retired.destinations.values().map(|counts| counts.uploaded);
        error.after_uploads(uploaded.sum())
    };
    let operation = desired
        .finish_recovery()
        .map_err(|error| after_uploads(error.into()))?;
    let shallow = finished
        .map_err(PushError::from)
        .and(walked)
        .map_err(after_uploads)?;
    if total == 0
        && let Some(name) = remote
    {
        let id = operation.remotes_catalog().resolve(Some(name))?;
        operation.validate_remote(id)?;
    }

    let catalog = operation.remotes_catalog();
    let mut destinations = BTreeMap::new();
    for (id, counts) in retired.destinations {
        let name = catalog.remote_name(id).map_err(RemoteCatalogError::from)?;
        destinations.insert(name, counts);
    }
    Ok(PushOutcome {
        scope,
        total,
        destinations,
        excluded_mounts,
        shallow,
        skipped: retired.skipped,
    })
}

/// The selection walk's state: it routes and deduplicates selected objects
/// and streams them into the publisher.
struct PushWalk<'op, 'a> {
    /// Taken while admitting; absent once a failed publication ended the walk.
    publisher: Option<gat_engine::Publisher<'op>>,
    routing: gat_engine::Routing<'op>,
    routes: TransferRoutes<'a>,
    scope: selection::PushScope<'op>,
    excluded_mounts: BTreeMap<MountName, MountExclusion>,
    unit: ProgressUnit,
    demand: ObjectDemand<'a, RemoteId>,
    retired: Retired,
}

impl PushWalk<'_, '_> {
    fn visit(&mut self, object: SelectedObject) -> Result<(), PushError> {
        let path = &object.representative_path;
        let oid = object.oid;
        if let Some(owner) = self.scope.excluded_by(path) {
            // Clone only the first entry's owner, even for large history walks.
            if let Some(exclusion) = self.excluded_mounts.get_mut(owner.name) {
                exclusion.entries += 1;
            } else {
                self.excluded_mounts.insert(
                    owner.name.clone(),
                    MountExclusion {
                        target: owner.target.clone(),
                        entries: 1,
                    },
                );
            }
            return Ok(());
        }

        let remote = self.routes.resolve::<PushError>(
            self.routing.policy,
            self.routing.remotes_catalog,
            path,
        )?;
        if !self.demand.admit(&object, remote.id(), |prior| {
            if self.scope.excluded_by(prior).is_some() {
                return Ok(None);
            }
            self.routes
                .resolve::<PushError>(self.routing.policy, self.routing.remotes_catalog, prior)
                .map(|route| Some(route.id()))
        })? {
            if self.unit == ProgressUnit::Files {
                self.publisher
                    .as_mut()
                    .expect("a failed publication ends the walk")
                    .share_path(oid, remote.id());
            }
            return Ok(());
        }
        let obligation = PublishObject::new(oid, object.representative_path, remote);
        let retired = &mut self.retired;
        let publisher = self
            .publisher
            .take()
            .expect("a failed publication ends the walk");
        self.publisher = Some(publisher.publish(obligation, &mut |obligation, status| {
            retired.record(obligation, status);
        })?);
        Ok(())
    }
}

/// Publication results retire in selection order, so cache skips need no sort.
struct Retired {
    skipped: Vec<PushSkip>,
    cache_skips: Option<HashSet<Oid>>,
    destinations: BTreeMap<RemoteId, PushCounts>,
}

impl Retired {
    fn record(&mut self, object: PublishObject, status: PublishStatus) {
        let counts = self.destinations.entry(object.remote.id()).or_default();
        let reason = match status {
            PublishStatus::AlreadyPresent => {
                counts.already_present += 1;
                return;
            }
            PublishStatus::Uploaded => {
                counts.uploaded += 1;
                return;
            }
            PublishStatus::CacheMissing => PushSkipReason::CacheMissing { oid: object.oid },
            PublishStatus::CacheCorrupt => PushSkipReason::CacheCorrupt { oid: object.oid },
        };
        counts.unpublished += 1;
        // Obligations retire in selection order, so the first skip of an OID
        // is the same regardless of the in-flight limit.
        if self
            .cache_skips
            .as_mut()
            .is_none_or(|seen| seen.insert(object.oid))
        {
            self.skipped.push(PushSkip {
                path: object.representative_path,
                reason,
            });
        }
    }
}

impl From<gat_engine::RepositoryError> for PushError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}
