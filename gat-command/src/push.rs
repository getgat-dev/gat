//! Streaming current- and history-aware push orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer::{TransferRequest, TransferSetupError, validate_remote_override};
use super::transfer_routes::TransferRoutes;
use gat_core::lexical_path::GatPath;
use gat_core::lock::LockEntry;
use gat_core::name::{MountName, RemoteName};
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
};
use gat_engine::{
    DesiredOperation, ObjectDemand, PublishError, PublishStatus, RemoteCopy, RemoteId,
    RemotePresenceError, Repository, UploadError, visit_transfer_entries,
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
    Setup(TransferSetupError),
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

impl<E> From<E> for PushError
where
    TransferSetupError: From<E>,
{
    fn from(error: E) -> Self {
        Self::Setup(error.into())
    }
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
        selection::resolve(&request.selection, operation.config())?;
    let repo = operation.repo();
    let remote = request.remote.as_ref();

    let unit = request.progress_unit(ProgressUnit::Entries);
    let pushing = progress.begin(ProgressSpec::items(ProgressOperation::Pushing, unit, None));
    let task = pushing.handle();
    task.set_activity(ProgressActivity::selection_or_state(
        request.history.is_some(),
    ));

    // The walk state borrows the operation; scope it so the borrow ends
    // before the final remote validation.
    let (walked, publisher, total, excluded_mounts, mut published) = {
        let mut publisher = transfers.publisher(task)?;
        let routing = publisher.routing();
        if request.history.is_none() {
            let mut scope = selection::PushScope::new(&selection, routing.policy);
            publisher = publisher.with_worktree_recovery(desired_view, &selection, move |path| {
                scope.excluded_by(path.as_borrowed()).is_none()
            });
        }
        let mut walk = PushWalk {
            scope: selection::PushScope::new(&selection, routing.policy),
            publisher: Some(publisher),
            routes: TransferRoutes::new(routing, remote),
            excluded_mounts: BTreeMap::new(),
            demand: ObjectDemand::new(
                request.history.is_none().then_some(desired_view),
                &selection,
            ),
            published: Published::default(),
        };
        let walked = visit_transfer_entries(
            repo,
            desired_view,
            request.history.as_ref(),
            &selection,
            |entry| walk.visit(entry),
        );
        (
            walked,
            walk.publisher,
            walk.demand.objects(),
            walk.excluded_mounts,
            walk.published,
        )
    };
    // A failed publisher ended the walk with its failure. Otherwise drain
    // started work even when the walk failed: an earlier object's
    // publication failure takes precedence over a later walk failure.
    // Progress ends on every path once the pipeline drained.
    let finished = publisher
        .map(|publisher| {
            publisher.finish(&mut |index, copy, status| published.record(index, copy, status))
        })
        .transpose();
    pushing.finish();
    let after_uploads = |error: PushError| {
        let uploaded = published
            .destinations
            .values()
            .map(|counts| counts.uploaded);
        error.after_uploads(uploaded.sum())
    };
    // Recovery evidence is persisted even after a failed push, whose own
    // failure is the one to report.
    let recovered = desired.finish_recovery();
    let shallow = finished
        .map_err(PushError::from)
        .and(walked)
        .map_err(after_uploads)?;
    let operation = recovered.map_err(|error| after_uploads(error.into()))?;
    if total == 0
        && let Some(name) = remote
    {
        validate_remote_override(&operation, name)?;
    }

    let catalog = operation.remotes_catalog();
    let skipped = first_skips(published.skipped);
    let mut destinations = BTreeMap::new();
    for (id, counts) in published.destinations {
        let name = catalog.remote_name(id)?;
        destinations.insert(name, counts);
    }
    Ok(PushOutcome {
        scope,
        total,
        destinations,
        excluded_mounts,
        skipped,
        shallow,
    })
}

/// The selection walk's state: it routes and deduplicates selected objects
/// and streams them into the publisher.
struct PushWalk<'op, 'a> {
    /// Taken while admitting; absent once a failed publication ended the walk.
    publisher: Option<gat_engine::Publisher<'op>>,
    routes: TransferRoutes<'op, 'a>,
    scope: selection::PushScope<'op>,
    excluded_mounts: BTreeMap<MountName, MountExclusion>,
    demand: ObjectDemand<'a, RemoteId>,
    published: Published,
}

impl PushWalk<'_, '_> {
    fn visit(&mut self, object: LockEntry<'_>) -> Result<(), PushError> {
        let path = object.as_borrowed().path;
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

        let remote = self.routes.resolve::<PushError>(path)?;
        let request = self.demand.route(object, remote, |prior| {
            if self.scope.excluded_by(prior).is_some() {
                return Ok(None);
            }
            self.routes
                .resolve::<PushError>(prior)
                .map(|route| Some(route.id()))
        })?;
        let publisher = self
            .publisher
            .take()
            .expect("a failed publication ends the walk");
        self.publisher = Some(publisher.publish(request, &mut |index, copy, status| {
            self.published.record(index, copy, status);
        })?);
        Ok(())
    }
}

/// Publication results, received in completion order.
#[derive(Default)]
struct Published {
    /// Cache problems by input index.
    skipped: Vec<(usize, PushSkip)>,
    destinations: BTreeMap<RemoteId, PushCounts>,
}

impl Published {
    fn record(&mut self, index: usize, object: RemoteCopy, status: PublishStatus) {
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
        let path = object.representative_path;
        self.skipped.push((index, PushSkip { path, reason }));
    }
}

/// Restores selection order and keeps the first skip of an object that
/// several remotes need.
fn first_skips(mut skipped: Vec<(usize, PushSkip)>) -> Vec<PushSkip> {
    skipped.sort_unstable_by_key(|(index, _)| *index);
    let mut seen = HashSet::new();
    skipped
        .into_iter()
        .map(|(_, skip)| skip)
        .filter(|skip| {
            let (PushSkipReason::CacheMissing { oid } | PushSkipReason::CacheCorrupt { oid }) =
                skip.reason;
            seen.insert(oid)
        })
        .collect()
}
