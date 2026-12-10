//! Explicit, short-lived desired-state capability: [`DesiredOperation`] is
//! the one type that owns both a
//! [`crate::operation::Operation`] and the `DesiredSnapshot`
//! pinned alongside it, so "this operation can read desired rows" is a
//! distinct, explicit type a caller either has or doesn't -- never an
//! `Option<DesiredSnapshot>` a desired-free command silently carries
//! around and might mistakenly query.
//!
//! Constructed only from the coherent snapshot/desired acquisition barrier
//! ([`super::repo_snapshot::recover_and_open_coherent_snapshot`]): every
//! `DesiredOperation` therefore carries a desired-state mirror refreshed in
//! the same repository-synchronization barrier that captured its
//! `Operation`'s config/policy, so the two can never observe different
//! repository generations.
//!
//! ## Desired-reader lifetime
//!
//! `DesiredOperation` is a *read capability*, not a mutation-phase-only
//! object: its underlying `SQLite` read transaction/WAL pin may legitimately
//! stay alive for the entire duration of a read-only streaming transfer.
//! Read-only `push`, `fetch`, and `status --remote` hold it (via
//! [`DesiredOperation::split_for_selection`]) across their whole bounded
//! remote-window execution -- selection, remote I/O, and completion all
//! interleave with the desired cursor still pinned -- rather than being
//! required to finish selection and discard the desired snapshot before
//! any network I/O starts.
//!
//! [`DesiredOperation::finish_selection`] is the one mandatory consuming boundary, but
//! it is required only immediately *before* a composite operation enters
//! mutating worktree/materialized-state reconciliation (`pull`'s
//! transition into the command's sync-with-operation boundary, `gat hook`'s
//! implicit-fetch transition into the same). A command that never mutates through this
//! `DesiredOperation` at all (plain `push`/`fetch`/`status --remote`) may
//! simply let it drop at the end of the command; there is no requirement
//! to call `finish_selection` first.

use crate::desired_snapshot::{DesiredSnapshot, DesiredView};
use crate::operation::Operation;
use crate::repo_snapshot::RepoSnapshotError;
use crate::repository::Repository as Repo;
use gat_core::progress::ProgressReporter;

type Result<T> = std::result::Result<T, RepoSnapshotError>;

/// An [`Operation`] plus the `DesiredSnapshot` captured alongside it.
/// Commands that need to read desired rows for selection/route/ownership
/// planning (`push`, `fetch`, `pull`, `status --remote`) hold this instead
/// of a desired-free `Operation`. A read-only command may keep it pinned
/// through its whole streaming transfer (see the module doc comment's
/// "Desired-reader lifetime" section); a composite command that later
/// mutates must call [`Self::finish_selection`] first.
pub struct DesiredOperation<'repo> {
    operation: Operation<'repo>,
    desired: DesiredSnapshot,
}

/// Transfer access during selection. Reconciliation requires consuming
/// `DesiredOperation::finish_selection` to release its desired-state snapshot.
///
/// ```compile_fail
/// use gat_engine::{DesiredOperation, SyncOptions, sync_from_snapshot};
/// fn mutate(desired: &mut DesiredOperation<'_>) {
///     let (mut transfers, view) = desired.split_for_selection();
///     sync_from_snapshot(&mut transfers, &SyncOptions::default(), None);
///     std::hint::black_box(view);
/// }
/// ```
///
/// ```compile_fail
/// use gat_engine::DesiredOperation;
/// fn reshape(desired: &mut DesiredOperation<'_>) {
///     let (mut transfers, _) = desired.split_for_selection();
///     transfers.reshape_lock_if_needed(|| {});
/// }
/// ```
pub struct SelectionOperation<'op, 'repo> {
    operation: &'op mut Operation<'repo>,
}

impl<'repo> SelectionOperation<'_, 'repo> {
    #[must_use]
    pub const fn repo(&self) -> &'repo Repo {
        self.operation.repo()
    }
    #[must_use]
    pub const fn config(&self) -> &gat_core::config::Config {
        self.operation.config()
    }
    #[must_use]
    pub const fn policy(&self) -> &crate::EffectivePathPolicy {
        self.operation.policy()
    }
    #[must_use]
    pub const fn remotes_catalog(&self) -> &crate::RemoteCatalog {
        self.operation.remotes_catalog()
    }
    #[must_use]
    pub const fn limits(&self) -> &crate::ExecutionLimits {
        self.operation.limits()
    }
    pub fn validate_remote(
        &self,
        id: crate::RemoteId,
    ) -> std::result::Result<(), crate::RemoteSessionError> {
        self.operation.validate_remote(id)
    }
    pub fn check_remote_presence_streaming<T: crate::RemotePresenceObligation>(
        &mut self,
        obligations: &[T],
        on_result: impl FnMut(crate::RemotePresenceResult),
        progress: &mut crate::ProgressUpdates,
    ) -> std::result::Result<(), crate::RemotePresenceError> {
        self.operation
            .check_remote_presence_streaming(obligations, on_result, progress)
    }
    pub fn download_window(
        &mut self,
        objects: &[crate::DownloadObject],
        progress: &mut crate::ProgressUpdates,
    ) -> std::result::Result<crate::DownloadOutcome, crate::ReceiveError> {
        crate::download_window(self.operation, objects, progress)
    }
    pub fn publish_window(
        &mut self,
        objects: &[impl crate::RemotePresenceObligation + Sync],
        progress: &mut crate::ProgressUpdates,
    ) -> std::result::Result<crate::PublishOutcome, crate::PublishError> {
        crate::publish_window(self.operation, objects, progress)
    }
}

impl<'repo> DesiredOperation<'repo> {
    /// Bundles an operation with the desired snapshot captured in the same
    /// coherent generation. Side-effect free.
    pub(crate) const fn new(operation: Operation<'repo>, desired: DesiredSnapshot) -> Self {
        Self { operation, desired }
    }

    /// Crosses the repository synchronization barrier and builds a
    /// `DesiredOperation`: the acquisition path for every command that needs
    /// desired rows. Recovers any interrupted mount mutation, reads effective
    /// config, and refreshes the desired-state mirror, all inside one
    /// [`gat_io::RepoLock`] acquisition.
    ///
    /// # Errors
    /// Returns [`RepoSnapshotError`] when the repository lock, mount
    /// recovery, configuration, desired-state refresh, or snapshot
    /// compilation fails.
    pub fn acquire(repo: &'repo Repo, progress: &dyn ProgressReporter) -> Result<Self> {
        let (snapshot, desired) =
            crate::repo_snapshot::recover_and_open_coherent_snapshot(repo, progress)?;
        let session = crate::session::Session::new(repo, snapshot.config());
        let operation = Operation::new(repo, snapshot, session);
        Ok(Self::new(operation, desired))
    }

    /// As [`Self::acquire`], but with deliberately tiny [`crate::limits::ExecutionLimits`]
    /// instead of production defaults -- for structural tests that need to
    /// force multiple bounded windows without huge fixtures.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn acquire_with_limits(
        repo: &'repo Repo,
        progress: &dyn ProgressReporter,
        limits: crate::limits::ExecutionLimits,
    ) -> Result<Self> {
        let (snapshot, desired) =
            crate::repo_snapshot::recover_and_open_coherent_snapshot(repo, progress)?;
        let session = crate::session::Session::configured(
            limits,
            repo.inputs.templates(),
            snapshot.config().network.resolve(),
            repo.cancellation.clone(),
        );
        let operation = Operation::new(repo, snapshot, session);
        Ok(Self::new(operation, desired))
    }

    /// Borrows the base [`Operation`] without consuming this
    /// `DesiredOperation` -- for reading operation/snapshot/session-level
    /// state (policy, limits, remotes, ...) while selection is still in
    /// progress. See [`Self::finish_selection`] for the explicit,
    /// consuming end of that lifetime.
    pub const fn operation(&self) -> &Operation<'repo> {
        &self.operation
    }

    /// Read-only desired rows for selection and route planning.
    /// This [`DesiredView`] exposes neither the materialized ledger nor
    /// state mutation.
    pub const fn desired_view(&self) -> DesiredView<'_> {
        self.desired.view()
    }

    /// Borrows transfer access and desired rows together. The transfer
    /// capability can update caches and remote objects, but cannot reconcile
    /// the worktree or mutate the pinned desired-state mirror. Obtain the
    /// full operation through [`Self::finish_selection`] before reconciliation.
    pub const fn split_for_selection(
        &mut self,
    ) -> (SelectionOperation<'_, 'repo>, DesiredView<'_>) {
        (
            SelectionOperation {
                operation: &mut self.operation,
            },
            self.desired.view(),
        )
    }

    /// Ends desired-state selection: drops the desired snapshot, releasing
    /// its `SQLite` read handle and WAL pin, before returning the base
    /// `Operation`. Required only before mutating reconciliation; read-only
    /// commands may keep the `DesiredOperation` through remote I/O and let
    /// it drop at the end (see the module docs).
    pub fn finish_selection(self) -> Operation<'repo> {
        drop(self.desired);
        self.operation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Constructing a `DesiredOperation` from already-captured
    /// operation/desired values must not perform any additional resource
    /// initialization: no remote operator, no
    /// second `state.sqlite3`/`cache.sqlite3` open.
    #[test]
    fn construction_performs_no_additional_side_effects() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());

        let remote_opens_before = crate::remote_session::test_support::remote_opens();
        let (snapshot, desired) = super::super::repo_snapshot::recover_and_open_coherent_snapshot(
            &repo,
            &gat_core::progress::NoopProgress,
        )
        .unwrap();
        let session = crate::session::Session::for_test();
        let operation = Operation::new(&repo, snapshot, session);
        let remote_opens_after_operation = crate::remote_session::test_support::remote_opens();

        let desired_op = DesiredOperation::new(operation, desired);
        let remote_opens_after = crate::remote_session::test_support::remote_opens();

        assert_eq!(remote_opens_after, remote_opens_after_operation);
        assert_eq!(remote_opens_after, remote_opens_before);

        assert!(std::ptr::eq(desired_op.operation().repo(), &raw const repo));
        let _ = desired_op.desired_view();
    }

    /// [`DesiredOperation::desired_view`] must
    /// observe the same rows the underlying [`DesiredSnapshot::view`] does
    /// -- it is a narrowing accessor, not a different read path.
    #[test]
    fn desired_view_observes_the_same_rows_as_the_underlying_snapshot() {
        use gat_core::lock::Entry;
        use gat_io::StateStore;

        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());

        let mut store = StateStore::open(repo.layout()).unwrap();
        store
            .upsert_desired_for_test(
                &[Entry {
                    path: gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap(),
                    oid: gat_core::oid::Oid::from_hex(&"0".repeat(64)).unwrap(),
                }],
                gat_core::lock::LockShardLevels::FLAT,
            )
            .unwrap();
        let desired = DesiredSnapshot::new(store);

        let (snapshot, _) = super::super::repo_snapshot::recover_and_open_coherent_snapshot(
            &repo,
            &gat_core::progress::NoopProgress,
        )
        .unwrap();
        let session = crate::session::Session::for_test();
        let operation = Operation::new(&repo, snapshot, session);
        let desired_op = DesiredOperation::new(operation, desired);

        let mut seen = Vec::new();
        desired_op
            .desired_view()
            .visit_entries(&gat_core::selection::Selection::default(), |row| {
                seen.push(row.path.to_string());
                Ok::<(), crate::RepositoryStateError>(())
            })
            .unwrap();
        assert_eq!(seen, vec!["a.bin".to_string()]);
    }

    /// `finish_selection` releases the desired-state WAL pin immediately,
    /// even though the returned base `Operation` stays alive.
    #[test]
    fn finish_selection_releases_the_desired_wal_pin_before_mutating_reconciliation() {
        use gat_core::lock::Entry;
        use gat_io::StateStore;

        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());

        // Seed desired state so the pinned reader has something to pin
        // against, exactly as the lower-level state-store test does.
        let mut writer = StateStore::open(repo.layout()).unwrap();
        writer
            .upsert_desired_for_test(
                &[Entry {
                    path: gat_core::lexical_path::GatPath::parse_canonical("seed.bin").unwrap(),
                    oid: gat_core::oid::Oid::from_hex(&"1".repeat(64)).unwrap(),
                }],
                gat_core::lock::LockShardLevels::FLAT,
            )
            .unwrap();

        // Acquire a `DesiredOperation` exactly as push/fetch/pull do: this
        // is the pinned-reader connection under test.
        let (snapshot, desired) = super::super::repo_snapshot::recover_and_open_coherent_snapshot(
            &repo,
            &gat_core::progress::NoopProgress,
        )
        .unwrap();
        let session = crate::session::Session::for_test();
        let operation = Operation::new(&repo, snapshot, session);
        let desired_op = DesiredOperation::new(operation, desired);

        // Simulate concurrent desired-state writers (a second process
        // running `gat add`/`gat mv`) landing commits while selection is
        // still in progress, so there is real WAL growth for a checkpoint
        // to (attempt to) reclaim.
        for i in 0..50u32 {
            let byte = (i % 250) as u8;
            writer
                .upsert_desired_for_test(
                    &[Entry {
                        path: gat_core::lexical_path::GatPath::parse_canonical(&format!(
                            "concurrent-{i}.bin"
                        ))
                        .unwrap(),
                        oid: gat_core::oid::Oid::from_hex(&format!("{byte:02x}").repeat(32))
                            .unwrap(),
                    }],
                    gat_core::lock::LockShardLevels::FLAT,
                )
                .unwrap();
        }

        let op = desired_op.finish_selection();

        // With the pin released, a checkpoint can truncate the WAL while the
        // base operation is still alive.
        writer.checkpoint_and_truncate_wal().unwrap();
        let db_path = tmp.path().join(".gat/state/state.sqlite3");
        let wal_path = db_path.with_file_name(format!(
            "{}-wal",
            db_path.file_name().unwrap().to_string_lossy()
        ));
        let wal_size_after_finish_selection = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert_eq!(
            wal_size_after_finish_selection, 0,
            "finish_selection must release the desired-state WAL pin immediately \
             once called -- a checkpoint right afterwards must be able to truncate \
             the WAL even though the base Operation is still alive"
        );

        assert!(std::ptr::eq(op.repo(), &raw const repo));
    }

    /// Config is snapshot-isolated for the lifetime of one acquired
    /// operation: an edit at any scope after acquisition is observed only by
    /// the next acquisition.
    #[test]
    fn config_edits_after_acquisition_do_not_rewrite_the_captured_config() {
        use gat_core::config::ConfigScope;

        for scope in ConfigScope::ALL {
            let home = tempfile::tempdir().unwrap();
            let tmp = crate::test_harness::test_repo();
            let repo = crate::Invocation::from_pairs([(
                if cfg!(windows) { "USERPROFILE" } else { "HOME" },
                home.path().as_os_str(),
            )])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());

            let desired_op =
                DesiredOperation::acquire(&repo, &gat_core::progress::NoopProgress).unwrap();
            assert_eq!(desired_op.operation().config().sync.trust_state, None);

            let mut config = repo.load_config_scoped(scope).unwrap();
            config.sync.trust_state = Some(true);
            repo.save_config_scoped(&config, scope).unwrap();

            assert_eq!(
                desired_op.operation().config().sync.trust_state,
                None,
                "{scope}"
            );
            let next = DesiredOperation::acquire(&repo, &gat_core::progress::NoopProgress).unwrap();
            assert_eq!(
                next.operation().config().sync.trust_state,
                Some(true),
                "{scope}"
            );
        }
    }
}
