//! Operation owner.
//!
//! [`Operation`] owns one command's repository reference, its captured
//! configuration and `gat.lock` generation, and its mutable [`Session`].
//! [`MutationGuard`] is the only way for it to change the working tree.

use super::operation_config::OperationConfig;
use super::session::Session;
use crate::desired_revision::{DesiredRevisionError, StaleDesiredRevisionError};
use crate::repository::{ConfigRevisions, Repository};
use gat_core::lock::CanonicalDesiredIdentity;
use gat_core::progress::{ProgressActivity, ProgressHandle, ProgressReporter};
use gat_io::{LockStore, RepoLock, StateStore};

/// Which `gat.lock` generation an operation acts on.
enum Generation {
    /// None was read yet. The first locked step adopts the live one, if the
    /// configuration read from these documents is still current.
    Unobserved(ConfigRevisions),
    Captured(CanonicalDesiredIdentity),
}

/// One operation's repository reference, captured configuration and desired
/// generation, and mutable session, owned together so that a caller can never
/// combine parts of different generations.
///
/// It has no access to desired rows. Only `DesiredOperation`, which adds the
/// pinned mirror of the same generation, can read them.
pub struct Operation<'repo> {
    repo: &'repo Repository,
    config: OperationConfig,
    generation: Generation,
    session: Session,
}

/// A disjoint borrow of every service a transfer coordinator needs,
/// produced by [`Operation::transfer_services`].
pub(crate) struct TransferServices<'op> {
    pub(crate) worktree: gat_io::WorktreeClient<'op>,
    pub(crate) cache_root: &'op gat_io::CacheRoot,
    pub(crate) policy: &'op super::path_policy::EffectivePathPolicy,
    pub(crate) remotes_catalog: &'op super::remote_catalog::RemoteCatalog,
    pub(crate) remotes: &'op mut super::remote_session::RemoteSession,
    pub(crate) remote_executor: &'op super::remote_executor::RemoteExecutor,
    pub(crate) limits: &'op super::limits::ExecutionLimits,
    pub(crate) cache_session: &'op mut super::cache_session::CacheSession,
}

impl<'op> TransferServices<'op> {
    pub(crate) fn recovery_source(&self) -> gat_io::WorktreeSource {
        self.remote_executor
            .cancellation()
            .recovery_source(self.worktree)
    }

    pub(crate) const fn routing(&self) -> crate::transfer::Routing<'op> {
        crate::transfer::Routing {
            policy: self.policy,
            remotes_catalog: self.remotes_catalog,
        }
    }

    /// Opens remote `id` through the operation's remote session, which
    /// remembers every outcome, a failure included, for later objects.
    /// `progress` returns to `activity` once a connection was checked.
    pub(crate) fn open_remote(
        &mut self,
        id: super::remote_catalog::RemoteId,
        progress: &gat_core::progress::ProgressHandle,
        activity: &gat_core::progress::ProgressActivity,
    ) -> Result<gat_io::RemoteClient, super::remote_session::OpenError> {
        self.remotes
            .open(self.remotes_catalog, id, progress, activity)
    }
}

impl<'repo> Operation<'repo> {
    /// Checks cancellation between phases, never inside a publication sequence.
    pub fn check_cancelled(&self) -> Result<(), crate::RepositoryError> {
        self.repo.check_cancelled()
    }

    /// Shares the invocation cancellation source; callers may cancel from another thread.
    #[cfg(any(test, feature = "test-support"))]
    pub fn transfer_cancellation(&self) -> crate::TransferCancellation {
        self.repo.cancellation.clone()
    }

    pub(crate) const fn new(
        repo: &'repo Repository,
        config: OperationConfig,
        desired: CanonicalDesiredIdentity,
        session: Session,
    ) -> Self {
        Self {
            repo,
            config,
            generation: Generation::Captured(desired),
            session,
        }
    }

    /// Completes an interrupted mount change and captures the configuration,
    /// but leaves `gat.lock` to the first step that changes something. A
    /// command that only reconciles thus observes the lock once. One that
    /// selects from it needs a [`crate::DesiredOperation`].
    ///
    /// # Errors
    /// Fails if the repository lock, mount recovery or configuration fails.
    pub fn acquire(
        repo: &'repo Repository,
        progress: &dyn ProgressReporter,
    ) -> Result<Self, crate::RepoSnapshotError> {
        let (_guard, pinned) = crate::repo_snapshot::lock_and_pin_config(repo, progress)?;
        let config = OperationConfig::compile(repo, pinned.effective)?;
        let session = Session::new(repo, config.config());
        Ok(Self {
            repo,
            config,
            generation: Generation::Unobserved(pinned.revisions),
            session,
        })
    }

    pub const fn repo(&self) -> &'repo Repository {
        self.repo
    }

    /// The `gat.lock` generation this operation acts on, once observed.
    pub(crate) const fn desired_identity(&self) -> Option<CanonicalDesiredIdentity> {
        match self.generation {
            Generation::Unobserved(_) => None,
            Generation::Captured(identity) => Some(identity),
        }
    }

    /// Before the first observation of `gat.lock`, checks that it belongs to
    /// the captured configuration. The caller holds the repository lock.
    fn confirm_configuration(&self) -> Result<(), crate::RepositoryError> {
        if let Generation::Unobserved(revisions) = &self.generation {
            self.repo.mounts().require_settled()?;
            revisions.require_current(self.repo)?;
        }
        Ok(())
    }

    /// This operation's compiled effective path policy (mount ownership and
    /// route resolution).
    pub const fn policy(&self) -> &super::path_policy::EffectivePathPolicy {
        self.config.policy()
    }

    /// This operation's compiled remote catalog.
    pub const fn remotes_catalog(&self) -> &super::remote_catalog::RemoteCatalog {
        self.config.remotes_catalog()
    }

    /// This operation's typed execution-resource bounds.
    pub const fn limits(&self) -> &super::limits::ExecutionLimits {
        &self.session.limits
    }

    /// Splits this operation into disjoint borrows of every service a
    /// transfer coordinator needs, so it can open remotes and dispatch
    /// through the executor while holding the cache session.
    pub(crate) fn transfer_services(&mut self) -> TransferServices<'_> {
        TransferServices {
            worktree: self.repo.worktree_client(),
            cache_root: self.config.cache_root(),
            policy: self.config.policy(),
            remotes_catalog: self.config.remotes_catalog(),
            remotes: &mut self.session.remotes,
            remote_executor: &self.session.remote_executor,
            limits: &self.session.limits,
            cache_session: &mut self.session.cache,
        }
    }

    /// Starts this operation's streaming download pipeline into the shared
    /// cache, which opens a remote only for objects the cache lacks.
    ///
    /// # Errors
    /// Returns an error if the cache lease cannot be acquired.
    pub fn downloader(
        &mut self,
        progress: gat_core::progress::ProgressHandle,
    ) -> Result<crate::Downloader<'_>, crate::SyncError> {
        self.hold_cache()?;
        Ok(crate::Downloader::new(self.transfer_services(), progress))
    }

    /// Validates one already-resolved remote without network I/O.
    /// Validation only borrows the captured configuration.
    ///
    /// ```
    /// use gat_engine::{Operation, RemoteId, RemoteOpenError};
    /// fn validate(operation: &Operation<'_>, id: RemoteId) -> Result<(), RemoteOpenError> {
    ///     operation.validate_remote(id)
    /// }
    /// ```
    pub fn validate_remote(
        &self,
        id: crate::remote_catalog::RemoteId,
    ) -> Result<(), crate::RemoteOpenError> {
        self.repo
            .validate_remote_url(self.config.remotes_catalog().url(id))
    }

    /// The captured effective configuration.
    pub const fn config(&self) -> &gat_core::config::Config {
        self.config.config()
    }

    /// Disjoint borrows for reconciliation, which reads the captured
    /// configuration while using the mutable session.
    pub(crate) const fn split_for_sync(
        &mut self,
    ) -> (&'repo Repository, &OperationConfig, &mut Session) {
        (self.repo, &self.config, &mut self.session)
    }

    /// Applies the configured lock shape, if needed, and adopts the resulting
    /// generation. The same critical section covers the reshape and its
    /// observation, so `Self::mutate` accepts this operation's own reshape
    /// and still rejects every other change.
    ///
    /// Returns the new shard levels when a reshape happened. `on_reshape` runs
    /// only after the mismatch is confirmed and what was captured still holds.
    ///
    /// # Errors
    /// Returns [`DesiredRevisionError`] when the captured generation or
    /// configuration is stale, the operation was cancelled before publication,
    /// or the lock cannot be reshaped or observed.
    pub fn reshape_lock_if_needed(
        &mut self,
        on_reshape: impl FnOnce(),
    ) -> Result<Option<gat_core::lock::LockShardLevels>, DesiredRevisionError> {
        let target = self.config().lock.shard_levels();
        let Some(reshape) = LockStore::begin_repository_reshape(self.repo.layout(), target)? else {
            return Ok(None);
        };
        self.confirm_configuration()?;
        if let Some(captured) = self.desired_identity() {
            self.repo.require_desired_identity(captured)?;
        }
        on_reshape();
        self.check_cancelled()?;
        let completed = reshape.apply()?;
        self.generation = Generation::Captured(self.repo.current_desired_identity()?);
        drop(completed);
        Ok(Some(target))
    }

    /// Keep the cache's objects from being collected until this operation
    /// ends. Every operation that writes the cache must call this before its
    /// first cache access.
    ///
    /// # Errors
    /// Returns an error if the cache lease cannot be acquired.
    pub(crate) fn hold_cache(&mut self) -> Result<(), crate::SyncError> {
        self.session
            .cache
            .hold(self.config.cache_root())
            .map_err(Into::into)
    }

    /// The single mutation gate. Refreshes the desired mirror from the live
    /// lock under the repository lock and compares that one observation with
    /// the captured generation, so the rows a pass reads are exactly the ones
    /// it was allowed to act on. A changed `gat.lock` is rejected before any
    /// working file or materialized state changes. The refreshed mirror stays:
    /// it is derived data.
    ///
    /// Without a captured generation this adopts the live one, once the
    /// configuration is confirmed. Later passes compare with it and need not
    /// check the configuration again.
    ///
    /// Reconciliation can recover objects into the cache, so this holds the
    /// cache first, as the lock order requires.
    pub(crate) fn mutate(
        &mut self,
        progress: Option<&ProgressHandle>,
    ) -> Result<MutationGuard<'_, 'repo>, crate::SyncError> {
        self.check_cancelled()?;
        self.hold_cache()?;
        let phase = |activity| {
            if let Some(progress) = progress {
                progress.set_activity(activity);
            }
            self.check_cancelled()
        };
        let lock = self
            .repo
            .acquire_repository_lock()
            .map_err(DesiredRevisionError::from)?;
        self.confirm_configuration()?;
        phase(ProgressActivity::LoadingMaterializedState)?;
        let mut store = StateStore::open(self.repo.layout())?;
        phase(ProgressActivity::LoadingTrackedState)?;
        let live = store.refresh_desired_state(self.repo.layout())?.identity();
        if self
            .desired_identity()
            .is_some_and(|captured| captured != live)
        {
            return Err(DesiredRevisionError::from(StaleDesiredRevisionError).into());
        }
        self.generation = Generation::Captured(live);
        Ok(MutationGuard {
            operation: self,
            store,
            _lock: lock,
        })
    }
}

/// Proof that this process may change the working tree and materialized state
/// of one [`Operation`]. Only [`Operation::mutate`] can create one.
///
/// It holds the repository lock for one reconciliation pass and must not
/// outlive it. Every writer of `gat.lock` takes the same lock, so nothing can
/// invalidate the refreshed `store` meanwhile. The store closes before the
/// lock is released.
pub(crate) struct MutationGuard<'op, 'repo> {
    pub(crate) operation: &'op mut Operation<'repo>,
    pub(crate) store: StateStore,
    _lock: RepoLock,
}

#[cfg(test)]
mod contract_tests {
    use crate::test_harness::{entry, tracked_repo};
    use crate::{DesiredOperation, Operation, Repository as Repo};
    use gat_core::lock::{Lock, LockShardLevels};
    use gat_io::StateStore;

    fn assert_stale(error: &crate::SyncError) {
        let source = std::error::Error::source(error).unwrap();
        assert!(matches!(
            source.downcast_ref(),
            Some(crate::DesiredRevisionError::Stale(
                crate::StaleDesiredRevisionError
            ))
        ));
    }

    fn operation(repo: &Repo) -> Operation<'_> {
        crate::repo_snapshot::acquire_operation_without_desired_state(
            repo,
            &gat_core::progress::NoopProgress,
        )
        .unwrap()
    }

    #[test]
    fn mutate_succeeds_when_the_desired_revision_is_unchanged() {
        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);

        let guard = operation.mutate(None).unwrap();
        assert!(std::ptr::eq(guard.operation.repo(), &raw const repo));
    }

    #[test]
    fn reshape_updates_the_operations_revision_under_the_same_lock() {
        let (_tmp, repo) = tracked_repo();
        let mut config = repo
            .load_config_scoped(gat_core::config::ConfigScope::Project)
            .unwrap();
        let target = LockShardLevels::new(1).unwrap();
        config.lock.shard_levels = Some(target);
        repo.write_scoped_config_fixture(&config, gat_core::config::ConfigScope::Project)
            .unwrap();
        let mut operation = operation(&repo);
        let before = operation.desired_identity();
        let callback_calls = std::cell::Cell::new(0);

        let reshaped = operation
            .reshape_lock_if_needed(|| callback_calls.set(callback_calls.get() + 1))
            .unwrap();

        assert_eq!(reshaped, Some(target));
        assert_eq!(callback_calls.get(), 1);
        assert_ne!(operation.desired_identity(), before);
        operation.mutate(None).unwrap();

        // The adopted revision already has the configured shape.
        let loads_before = gat_io::lock_test_support::reshape_full_loads();
        assert_eq!(
            operation
                .reshape_lock_if_needed(|| panic!("nothing to reshape"))
                .unwrap(),
            None
        );
        assert_eq!(
            gat_io::lock_test_support::reshape_full_loads(),
            loads_before
        );
    }

    #[test]
    fn cancellation_at_reshape_leaves_the_original_lock_in_place() {
        let (tmp, repo) = tracked_repo();
        let lock = tmp.path().join("gat.lock");
        let before = std::fs::read(&lock).unwrap();
        let mut config = gat_core::config::Config::default();
        config.lock.shard_levels = Some(LockShardLevels::new(1).unwrap());
        repo.write_config_fixture(&config).unwrap();
        let mut operation = unobserved(&repo);

        let error = operation
            .reshape_lock_if_needed(|| repo.cancellation.cancel())
            .unwrap_err();
        assert!(matches!(
            error,
            crate::DesiredRevisionError::Configuration(source)
                if matches!(*source, crate::RepositoryError::Cancelled)
        ));
        assert_eq!(operation.desired_identity(), None);
        assert_eq!(std::fs::read(lock).unwrap(), before);
    }

    #[test]
    fn an_absent_lock_is_not_reshaped() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut config = gat_core::config::Config::default();
        config.lock.shard_levels = Some(LockShardLevels::new(1).unwrap());
        repo.write_config_fixture(&config).unwrap();
        assert_eq!(
            operation(&repo)
                .reshape_lock_if_needed(|| panic!("nothing to reshape"))
                .unwrap(),
            None
        );
        assert!(!tmp.path().join("gat.lock").exists());
    }

    #[test]
    fn reshape_rejects_a_concurrent_change_before_adopting_its_revision() {
        let (tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);
        let captured = operation.desired_identity();
        let replacement = Lock {
            entries: vec![entry("replacement.bin", 2)],
        };
        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &replacement,
            LockShardLevels::new(1).unwrap(),
        )
        .unwrap();

        assert!(matches!(
            operation.reshape_lock_if_needed(|| panic!("must not start a stale reshape")),
            Err(crate::DesiredRevisionError::Stale(_))
        ));
        assert_eq!(operation.desired_identity(), captured);
        assert!(tmp.path().join("gat.lock").is_dir());
        assert_eq!(
            gat_io::LockStore::load_repository(repo.layout()).unwrap(),
            replacement
        );
    }

    #[test]
    fn matching_shape_skips_callback_lock_and_full_load() {
        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);
        let callback_calls = std::cell::Cell::new(0);
        let loads_before = gat_io::lock_test_support::reshape_full_loads();
        let (attempted_tx, attempted_rx) = std::sync::mpsc::channel();

        let reshaped = gat_io::atomic_test_support::with_acquire_attempt_hook(
            std::thread::current().id(),
            attempted_tx,
            || operation.reshape_lock_if_needed(|| callback_calls.set(callback_calls.get() + 1)),
        )
        .unwrap();

        assert_eq!(reshaped, None);
        assert_eq!(callback_calls.get(), 0);
        assert!(attempted_rx.try_recv().is_err());
        assert_eq!(
            gat_io::lock_test_support::reshape_full_loads(),
            loads_before
        );
    }

    fn unobserved(repo: &Repo) -> Operation<'_> {
        Operation::acquire(repo, &gat_core::progress::NoopProgress).unwrap()
    }

    #[test]
    fn the_first_locked_step_adopts_the_live_lock_and_later_ones_hold_to_it() {
        for reshape in [false, true] {
            let (_tmp, repo) = tracked_repo();
            let mut config = gat_core::config::Config::default();
            config.lock.shard_levels = Some(LockShardLevels::new(u8::from(reshape)).unwrap());
            repo.write_config_fixture(&config).unwrap();
            let mut operation = unobserved(&repo);
            let edited = Lock {
                entries: vec![entry("a.bin", 1), entry("later.bin", 2)],
            };
            gat_io::lock_test_support::write_lock_externally(
                repo.layout(),
                &edited,
                LockShardLevels::FLAT,
            )
            .unwrap();

            let reshaped = operation.reshape_lock_if_needed(|| {}).unwrap();
            assert_eq!(reshaped.is_some(), reshape);
            let guard = operation.mutate(None).unwrap();
            assert_eq!(guard.store.load_desired_as_lock().unwrap(), edited);
            drop(guard);

            repo.publish_lock_fixture(&Lock::default()).unwrap();
            assert_stale(&operation.mutate(None).map(drop).unwrap_err());
        }
    }

    #[test]
    fn the_first_locked_step_rejects_a_configuration_that_may_not_match_the_lock() {
        type Change = fn(&Repo, &std::path::Path);
        let edit: Change = |repo, _| {
            let mut config = repo
                .load_config_scoped(gat_core::config::ConfigScope::Project)
                .unwrap();
            config.sync.trust_state = Some(true);
            repo.write_config_fixture(&config).unwrap();
        };
        // The journal alone marks a mount change as unfinished.
        let mount: Change = |_, root| {
            std::fs::write(root.join(".gat/mount-transaction.json"), "{}").unwrap();
        };
        for (change, expected) in [
            (
                edit,
                crate::SyncMutationAuthorityFailureKind::ConfigurationChanged(
                    gat_core::config::ConfigScope::Project,
                ),
            ),
            (mount, crate::SyncMutationAuthorityFailureKind::MountPending),
        ] {
            let (tmp, repo) = tracked_repo();
            let mut config = gat_core::config::Config::default();
            config.lock.shard_levels = Some(LockShardLevels::new(1).unwrap());
            repo.write_config_fixture(&config).unwrap();
            let mut operation = unobserved(&repo);
            change(&repo, tmp.path());

            assert!(matches!(
                operation.reshape_lock_if_needed(|| panic!("must not start")),
                Err(crate::DesiredRevisionError::Configuration(_))
            ));
            let error = operation.mutate(None).map(drop).unwrap_err();
            assert_eq!(
                error.kind(),
                &crate::SyncErrorKind::MutationAuthority(expected)
            );
            assert!(tmp.path().join("gat.lock").is_file());
        }
    }

    #[test]
    fn mutate_rejects_a_stale_desired_revision() {
        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);

        repo.publish_lock_fixture(&Lock {
            entries: vec![entry("a.bin", 1), entry("b.bin", 2)],
        })
        .unwrap();

        let error = operation.mutate(None).map(|_| ()).unwrap_err();
        assert_stale(&error);
    }

    #[test]
    fn mutate_after_a_long_remote_phase_with_concurrent_wal_churn_still_rejects_stale_state() {
        let (tmp, repo) = tracked_repo();
        let desired_operation =
            DesiredOperation::acquire(&repo, &gat_core::progress::NoopProgress).unwrap();
        let database_path = tmp.path().join(".gat/state/state.sqlite3");
        let wal_path = database_path.with_file_name(format!(
            "{}-wal",
            database_path.file_name().unwrap().to_string_lossy()
        ));
        let mut lock = Lock {
            entries: vec![entry("a.bin", 1)],
        };

        for index in 0..8u8 {
            let added = entry(&format!("noise-{index}.bin"), index + 2);
            lock.entries.push(added.clone());
            lock.entries
                .sort_by(|left, right| left.path.cmp(&right.path));
            repo.publish_lock_fixture(&lock).unwrap();

            let mut writer = StateStore::open(repo.layout()).unwrap();
            writer
                .upsert_desired_for_test(&[added], LockShardLevels::FLAT)
                .unwrap();
            writer.set_busy_timeout_ms_for_test(0).unwrap();
            writer.checkpoint_and_truncate_wal().unwrap_err();
            assert!(
                std::fs::metadata(&wal_path).map_or(0, |meta| meta.len()) > 0,
                "round {index}: the live desired operation must retain its WAL pin"
            );
        }

        let mut operation = desired_operation.finish_selection();
        let writer = StateStore::open(repo.layout()).unwrap();
        writer.checkpoint_and_truncate_wal().unwrap();
        assert_eq!(
            std::fs::metadata(&wal_path).map_or(0, |meta| meta.len()),
            0,
            "finish_selection must immediately release the desired WAL pin"
        );

        let error = operation.mutate(None).map(|_| ()).unwrap_err();
        assert_stale(&error);
    }

    #[test]
    fn mutate_lock_blocks_a_concurrent_desired_state_write_until_the_guard_is_dropped() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;

        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);
        let guard_released = Arc::new(AtomicBool::new(false));
        let writer_observed_release = Arc::new(AtomicBool::new(false));
        let layout = repo.layout().clone();
        let (start_tx, start_rx) = mpsc::channel::<()>();
        let (attempted_tx, attempted_rx) = mpsc::channel();
        let writer = {
            let guard_released = Arc::clone(&guard_released);
            let writer_observed_release = Arc::clone(&writer_observed_release);
            std::thread::spawn(move || {
                start_rx.recv().unwrap();
                let _lock = gat_io::RepoLock::acquire_repository(&layout).unwrap();
                gat_io::lock_test_support::write_lock_externally(
                    &layout,
                    &Lock {
                        entries: vec![entry("a.bin", 1), entry("concurrent.bin", 2)],
                    },
                    LockShardLevels::FLAT,
                )
                .unwrap();
                writer_observed_release
                    .store(guard_released.load(Ordering::SeqCst), Ordering::SeqCst);
            })
        };

        let guard = operation.mutate(None).unwrap();
        gat_io::atomic_test_support::with_acquire_attempt_hook(
            writer.thread().id(),
            attempted_tx,
            || {
                start_tx.send(()).unwrap();
                attempted_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("writer must attempt to acquire the repository lock");
                guard_released.store(true, Ordering::SeqCst);
                drop(guard);
            },
        );

        writer.join().unwrap();
        assert!(
            writer_observed_release.load(Ordering::SeqCst),
            "the mutation guard must hold RepoLock until it is dropped"
        );
    }

    #[test]
    fn a_long_mutation_does_not_block_another_repository_of_the_same_user() {
        let home = tempfile::tempdir().unwrap();
        let (busy, other) = (tracked_repo().0, tracked_repo().0);
        let busy = crate::test_harness::repository_with_home(busy.path(), home.path());
        let mut operation = operation(&busy);
        let _guard = operation.mutate(None).unwrap();

        // Lock ownership is per thread, so another one stands in for the
        // process working in the other repository.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let repo = crate::test_harness::repository_with_home(other.path(), home.path());
                repo.compare_current(&gat_core::progress::NoopProgress)
                    .unwrap();
                let mut operation =
                    DesiredOperation::acquire(&repo, &gat_core::progress::NoopProgress)
                        .unwrap()
                        .finish_selection();
                crate::workspace::sync::sync_from_snapshot(
                    &mut operation,
                    &crate::SyncOptions::default(),
                    None,
                )
                .unwrap();
            });
        });
        assert!(!home.path().join(".gat").exists());
    }

    #[test]
    fn mutate_succeeds_despite_concurrent_config_edits() {
        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);

        let mut project = repo
            .load_config_scoped(gat_core::config::ConfigScope::Project)
            .unwrap();
        project.sync.trust_state = Some(true);
        repo.write_scoped_config_fixture(&project, gat_core::config::ConfigScope::Project)
            .unwrap();

        let mut local = repo
            .load_config_scoped(gat_core::config::ConfigScope::Local)
            .unwrap();
        local.cache.materialization_strategy =
            Some(gat_core::config::MaterializationStrategy::from_values(&["copy"]).unwrap());
        repo.write_scoped_config_fixture(&local, gat_core::config::ConfigScope::Local)
            .unwrap();

        operation.mutate(None).unwrap();
    }

    /// The pass must act on the rows of the captured generation even if a
    /// writer ignores the repository lock and the mirror is already current.
    #[test]
    fn mutate_rejects_a_lock_rewrite_that_bypassed_the_repository_lock() {
        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);
        let _lock = repo.acquire_repository_lock().unwrap();

        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &Lock {
                entries: vec![entry("a.bin", 1), entry("external-bypass.bin", 2)],
            },
            LockShardLevels::FLAT,
        )
        .unwrap();
        let mut store = StateStore::open(repo.layout()).unwrap();
        let refreshed = crate::test_support::refresh_desired_index(&repo, &mut store).unwrap();
        assert_ne!(Some(refreshed.identity()), operation.desired_identity());

        let error = operation.mutate(None).map(drop).unwrap_err();
        assert_stale(&error);
        assert_eq!(
            std::error::Error::source(&error).unwrap().to_string(),
            "desired state (gat.lock) changed during this operation; \
             re-run the command to observe the current state before mutating anything"
        );
    }

    #[test]
    fn a_pass_observes_the_desired_state_once() {
        let (tmp, repo) = tracked_repo();
        // Without a ledger the shard has to be read, so a second observation
        // would read it again.
        let mut operation = operation(&repo);
        std::fs::remove_dir_all(tmp.path().join(".gat/state")).unwrap();
        let access =
            crate::test_harness::observe_lock_shard_content_access(&tmp.path().join("gat.lock"));
        crate::test_support::reset_canonical_observations();

        let guard = operation.mutate(None).unwrap();

        assert_eq!(access.count(), 1);
        assert_eq!(crate::test_support::canonical_observations(), 0);
        assert_eq!(guard.store.load_desired_as_lock().unwrap().entries.len(), 1);
    }

    #[test]
    fn mutate_revalidation_fails_closed_on_a_shard_rewritten_mid_read() {
        let (tmp, repo) = tracked_repo();
        let mut store = StateStore::open(repo.layout()).unwrap();
        crate::test_support::refresh_desired_index(&repo, &mut store).unwrap();
        let mut operation = operation(&repo);
        let target = tmp.path().join("gat.lock");

        let mut touched = std::fs::read(&target).unwrap();
        touched.push(b'\n');
        std::fs::write(&target, &touched).unwrap();

        let _race_guard = gat_io::lock_race_test_hooks::install(target.clone(), move |path| {
            if path == target {
                std::fs::write(path, b"rewritten-mid-read-different-length-payload").unwrap();
            }
        });

        let error = operation.mutate(None).map(|_| ()).unwrap_err();
        let retained_changed_during_observation =
            std::iter::successors(Some(&error as &dyn std::error::Error), |source| {
                source.source()
            })
            .any(|source| source.to_string().contains("changed while being observed"));
        assert!(
            retained_changed_during_observation,
            "mid-read rewrites must fail closed and retain their physical source: {error:?}"
        );
    }
}
