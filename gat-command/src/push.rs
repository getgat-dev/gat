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
    DesiredOperation, HistoryError, ProgressUpdates, PublishError, PublishObject, PublishStatus,
    RemoteCatalogError, RemoteId, RemotePresenceError, RemoteSessionError, Repository,
    SelectedObject, UnknownRemoteOverrideError, UploadError, visit_current_state_objects,
    visit_history_objects,
};
use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroUsize;

/// Why an entry selected for push was not uploaded. Different revisions
/// of the same path can refer to distinct missing or corrupt objects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushSkipReason {
    MountOwned {
        owner_name: MountName,
        owner_target: GatPath,
    },
    CacheMissing {
        oid: Oid,
    },
    CacheCorrupt {
        oid: Oid,
    },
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
    /// Mount exclusions by entry and cache problems by distinct object,
    /// using the first affected path in selection order.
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
    /// A later selection or routing failure stopped the walk after the
    /// publisher completed these uploads. Each destination counts separately.
    #[error("{source}")]
    Partial {
        uploaded: NonZeroUsize,
        #[source]
        source: Box<Self>,
    },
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
    let mut desired = DesiredOperation::acquire(repo, progress)?;
    push_with_desired_operation(&mut desired, request, progress)
}

pub fn push_with_desired_operation(
    desired: &mut DesiredOperation<'_>,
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
    let allow_mount_owned = selection
        .scope_path()
        .is_some_and(|scope| policy.owner_for_path(scope).is_some());
    // A single destination makes the (remote, OID) count the exact object
    // count. Only routed pushes can need a second membership set.
    let can_route_to_multiple_remotes = remote.is_none() && policy.may_route_to_multiple_remotes();

    let pushing = progress.begin(ProgressSpec::items(
        ProgressOperation::Pushing,
        ProgressUnit::Entries,
        None,
    ));
    let task = pushing.handle();
    task.set_activity(ProgressActivity::selection_or_state(
        request.history.is_some(),
    ));

    // The walk state borrows the operation; scope it so the borrow ends
    // before the final remote validation.
    let (walked, publisher, seen, routed_oids, mut retired) = {
        let publisher = transfers.publisher(ProgressUpdates::new(task));
        let mut walk = PushWalk {
            routing: publisher.routing(),
            publisher: Some(publisher),
            routes: TransferRoutes::new(remote),
            allow_mount_owned,
            seen: HashSet::new(),
            routed_oids: can_route_to_multiple_remotes.then(HashSet::new),
            retired: Retired {
                skipped: Vec::new(),
                cache_skips: can_route_to_multiple_remotes.then(HashSet::new),
                destinations: BTreeMap::new(),
            },
            next_index: 0,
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
            walk.seen,
            walk.routed_oids,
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
    // A publisher failure can leave completed uploads behind an earlier
    // failed obligation. Only a successful drain gives an exact count.
    let shallow = match (finished?, walked) {
        (Some(()), Err(source)) => {
            let uploaded = retired
                .destinations
                .values()
                .map(|counts| counts.uploaded)
                .sum();
            return Err(match NonZeroUsize::new(uploaded) {
                Some(uploaded) => PushError::Partial {
                    uploaded,
                    source: Box::new(source),
                },
                None => source,
            });
        }
        (_, result) => result?,
    };
    let total = routed_oids.map_or(seen.len(), |oids| oids.len());

    if total == 0
        && let Some(name) = remote
    {
        let operation = transfers.operation();
        let id = operation.remotes_catalog().resolve(Some(name))?;
        operation.validate_remote(id)?;
    }

    let catalog = transfers.operation().remotes_catalog();
    let mut destinations = BTreeMap::new();
    for (id, counts) in retired.destinations {
        let name = catalog.remote_name(id).map_err(RemoteCatalogError::from)?;
        destinations.insert(name, counts);
    }
    let mut skipped = retired.skipped;
    skipped.sort_unstable_by_key(|(index, _)| *index);
    Ok(PushOutcome {
        scope,
        total,
        destinations,
        shallow,
        skipped: skipped.into_iter().map(|(_, skip)| skip).collect(),
    })
}

/// The selection walk's state: it routes and deduplicates selected objects
/// and streams them into the publisher.
struct PushWalk<'op, 'a> {
    /// Taken while admitting; absent once a failed publication ended the walk.
    publisher: Option<gat_engine::Publisher<'op, PushObligation>>,
    routing: gat_engine::Routing<'op>,
    routes: TransferRoutes<'a>,
    allow_mount_owned: bool,
    seen: HashSet<(RemoteId, Oid)>,
    routed_oids: Option<HashSet<Oid>>,
    retired: Retired,
    next_index: usize,
}

impl PushWalk<'_, '_> {
    fn visit(&mut self, object: SelectedObject) -> Result<(), PushError> {
        let path = object.representative_path;
        let oid = object.oid;
        let selected_index = self.next_index;
        self.next_index += 1;
        let policy = self.routing.policy;
        if !self.allow_mount_owned
            && let Some(owner) = policy.owner_for_path(&path)
        {
            self.retired.skipped.push((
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

        let remote =
            self.routes
                .resolve::<PushError>(policy, self.routing.remotes_catalog, &path)?;
        if !self.seen.insert((remote.id(), oid)) {
            return Ok(());
        }
        if let Some(oids) = &mut self.routed_oids {
            oids.insert(oid);
        }
        let obligation = PushObligation {
            object: PublishObject::new(oid, path, remote),
            selected_index,
        };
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

/// Skips reported by retired obligations, which arrive in selection order.
struct Retired {
    skipped: Vec<(usize, PushSkip)>,
    cache_skips: Option<HashSet<Oid>>,
    destinations: BTreeMap<RemoteId, PushCounts>,
}

impl Retired {
    fn record(&mut self, obligation: PushObligation, status: PublishStatus) {
        let PushObligation {
            object,
            selected_index,
        } = obligation;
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
            self.skipped.push((
                selected_index,
                PushSkip {
                    path: object.representative_path,
                    reason,
                },
            ));
        }
    }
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

impl From<gat_engine::RepositoryError> for PushError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}
