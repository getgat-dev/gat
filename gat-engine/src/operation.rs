//! Operation owner.
//!
//! [`Operation`] is the single owner of one command's `&Repository`, its
//! immutable [`Snapshot`], and its mutable [`Session`]. It bundles the state
//! captured for one repository generation and performs no I/O during
//! construction.

use super::session::Session;
use super::snapshot::Snapshot;
use crate::repository::Repository;

/// One operation's repository reference, immutable snapshot, and mutable
/// execution session, owned together so a caller can never mix a snapshot
/// captured for one repository generation with a session (or `&Repository`) from
/// another.
///
/// # Structural guarantee: no desired-row access
///
/// `Operation` has no `desired`/`desired_view` field or method anywhere in
/// this module -- only the higher-level `DesiredOperation`,
/// which wraps an `Operation` plus an explicit desired-state mirror, exposes
/// desired-row reads. A desired-free command (`sync`, dry-run planning,
/// repair) therefore cannot reach desired rows by construction: there is no
/// method to call, not merely a runtime check that would reject one.
pub struct Operation<'repo> {
    repo: &'repo Repository,
    snapshot: Snapshot,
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

    /// Checks a resolved remote against this operation's catalog and path
    /// policy without network I/O.
    pub(crate) fn validate_remote(
        &self,
        remote: &super::path_policy::ResolvedRemote,
    ) -> Result<(), crate::RemoteIdentityError> {
        self.remotes_catalog
            .validate_id(remote.id())
            .and_then(|()| self.policy.validate_remote(remote))
    }

    /// Opens remote `id` through the operation's remote session, which
    /// remembers every outcome, a failure included, for later objects.
    pub(crate) fn open_remote(
        &mut self,
        id: super::remote_catalog::RemoteId,
        progress: &gat_core::progress::ProgressHandle,
    ) -> Result<gat_io::RemoteClient, super::remote_session::OpenError> {
        self.remotes.open(self.remotes_catalog, id, progress)
    }
}

impl<'repo> Operation<'repo> {
    /// Checks cancellation between phases, never inside a publication sequence.
    pub fn check_cancelled(&self) -> Result<(), crate::RepositoryError> {
        self.repo.check_cancelled()
    }

    /// Shares the invocation cancellation source; callers may cancel from another thread.
    pub fn transfer_cancellation(&self) -> crate::TransferCancellation {
        self.session.transfer_cancellation()
    }
    /// Bundles an already-captured `snapshot` and `session`; performs no I/O.
    pub(crate) const fn new(repo: &'repo Repository, snapshot: Snapshot, session: Session) -> Self {
        Self {
            repo,
            snapshot,
            session,
        }
    }

    pub const fn repo(&self) -> &'repo Repository {
        self.repo
    }

    /// This operation's captured [`crate::repository_state::DesiredRevision`].
    pub(crate) const fn desired_revision(&self) -> &crate::repository_state::DesiredRevision {
        self.snapshot.desired_revision()
    }

    /// This operation's compiled effective path policy (mount ownership and
    /// route resolution).
    pub const fn policy(&self) -> &super::path_policy::EffectivePathPolicy {
        self.snapshot.policy()
    }

    /// This operation's compiled remote catalog.
    pub const fn remotes_catalog(&self) -> &super::remote_catalog::RemoteCatalog {
        self.snapshot.remotes_catalog()
    }

    /// This operation's typed execution-resource bounds.
    pub const fn limits(&self) -> &super::limits::ExecutionLimits {
        self.session.limits()
    }

    /// Splits this operation into disjoint borrows of every service a
    /// transfer coordinator needs, so it can open remotes and dispatch
    /// through the executor while holding the cache session.
    pub(crate) fn transfer_services(&mut self) -> TransferServices<'_> {
        let (remotes, remote_executor, limits, cache_session) = self.session.split_mut();
        TransferServices {
            worktree: self.repo.worktree_client(),
            cache_root: self.snapshot.cache_root(),
            policy: self.snapshot.policy(),
            remotes_catalog: self.snapshot.remotes_catalog(),
            remotes,
            remote_executor,
            limits,
            cache_session,
        }
    }

    /// Starts this operation's streaming publication pipeline.
    pub fn publisher(
        &mut self,
        progress: gat_core::progress::ProgressHandle,
    ) -> crate::Publisher<'_> {
        crate::Publisher::new(self.transfer_services(), progress)
    }

    /// Starts this operation's streaming remote-presence check.
    pub fn presence_check(
        &mut self,
        progress: gat_core::progress::ProgressHandle,
    ) -> crate::PresenceCheck<'_> {
        crate::PresenceCheck::new(self.transfer_services(), progress)
    }

    /// Starts this operation's streaming download pipeline into the shared
    /// cache, which opens a remote only for objects the cache lacks.
    pub fn downloader(
        &mut self,
        progress: gat_core::progress::ProgressHandle,
    ) -> crate::Downloader<'_> {
        crate::Downloader::new(self.transfer_services(), progress)
    }

    /// Validates one already-resolved remote without network I/O.
    /// Validation only borrows the captured configuration.
    ///
    /// ```
    /// use gat_engine::{Operation, RemoteId, RemoteSessionError};
    /// fn validate(operation: &Operation<'_>, id: RemoteId) -> Result<(), RemoteSessionError> {
    ///     operation.validate_remote(id)
    /// }
    /// ```
    pub fn validate_remote(
        &self,
        id: crate::remote_catalog::RemoteId,
    ) -> Result<(), crate::remote_session::RemoteSessionError> {
        crate::remote_session::RemoteSession::validate(
            self.snapshot.remotes_catalog(),
            id,
            &self.repo.inputs.templates(),
        )
    }

    /// This operation's loaded effective [`gat_core::config::Config`].
    pub const fn config(&self) -> &gat_core::config::Config {
        self.snapshot.config()
    }

    /// Splits this operation into disjoint snapshot and session borrows for
    /// reconciliation, which reads captured configuration while using the
    /// mutable session.
    pub(crate) const fn split_for_sync(&mut self) -> (&'repo Repository, &Snapshot, &mut Session) {
        (self.repo, &self.snapshot, &mut self.session)
    }

    /// Applies the configured lock shape, if needed, and adopts the
    /// resulting desired revision so this operation's own reshape is not
    /// later rejected by `Self::mutate` as a concurrent change.
    ///
    /// # Errors
    /// Returns [`crate::repository_state::DesiredRevisionError`] when the
    /// captured revision is stale or the reshape or revision observation fails.
    pub fn reshape_lock_if_needed(
        &mut self,
        on_reshape: impl FnOnce(),
    ) -> Result<
        Option<gat_core::lock::LockShardLevels>,
        crate::repository_state::DesiredRevisionError,
    > {
        let reshaped = crate::repository_state::reshape_and_capture_revision(
            self.repo,
            self.snapshot.config(),
            self.desired_revision(),
            on_reshape,
        )?;
        if let Some((levels, desired_revision)) = reshaped {
            self.snapshot.replace_desired_revision(desired_revision);
            Ok(Some(levels))
        } else {
            Ok(None)
        }
    }

    /// The single mutation gate: acquires [`gat_io::RepoLock`], revalidates
    /// this operation's captured [`crate::repository_state::DesiredRevision`]
    /// against the current canonical desired state, and only then returns a
    /// [`super::mutation::MutationGuard`] borrowing this operation. A
    /// concurrent `gat.lock` change since capture is rejected before any
    /// worktree or materialized-state mutation. Engine reconciliation is the
    /// sole caller; command orchestration cannot acquire the guard.
    pub(crate) fn mutate(
        &mut self,
    ) -> std::result::Result<
        super::mutation::MutationGuard<'_, 'repo>,
        crate::repository_state::DesiredRevisionError,
    > {
        let access = self
            .repo
            .acquire_mutation_access(self.snapshot.desired_revision())?;
        Ok(super::mutation::MutationGuard::new(self, access))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Constructing an `Operation` from already-captured snapshot/session
    /// values must not perform any additional resource initialization: no
    /// remote operator, no `cache.sqlite3` open.
    #[test]
    fn construction_performs_no_additional_side_effects() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let config = repo.load_config().unwrap();
        let desired_revision = repo.current_desired_revision().unwrap();
        let snapshot = repo.snapshot(config, desired_revision).unwrap();
        let session = Session::for_test();

        let remote_opens_before = crate::remote_session::test_support::remote_opens();
        let op = Operation::new(&repo, snapshot, session);
        let remote_opens_after = crate::remote_session::test_support::remote_opens();

        assert_eq!(remote_opens_after, remote_opens_before);

        // The public semantic accessor still reaches the original repository.
        assert!(std::ptr::eq(op.repo(), &raw const repo));
    }
}

#[cfg(test)]
mod contract_tests {
    use crate::{DesiredOperation, Operation, Repository as Repo};
    use gat_core::lock::{Entry, Lock, LockShardLevels};
    use gat_core::{lexical_path::GatPath, oid::Oid};
    use gat_io::StateStore;

    fn entry(path: &str, byte: u8) -> Entry {
        Entry {
            path: GatPath::parse_canonical(path).unwrap(),
            oid: Oid::from_hex(&format!("{byte:02x}").repeat(32)).unwrap(),
        }
    }

    fn tracked_repo() -> (crate::test_harness::TestRepo, Repo) {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        repo.publish_lock_fixture(&Lock {
            entries: vec![entry("a.bin", 1)],
        })
        .unwrap();
        (tmp, repo)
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

        let guard = operation.mutate().unwrap();
        assert!(std::ptr::eq(guard.operation().repo(), &raw const repo));
    }

    #[test]
    fn reshape_updates_the_operations_revision_under_the_same_lock() {
        let (_tmp, repo) = tracked_repo();
        let mut config = repo
            .load_config_scoped(gat_core::config::ConfigScope::Project)
            .unwrap();
        let target = LockShardLevels::new(1).unwrap();
        config.lock.shard_levels = Some(target);
        repo.save_config_scoped(&config, gat_core::config::ConfigScope::Project)
            .unwrap();
        let mut operation = operation(&repo);
        let before = *operation.desired_revision();
        let callback_calls = std::cell::Cell::new(0);

        let reshaped = operation
            .reshape_lock_if_needed(|| callback_calls.set(callback_calls.get() + 1))
            .unwrap();

        assert_eq!(reshaped, Some(target));
        assert_eq!(callback_calls.get(), 1);
        assert_ne!(*operation.desired_revision(), before);
        operation.mutate().unwrap();
    }

    #[test]
    fn reshape_rejects_a_concurrent_change_before_adopting_its_revision() {
        let (tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);
        let captured = *operation.desired_revision();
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
        assert_eq!(*operation.desired_revision(), captured);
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

    #[test]
    fn mutate_rejects_a_stale_desired_revision() {
        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);

        repo.publish_lock_fixture(&Lock {
            entries: vec![entry("a.bin", 1), entry("b.bin", 2)],
        })
        .unwrap();

        let error = operation.mutate().map(|_| ()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "desired state (gat.lock) changed during this operation; \
             re-run the command to observe the current state before mutating anything"
        );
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
            writer.checkpoint_and_truncate_wal().unwrap();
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

        let error = operation.mutate().map(|_| ()).unwrap_err();
        assert!(matches!(
            error,
            crate::DesiredRevisionError::Stale(crate::StaleDesiredRevisionError)
        ));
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

        let guard = operation.mutate().unwrap();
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
    fn mutate_succeeds_despite_concurrent_config_edits() {
        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);

        let mut project = repo
            .load_config_scoped(gat_core::config::ConfigScope::Project)
            .unwrap();
        project.sync.trust_state = Some(true);
        repo.save_config_scoped(&project, gat_core::config::ConfigScope::Project)
            .unwrap();

        let mut local = repo
            .load_config_scoped(gat_core::config::ConfigScope::Local)
            .unwrap();
        local.cache.materialization_strategy =
            Some(gat_core::config::MaterializationStrategy::from_values(&["copy"]).unwrap());
        repo.save_config_scoped(&local, gat_core::config::ConfigScope::Local)
            .unwrap();

        operation.mutate().unwrap();
    }

    #[test]
    fn require_desired_identity_rejects_a_lock_rewrite_that_bypassed_repo_lock() {
        let (_tmp, repo) = tracked_repo();
        let mut operation = operation(&repo);
        let expected = operation.desired_revision().identity();
        let guard = operation.mutate().unwrap();

        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &Lock {
                entries: vec![entry("a.bin", 1), entry("external-bypass.bin", 2)],
            },
            LockShardLevels::FLAT,
        )
        .unwrap();
        let mut store = StateStore::open(repo.layout()).unwrap();
        let refreshed = crate::workspace::sync::refresh_desired_index(&repo, &mut store).unwrap();
        assert_ne!(refreshed.identity(), expected);

        let error = guard
            .require_desired_identity(refreshed.identity())
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "desired state (gat.lock) changed during this operation; \
             re-run the command to observe the current state before mutating anything"
        );
    }

    #[test]
    fn mutate_revalidation_fails_closed_on_a_shard_rewritten_mid_read() {
        let (tmp, repo) = tracked_repo();
        let mut store = StateStore::open(repo.layout()).unwrap();
        crate::workspace::sync::refresh_desired_index(&repo, &mut store).unwrap();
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

        let error = operation.mutate().map(|_| ()).unwrap_err();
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
