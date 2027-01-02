//! Atomic publication of repository files such as `gat.lock` and `gat.yaml`.
//! A complete temporary file is synced, then renamed into place, so a reader
//! never observes a partial file and an interrupted write leaves the previous
//! file untouched. Temporary names never collide between concurrent writers.
//! Temporary files sit beside their destination unless the caller names
//! another staging directory on the same filesystem.
//!
//! This module owns atomic publication alongside [`RepoLock`], the
//! repository-wide advisory lock guarding this same
//! repo-local state against overlapping `gat` processes. Physical stage,
//! path, cleanup, and operating-system failure invariants stay here;
//! higher layers classify them into semantic operation failures.

use crate::advisory_lock::{self, LockMode, LockWaitError};
use crate::file_state::StatProof;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

/// Local filesystem failures from atomically publishing a file
/// (`write_atomic`/`write_atomic_if_absent`/`write_atomic_with_proof`) or
/// acquiring the repo-wide advisory lock ([`RepoLock`]). Every write
/// through this module goes through the same create-temp-file /
/// write-contents / sync / rename-into-place sequence, so each stage gets
/// its own variant here so callers retain whether the failed action was
/// creating, writing, syncing, renaming, or locking.
#[derive(Debug, thiserror::Error)]
pub enum AtomicError {
    /// A parent directory or repository storage protection could not be
    /// prepared. `path` identifies the directory or required self-ignore file.
    #[error("could not prepare local storage at `{}`", path.display())]
    DirectoryUnavailable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The temp file itself could not be created.
    #[error("could not create a temporary file in `{}`", dir.display())]
    TempFileUnavailable {
        dir: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The temp file's contents could not be written.
    #[error("could not write `{}`", path.display())]
    WriteFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The temp file could not be synced, or its metadata could not be read
    /// for a proof, before publishing.
    #[error("could not sync the temporary file publishing `{}`", path.display())]
    SyncFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The completed temp file could not be renamed into place at `path`.
    #[error("could not publish `{}`", path.display())]
    PublishFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// `RepoLock::acquire_repository`'s lock file itself (`.gat/state/sync.lock`)
    /// could not be created/opened.
    #[error("could not open lock file `{}`", path.display())]
    LockFileUnavailable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Acquiring the advisory lock on an already-open lock file failed for
    /// a reason other than another process actively holding it (e.g. an
    /// unsupported filesystem) -- distinct from [`AtomicError::LockTimedOut`],
    /// which is the expected "another live process holds it" case.
    #[error("could not acquire the lock at `{}`", path.display())]
    LockAcquireFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Another `gat` process demonstrably held the lock (the OS reported
    /// it as contended) for longer than `LOCK_WAIT`.
    #[error("timed out waiting for the contended lock at `{}`", path.display())]
    LockTimedOut { path: PathBuf },
}

impl AtomicError {
    /// The OS category, when this is an I/O failure rather than lock contention.
    #[must_use]
    pub fn io_kind(&self) -> Option<std::io::ErrorKind> {
        match self {
            Self::DirectoryUnavailable { source, .. }
            | Self::TempFileUnavailable { source, .. }
            | Self::WriteFailed { source, .. }
            | Self::SyncFailed { source, .. }
            | Self::PublishFailed { source, .. }
            | Self::LockFileUnavailable { source, .. }
            | Self::LockAcquireFailed { source, .. } => Some(source.kind()),
            Self::LockTimedOut { .. } => None,
        }
    }
}

/// Result of an atomic filesystem operation.
pub type Result<T> = std::result::Result<T, AtomicError>;

/// How many times [`retry_transient`] repeats a failed rename.
const RENAME_RETRIES: u32 = 10;

/// Whether a rename that failed with `error` can succeed moments later.
///
/// Windows refuses to move or replace a file while another handle has it open
/// without `FILE_SHARE_DELETE`, such as a virus scanner's or an editor's. It
/// reports a sharing violation for the file being moved and "Access is denied"
/// for the one being replaced. Unix renames never fail transiently.
fn is_transient(error: &std::io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    cfg!(windows)
        && (error.kind() == std::io::ErrorKind::PermissionDenied
            || error.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

/// Run `rename`, which publishes at `destination`, retrying transient failures
/// with a short backoff. A directory at `destination` is a real obstruction
/// that Windows reports like a transient one, so it fails at once.
pub(crate) fn retry_transient<T>(
    destination: &Path,
    mut rename: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut attempt = 0;
    loop {
        match rename() {
            Err(error)
                if is_transient(&error) && attempt < RENAME_RETRIES && !destination.is_dir() =>
            {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
            }
            result => return result,
        }
    }
}

/// Rename `from` to `to` through [`retry_transient`].
pub(crate) fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    retry_transient(to, || std::fs::rename(from, to))
}

/// Publish `tmp` at `path` with [`retry_transient`], replacing any file there.
/// The payload is either the open file or a sealed file's proof.
pub(crate) fn persist_with_retry<T>(
    tmp: tempfile::NamedTempFile<T>,
    path: &Path,
) -> std::result::Result<T, tempfile::PersistError<T>> {
    persist_retrying(tmp, path, |tmp, path| tmp.persist(path))
}

/// As [`persist_with_retry`], but fail with
/// [`AlreadyExists`](std::io::ErrorKind::AlreadyExists) instead of replacing
/// anything at `path`.
///
/// Some filesystems, such as FUSE mounts and macOS volumes, support neither an
/// exclusive rename nor hard links. The destination is checked just before an
/// ordinary rename there, which can replace a file created in between.
pub(crate) fn persist_new<T>(
    tmp: tempfile::NamedTempFile<T>,
    path: &Path,
) -> std::result::Result<T, tempfile::PersistError<T>> {
    persist_new_with(tmp, path, |tmp, path| tmp.persist_noclobber(path))
}

fn persist_new_with<T>(
    tmp: tempfile::NamedTempFile<T>,
    path: &Path,
    exclusive: impl Fn(
        tempfile::NamedTempFile<T>,
        &Path,
    ) -> std::result::Result<T, tempfile::PersistError<T>>,
) -> std::result::Result<T, tempfile::PersistError<T>> {
    persist_retrying(tmp, path, |tmp, path| {
        exclusive(tmp, path).or_else(|failed| {
            let vacant = failed.error.kind() != std::io::ErrorKind::AlreadyExists
                && !is_transient(&failed.error)
                && matches!(crate::local_directory::entry_exists(path), Ok(false));
            if vacant {
                failed.file.persist(path)
            } else {
                Err(failed)
            }
        })
    })
}

fn persist_retrying<T>(
    tmp: tempfile::NamedTempFile<T>,
    path: &Path,
    persist: impl Fn(
        tempfile::NamedTempFile<T>,
        &Path,
    ) -> std::result::Result<T, tempfile::PersistError<T>>,
) -> std::result::Result<T, tempfile::PersistError<T>> {
    // A failed attempt hands the file back for the next one.
    let mut pending = Some(tmp);
    retry_transient(path, || {
        let tmp = pending.take().expect("a failed attempt returns its file");
        persist(tmp, path).map_err(|failed| {
            pending = Some(failed.file);
            failed.error
        })
    })
    .map_err(|error| tempfile::PersistError {
        error,
        file: pending.expect("a failed attempt returns its file"),
    })
}

/// Create a private staging file whose published mode follows the umask, like
/// any ordinarily created file. `tempfile` defaults to owner-only access, which
/// a rename would carry over to repository files and shared remotes.
pub(crate) fn publishable_tempfile(
    prefix: &str,
    dir: &Path,
) -> std::io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    builder.tempfile_in(dir)
}

impl From<crate::local_directory::PreparationError> for AtomicError {
    fn from(error: crate::local_directory::PreparationError) -> Self {
        Self::DirectoryUnavailable {
            path: error.path,
            source: error.source,
        }
    }
}

/// The directory holding `path`, created if missing. Staging there keeps the
/// final rename on one filesystem.
pub(crate) fn staging_beside(path: &Path) -> Result<&Path> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::create_dir_all(parent).map_err(|source| {
                AtomicError::DirectoryUnavailable {
                    path: parent.to_path_buf(),
                    source,
                }
            })?;
            Ok(parent)
        }
        _ => Ok(Path::new(".")),
    }
}

/// Lock publication also uses this prefix to identify abandoned files in
/// its reserved staging directory.
pub(crate) const TEMP_PREFIX: &str = ".tmp-";

/// Create a temp file in `staging` for eventual publication at `path`. It
/// takes over the mode of a regular file already there, so a replacement
/// neither widens nor revokes access.
pub(crate) fn create_atomic_tmp(staging: &Path, path: &Path) -> Result<tempfile::NamedTempFile> {
    replacement(staging, path, publishable_tempfile(TEMP_PREFIX, staging))
}

/// Gives a newly `created` temp file the mode of the file it will replace.
fn replacement(
    staging: &Path,
    path: &Path,
    created: std::io::Result<tempfile::NamedTempFile>,
) -> Result<tempfile::NamedTempFile> {
    created
        .and_then(|tmp| inherit_mode(tmp.as_file(), path).map(|()| tmp))
        .map_err(|source| AtomicError::TempFileUnavailable {
            dir: staging.to_path_buf(),
            source,
        })
}

/// Gives `file` the mode of the regular file at `existing`, if there is one.
#[cfg(unix)]
pub(crate) fn inherit_mode(file: &std::fs::File, existing: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    // An unreadable or non-regular destination is left for the rename to report.
    let Some(existing) = std::fs::symlink_metadata(existing)
        .ok()
        .filter(std::fs::Metadata::is_file)
    else {
        return Ok(());
    };
    let mode = |metadata: &std::fs::Metadata| metadata.permissions().mode() & 0o777;
    if mode(&existing) != mode(&file.metadata()?) {
        file.set_permissions(std::fs::Permissions::from_mode(mode(&existing)))?;
    }
    Ok(())
}

/// Permissions here come from the containing directory, not a file mode.
#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "Only Unix files have a mode; callers share one cross-platform API"
)]
pub(crate) const fn inherit_mode(_file: &std::fs::File, _existing: &Path) -> std::io::Result<()> {
    Ok(())
}

fn stage_open(staging: &Path, path: &Path, contents: &[u8]) -> Result<tempfile::NamedTempFile> {
    fill(create_atomic_tmp(staging, path)?, path, contents)
}

fn fill(
    mut tmp: tempfile::NamedTempFile,
    path: &Path,
    contents: &[u8],
) -> Result<tempfile::NamedTempFile> {
    tmp.write_all(contents)
        .map_err(|source| AtomicError::WriteFailed {
            path: tmp.path().to_path_buf(),
            source,
        })?;
    sync_atomic_tmp(&tmp, path)?;
    Ok(tmp)
}

/// Atomically write `contents` to `path`, replacing any file there.
pub(crate) fn write_atomic(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    publish(
        stage_open(staging_beside(path)?, path, contents.as_ref())?,
        path,
    )
    .map(drop)
}

/// As [`write_atomic`], but only the owner can access a file that did not
/// exist before. Use this for files that can hold credentials.
pub(crate) fn write_atomic_private(path: &Path, contents: &str) -> Result<()> {
    let staging = staging_beside(path)?;
    // Temporary files are private unless a mode is requested.
    let private = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(staging);
    let tmp = replacement(staging, path, private)?;
    publish(fill(tmp, path, contents.as_bytes())?, path).map(drop)
}

/// As [`write_atomic`], but the published file is executable by everyone who
/// may read it. Windows has no executable bit.
pub(crate) fn write_atomic_executable(path: &Path, contents: &[u8]) -> Result<()> {
    let tmp = create_atomic_tmp(staging_beside(path)?, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let file = tmp.as_file();
        let marked = file.metadata().and_then(|metadata| {
            let mode = metadata.permissions().mode() & 0o777;
            file.set_permissions(std::fs::Permissions::from_mode(mode | (mode & 0o444) >> 2))
        });
        marked.map_err(|source| AtomicError::WriteFailed {
            path: tmp.path().to_path_buf(),
            source,
        })?;
    }
    publish(fill(tmp, path, contents)?, path).map(drop)
}

fn sync_atomic_tmp(tmp: &tempfile::NamedTempFile, path: &Path) -> Result<()> {
    tmp.as_file()
        .sync_all()
        .map_err(|source| AtomicError::SyncFailed {
            path: path.to_path_buf(),
            source,
        })
}

fn publish<T>(tmp: tempfile::NamedTempFile<T>, path: &Path) -> Result<T> {
    persist_with_retry(tmp, path).map_err(|error| AtomicError::PublishFailed {
        path: path.to_path_buf(),
        source: error.error,
    })
}

/// Create `path` with `contents` unless something already exists there, which
/// is left untouched and unread. Returns whether this call created the file.
/// Exactly one of several racing callers creates it, except on filesystems
/// where [`persist_new`] cannot check and publish in one step.
pub(crate) fn write_atomic_if_absent(path: &Path, contents: &str) -> Result<bool> {
    let tmp = stage_open(staging_beside(path)?, path, contents.as_bytes())?;
    match persist_new(tmp, path) {
        Ok(_) => Ok(true),
        Err(failed) if failed.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(failed) => Err(AtomicError::PublishFailed {
            path: path.to_path_buf(),
            source: failed.error,
        }),
    }
}

/// As [`write_atomic`], but also returns the proof of the bytes just written.
pub(crate) fn write_atomic_with_proof(
    path: &Path,
    contents: impl AsRef<[u8]>,
) -> Result<StatProof> {
    stage_atomic(staging_beside(path)?, path, contents)?.publish(path)
}

/// Write and sync `contents` in `staging` for later publication at `path`.
pub(crate) fn stage_atomic(
    staging: &Path,
    path: &Path,
    contents: impl AsRef<[u8]>,
) -> Result<FinalizedFile> {
    FinalizedFile::new(stage_open(staging, path, contents.as_ref())?, path)
}

/// A closed, fully written temporary file. The temporary path still owns
/// cleanup. Keeping the proof as its payload lets a batch postpone rename
/// without holding one descriptor per object or reopening any path.
pub(crate) struct FinalizedFile(tempfile::NamedTempFile<StatProof>);

impl FinalizedFile {
    /// Sync a fully written file, then seal it.
    pub(crate) fn sync(tmp: tempfile::NamedTempFile, path: &Path) -> Result<Self> {
        sync_atomic_tmp(&tmp, path)?;
        Self::new(tmp, path)
    }

    /// The proof of the staged bytes, which publication preserves.
    pub(crate) fn proof(&self) -> StatProof {
        *self.0.as_file()
    }

    /// All writes, permission changes and durability syncs must be complete.
    /// Capture the proof on the writing handle. A rename (including retries)
    /// preserves size and modification time, so no destination stat is needed.
    fn new(tmp: tempfile::NamedTempFile, path: &Path) -> Result<Self> {
        let metadata = tmp
            .as_file()
            .metadata()
            .map_err(|source| AtomicError::SyncFailed {
                path: path.to_path_buf(),
                source,
            })?;
        let proof = crate::file_state::stat_proof_from_metadata(&metadata).ok_or_else(|| {
            AtomicError::SyncFailed {
                path: path.to_path_buf(),
                source: std::io::Error::other(
                    "temp file metadata does not describe a regular file",
                ),
            }
        })?;
        Ok(Self(tempfile::NamedTempFile::from_parts(
            proof,
            tmp.into_temp_path(),
        )))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn size(&self) -> u64 {
        self.0.as_file().size
    }

    /// Returns the proof of exactly the bytes published.
    pub(crate) fn publish(self, path: &Path) -> Result<StatProof> {
        let proof = publish(self.0, path)?;
        #[cfg(test)]
        tests::after_publish(path);
        Ok(proof)
    }

    /// Attempt to publish without replacing anything. On failure return the
    /// sealed file so the caller can check the destination and fall back to
    /// ordinary publication, including its Windows retries.
    pub(crate) fn try_publish_new(self, path: &Path) -> std::result::Result<StatProof, Self> {
        self.0
            .persist_noclobber(path)
            .map_err(|error| Self(error.file))
    }
}

/// Best-effort sync of a directory's entries after a rename, for callers that
/// remain recoverable if the rename does not survive a power loss.
pub(crate) fn sync_dir(dir: &Path) {
    let _ = crate::directory_sync::DirectorySync::Required.sync(dir);
}

/// How long to wait for another process's advisory lock before giving up.
/// This timeout only activates when
/// another process is *demonstrably alive* (the OS reports the lock as
/// held). A crashed or killed process's lock is released automatically by
/// the OS when its file descriptor closes, so there is no stale-lock
/// stealing here.
const LOCK_WAIT: Duration = Duration::from_secs(10);

thread_local! {
    // Weak handles make the registry non-owning. Each repository retains its
    // own OS lock, and only the final guard releases that lock.
    static HELD_LOCKS: RefCell<HashMap<Arc<PathBuf>, Weak<std::fs::File>>> = RefCell::new(HashMap::new());
}

/// A cooperative, OS advisory-lock-based file lock (`.gat/state/sync.lock`)
/// held across an entire plan+execute, a single materialized-state
/// mutation, or a `gat.lock` shape reshape/entry write, so two overlapping
/// `gat sync`/hook invocations (e.g. a rebase that fires `post-rewrite` per
/// commit), a `gat add`/`rm`/`mv` racing a sync, or any of those racing a
/// `lock.shard_levels` reshape, never interleave their reads and writes of
/// repo-local state.
///
/// Uses `flock(2)` (Unix) or `LockFileEx` (Windows) for true ownership
/// semantics: a live process's lock cannot be stolen by an age heuristic,
/// and a crashed/killed process's lock is released automatically by the OS
/// when its file descriptors close. RAII: dropping the final reentrant
/// guard explicitly releases the advisory lock before closing its handle. Reentrant
/// guards share ownership only within the same thread and canonical repository.
/// Guards cannot move to another thread because the registry is thread-local.
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<gat_io::RepoLock>();
/// ```
pub struct RepoLock {
    file: Rc<std::fs::File>,
    identity: Arc<PathBuf>,
}

impl RepoLock {
    /// Acquire this repository's mutation lock without exposing its path. See
    /// [`crate::CacheLease`] for the order of every lock Gat waits for.
    pub fn acquire_repository(layout: &crate::RepositoryLayout) -> Result<Self> {
        layout.local_directory().ensure()?;
        let identity = layout.local_directory().lock_identity().map_err(|source| {
            AtomicError::DirectoryUnavailable {
                path: layout.cache_root_path().to_path_buf(),
                source,
            }
        })?;
        Self::acquire_at(layout.sync_lock_path(), identity)
    }

    /// Whether this thread already owns `layout`'s lock.
    fn is_held(layout: &crate::RepositoryLayout) -> bool {
        layout
            .local_directory()
            .lock_identity()
            .is_ok_and(|identity| {
                HELD_LOCKS.with(|locks| {
                    locks
                        .borrow()
                        .get(&identity)
                        .is_some_and(|file| file.strong_count() > 0)
                })
            })
    }

    fn acquire_at(path: PathBuf, identity: Arc<PathBuf>) -> Result<Self> {
        if let Some(file) =
            HELD_LOCKS.with(|locks| locks.borrow().get(&identity).and_then(Weak::upgrade))
        {
            return Ok(Self { file, identity });
        }
        staging_beside(&path)?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| AtomicError::LockFileUnavailable {
                path: path.clone(),
                source,
            })?;

        #[cfg(any(test, feature = "test-support"))]
        test_support::notify_acquire_attempt();

        match advisory_lock::acquire(&file, LockMode::Exclusive, LOCK_WAIT) {
            Ok(()) => {
                let file = Rc::new(file);
                HELD_LOCKS.with(|locks| {
                    locks
                        .borrow_mut()
                        .insert(Arc::clone(&identity), Rc::downgrade(&file))
                });
                Ok(Self { file, identity })
            }
            Err(LockWaitError::TimedOut) => Err(AtomicError::LockTimedOut { path }),
            Err(LockWaitError::Io(source)) => Err(AtomicError::LockAcquireFailed { path, source }),
        }
    }
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        if Rc::strong_count(&self.file) == 1 {
            // Closing alone can leave the lock held by a descriptor inherited
            // by a concurrent fork, until that child execs or exits. Unlock the
            // shared open file description as soon as our final guard is done.
            // If unlocking fails, closing the file remains the fallback.
            let _ = self.file.unlock();
            // A guard may outlive the registry during thread-local teardown.
            // The OS lock is still released in that case.
            let _ = HELD_LOCKS.try_with(|locks| locks.borrow_mut().remove(&self.identity));
        }
    }
}

/// Authority to publish configuration. Every repository of a user shares the
/// global scope, so a candidate validated against it needs the user-wide lock
/// besides the repository's own. Nothing else takes the user-wide lock: other
/// operations would make unrelated repositories wait for each other.
pub struct ConfigurationLock {
    // Released before the user-wide lock, which was acquired first.
    _repository: RepoLock,
    global: Result<Option<RepoLock>>,
}

impl ConfigurationLock {
    /// Take the user-wide lock in `global`, then `layout`'s repository lock.
    /// The calling thread must not own the repository lock yet.
    ///
    /// A `global` directory that cannot be locked, such as a read-only home,
    /// only prevents publishing the global scope. See [`Self::for_scope`].
    ///
    /// # Errors
    /// Fails if either lock stays contended or the repository lock is
    /// unusable.
    pub fn acquire(layout: &crate::RepositoryLayout, global: Option<&Path>) -> Result<Self> {
        debug_assert!(
            !RepoLock::is_held(layout),
            "the configuration lock must be taken before the repository lock"
        );
        let global = match global.map(Self::acquire_global).transpose() {
            Err(error @ AtomicError::LockTimedOut { .. }) => return Err(error),
            global => global,
        };
        Ok(Self {
            _repository: RepoLock::acquire_repository(layout)?,
            global,
        })
    }

    /// Require the authority that publishing `scope` needs.
    ///
    /// # Errors
    /// Returns why the user-wide lock could not be used, if `scope` is global.
    pub fn for_scope(self, scope: gat_core::config::ConfigScope) -> Result<Self> {
        if scope == gat_core::config::ConfigScope::Global {
            let global = Ok(self.global?);
            return Ok(Self { global, ..self });
        }
        Ok(self)
    }

    fn acquire_global(directory: &Path) -> Result<RepoLock> {
        let unavailable = |source| AtomicError::DirectoryUnavailable {
            path: directory.to_path_buf(),
            source,
        };
        std::fs::create_dir_all(directory).map_err(unavailable)?;
        let path = std::fs::canonicalize(directory)
            .map_err(unavailable)?
            .join("configuration.lock");
        RepoLock::acquire_at(path.clone(), Arc::new(path))
    }
}

/// Test-only synchronization hook for deterministically proving that a
/// concurrent `RepoLock::acquire_repository` call on another thread has actually
/// reached the OS-level lock boundary (i.e. is about to make, or is
/// retrying, its `try_lock_exclusive` call) rather than guessing with a
/// fixed sleep. Registrations are keyed per-`ThreadId` in a shared map, so
/// two `#[test]` functions running concurrently (as `cargo test` does by
/// default) can each install their own hook for their own target thread
/// without one overwriting the other's -- unlike a single global slot,
/// which would let one test's registration clobber another's and cause the
/// unrelated test to hang waiting on a notification that never arrives.
/// Gated on the `test-support` feature (in addition to `cfg(test)`) so
/// the root `gat` crate's own tests -- which link `gat-io` as an ordinary
/// (non-test) dependency and so cannot see another crate's `#[cfg(test)]`
/// items directly -- can still install and observe this instrumentation
/// via `gat-io = { path = "gat-io", features = ["test-support"] }` in
/// `[dev-dependencies]`; Cargo's feature unification then activates it
/// for every build of `gat-io` in that same `cargo test` invocation.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::mpsc::Sender;
    use std::thread::ThreadId;

    static ACQUIRE_ATTEMPT_HOOKS: Mutex<Option<HashMap<ThreadId, Sender<()>>>> = Mutex::new(None);

    /// RAII guard that removes this test's own hook registration when
    /// dropped -- including on panic/unwind -- so a failing assertion in
    /// one test can never leave a stale entry behind for a later test that
    /// happens to reuse the same `ThreadId`.
    struct AcquireAttemptHookGuard(ThreadId);

    impl Drop for AcquireAttemptHookGuard {
        fn drop(&mut self) {
            if let Some(map) = ACQUIRE_ATTEMPT_HOOKS.lock().unwrap().as_mut() {
                map.remove(&self.0);
            }
        }
    }

    /// Install `sender` so `super::RepoLock::acquire_repository` notifies it the
    /// first time it's called on `thread_id`, for the duration of `f`.
    /// Only this thread's own registration is ever installed or removed,
    /// so this is safe to call from multiple tests running in parallel.
    ///
    /// # Panics
    /// Panics if the hook registry mutex is poisoned.
    pub fn with_acquire_attempt_hook<T>(
        thread_id: ThreadId,
        sender: Sender<()>,
        f: impl FnOnce() -> T,
    ) -> T {
        ACQUIRE_ATTEMPT_HOOKS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(thread_id, sender);
        let _guard = AcquireAttemptHookGuard(thread_id);
        f()
    }

    /// # Panics
    /// Panics if the hook registry mutex is poisoned.
    pub fn notify_acquire_attempt() {
        if let Some(sender) = ACQUIRE_ATTEMPT_HOOKS
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|map| map.get(&std::thread::current().id()))
        {
            let _ = sender.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_local_guard_releases_lock_after_registry_teardown() {
        thread_local! {
            static GUARD: RefCell<Option<RepoLock>> = const { RefCell::new(None) };
        }
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let worker_layout = layout.clone();
        std::thread::spawn(move || {
            // Initialize the guard slot first so its destructor runs after
            // the registry's destructor on thread exit.
            GUARD.with(|slot| {
                *slot.borrow_mut() = Some(RepoLock::acquire_repository(&worker_layout).unwrap());
            });
        })
        .join()
        .unwrap();
        let probe = std::fs::OpenOptions::new()
            .write(true)
            .open(layout.sync_lock_path())
            .unwrap();
        probe.try_lock().unwrap();
    }

    #[test]
    fn nested_locks_for_different_repositories_initialize_and_lock_each_repository() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let a = crate::RepositoryLayout::at(a.path().to_path_buf());
        let b = crate::RepositoryLayout::at(b.path().to_path_buf());
        let _a = RepoLock::acquire_repository(&a).unwrap();
        let _b = RepoLock::acquire_repository(&b).unwrap();
        assert_eq!(
            std::fs::read(b.cache_root_path().join(".gitignore")).unwrap(),
            b"*\n"
        );
        let probe = std::fs::OpenOptions::new()
            .write(true)
            .open(b.sync_lock_path())
            .unwrap();
        assert!(matches!(
            probe.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    }

    #[test]
    fn dropping_outer_guard_keeps_the_os_lock_until_the_last_nested_guard() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let outer = RepoLock::acquire_repository(&layout).unwrap();
        let inner = RepoLock::acquire_repository(&layout).unwrap();
        drop(outer);
        let probe = std::fs::OpenOptions::new()
            .write(true)
            .open(layout.sync_lock_path())
            .unwrap();
        assert!(matches!(
            probe.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(inner);
        probe.try_lock().unwrap();
        assert!(HELD_LOCKS.with(|locks| locks.borrow().is_empty()));
    }

    #[cfg(unix)]
    #[test]
    fn last_guard_releases_lock_while_a_duplicate_descriptor_remains_open() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let outer = RepoLock::acquire_repository(&layout).unwrap();
        let inner = RepoLock::acquire_repository(&layout).unwrap();
        // A concurrent fork can retain this same open file description until
        // exec closes it. Duplicate it directly to reproduce that deterministically.
        let duplicate = outer.file.try_clone().unwrap();
        let probe = std::fs::OpenOptions::new()
            .write(true)
            .open(layout.sync_lock_path())
            .unwrap();
        drop(outer);
        assert!(matches!(
            probe.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(inner);
        probe.try_lock().unwrap();
        drop(duplicate);
    }

    #[cfg(unix)]
    #[test]
    fn published_files_follow_the_umask() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let mode = |name: &str| {
            let path = temp.path().join(name);
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        std::fs::File::create(temp.path().join("ordinary")).unwrap();
        write_atomic(&temp.path().join("published"), "contents").unwrap();
        assert_eq!(mode("published"), mode("ordinary"));
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_file_preserves_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        for mode in [0o600, 0o664, 0o444] {
            std::fs::write(&path, "before").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            for (write, contents) in [
                (
                    (|path, contents| write_atomic(path, contents))
                        as fn(&Path, &str) -> Result<()>,
                    "after",
                ),
                (write_atomic_private, "private"),
            ] {
                write(&path, contents).unwrap();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
                let actual = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(actual, mode);
            }
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn a_failed_persist_returns_its_file_for_reuse() {
        let temp = tempfile::tempdir().unwrap();
        let obstruction = temp.path().join("directory");
        std::fs::create_dir(&obstruction).unwrap();
        let tmp = publishable_tempfile(".tmp-", temp.path()).unwrap();
        std::fs::write(tmp.path(), "contents").unwrap();
        let failed = persist_with_retry(tmp, &obstruction).unwrap_err();
        let path = temp.path().join("file");
        persist_with_retry(failed.file, &path).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"contents");
    }

    #[test]
    fn only_windows_retries_a_file_that_another_handle_keeps_open() {
        let temp = tempfile::tempdir().unwrap();
        let sharing_violation = 32;
        let mut attempts = 0;
        let result = retry_transient(&temp.path().join("file"), || {
            attempts += 1;
            if attempts == 1 {
                return Err(std::io::Error::from_raw_os_error(sharing_violation));
            }
            Ok(())
        });
        assert_eq!(result.is_ok(), cfg!(windows));
        assert_eq!(attempts, if cfg!(windows) { 2 } else { 1 });
    }

    #[test]
    fn new_files_are_published_without_an_exclusive_rename() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        let publish = |contents: &str| {
            let tmp = publishable_tempfile(".tmp-", temp.path()).unwrap();
            std::fs::write(tmp.path(), contents).unwrap();
            persist_new_with(tmp, &path, |file, _| {
                Err(tempfile::PersistError {
                    error: std::io::ErrorKind::Unsupported.into(),
                    file,
                })
            })
            .map(drop)
            .map_err(|failed| failed.error.kind())
        };
        assert_eq!(publish("first"), Ok(()));
        assert_eq!(publish("second"), Err(std::io::ErrorKind::Unsupported));
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert!(temp_file_leftovers(temp.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn repository_aliases_share_the_same_reentrant_lock() {
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repository");
        std::fs::create_dir(&repository).unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&repository, &alias).unwrap();
        let layout = crate::RepositoryLayout::at(repository);
        let alias = crate::RepositoryLayout::at(alias);
        let first = RepoLock::acquire_repository(&layout).unwrap();
        let second = RepoLock::acquire_repository(&alias).unwrap();
        assert!(Rc::ptr_eq(&first.file, &second.file));
    }

    #[test]
    #[cfg(unix)]
    fn write_atomic_reports_permission_denied_for_an_unwritable_parent_directory() {
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locked-down");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let err = write_atomic(&dir.join("f.txt"), "hello").unwrap_err();
        assert!(matches!(
            err,
            AtomicError::TempFileUnavailable {
                source,
                ..
            } if source.kind() == std::io::ErrorKind::PermissionDenied
        ));

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `write_atomic_with_proof`'s returned proof describes
    /// exactly the bytes published -- correct size, and a live no-follow
    /// stat of the destination still exactly matches it (POSIX
    /// `rename(2)` never changes size/mtime, so a proof minted from the
    /// pre-rename temp file is exactly as valid as a post-rename stat
    /// would be).
    #[test]
    fn write_atomic_with_proof_returns_a_proof_describing_the_published_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        let published = write_atomic_with_proof(&path, "hello, proof").unwrap();

        assert_eq!(published.size, "hello, proof".len() as u64);
        assert_eq!(
            crate::file_state::observe_regular_file_no_follow(&path),
            Some(published)
        );
    }

    fn temp_file_leftovers(dir: &Path) -> Vec<std::fs::DirEntry> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect()
    }

    type AfterPublish = Box<dyn FnOnce(&Path)>;

    thread_local! {
        // Each test owns its callback; taking it before invocation also allows
        // the replacement writer to use the same publication helper.
        static AFTER_PUBLISH: std::cell::RefCell<Option<AfterPublish>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_publish(path: &Path) {
        let callback = AFTER_PUBLISH.with(|slot| slot.borrow_mut().take());
        if let Some(callback) = callback {
            callback(path);
        }
    }

    /// Force a replacement after the original rename but before its proof
    /// returns. This tests the metadata race without saturating Windows rename
    /// retries with unrelated publication contention.
    #[test]
    fn write_atomic_with_proof_never_reports_a_racing_writers_metadata() {
        struct ClearHook;
        impl Drop for ClearHook {
            fn drop(&mut self) {
                AFTER_PUBLISH.with(|slot| slot.borrow_mut().take());
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        let original = "original";
        let replacement = "a different writer's longer replacement";
        let _clear_hook = ClearHook;
        AFTER_PUBLISH.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |path| {
                write_atomic_with_proof(path, replacement).unwrap();
            }));
        });

        let published = write_atomic_with_proof(&path, original).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        let current = crate::file_state::observe_regular_file_no_follow(&path).unwrap();
        assert_eq!(current.size, replacement.len() as u64);
        assert_eq!(published.size, original.len() as u64);
        assert_ne!(published, current);
    }

    #[test]
    fn write_atomic_creates_file_with_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        write_atomic(&path, "hello").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
    }

    #[test]
    fn write_atomic_creates_missing_parent_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a/b/c/f.txt");
        write_atomic(&path, "nested").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "nested");
    }

    #[test]
    fn write_atomic_overwrites_existing_file_completely() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        write_atomic(&path, "first, much longer content").unwrap();
        write_atomic(&path, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
    }

    #[test]
    fn write_atomic_leaves_no_leftover_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        write_atomic(&path, "content").unwrap();
        let leftovers = temp_file_leftovers(tmp.path());
        assert!(leftovers.is_empty(), "leftover entries: {leftovers:?}");
    }

    #[test]
    fn write_atomic_from_concurrent_threads_never_corrupts_the_file() {
        // Many threads race to write the same path concurrently with
        // distinct, easily-distinguished contents. Whichever writer wins,
        // the file must always be one writer's complete, uncorrupted
        // content -- never a torn mix of two, and never left as a stray
        // temp file due to a fixed/colliding temp name.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        let candidates: Vec<String> = (0..16).map(|i| "x".repeat(1000 + i)).collect();
        std::thread::scope(|s| {
            for content in &candidates {
                let path = &path;
                s.spawn(move || write_atomic(path, content).unwrap());
            }
        });
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(
            candidates.iter().any(|c| c == &stored),
            "final content wasn't any single writer's complete output"
        );
        let leftovers = temp_file_leftovers(tmp.path());
        assert!(leftovers.is_empty(), "leftover entries: {leftovers:?}");
    }

    #[test]
    fn write_atomic_if_absent_creates_a_missing_file_and_reports_true() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        let created = write_atomic_if_absent(&path, "hello").unwrap();
        assert!(created);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
    }

    #[test]
    fn write_atomic_if_absent_never_overwrites_an_existing_file_and_reports_false() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        std::fs::write(&path, "original").unwrap();
        let created = write_atomic_if_absent(&path, "would-be-overwrite").unwrap();
        assert!(!created);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
    }

    #[test]
    fn write_atomic_if_absent_creates_missing_parent_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a/b/c/f.txt");
        let created = write_atomic_if_absent(&path, "nested").unwrap();
        assert!(created);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "nested");
    }

    #[test]
    fn write_atomic_if_absent_leaves_no_leftover_temp_files_whether_created_or_not() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        write_atomic_if_absent(&path, "first").unwrap();
        write_atomic_if_absent(&path, "second").unwrap();
        let leftovers = temp_file_leftovers(tmp.path());
        assert!(leftovers.is_empty(), "leftover entries: {leftovers:?}");
    }

    /// A deterministic creation race: many threads race to
    /// `write_atomic_if_absent` the same path with distinct,
    /// easily-distinguished contents. Exactly one call across the whole
    /// race must report `created == true`, and the file's final content
    /// must be exactly that one winner's content -- proving the
    /// create-if-absent semantics hold under real concurrency, not just
    /// when called strictly before-or-after an existence check.
    #[test]
    fn write_atomic_if_absent_under_concurrent_racing_writers_exactly_one_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        let candidates: Vec<String> = (0..16).map(|i| format!("winner-{i}")).collect();

        let results: Vec<(String, bool)> = std::thread::scope(|s| {
            #[allow(
                clippy::needless_collect,
                reason = "Spawn every worker before joining any of them so the test exercises concurrent execution"
            )]
            let handles: Vec<_> = candidates
                .iter()
                .map(|content| {
                    let path = &path;
                    s.spawn(move || {
                        (
                            content.clone(),
                            write_atomic_if_absent(path, content).unwrap(),
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let winners: Vec<&(String, bool)> =
            results.iter().filter(|(_, created)| *created).collect();
        assert_eq!(
            winners.len(),
            1,
            "exactly one racing writer must create the file, got: {results:?}"
        );
        let stored = std::fs::read_to_string(&path).unwrap();
        assert_eq!(stored, winners[0].0);
    }
}
