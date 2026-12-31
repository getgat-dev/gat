//! Coordination between garbage collection and the operations that rely on
//! cached objects.
//!
//! An operation such as `gat add` stores or reuses an object well before it
//! publishes the lock row that keeps the object reachable. It holds a shared
//! [`CacheLease`] over that whole interval. A sweep holds the exclusive
//! [`CacheClaim`] from before it reads any lock until its last deletion, so it
//! either sees the published row or runs before the object was relied upon.
//!
//! ## Lock order
//!
//! Every process takes the locks it waits for in this order, skipping those it
//! does not need:
//!
//! 1. The cache lease or claim.
//! 2. The user-wide lock of a [`ConfigurationLock`](crate::ConfigurationLock),
//!    held only to publish configuration: setting, resource and mount edits,
//!    and the recovery of an interrupted mount.
//! 3. The [`RepoLock`](crate::RepoLock) of one repository. No operation holds
//!    those of two repositories.
//!
//! `gat add` waits for the repository lock while holding its lease, so an
//! operation that already owned the repository lock would stall both itself
//! and every other repository mutation behind a running collection. An
//! operation that finds a pending mount under its repository lock releases that
//! lock before it takes the user-wide one to recover the mount. The holder of a
//! claim must not wait for the repository lock at all. Waits are bounded, so
//! breaking this order costs an error rather than a deadlock.

use super::object::CacheError;
use super::root::CacheRoot;
use crate::advisory_lock::{self, LockMode, LockWaitError};
use std::fs::File;
use std::path::Path;
use std::time::Duration;

/// Sits beside the object namespace and is never deleted: unlinking it would
/// let two processes lock different files.
pub(super) const LEASE_FILENAME: &str = "cache.lock";

const LEASE_WAIT: Duration = Duration::from_secs(10);

/// Keeps cached objects from being collected while an operation relies on them.
#[derive(Debug)]
#[must_use = "objects are protected only while the lease is held"]
pub struct CacheLease {
    _file: Option<LockedFile>,
}

/// Exclusive use of a cache, required to delete its objects.
#[derive(Debug)]
#[must_use = "other processes are excluded only while the claim is held"]
pub struct CacheClaim {
    _file: LockedFile,
}

#[derive(Debug)]
struct LockedFile(File);

impl Drop for LockedFile {
    fn drop(&mut self) {
        // A child forked concurrently can inherit the descriptor, so closing
        // ours may not release the lock. Closing remains the fallback.
        let _ = self.0.unlock();
    }
}

impl CacheRoot {
    /// Protect this cache's objects from collection, creating the cache if
    /// necessary.
    ///
    /// A cache whose lock file cannot be used, such as a read-only one, yields
    /// a lease that protects nothing. Reusing its objects must still work, and
    /// a process able to delete them needs the same lock file.
    ///
    /// # Errors
    /// Returns [`CacheError::InUse`] if another process keeps its claim for
    /// longer than the bounded wait.
    pub fn lease(&self) -> crate::CacheResult<CacheLease> {
        match self.lock(LockMode::Shared) {
            Ok(file) => Ok(CacheLease { _file: Some(file) }),
            Err(error @ CacheError::InUse { .. }) => Err(error),
            Err(_unusable) => Ok(CacheLease { _file: None }),
        }
    }

    /// Exclude every operation holding a lease or claim on this cache. A cache
    /// that does not exist holds nothing to delete and is not created.
    ///
    /// # Errors
    /// Returns [`CacheError::InUse`] if the cache stays in use for longer than
    /// the bounded wait, or the failure to prepare or lock its lock file.
    pub fn claim(&self) -> crate::CacheResult<Option<CacheClaim>> {
        if matches!(self.display_path().try_exists(), Ok(false)) {
            return Ok(None);
        }
        self.lock(LockMode::Exclusive)
            .map(|file| Some(CacheClaim { _file: file }))
    }

    fn lock(&self, mode: LockMode) -> crate::CacheResult<LockedFile> {
        let path = self.display_path().join(LEASE_FILENAME);
        let file = self.open_lock_file(&path, mode)?;
        match advisory_lock::acquire(&file, mode, wait()) {
            Ok(()) => Ok(LockedFile(file)),
            Err(LockWaitError::TimedOut) => Err(CacheError::InUse { path }),
            Err(LockWaitError::Io(source)) => Err(CacheError::LeaseUnavailable { path, source }),
        }
    }

    fn open_lock_file(&self, path: &Path, mode: LockMode) -> crate::CacheResult<File> {
        // A shared cache can belong to another user. Locking needs no write
        // access except on network filesystems, where an exclusive lock does.
        let mut options = File::options();
        options.read(true).write(mode == LockMode::Exclusive);
        let opened = match options.open(path) {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => File::open(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                super::object::ensure_cache_directory(self.writer().prepare_write()?)?;
                options.write(true).create(true).open(path)
            }
            opened => opened,
        };
        opened.map_err(|source| CacheError::LeaseUnavailable {
            path: path.to_path_buf(),
            source,
        })
    }
}

#[cfg(not(any(test, feature = "test-support")))]
const fn wait() -> Duration {
    LEASE_WAIT
}

#[cfg(any(test, feature = "test-support"))]
fn wait() -> Duration {
    if test_support::NO_WAIT.get() {
        Duration::ZERO
    } else {
        LEASE_WAIT
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        pub(super) static NO_WAIT: Cell<bool> = const { Cell::new(false) };
    }

    /// Runs `f` with contended leases and claims failing immediately on this
    /// thread instead of after the production wait.
    pub fn without_waiting<T>(f: impl FnOnce() -> T) -> T {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                NO_WAIT.set(self.0);
            }
        }
        let _restore = Restore(NO_WAIT.replace(true));
        f()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::without_waiting;
    use super::*;

    fn cache(directory: &std::path::Path) -> CacheRoot {
        crate::RepositoryLayout::at(directory.to_owned()).resolve_cache_root(None)
    }

    #[test]
    fn a_claim_excludes_leases_and_other_claims_until_it_is_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let (first, second) = (cache(temp.path()), cache(temp.path()));
        without_waiting(|| {
            let lease = first.lease().unwrap();
            let sibling = second.lease().unwrap();
            assert!(matches!(second.claim(), Err(CacheError::InUse { .. })));
            drop((lease, sibling));

            let claim = second.claim().unwrap().unwrap();
            assert!(matches!(first.lease(), Err(CacheError::InUse { .. })));
            assert!(matches!(first.claim(), Err(CacheError::InUse { .. })));
            drop(claim);
            let _lease = first.lease().unwrap();
        });
    }

    #[test]
    fn a_claim_never_creates_a_cache() {
        let temp = tempfile::tempdir().unwrap();
        let cache = cache(temp.path());
        assert!(cache.claim().unwrap().is_none());
        assert!(!temp.path().join(".gat").exists());
        let _lease = cache.lease().unwrap();
        assert!(cache.display_path().join(LEASE_FILENAME).is_file());
    }

    /// Existing objects stay reusable, but nothing may delete them unlocked.
    #[test]
    fn an_unusable_lock_file_permits_reuse_but_no_claim() {
        let temp = tempfile::tempdir().unwrap();
        let cache = cache(temp.path());
        std::fs::create_dir(temp.path().join(".gat")).unwrap();
        std::fs::write(cache.display_path(), b"obstruction").unwrap();
        assert!(matches!(cache.lease().unwrap(), CacheLease { _file: None }));
        assert!(matches!(
            cache.claim(),
            Err(CacheError::LeaseUnavailable { .. })
        ));
    }
}
