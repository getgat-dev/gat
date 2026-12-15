//! Repository-bound add/remove/move state workflows.
//!
//! Commands retain selector, ownership, progress, and rollback policy. This
//! service owns refreshed desired/materialized state and delegates all
//! publication-shape, repository-lock, shard, receipt, proof, and `SQLite`
//! decisions to `gat-io`.

use crate::SyncError;
use crate::cache_session::CacheSession;
use crate::repository::Repository;
use gat_core::config::{Config, IngestStrategy};
use gat_core::git_ignore::GitIgnoreRule;
use gat_core::globs::GatGlobPattern;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_core::selection::DesiredScope;
use gat_io::GatIgnore;
use gat_io::{
    AddCandidateDiscoveryError, DesiredMutationOpenError, DesiredMutationSession,
    DesiredPublicationError, DesiredStateOpenError, DesiredStateSession,
    MaterializationPreparationError, PreparedMaterialization,
};
use std::collections::HashMap;

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Below this size, buffered streaming avoids the setup cost of the
/// configured large-file copy/hash strategy.
pub const LARGE_FILE_INGEST_THRESHOLD: u64 = 64 * 1024 * 1024;

/// A path eligible for add preparation, carrying what is already known about
/// its desired entry so preparation looks up only what discovery did not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddCandidate {
    path: GatPath,
    desired: DesiredOid,
}

impl AddCandidate {
    /// A path named directly, whose desired entry is not yet known.
    #[must_use]
    pub const fn new(path: GatPath) -> Self {
        Self {
            path,
            desired: DesiredOid::Unknown,
        }
    }

    #[must_use]
    pub const fn path(&self) -> &GatPath {
        &self.path
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DesiredOid {
    Known(Oid),
    Absent,
    Unknown,
}

/// An engine-owned semantic entry paired with private I/O proof state.
///
/// Callers may inspect the entry for command policy. Only repository services
/// can construct or consume the proof-bearing representation.
#[derive(Debug)]
pub struct MaterializedEntry(PreparedMaterialization);

impl MaterializedEntry {
    #[must_use]
    pub const fn entry(&self) -> &Entry {
        self.0.entry()
    }
}

impl PartialEq for MaterializedEntry {
    fn eq(&self, other: &Self) -> bool {
        self.entry() == other.entry()
    }
}

impl Eq for MaterializedEntry {}

/// Semantic preparation/read stages for repository mutation workflows.
#[derive(Debug, thiserror::Error)]
pub enum RepositoryStateError {
    #[error("could not open repository state")]
    Open {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not refresh desired repository state")]
    Refresh {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not read desired repository state")]
    Read {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not verify reusable materialized entries")]
    Verify {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not discover repository paths")]
    Discover {
        #[source]
        source: BoxedSource,
    },
    /// A file selected for tracking has a name no Gat path can spell.
    #[error("could not represent a discovered path")]
    UnrepresentablePath {
        path: String,
        #[source]
        source: BoxedSource,
    },
    #[error("could not read the repository .gatignore")]
    GatIgnore {
        #[source]
        source: std::io::Error,
    },
    #[error("could not ingest worktree content")]
    Ingest {
        #[source]
        source: Box<SyncError>,
    },
}

impl RepositoryStateError {
    pub(crate) fn open(source: gat_io::StateStoreError) -> Self {
        Self::Open {
            source: Box::new(source.into()),
        }
    }

    pub(crate) fn refresh(source: SyncError) -> Self {
        Self::Refresh {
            source: Box::new(source),
        }
    }

    fn from_open(error: DesiredStateOpenError) -> Self {
        match error {
            DesiredStateOpenError::Open(source) => Self::Open {
                source: Box::new(source.into()),
            },
            DesiredStateOpenError::Refresh(source) => Self::Refresh {
                source: Box::new(source.into()),
            },
        }
    }

    pub(crate) fn read(source: gat_io::StateStoreError) -> Self {
        Self::Read {
            source: Box::new(source.into()),
        }
    }

    fn verify(source: MaterializationPreparationError) -> Self {
        Self::Verify {
            source: Box::new(preparation_failure(source)),
        }
    }

    fn discover(source: gat_io::GitDiscoveryError) -> Self {
        if let gat_io::GitDiscoveryErrorKind::InvalidPath { path } = source.kind() {
            Self::UnrepresentablePath {
                path: path.clone(),
                source: Box::new(source),
            }
        } else {
            Self::Discover {
                source: Box::new(source),
            }
        }
    }

    fn ingest(source: MaterializationPreparationError) -> Self {
        Self::Ingest {
            source: Box::new(preparation_failure(source)),
        }
    }
}

/// Proof that a mutation published a new desired state. `.gitignore` is
/// then behind it until [`DesiredMutation::reconcile_gitignore`] takes this.
#[derive(Debug)]
#[must_use = "`.gitignore` must be reconciled with a published desired state"]
pub struct Publication(());

/// Semantic mutation stages for desired/materialized repository state.
#[derive(Debug, thiserror::Error)]
pub enum RepositoryMutationError {
    #[error("desired state changed during preparation")]
    Stale,
    #[error("could not acquire repository mutation state")]
    Acquire {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not read repository mutation state")]
    Read {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not publish desired repository state")]
    Publish {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not record materialized repository state")]
    RecordMaterialized {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not forget materialized repository state")]
    ForgetMaterialized {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not reconcile the repository .gitignore")]
    ReconcileGitIgnore {
        #[source]
        source: Box<SyncError>,
    },
}

impl RepositoryMutationError {
    /// Whether the mutation had already published its desired state when
    /// it failed, so that what is tracked changed and only bookkeeping is
    /// behind.
    #[must_use]
    pub const fn is_after_publication(&self) -> bool {
        matches!(
            self,
            Self::RecordMaterialized { .. }
                | Self::ForgetMaterialized { .. }
                | Self::ReconcileGitIgnore { .. }
        )
    }

    fn acquire(source: DesiredMutationOpenError) -> Self {
        let source = match source {
            DesiredMutationOpenError::Stale => return Self::Stale,
            DesiredMutationOpenError::Acquire(source) => source.into(),
            DesiredMutationOpenError::Open(source) => source.into(),
            DesiredMutationOpenError::Refresh(source) => source.into(),
        };
        Self::Acquire {
            source: Box::new(source),
        }
    }

    fn read(source: gat_io::StateStoreError) -> Self {
        Self::Read {
            source: Box::new(source.into()),
        }
    }

    fn publish(source: DesiredPublicationError) -> Self {
        let source = publication_failure(source);
        Self::Publish {
            source: Box::new(source),
        }
    }
}

fn publication_failure(source: DesiredPublicationError) -> SyncError {
    match source {
        DesiredPublicationError::State(source) => source.into(),
        DesiredPublicationError::Lock(source) => source.into(),
        DesiredPublicationError::Atomic(source) => source.into(),
    }
}

fn preparation_failure(source: MaterializationPreparationError) -> SyncError {
    match source {
        MaterializationPreparationError::State(source) => source.into(),
        MaterializationPreparationError::Worktree(source) => source.into(),
        MaterializationPreparationError::Cache(source) => source.into(),
    }
}

/// Unlocked desired/materialized preparation bound to one repository and one
/// immutable effective-config snapshot.
pub struct DesiredState<'repo, 'config> {
    repo: &'repo Repository,
    config: &'config Config,
    gatignore: GatIgnore,
    session: DesiredStateSession<'repo>,
}

impl<'repo, 'config> DesiredState<'repo, 'config> {
    pub(crate) fn open(
        repo: &'repo Repository,
        config: &'config Config,
    ) -> Result<Self, RepositoryStateError> {
        let gatignore =
            GatIgnore::load(repo.layout()).map_err(|error| RepositoryStateError::GatIgnore {
                source: error.into_source(),
            })?;
        let session =
            DesiredStateSession::open(repo.layout()).map_err(RepositoryStateError::from_open)?;
        Ok(Self {
            repo,
            config,
            gatignore,
            session,
        })
    }

    /// Create the side-effect-free cache capability shared by every
    /// materialization batch in one add invocation.
    pub fn materialization_session(&self) -> MaterializationSession<'_, 'repo, 'config> {
        MaterializationSession {
            desired: self,
            cache_root: self.repo.resolved_cache_root_from(self.config),
            cache: CacheSession::default(),
        }
    }

    pub fn ingest_strategy(&self) -> IngestStrategy {
        self.config.cache.ingest_strategy()
    }

    pub fn is_gatignored(&self, path: &GatPath) -> bool {
        self.gatignore.is_ignored(path)
    }

    /// Splits candidates into entries whose worktree identity is unchanged and
    /// paths that must be hashed, without consulting the object cache.
    pub fn partition_reusable(
        &self,
        candidates: Vec<AddCandidate>,
    ) -> Result<(Vec<MaterializedEntry>, Vec<GatPath>), RepositoryStateError> {
        self.partition_reusable_with(candidates, None)
    }

    fn partition_reusable_with(
        &self,
        candidates: Vec<AddCandidate>,
        presence: Option<&gat_io::CachePresence>,
    ) -> Result<(Vec<MaterializedEntry>, Vec<GatPath>), RepositoryStateError> {
        let mut unknown = candidates
            .iter()
            .filter(|candidate| candidate.desired == DesiredOid::Unknown)
            .map(|candidate| &candidate.path)
            .peekable();
        let looked_up: HashMap<GatPath, Oid> = if unknown.peek().is_none() {
            HashMap::new()
        } else {
            self.session
                .desired_entries_exact(unknown)
                .map_err(RepositoryStateError::read)?
                .into_iter()
                .map(|entry| (entry.path, entry.oid))
                .collect()
        };
        let candidates = candidates
            .into_iter()
            .map(|candidate| {
                let oid = match candidate.desired {
                    DesiredOid::Known(oid) => Some(oid),
                    DesiredOid::Absent => None,
                    DesiredOid::Unknown => looked_up.get(&candidate.path).copied(),
                };
                (candidate.path, oid)
            })
            .collect();
        let (reused, to_hash) = self
            .session
            .partition_reusable(candidates, presence)
            .map_err(RepositoryStateError::verify)?;
        Ok((reused.into_iter().map(MaterializedEntry).collect(), to_hash))
    }

    /// The files an add of `dir` (or of the root) would track, narrowed to
    /// those `residual` selects. `force` adds past `.gatignore`. `progress`
    /// counts each file as it is found.
    pub fn discover_add_candidates(
        &self,
        dir: Option<&GatPath>,
        residual: Option<&GatGlobPattern>,
        force: bool,
        exclusions: &mut Vec<crate::AddExclusion>,
        progress: &gat_core::progress::ProgressHandle,
    ) -> Result<Vec<AddCandidate>, RepositoryStateError> {
        let gatignore = (!force).then_some(&self.gatignore);
        self.session
            .discover_add_candidates(dir, residual, gatignore, exclusions, progress)
            .map(|candidates| {
                candidates
                    .into_iter()
                    .map(|(path, desired_oid)| AddCandidate {
                        path,
                        desired: desired_oid.map_or(DesiredOid::Absent, DesiredOid::Known),
                    })
                    .collect()
            })
            .map_err(|source: AddCandidateDiscoveryError| match source {
                AddCandidateDiscoveryError::State(source) => RepositoryStateError::read(source),
                AddCandidateDiscoveryError::Git(source) => RepositoryStateError::discover(source),
            })
    }

    /// Whether Git itself tracks `path`.
    pub fn is_git_tracked(&self, path: &GatPath) -> Result<bool, RepositoryStateError> {
        self.session
            .is_git_tracked(path)
            .map_err(RepositoryStateError::discover)
    }

    pub fn into_mutation(self) -> Result<DesiredMutation<'repo, 'config>, RepositoryMutationError> {
        let session = self
            .session
            .into_mutation(self.config.lock.shard_levels())
            .map_err(RepositoryMutationError::acquire)?;
        Ok(DesiredMutation::new(self.repo, self.config, session))
    }
}

/// Add-scoped proof-client ownership.
///
/// Construction only resolves the effective cache location. Proof-database
/// opening remains lazy until the first batch that needs hashing.
pub struct MaterializationSession<'state, 'repo, 'config> {
    desired: &'state DesiredState<'repo, 'config>,
    cache_root: gat_io::CacheRoot,
    cache: CacheSession,
}

impl MaterializationSession<'_, '_, '_> {
    /// Reuse requires both unchanged worktree identity and a present cache object.
    /// Presence checks neither open the proof database nor register byte access.
    pub fn partition_reusable(
        &self,
        candidates: Vec<AddCandidate>,
    ) -> Result<(Vec<MaterializedEntry>, Vec<GatPath>), RepositoryStateError> {
        self.desired
            .partition_reusable_with(candidates, Some(&self.cache_root.presence()))
    }

    pub fn ingest_materialized_entries(
        &mut self,
        files: &[GatPath],
        strategy: IngestStrategy,
        progress: &gat_core::progress::ProgressHandle,
    ) -> Result<Vec<MaterializedEntry>, RepositoryStateError> {
        self.cache
            .ingest_materializations(
                &self.desired.session,
                &self.cache_root,
                files,
                strategy,
                progress,
            )
            .map(|entries| entries.into_iter().map(MaterializedEntry).collect())
            .map_err(RepositoryStateError::ingest)
    }
}

/// One lock-stable desired/materialized mutation bound to exactly one
/// repository.
pub struct DesiredMutation<'repo, 'config> {
    repo: &'repo Repository,
    config: &'config Config,
    session: DesiredMutationSession<'repo>,
}

impl<'repo, 'config> DesiredMutation<'repo, 'config> {
    pub(crate) fn acquire(
        repo: &'repo Repository,
        config: &'config Config,
    ) -> Result<Self, RepositoryMutationError> {
        let session = DesiredMutationSession::acquire(repo.layout(), config.lock.shard_levels())
            .map_err(RepositoryMutationError::acquire)?;
        Ok(Self::new(repo, config, session))
    }

    const fn new(
        repo: &'repo Repository,
        config: &'config Config,
        session: DesiredMutationSession<'repo>,
    ) -> Self {
        Self {
            repo,
            config,
            session,
        }
    }

    pub fn desired_any_subtree(&self, path: &GatPath) -> Result<bool, RepositoryMutationError> {
        self.session
            .desired_any_subtree(path)
            .map_err(RepositoryMutationError::read)
    }

    pub fn publish_upserts(
        &mut self,
        entries: Vec<MaterializedEntry>,
    ) -> Result<Publication, RepositoryMutationError> {
        self.session
            .publish_upserts(entries.into_iter().map(|entry| entry.0).collect())
            .map(Publication)
            .map_err(RepositoryMutationError::publish)
    }

    pub fn record_published_materialized(&mut self) -> Result<(), RepositoryMutationError> {
        self.session
            .record_published_materialized()
            .map_err(|source| RepositoryMutationError::RecordMaterialized {
                source: Box::new(source.into()),
            })
    }

    pub fn prepare_move(
        &mut self,
        src: &GatPath,
        dst: &GatPath,
    ) -> Result<Option<PreparedMove<'_, 'repo>>, RepositoryMutationError> {
        self.session
            .prepare_move(src, dst)
            .map(|plan| plan.map(|plan| PreparedMove { plan }))
            .map_err(RepositoryMutationError::read)
    }

    pub fn resolve_removals<'a>(
        &mut self,
        scopes: impl IntoIterator<Item = DesiredScope<'a>>,
        remove: impl FnMut(&GatPath) -> bool,
    ) -> Result<(), RepositoryMutationError> {
        self.session
            .resolve_removals(scopes, remove)
            .map_err(RepositoryMutationError::read)
    }

    pub fn publish_removals(
        &mut self,
        exact_paths: &[GatPath],
        prefixes: &[GatPath],
    ) -> Result<Publication, RepositoryMutationError> {
        self.session
            .publish_removals(exact_paths, prefixes)
            .map(Publication)
            .map_err(RepositoryMutationError::publish)
    }

    pub fn forget_materialized(
        &mut self,
        paths: &[GatPath],
    ) -> Result<(), RepositoryMutationError> {
        self.session.forget_materialized(paths).map_err(|source| {
            RepositoryMutationError::ForgetMaterialized {
                source: Box::new(source.into()),
            }
        })
    }

    /// Reconcile Gat's managed `.gitignore` block with the desired state
    /// this mutation `published` and record the result, so a following sync
    /// proves it current without reconciling again. `proposed` holds the
    /// rules this mutation suggests for the paths it tracked;
    /// reconciliation keeps those that cover a tracked path.
    pub fn reconcile_gitignore(
        &mut self,
        _published: Publication,
        proposed: &[GitIgnoreRule<'_>],
    ) -> Result<Option<crate::gitignore::GitIgnoreStatus>, RepositoryMutationError> {
        crate::gitignore::reconcile_proven(
            self.repo,
            &mut self.session.gitignore_state(),
            self.config,
            proposed,
        )
        .map_err(|source| RepositoryMutationError::ReconcileGitIgnore {
            source: Box::new(Box::new(source).into()),
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn load_materialized_for_test(
    repo: &Repository,
) -> Result<gat_core::lock::Lock, RepositoryStateError> {
    gat_io::state_load_materialized_for_test(repo.layout()).map_err(RepositoryStateError::read)
}

/// Seeds semantic materialized entries for integration tests and benchmark
/// fixtures while keeping persistence rows and filesystem proofs below I/O.
#[cfg(any(test, feature = "test-support"))]
pub fn record_materialized_for_test(
    repo: &Repository,
    entries: &[Entry],
) -> Result<(), RepositoryMutationError> {
    gat_io::state_record_materialized_for_test(repo.layout(), entries).map_err(|source| {
        RepositoryMutationError::RecordMaterialized {
            source: Box::new(publication_failure(source)),
        }
    })
}

/// A repository-locked move, consumed when its prepared state is published.
pub struct PreparedMove<'session, 'repo> {
    plan: gat_io::PreparedRepositoryMove<'session, 'repo>,
}

impl PreparedMove<'_, '_> {
    pub fn source_paths(&self) -> impl Iterator<Item = &GatPath> {
        self.plan.source_paths()
    }
    #[must_use]
    pub fn collisions(&self) -> &[Entry] {
        self.plan.collisions()
    }
    /// Publish the move: every source path moves below its destination, and
    /// tracked destination collisions are dropped.
    pub fn publish(self) -> Result<Publication, RepositoryMutationError> {
        self.plan
            .publish()
            .map(Publication)
            .map_err(RepositoryMutationError::publish)
    }
}
