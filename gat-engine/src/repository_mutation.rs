//! Repository-bound add/remove/move state workflows.
//!
//! Commands retain selector, ownership, progress, and rollback policy. This
//! service owns refreshed desired/materialized state and delegates all
//! publication-shape, repository-lock, shard, receipt, proof, and `SQLite`
//! decisions to `gat-io`.

use crate::SyncError;
use crate::cache_session::CacheSession;
use crate::repository::{Confirmed, PinnedConfig, Repository};
use gat_core::config::{Config, IngestStrategy};
use gat_core::git_ignore::GitIgnoreRule;
use gat_core::globs::GatGlobPattern;
use gat_core::lexical_path::GatPath;
use gat_core::lock::{Entry, LockDomainError, LockEntry};
use gat_core::selection::DesiredScope;
use gat_io::GatIgnore;
use gat_io::{
    DesiredMutationOpenError, DesiredMutationSession, DesiredPublicationError,
    DesiredStateOpenError, DesiredStateSession, MaterializationPreparationError,
    PreparedMaterialization, WorktreeMutationError,
};
use std::cell::OnceCell;
use std::sync::OnceLock;

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Below this size, buffered streaming avoids the setup cost of the
/// configured large-file copy/hash strategy.
pub const LARGE_FILE_INGEST_THRESHOLD: u64 = 64 * 1024 * 1024;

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
    #[error("repository operation cancelled")]
    Cancelled,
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

    pub(crate) fn from_open(error: DesiredStateOpenError) -> Self {
        match error {
            DesiredStateOpenError::Open(source) => Self::open(source),
            DesiredStateOpenError::Refresh(source) => Self::refresh(source.into()),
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

    fn ingest(source: MaterializationPreparationError) -> Self {
        Self::Ingest {
            source: Box::new(preparation_failure(source)),
        }
    }
}

impl From<gat_io::GitDiscoveryError> for RepositoryStateError {
    fn from(source: gat_io::GitDiscoveryError) -> Self {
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
}

/// Proof that a mutation published a new desired state. `.gitignore` is
/// then behind it until [`DesiredMutation::reconcile_gitignore`] takes this.
#[derive(Debug)]
#[must_use = "`.gitignore` must be reconciled with a published desired state"]
pub struct Publication(());

/// Semantic mutation stages for desired/materialized repository state.
#[derive(Debug, thiserror::Error)]
pub enum RepositoryMutationError {
    #[error("repository state changed during preparation")]
    Stale,
    #[error("the update would track a file as a directory")]
    DirectoryConflict {
        ancestor: String,
        descendant: String,
    },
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
    #[error("could not check worktree files for local edits")]
    CheckEdits {
        #[source]
        source: Box<SyncError>,
    },
    #[error("could not publish desired repository state")]
    Publish {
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
        matches!(self, Self::ReconcileGitIgnore { .. })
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
        let source = match source {
            DesiredPublicationError::Lock(gat_io::LockError::Domain(
                LockDomainError::DirectoryPrefixConflict {
                    ancestor,
                    descendant,
                },
            )) => {
                return Self::DirectoryConflict {
                    ancestor,
                    descendant,
                };
            }
            DesiredPublicationError::State(source) => source.into(),
            DesiredPublicationError::Lock(source) => source.into(),
            DesiredPublicationError::Atomic(source) => source.into(),
        };
        Self::Publish {
            source: Box::new(source),
        }
    }
}

fn preparation_failure(source: MaterializationPreparationError) -> SyncError {
    match source {
        MaterializationPreparationError::State(source) => source.into(),
        MaterializationPreparationError::Worktree(source)
        | MaterializationPreparationError::Ingest(source) => source.into(),
    }
}

/// What `gat add` prepares without the repository lock: discovery, hashing and
/// caching against one pinned desired state and configuration.
pub struct AddPreparation<'repo, 'config> {
    repo: &'repo Repository,
    config: &'config PinnedConfig,
    cache_root: gat_io::CacheRoot,
    gatignore: GatIgnore,
    session: DesiredStateSession<'repo>,
    /// Taken by the first materialization and held through publication, so a
    /// collection cannot delete an object before `gat.lock` references it.
    lease: OnceCell<gat_io::CacheLease>,
}

impl<'repo, 'config> AddPreparation<'repo, 'config> {
    pub(crate) fn open(
        repo: &'repo Repository,
        config: &'config PinnedConfig,
        force: bool,
    ) -> Result<Self, RepositoryStateError> {
        let gatignore = if force {
            GatIgnore::default()
        } else {
            GatIgnore::load(repo.layout()).map_err(|error| RepositoryStateError::GatIgnore {
                source: error.into_source(),
            })?
        };
        let session =
            DesiredStateSession::open(repo.layout()).map_err(RepositoryStateError::from_open)?;
        Ok(Self {
            repo,
            config,
            cache_root: repo.resolved_cache_root_from(&config.effective),
            gatignore,
            session,
            lease: OnceCell::new(),
        })
    }

    /// Share a lazy proof client across all batches of this add.
    pub fn materialization_session(&self) -> MaterializationSession<'_, 'repo, 'config> {
        MaterializationSession {
            desired: self,
            cache: CacheSession::default(),
            used_strategy: OnceLock::new(),
        }
    }

    pub fn is_gatignored(&self, path: &GatPath) -> bool {
        self.gatignore.is_ignored(path)
    }

    pub fn inspect_add_path(
        &self,
        path: &GatPath,
    ) -> Result<crate::EntryKind, crate::WorktreePathError> {
        self.session.inspect_add_path(&self.cache_root, path)
    }

    /// Visit selected files in order so preparation can run between subtrees.
    ///
    /// # Errors
    ///
    /// Returns discovery or visitor errors, and
    /// [`RepositoryStateError::Cancelled`] at the first file reached after
    /// the invocation is cancelled.
    pub fn visit_add_candidates(
        &self,
        dir: Option<&GatPath>,
        residual: Option<&GatGlobPattern>,
        exclusions: &mut Vec<crate::AddExclusion>,
        mut visit: impl FnMut(GatPath) -> Result<(), RepositoryStateError>,
    ) -> Result<(), RepositoryStateError> {
        self.session.visit_add_candidates(
            dir,
            residual,
            &self.gatignore,
            &self.cache_root,
            exclusions,
            |path| {
                if self.repo.cancellation.is_cancelled() {
                    return Err(RepositoryStateError::Cancelled);
                }
                visit(path)
            },
        )
    }

    /// Whether Git itself tracks `path`.
    pub fn is_git_tracked(&self, path: &GatPath) -> Result<bool, RepositoryStateError> {
        Ok(self.session.is_git_tracked(path)?)
    }

    /// Recheck both ownership and desired state after unlocked preparation.
    /// An empty mount can reserve a target without changing any lock rows.
    /// Keep repository authority until publication and reconciliation finish.
    ///
    /// # Errors
    ///
    /// Returns [`RepositoryMutationError::Stale`] if the captured state has
    /// changed, or propagates acquisition, recovery and callback failures.
    pub fn with_mutation<T, E>(
        self,
        publish: impl FnOnce(&Confirmed, &mut DesiredMutation<'repo, 'config>) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<crate::RepoSnapshotError> + From<RepositoryMutationError>,
    {
        let _guard = crate::repo_snapshot::lock_after_recovery(
            self.repo,
            &gat_core::progress::NoopProgress,
        )?;
        let confirmed = self.config.confirm::<E>(self.repo)?;
        let _lease = self.lease;
        let config = &self.config.effective;
        let session = self
            .session
            .into_mutation(config.lock.shard_levels())
            .map_err(RepositoryMutationError::acquire)?;
        publish(
            &confirmed,
            &mut DesiredMutation::new(self.repo, config, session),
        )
    }
}

/// Add-scoped proof-client ownership.
///
/// The proof database stays closed until a batch needs hashing.
pub struct MaterializationSession<'state, 'repo, 'config> {
    desired: &'state AddPreparation<'repo, 'config>,
    cache: CacheSession,
    used_strategy: OnceLock<IngestStrategy>,
}

impl MaterializationSession<'_, '_, '_> {
    /// Staging can use the configured strategy even when the resulting
    /// digest allows us to discard the staged file and reuse the object.
    #[must_use]
    pub fn used_strategy(&self) -> Option<IngestStrategy> {
        self.used_strategy.get().copied()
    }

    /// Prepare a window in input order, leaving out the files whose record
    /// is already complete. Each file contributes exactly once to the same
    /// counter, whether reused or newly ingested.
    ///
    /// # Errors
    ///
    /// Returns the first failure in input order, or
    /// [`RepositoryStateError::Cancelled`] once the invocation is cancelled.
    /// Objects already cached stay there.
    pub fn prepare(
        &mut self,
        files: Vec<GatPath>,
        progress: &gat_core::progress::ProgressHandle,
    ) -> Result<Vec<MaterializedEntry>, RepositoryStateError> {
        if self.desired.lease.get().is_none() {
            let lease =
                self.desired
                    .cache_root
                    .lease()
                    .map_err(|source| RepositoryStateError::Ingest {
                        source: Box::new(source.into()),
                    })?;
            let _ = self.desired.lease.set(lease);
        }
        let strategy = self.desired.config.effective.cache.ingest_strategy();
        self.cache
            .prepare_materializations(
                &self.desired.session,
                &self.desired.cache_root,
                files,
                |size| {
                    (size > LARGE_FILE_INGEST_THRESHOLD)
                        .then(|| *self.used_strategy.get_or_init(|| strategy))
                },
                &|| self.desired.repo.cancellation.is_cancelled(),
                progress,
            )
            .map(|entries| entries.into_iter().map(MaterializedEntry).collect())
            .map_err(|error| match error {
                MaterializationPreparationError::Worktree(WorktreeMutationError::Cancelled)
                | MaterializationPreparationError::Ingest(WorktreeMutationError::Cancelled) => {
                    RepositoryStateError::Cancelled
                }
                MaterializationPreparationError::Ingest(_) => RepositoryStateError::ingest(error),
                _ => RepositoryStateError::verify(error),
            })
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
        _confirmed: &Confirmed,
        entries: Vec<MaterializedEntry>,
    ) -> Result<Publication, RepositoryMutationError> {
        self.session
            .publish_upserts(entries.into_iter().map(|entry| entry.0).collect())
            .map(Publication)
            .map_err(RepositoryMutationError::publish)
    }

    pub fn prepare_move(
        &mut self,
        src: &GatPath,
        dst: &GatPath,
    ) -> Result<Option<PreparedMove<'_, 'repo>>, RepositoryMutationError> {
        self.session
            .prepare_move(src, dst)
            .map(|plan| plan.map(|plan| PreparedMove { plan }))
            .map_err(|error| match error {
                DesiredPublicationError::State(source) => RepositoryMutationError::read(source),
                error => RepositoryMutationError::publish(error),
            })
    }

    /// Visit the desired rows in any of `scopes`, once each in path order.
    pub fn visit_desired<'a>(
        &self,
        scopes: impl IntoIterator<Item = DesiredScope<'a>>,
        visit: impl FnMut(LockEntry<'_>),
    ) -> Result<(), RepositoryMutationError> {
        self.session
            .visit_desired(scopes, visit)
            .map_err(RepositoryMutationError::read)
    }

    /// Check whether the files of tracked `paths` can be deleted without losing
    /// local edits, by the same comparison that sync uses.
    ///
    /// # Errors
    ///
    /// Fails if a file or its recorded state cannot be read.
    pub fn check_removals(
        &self,
        paths: &[GatPath],
    ) -> Result<gat_io::RemovalCheck, RepositoryMutationError> {
        self.session
            .check_removals(&self.cache_client(), &self.repo.recovery_source(), paths)
            .map_err(|source| RepositoryMutationError::CheckEdits {
                source: Box::new(source.into()),
            })
    }

    /// Deletes working files and the directories this empties. A file that is
    /// already gone, or replaced by a directory, is skipped.
    ///
    /// # Errors
    ///
    /// Every removal is attempted before the first failure in input order is
    /// returned; a failure skips pruning and may leave some files removed.
    pub fn delete_files(
        &self,
        _confirmed: &Confirmed,
        files: &[gat_io::FileRemoval],
        progress: &gat_core::progress::ProgressHandle,
    ) -> Result<(), crate::WorktreeRemoveError> {
        self.repo
            .worktree_client()
            .remove_and_prune(&self.cache_client(), files, progress)
    }

    /// Working files need the cache's location, but none of its objects.
    fn cache_client(&self) -> gat_io::CacheClient {
        self.repo
            .resolved_cache_root_from(self.config)
            .open_client()
    }

    /// Stop tracking the exact paths and everything at or below each prefix.
    pub fn publish_removals(
        &mut self,
        _confirmed: &Confirmed,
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
        _confirmed: &Confirmed,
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
            source: Box::new(source.into()),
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
    gat_io::state_record_materialized_for_test(repo.layout(), entries)
        .map_err(RepositoryMutationError::publish)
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
    pub fn publish(self, _confirmed: &Confirmed) -> Result<Publication, RepositoryMutationError> {
        self.plan
            .publish()
            .map(Publication)
            .map_err(RepositoryMutationError::publish)
    }
}
