//! Which generation of `gat.lock` an operation depends on.
//!
//! An operation captures the [`CanonicalDesiredIdentity`] of the lock it
//! selects from. It may do remote and cache I/O outside [`gat_io::RepoLock`],
//! but `Operation::mutate` must find the same identity under the lock before
//! it changes the working tree. Retiring an exact stat proof disproved by
//! recovery is independent of the identity: it can neither adopt a file nor
//! replace a newer proof.

use crate::repository::Repository;
use crate::repository_access::RepositoryAccessError;
use gat_core::lock::CanonicalDesiredIdentity;
use gat_io::{AtomicError, LockError, StateStore};

/// Failure to observe the desired state or to find it unchanged.
#[derive(Debug, thiserror::Error)]
pub enum DesiredRevisionError {
    #[error(transparent)]
    Access(RepositoryAccessError),
    #[error(transparent)]
    Stale(#[from] StaleDesiredRevisionError),
    /// The captured configuration may not belong to the live lock.
    #[error(transparent)]
    Configuration(Box<crate::RepositoryError>),
}

impl From<LockError> for DesiredRevisionError {
    fn from(source: LockError) -> Self {
        Self::Access(RepositoryAccessError::from_lock(source))
    }
}

impl From<crate::RepositoryError> for DesiredRevisionError {
    fn from(source: crate::RepositoryError) -> Self {
        Self::Configuration(Box::new(source))
    }
}

impl From<AtomicError> for DesiredRevisionError {
    fn from(source: AtomicError) -> Self {
        Self::Access(RepositoryAccessError::from_atomic(source))
    }
}

/// `gat.lock` no longer holds the generation an operation captured.
#[derive(Debug, thiserror::Error)]
#[error(
    "desired state (gat.lock) changed during this operation; \
     re-run the command to observe the current state before mutating anything"
)]
pub struct StaleDesiredRevisionError;

impl Repository {
    /// Observes the identity of the live `gat.lock`.
    ///
    /// An existing state database only saves reading files whose recorded stat
    /// still matches. It is never created, so read-only commands can call
    /// this. A rewrite that exactly reproduces the recorded stat goes
    /// unnoticed.
    ///
    /// A change of the shard layout alone also changes the identity.
    ///
    /// # Errors
    /// Fails when `gat.lock` cannot be read or changes while being observed.
    pub(crate) fn current_desired_identity(
        &self,
    ) -> Result<CanonicalDesiredIdentity, DesiredRevisionError> {
        // Lets tests prove that an operation relies on the refresh it already
        // ran instead of observing the lock a second time.
        #[cfg(any(test, feature = "test-support"))]
        crate::test_support::record_canonical_observation();

        Ok(StateStore::observe_canonical_identity(self.layout())?)
    }

    /// The caller must hold the repository lock through the change.
    pub(crate) fn require_desired_identity(
        &self,
        expected: CanonicalDesiredIdentity,
    ) -> Result<(), DesiredRevisionError> {
        if self.current_desired_identity()? != expected {
            return Err(StaleDesiredRevisionError.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod contract_tests {
    use crate::test_harness::{entry, tracked_repo};
    use gat_core::lock::{Lock, LockShardLevels};
    use gat_io::{LockStore, StateStore};

    #[test]
    fn a_shard_layout_only_reshape_changes_the_desired_identity() {
        let (_tmp, repo) = tracked_repo();
        let before = repo.current_desired_identity().unwrap();
        let lock = LockStore::load_repository(repo.layout()).unwrap();
        let _completed =
            LockStore::begin_repository_reshape(repo.layout(), LockShardLevels::new(2).unwrap())
                .unwrap()
                .unwrap()
                .apply()
                .unwrap();
        assert_eq!(LockStore::load_repository(repo.layout()).unwrap(), lock);

        assert_ne!(repo.current_desired_identity().unwrap(), before);
    }

    #[test]
    fn lock_shard_content_access_counts_full_reads_and_parses_on_other_threads() {
        let (tmp, repo) = tracked_repo();
        let access =
            crate::test_harness::observe_lock_shard_content_access(&tmp.path().join("gat.lock"));
        std::thread::scope(|scope| {
            scope.spawn(|| gat_io::LockStore::load_repository(repo.layout()).unwrap());
        });
        assert!(
            access.count() > 0,
            "a full read and parse on another thread counts"
        );
    }

    #[test]
    fn current_desired_identity_reuses_a_safe_stat_cache_hit_without_reading_shard_content() {
        let (tmp, repo) = tracked_repo();
        let mut store = StateStore::open(repo.layout()).unwrap();
        crate::test_support::refresh_desired_index(&repo, &mut store).unwrap();
        let expected = repo.current_desired_identity().unwrap();

        let access =
            crate::test_harness::observe_lock_shard_content_access(&tmp.path().join("gat.lock"));
        let actual = repo.current_desired_identity().unwrap();

        assert_eq!(actual, expected);
        assert_eq!(
            access.count(),
            0,
            "a stat cache hit must not read the shard"
        );
    }

    #[test]
    fn a_missing_or_corrupt_mirror_is_neither_needed_nor_written() {
        let (tmp, repo) = tracked_repo();
        let expected = repo.current_desired_identity().unwrap();
        let state = tmp.path().join(".gat/state");
        std::fs::remove_dir_all(&state).unwrap();
        assert_eq!(repo.current_desired_identity().unwrap(), expected);
        assert!(!state.exists());

        std::fs::create_dir_all(&state).unwrap();
        let database = state.join("state.sqlite3");
        let corrupt = b"not a sqlite database";
        std::fs::write(&database, corrupt).unwrap();
        assert_eq!(repo.current_desired_identity().unwrap(), expected);
        assert_eq!(std::fs::read(database).unwrap(), corrupt);
    }

    #[test]
    fn refresh_and_current_desired_identity_agree_on_the_same_prior_and_bytes() {
        let (tmp, repo) = tracked_repo();
        let mut store = StateStore::open(repo.layout()).unwrap();
        let established = crate::test_support::refresh_desired_index(&repo, &mut store).unwrap();
        let refreshed = crate::test_support::refresh_desired_index(&repo, &mut store).unwrap();
        assert_eq!(
            refreshed.identity(),
            repo.current_desired_identity().unwrap()
        );
        assert_eq!(established.identity(), refreshed.identity());

        repo.publish_lock_fixture(&Lock {
            entries: vec![entry("a.bin", 1), entry("b.bin", 2)],
        })
        .unwrap();
        let changed = crate::test_support::refresh_desired_index(&repo, &mut store).unwrap();
        let changed_identity = repo.current_desired_identity().unwrap();
        assert_eq!(changed.identity(), changed_identity);
        assert_ne!(changed.identity(), refreshed.identity());

        drop(store);
        let database_path = tmp.path().join(".gat/state/state.sqlite3");
        std::fs::remove_file(&database_path).unwrap();
        for suffix in ["-wal", "-shm"] {
            let sidecar = database_path.with_file_name(format!(
                "{}{suffix}",
                database_path.file_name().unwrap().to_string_lossy()
            ));
            let _ = std::fs::remove_file(sidecar);
        }
        assert_eq!(repo.current_desired_identity().unwrap(), changed_identity);
    }
}
