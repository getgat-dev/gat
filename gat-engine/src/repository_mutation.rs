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
use gat_core::globs::GatGlobPattern;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_io::GatIgnore;
use gat_io::{
    AddCandidateDiscoveryError, DesiredCandidateScope, DesiredMutationOpenError,
    DesiredMutationSession, DesiredPublicationError, DesiredStateOpenError, DesiredStateSession,
    MaterializationPreparationError, PreparedMaterialization,
};
use std::collections::{BTreeSet, HashMap};

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Below this size, buffered streaming avoids the setup cost of the
/// configured large-file copy/hash strategy.
pub const LARGE_FILE_INGEST_THRESHOLD: u64 = 64 * 1024 * 1024;

/// Git's semantic status for one root-relative path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GitPathStatus {
    pub tracked: bool,
    pub gitignored: bool,
}

impl From<gat_io::GitPathStatus> for GitPathStatus {
    fn from(status: gat_io::GitPathStatus) -> Self {
        Self {
            tracked: status.tracked,
            gitignored: status.gitignored,
        }
    }
}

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

/// Semantic bounds for a command-owned desired-state candidate scan.
#[derive(Clone, Debug)]
pub enum DesiredScope {
    Any,
    Subtree(GatPath),
    Prefix(String),
    Exact(GatPath),
}

impl DesiredScope {
    fn into_io(self) -> DesiredCandidateScope {
        match self {
            Self::Any => DesiredCandidateScope::Any,
            Self::Subtree(path) => DesiredCandidateScope::Subtree(path),
            Self::Prefix(prefix) => DesiredCandidateScope::Prefix(prefix),
            Self::Exact(path) => DesiredCandidateScope::Exact(path),
        }
    }
}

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

    fn discover(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Discover {
            source: Box::new(source),
        }
    }

    fn ingest(source: MaterializationPreparationError) -> Self {
        Self::Ingest {
            source: Box::new(preparation_failure(source)),
        }
    }
}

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
    #[error("could not regenerate repository excludes")]
    RegenerateExcludes {
        #[source]
        source: Box<SyncError>,
    },
}

impl RepositoryMutationError {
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

    pub fn desired_any_exact(&self, path: &GatPath) -> Result<bool, RepositoryStateError> {
        self.session
            .desired_any_exact(path)
            .map_err(RepositoryStateError::read)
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
        self.gatignore.is_ignored(path.as_str())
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
        let unknown: Vec<GatPath> = candidates
            .iter()
            .filter(|candidate| candidate.desired == DesiredOid::Unknown)
            .map(|candidate| candidate.path.clone())
            .collect();
        let looked_up: HashMap<GatPath, Oid> = if unknown.is_empty() {
            HashMap::new()
        } else {
            self.session
                .desired_entries_exact(&unknown)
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

    pub fn discover_add_candidates(
        &self,
        dir: Option<&GatPath>,
        residual: Option<&GatGlobPattern>,
        force: bool,
        exclusions: &mut Vec<crate::AddExclusion>,
    ) -> Result<Vec<AddCandidate>, RepositoryStateError> {
        self.session
            .discover_add_candidates(dir, residual, &self.gatignore, force, exclusions)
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

    pub fn with_git_path_status_lookup<T, E>(
        &self,
        f: impl FnOnce(&mut dyn FnMut(&str) -> Result<GitPathStatus, E>) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<RepositoryStateError>,
    {
        self.session
            .with_git_path_status_lookup(|lookup| {
                let mut adapted = |rel: &str| {
                    lookup(rel)
                        .map(GitPathStatus::from)
                        .map_err(RepositoryStateError::discover)
                        .map_err(E::from)
                };
                f(&mut adapted)
            })
            .map_err(RepositoryStateError::discover)
            .map_err(E::from)?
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
        progress: &gat_core::progress::WorkProgress<'_>,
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
    /// The recorded exclude block and every desired path published since,
    /// observed under mutation authority. `None` when there is no recorded
    /// block or a publication is not known path by path, which forces a full
    /// exclude render.
    exclude_edit: Option<crate::excludes::ExcludeEdit>,
    /// Paths the last removal resolution accepted, while an edit is tracked.
    resolved_removals: Option<BTreeSet<GatPath>>,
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

    fn new(
        repo: &'repo Repository,
        config: &'config Config,
        mut session: DesiredMutationSession<'repo>,
    ) -> Self {
        let exclude_edit = crate::excludes::ExcludeEdit::begin(&session.exclude_state(), config);
        Self {
            repo,
            config,
            session,
            exclude_edit,
            resolved_removals: None,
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
    ) -> Result<(), RepositoryMutationError> {
        let paths: Vec<_> = entries
            .iter()
            .map(|entry| entry.entry().path.clone())
            .collect();
        let published = self
            .session
            .publish_upserts(entries.into_iter().map(|entry| entry.0).collect());
        track_exclude_edit(&mut self.exclude_edit, published.is_ok(), |edit| {
            edit.insert(paths);
        });
        published.map_err(RepositoryMutationError::publish)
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
        let exclude_edit = &mut self.exclude_edit;
        self.session
            .prepare_move(src, dst)
            .map(|plan| {
                plan.map(|plan| PreparedMove {
                    plan,
                    src: src.clone(),
                    dst: dst.clone(),
                    exclude_edit,
                })
            })
            .map_err(RepositoryMutationError::read)
    }

    pub fn resolve_removals(
        &mut self,
        scopes: Vec<DesiredScope>,
        mut remove: impl FnMut(&GatPath) -> bool,
    ) -> Result<(), RepositoryMutationError> {
        let scopes = scopes
            .into_iter()
            .map(DesiredScope::into_io)
            .collect::<Vec<_>>();
        let track = self.exclude_edit.is_some();
        let mut accepted = BTreeSet::new();
        let resolved = self.session.resolve_removals(&scopes, |path| {
            let removed = remove(path);
            if removed && track {
                accepted.insert(path.clone());
            }
            removed
        });
        self.resolved_removals = (resolved.is_ok() && track).then_some(accepted);
        resolved.map_err(RepositoryMutationError::read)
    }

    pub fn publish_removals(
        &mut self,
        exact_paths: &[GatPath],
        prefixes: &[GatPath],
    ) -> Result<(), RepositoryMutationError> {
        let published = self.session.publish_removals(exact_paths, prefixes);
        // Every publication shape removes exactly the resolved paths when
        // they are also the exact paths requested. Otherwise (prefixes, or no
        // resolution) the removed set is not known here; render in full.
        let resolved = self.resolved_removals.take();
        let known = published.is_ok()
            && prefixes.is_empty()
            && resolved.as_ref().is_some_and(|resolved| {
                resolved.len() == exact_paths.len()
                    && exact_paths.iter().all(|path| resolved.contains(path))
            });
        track_exclude_edit(&mut self.exclude_edit, known, |edit| {
            edit.remove(resolved.into_iter().flatten());
        });
        published.map_err(RepositoryMutationError::publish)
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

    /// Bring the managed Git exclusions up to date and record their
    /// generating inputs, so a following sync proves them current without
    /// regenerating them.
    pub fn sync_excludes(
        &mut self,
    ) -> Result<crate::excludes::SyncStatus, RepositoryMutationError> {
        let synced = crate::excludes::sync_proven(
            self.repo,
            &mut self.session.exclude_state(),
            self.config,
            self.exclude_edit.as_ref(),
        );
        // Later publications edit the block now recorded, if one is.
        self.exclude_edit = synced
            .as_ref()
            .ok()
            .and_then(|(_, identity)| *identity)
            .map(crate::excludes::ExcludeEdit::from_baseline);
        synced.map(|(status, _)| status).map_err(|source| {
            RepositoryMutationError::RegenerateExcludes {
                source: Box::new(Box::new(source).into()),
            }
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
    src: GatPath,
    dst: GatPath,
    exclude_edit: &'session mut Option<crate::excludes::ExcludeEdit>,
}

impl PreparedMove<'_, '_> {
    pub fn source_paths(&self) -> impl Iterator<Item = &GatPath> {
        self.plan.source_paths()
    }
    #[must_use]
    pub fn collisions(&self) -> &[Entry] {
        self.plan.collisions()
    }
    /// Publish the move: every source path moves below `dst`, and tracked
    /// destination collisions are dropped.
    pub fn publish(self) -> Result<(), RepositoryMutationError> {
        let moved: Vec<GatPath> = self.plan.source_paths().cloned().collect();
        let collisions: Vec<GatPath> = self
            .plan
            .collisions()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let published = self.plan.publish();
        track_exclude_edit(self.exclude_edit, published.is_ok(), |edit| {
            let destinations: Vec<GatPath> = moved
                .iter()
                .map(|path| path.with_replaced_prefix(&self.src, &self.dst))
                .collect();
            edit.remove(moved.into_iter().chain(collisions));
            edit.insert(destinations);
        });
        published.map_err(RepositoryMutationError::publish)
    }
}

/// Extend the exclude edit after a publication, or forget it (baseline and
/// delta) when the publication failed (it may still have landed) or is not
/// known path by path.
fn track_exclude_edit(
    edit: &mut Option<crate::excludes::ExcludeEdit>,
    known: bool,
    apply: impl FnOnce(&mut crate::excludes::ExcludeEdit),
) {
    match edit {
        Some(edit) if known => apply(edit),
        _ => *edit = None,
    }
}
