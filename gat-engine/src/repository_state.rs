//! Canonical desired-state revision identity.
//!
//! [`DesiredRevision`] deterministically identifies the canonical
//! desired-state generation `gat.lock` currently represents -- a thin
//! wrapper around a shared [`CanonicalDesiredIdentity`]
//! ([`gat_core::lock`]), never a second, independently-derived identity
//! and never a second retained copy of the lock contents themselves.
//! It identifies only desired state and says nothing about effective config:
//! composite operations use their captured config for reconciliation.
//! Publishing newly tracked paths also requires a separate ownership check.
//!
//! A composite operation (`pull`, hook-triggered fetch+sync, repair+resync)
//! may do real remote/cache I/O *outside* [`gat_io::RepoLock`], but
//! must prove -- via [`crate::repository::Repository::revalidate_desired_revision`] -- that the
//! desired revision it is about to mutate the working tree/materialized
//! state under still matches the revision its policy/selection were
//! derived from, before performing that mutation. Retiring an exact stat
//! proof disproved by recovery is independent of the desired revision.
//! It can neither adopt a file nor replace a newer proof.
//!
//! Desired-revision acquisition and revalidation are repository behavior
//! with their own I/O (reading `gat.lock`,
//! best-effort accelerating from the materialized-state mirror), not a
//! neutral runtime session primitive. It delegates observation to
//! [`gat_io::StateStore`], which keeps the optional `SQLite`
//! stat-cache accelerator inside `gat-io`; engine never sees the catalog,
//! stat proofs, or state implementation.

use crate::repository::{RepoError, Repository as Repo};
use gat_core::lock::CanonicalDesiredIdentity;
use gat_io::AtomicError;
use gat_io::{LockError, LockStore, StateStore};

/// Failure to observe, revalidate, or reshape-and-capture a
/// [`DesiredRevision`].
#[derive(Debug, thiserror::Error)]
pub enum DesiredRevisionError {
    #[error(transparent)]
    Access(crate::repository_access::RepositoryAccessError),
    #[error(transparent)]
    Repository(#[from] RepoError),
    #[error(transparent)]
    Stale(#[from] StaleDesiredRevisionError),
}

impl From<LockError> for DesiredRevisionError {
    fn from(source: LockError) -> Self {
        Self::Access(crate::repository_access::RepositoryAccessError::from_lock(
            source,
        ))
    }
}

impl From<AtomicError> for DesiredRevisionError {
    fn from(source: AtomicError) -> Self {
        Self::Access(crate::repository_access::RepositoryAccessError::from_atomic(source))
    }
}

type Result<T> = std::result::Result<T, DesiredRevisionError>;

/// The canonical desired-state (`gat.lock`) generation an operation depends
/// on for reconciliation: the shared [`CanonicalDesiredIdentity`] captured at
/// one point in time. It carries no config identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesiredRevision {
    identity: CanonicalDesiredIdentity,
}

impl DesiredRevision {
    /// Wraps an identity already established by a desired-index refresh,
    /// which proves the exact generation it materialized.
    pub(crate) const fn from_identity(identity: CanonicalDesiredIdentity) -> Self {
        Self { identity }
    }

    pub(crate) const fn identity(&self) -> CanonicalDesiredIdentity {
        self.identity
    }
}

/// A composite operation's captured [`DesiredRevision`] no longer matches the
/// current canonical desired state.
#[derive(Debug)]
pub struct StaleDesiredRevisionError;

impl std::fmt::Display for StaleDesiredRevisionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "desired state (gat.lock) changed during this operation; \
             re-run the command to observe the current state before mutating anything"
        )
    }
}

impl std::error::Error for StaleDesiredRevisionError {}

pub(crate) fn observe_desired_revision(repo: &Repo) -> Result<DesiredRevision> {
    // Lets tests prove that warm snapshot acquisition reuses the refresh
    // identity instead of performing a second canonical observation.
    #[cfg(any(test, feature = "test-support"))]
    crate::test_support::record_canonical_observation();

    let identity = StateStore::observe_canonical_identity(repo.layout())?;
    Ok(DesiredRevision::from_identity(identity))
}

/// Reshapes `gat.lock` if `cfg.lock.shard_levels()` calls for a different
/// on-disk shape, and captures the resulting [`DesiredRevision`] inside the
/// same [`gat_io::RepoLock`] critical section.
///
/// A reshape is the calling operation's own desired-state mutation, so
/// `gat sync` adopts the returned revision instead of tripping the mutation
/// gate. Capturing it under the reshape's lock keeps an external write from
/// being folded into the post-reshape revision. The revision is read from
/// `gat.lock` directly, never from the materialized mirror.
///
/// Returns the new shard levels and revision when a reshape happened, or
/// `None` when the on-disk shape already matches. `on_reshape` runs only
/// after the mismatch and original revision are confirmed under the repository lock.
pub(crate) fn reshape_and_capture_revision(
    repo: &Repo,
    cfg: &gat_core::config::Config,
    expected: &DesiredRevision,
    on_reshape: impl FnOnce(),
) -> Result<Option<(gat_core::lock::LockShardLevels, DesiredRevision)>> {
    let target = cfg.lock.shard_levels();
    let Some(reshape) = LockStore::begin_repository_reshape(repo.layout(), target)? else {
        return Ok(None);
    };
    // The pending reshape holds the repository lock. Only adopt a new
    // revision if we are converting the generation this operation captured.
    repo.require_desired_revision(expected)?;
    on_reshape();
    let completed = reshape.apply()?;
    let revision = repo.current_desired_revision()?;
    drop(completed);
    Ok(Some((target, revision)))
}

#[cfg(test)]
mod contract_tests {
    use crate::Repository as Repo;
    use gat_core::config::ConfigScope;
    use gat_core::lock::{Entry, Lock, LockShardLevels};
    use gat_core::{lexical_path::GatPath, oid::Oid};
    use gat_io::{LockStore, StateStore};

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

    #[test]
    fn repository_revalidation_accepts_a_config_only_change() {
        let (_tmp, repo) = tracked_repo();
        let expected = repo.current_desired_revision().unwrap();
        let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
        config.sync.trust_state = Some(true);
        repo.save_config_scoped(&config, ConfigScope::Project)
            .unwrap();

        repo.revalidate_desired_revision(&expected).unwrap();
    }

    #[test]
    fn repository_revalidation_rejects_a_desired_state_change() {
        let (_tmp, repo) = tracked_repo();
        let expected = repo.current_desired_revision().unwrap();
        repo.publish_lock_fixture(&Lock {
            entries: vec![entry("a.bin", 1), entry("b.bin", 2)],
        })
        .unwrap();

        let error = repo.revalidate_desired_revision(&expected).unwrap_err();
        assert_eq!(
            error.to_string(),
            "desired state (gat.lock) changed during this operation; \
             re-run the command to observe the current state before mutating anything"
        );
    }

    #[test]
    fn repository_revalidation_rejects_a_combined_change_on_the_desired_state_half() {
        let (_tmp, repo) = tracked_repo();
        let expected = repo.current_desired_revision().unwrap();
        let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
        config.sync.trust_state = Some(true);
        repo.save_config_scoped(&config, ConfigScope::Project)
            .unwrap();
        repo.publish_lock_fixture(&Lock {
            entries: vec![entry("a.bin", 1), entry("b.bin", 2)],
        })
        .unwrap();

        assert!(matches!(
            repo.revalidate_desired_revision(&expected),
            Err(crate::DesiredRevisionError::Stale(_))
        ));
    }

    #[test]
    fn repository_revalidation_accepts_an_unchanged_revision() {
        let (_tmp, repo) = tracked_repo();
        let expected = repo.current_desired_revision().unwrap();
        repo.revalidate_desired_revision(&expected).unwrap();
    }

    #[test]
    fn shard_layout_only_reshape_changes_the_desired_revision() {
        let (_tmp, repo) = tracked_repo();
        let before = repo.current_desired_revision().unwrap();
        let lock = LockStore::load_repository(repo.layout()).unwrap();
        let _completed =
            LockStore::begin_repository_reshape(repo.layout(), LockShardLevels::new(2).unwrap())
                .unwrap()
                .unwrap()
                .apply()
                .unwrap();
        assert_eq!(LockStore::load_repository(repo.layout()).unwrap(), lock);

        assert_ne!(repo.current_desired_revision().unwrap(), before);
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
    fn current_desired_revision_reuses_a_safe_stat_cache_hit_without_reading_shard_content() {
        let (tmp, repo) = tracked_repo();
        let mut store = StateStore::open(repo.layout()).unwrap();
        crate::workspace::sync::refresh_desired_index(&repo, &mut store).unwrap();
        let expected = repo.current_desired_revision().unwrap();

        let access =
            crate::test_harness::observe_lock_shard_content_access(&tmp.path().join("gat.lock"));
        let actual = repo.current_desired_revision().unwrap();

        assert_eq!(actual, expected);
        assert_eq!(
            access.count(),
            0,
            "a stat cache hit must not read the shard"
        );
    }

    #[test]
    fn refresh_and_current_desired_revision_agree_on_the_same_prior_and_bytes() {
        let (tmp, repo) = tracked_repo();
        let mut store = StateStore::open(repo.layout()).unwrap();
        let established = crate::workspace::sync::refresh_desired_index(&repo, &mut store).unwrap();
        let refreshed = crate::workspace::sync::refresh_desired_index(&repo, &mut store).unwrap();
        assert_eq!(
            refreshed.identity(),
            repo.current_desired_revision().unwrap().identity()
        );
        assert_eq!(established.identity(), refreshed.identity());

        repo.publish_lock_fixture(&Lock {
            entries: vec![entry("a.bin", 1), entry("b.bin", 2)],
        })
        .unwrap();
        let changed = crate::workspace::sync::refresh_desired_index(&repo, &mut store).unwrap();
        let changed_revision = repo.current_desired_revision().unwrap();
        assert_eq!(changed.identity(), changed_revision.identity());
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
        assert_eq!(repo.current_desired_revision().unwrap(), changed_revision);
    }
}
