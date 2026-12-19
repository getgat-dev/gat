//! Synchronous file publication capabilities. Call only from admitted local work.
//!
//! Staging owns a separate copy, atomically renamed over a regular destination.
//! Parent-directory sync after mkdir and rename uses the remote’s configured policy.
//! Parent directories must be trusted; checking a leaf does not prevent concurrent
//! parent substitution.

use super::RemoteClient;
use crate::directory_sync::DirectorySync;
use gat_core::oid::Oid;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Called after staging reports a missing parent. Try mkdir directly so a
/// fresh shard needs no separate existence check. Other workers can race it.
fn create_missing_directory(
    path: &Path,
    sync_parent: &impl Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing root"))?;
    let created = match std::fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_missing_directory(parent, sync_parent)?;
            std::fs::create_dir(path)
        }
        result => result,
    };
    match created {
        Ok(()) => sync_parent(parent),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {
            sync_parent(parent)
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileWritePhase {
    Cancelled,
    Stage,
    Copy,
    Sync,
    Publish,
    Cleanup,
    DirectorySync,
}

/// Physical failure, including whether the final name was already published.
/// Sources must be mapped structurally, never rendered as user-facing text.
#[derive(Debug, thiserror::Error)]
#[error("file object write failed")]
pub struct FileWriteError {
    pub phase: FileWritePhase,
    #[source]
    pub source: io::Error,
    pub cleanup: Option<io::Error>,
}

impl FileWriteError {
    /// Only parent-directory durability work happens after atomic publication.
    #[must_use]
    pub const fn is_published(&self) -> bool {
        match self.phase {
            FileWritePhase::DirectorySync => true,
            FileWritePhase::Cancelled
            | FileWritePhase::Stage
            | FileWritePhase::Copy
            | FileWritePhase::Sync
            | FileWritePhase::Publish
            | FileWritePhase::Cleanup => false,
        }
    }
}

/// No I/O or payload allocation occurs during preparation.
pub struct PreparedFileWrite {
    directory_sync: DirectorySync,
    destination: PathBuf,
    size: u64,
}

pub struct PreparedFilePresence(PathBuf);

/// Includes the sole copy buffer and inline incremental hash/ingest storage.
/// Path/handle metadata and allocator overhead are not payload allocations.
const RECEIVE_BUFFER_BYTES: usize =
    super::TRANSFER_CHUNK_SIZE + std::mem::size_of::<crate::CacheIngest>();

pub struct PreparedFileRead {
    source: PathBuf,
    oid: Oid,
}

#[derive(Debug, thiserror::Error)]
pub enum FileReceiveError {
    #[error("file receive cancelled")]
    Cancelled,
    #[error("file receive source failed")]
    Remote(#[source] super::RemoteError),
    #[error("file receive cache failed")]
    Cache(#[source] crate::CacheError),
}

impl PreparedFileRead {
    /// Open once, then read/hash/append to EOF using one reusable buffer. Type
    /// checks do not discover transfer ranges or choose a tiny-object pipeline.
    /// Parent directories are trusted; path checks cannot prevent substitution
    /// races. The opened handle is also checked before reading any content.
    pub fn receive(
        self,
        cache: crate::CacheWriter,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<crate::ExpectedIngest, FileReceiveError> {
        if cancelled() {
            return Err(FileReceiveError::Cancelled);
        }
        #[cfg(test)]
        tests::record(|counts| counts.metadata += 1);
        let metadata = std::fs::symlink_metadata(&self.source).map_err(Self::remote_error)?;
        if !metadata.is_file() {
            return Err(Self::remote_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "object is not a regular file",
            )));
        }
        if cancelled() {
            return Err(FileReceiveError::Cancelled);
        }
        #[cfg(test)]
        tests::record(|counts| counts.source_opens += 1);
        #[cfg(any(test, feature = "test-support"))]
        crate::file_state::read_test_hooks::fire_before_read(&self.source);
        let source = std::fs::File::open(&self.source).map_err(Self::remote_error)?;
        #[cfg(test)]
        tests::record(|counts| counts.metadata += 1);
        let metadata = source.metadata().map_err(Self::remote_error)?;
        if !metadata.is_file() {
            return Err(Self::remote_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "opened object is not a regular file",
            )));
        }
        if cancelled() {
            return Err(FileReceiveError::Cancelled);
        }
        let buffer_bytes = usize::try_from(metadata.len())
            .unwrap_or(usize::MAX)
            .clamp(1, super::TRANSFER_CHUNK_SIZE);
        self.receive_reader(source, cache, cancelled, buffer_bytes)
    }

    fn remote_error(source: io::Error) -> FileReceiveError {
        FileReceiveError::Remote(super::classify_file_io_error(
            source,
            "file object read failed",
        ))
    }

    fn receive_reader(
        self,
        mut source: impl Read,
        cache: crate::CacheWriter,
        cancelled: impl Fn() -> bool,
        buffer_bytes: usize,
    ) -> Result<crate::ExpectedIngest, FileReceiveError> {
        let mut ingest = cache.begin_ingest().map_err(FileReceiveError::Cache)?;
        let mut buffer = vec![0; buffer_bytes];
        #[cfg(test)]
        tests::record(|counts| {
            counts.buffers += 1;
            counts.buffer_capacity += buffer.capacity();
        });
        loop {
            if cancelled() {
                return Err(FileReceiveError::Cancelled);
            }
            let count = match source.read(&mut buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result.map_err(Self::remote_error)?,
            };
            if count == 0 {
                break;
            }
            ingest
                .append(&buffer[..count])
                .map_err(FileReceiveError::Cache)?;
        }
        drop(source);
        drop(buffer);
        ingest
            .finish_unless_cancelled(self.oid, cancelled)
            .map_err(FileReceiveError::Cache)?
            .ok_or(FileReceiveError::Cancelled)
    }
}

impl PreparedFilePresence {
    /// Metadata only: no content opens, timestamps, or extended attributes.
    /// A symlink is not an object, including a dangling symlink.
    pub fn check(self) -> io::Result<bool> {
        self.check_with(|path| std::fs::symlink_metadata(path))
    }

    fn check_with(
        self,
        metadata: impl FnOnce(&Path) -> io::Result<std::fs::Metadata>,
    ) -> io::Result<bool> {
        #[cfg(test)]
        tests::record(|counts| counts.metadata += 1);
        match metadata(&self.0) {
            Ok(metadata) if metadata.is_file() => Ok(true),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "object is not a regular file",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FileUploadError {
    #[error("file upload cancelled")]
    Cancelled,
    #[error("cache source open failed")]
    CacheOpen(#[source] crate::CacheObjectOpenError),
    #[error("cache source read failed")]
    CacheRead {
        #[source]
        source: io::Error,
        cleanup: Option<FileWriteError>,
    },
    #[error("file publication failed")]
    Write(#[source] FileWriteError),
}

/// See [`RemoteClient::presence_batch_limit`].
const FILE_PRESENCE_BATCH: usize = 16;

impl RemoteClient {
    /// Physical presence grouping, without changing logical per-object admission.
    ///
    /// A file check is one `lstat`, so a batch amortizes the blocking-worker
    /// hand-off on fast local disks, while several batches per remote keep
    /// latency-bound mounts (NFS, SMB, 9P) from serializing every check
    /// behind one worker. With the default 128 presence admissions per
    /// remote, 16 runs up to eight workers per remote.
    #[must_use]
    pub fn presence_batch_limit(&self) -> usize {
        if self.backend.file_root.is_some() {
            FILE_PRESENCE_BATCH
        } else {
            1
        }
    }

    #[must_use]
    pub fn download_buffer_bytes(&self) -> usize {
        if self.backend.file_root.is_some() {
            RECEIVE_BUFFER_BYTES
        } else {
            super::DOWNLOAD_BUFFER_BYTES
        }
    }

    /// Pure preparation; physical work starts only after local admission.
    #[must_use]
    pub(super) fn prepare_file_read(&self, oid: Oid) -> Option<PreparedFileRead> {
        self.file_object_path(&oid)
            .map(|source| PreparedFileRead { source, oid })
    }

    #[must_use]
    pub fn prepare_file_presence(&self, oid: &Oid) -> Option<PreparedFilePresence> {
        self.file_object_path(oid).map(PreparedFilePresence)
    }

    /// Select the filesystem capability without exposing its resolved root.
    /// The operator's canonical root preserves query-root and platform handling.
    #[must_use]
    pub(super) fn prepare_file_write(&self, oid: &Oid, size: u64) -> Option<PreparedFileWrite> {
        self.file_object_path(oid)
            .map(|destination| PreparedFileWrite {
                destination,
                size,
                directory_sync: self.backend.directory_sync,
            })
    }

    fn file_object_path(&self, oid: &Oid) -> Option<PathBuf> {
        self.backend
            .file_root
            .as_deref()
            .map(|root| crate::cache::layout::object_path(root, oid))
    }
}

impl PreparedFileWrite {
    /// One reusable buffer, including a byte for detecting growth of tiny files.
    #[must_use]
    pub fn buffer_bytes(&self) -> usize {
        super::upload_buffer_bytes(self.size)
    }

    /// One admitted worker owns the source, staging, copy buffer and cleanup.
    /// No nested dispatch, whole-file buffering, or network work occurs here.
    pub fn upload(
        self,
        source: crate::CacheObject,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<(), FileUploadError> {
        if cancelled() {
            return Err(FileUploadError::Cancelled);
        }
        #[cfg(test)]
        tests::record(|counts| counts.source_opens += 1);
        let mut source = source.open().map_err(FileUploadError::CacheOpen)?;
        if cancelled() {
            return Err(FileUploadError::Cancelled);
        }
        let buffer_bytes = self.buffer_bytes();
        let mut writer = self.begin().map_err(FileUploadError::Write)?;
        let mut buffer = vec![0; buffer_bytes];
        #[cfg(test)]
        tests::record(|counts| {
            counts.buffers += 1;
            counts.buffer_capacity += buffer.capacity();
        });
        loop {
            if cancelled() {
                return Err(FileUploadError::Write(writer.fail(
                    FileWritePhase::Cancelled,
                    io::Error::from(io::ErrorKind::Interrupted),
                )));
            }
            let count = match source.read(&mut buffer) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(FileUploadError::CacheRead {
                        source,
                        cleanup: writer.abort().err(),
                    });
                }
            };
            if count == 0 {
                break;
            }
            if !matches!(writer.state, CopyState::Copying(remaining) if count as u64 <= remaining) {
                return Err(FileUploadError::CacheRead {
                    source: io::Error::new(io::ErrorKind::InvalidData, "cache source grew"),
                    cleanup: writer.abort().err(),
                });
            }
            if let Err(source) = writer.append(&buffer[..count]) {
                return Err(FileUploadError::Write(
                    writer.fail(FileWritePhase::Copy, source),
                ));
            }
        }
        drop(source);
        if !matches!(writer.state, CopyState::Copying(0)) {
            return Err(FileUploadError::CacheRead {
                source: io::Error::new(io::ErrorKind::UnexpectedEof, "cache source shrank"),
                cleanup: writer.abort().err(),
            });
        }
        writer
            .finish_checked(cancelled)
            .map_err(FileUploadError::Write)
    }

    /// Start after local admission. Staging is beside the final name, including
    /// when the object directory is itself a mount point.
    #[allow(
        clippy::missing_panics_doc,
        reason = "Object destinations are constructed with a parent directory"
    )]
    pub fn begin(self) -> Result<FileObjectWriter, FileWriteError> {
        self.begin_with(DirectorySync::sync)
    }

    /// `sync_directory` syncs a created directory's parent under the remote's
    /// [`DirectorySync`] mode.
    fn begin_with(
        self,
        sync_directory: impl Fn(DirectorySync, &Path) -> io::Result<()>,
    ) -> Result<FileObjectWriter, FileWriteError> {
        let parent = self.destination.parent().expect("object key has a parent");
        let stage = || {
            #[cfg(test)]
            tests::record(|counts| counts.staging_opens += 1);
            tempfile::Builder::new()
                .prefix(".gat-upload-")
                .tempfile_in(parent)
        };
        // Existing object directories need only the staging open. Create and
        // sync missing parents before retrying ENOENT once.
        let temporary = stage()
            .or_else(|error| {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(error);
                }
                create_missing_directory(parent, &|dir| sync_directory(self.directory_sync, dir))?;
                stage()
            })
            .map_err(|source| FileWriteError {
                phase: FileWritePhase::Stage,
                source,
                cleanup: None,
            })?;
        Ok(FileObjectWriter {
            directory_sync: self.directory_sync,
            temporary,
            destination: self.destination,
            state: CopyState::Copying(self.size),
        })
    }
}

/// Owns a private staging file. Explicit abort reports cleanup
/// errors; Drop is a best-effort fallback, not the normal cancellation path.
pub struct FileObjectWriter {
    directory_sync: DirectorySync,
    temporary: tempfile::NamedTempFile,
    destination: PathBuf,
    state: CopyState,
}

/// Only a healthy copy carries a remaining-byte budget. Failed copies can
/// still be aborted, but cannot resume or proceed to publication.
enum CopyState {
    Copying(u64),
    Failed,
}

impl FileObjectWriter {
    /// Source identity verification remains the caller's responsibility.
    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let CopyState::Copying(remaining) = self.state else {
            return Err(io::Error::other("copy previously failed"));
        };
        // Poison before attempting I/O: even a partially written chunk must
        // never leave the staging file eligible for publication.
        self.state = CopyState::Failed;
        let remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "source grew"))?;
        self.temporary.write_all(bytes)?;
        self.state = CopyState::Copying(remaining);
        Ok(())
    }

    /// Preserve a primary failure while explicitly disposing of staging.
    #[must_use]
    fn fail(self, phase: FileWritePhase, source: io::Error) -> FileWriteError {
        FileWriteError {
            phase,
            source,
            cleanup: self.temporary.close().err(),
        }
    }

    pub fn abort(self) -> Result<(), FileWriteError> {
        self.temporary.close().map_err(|source| FileWriteError {
            phase: FileWritePhase::Cleanup,
            source,
            cleanup: None,
        })
    }

    /// Check cancellation immediately before calling this method. Once started,
    /// publication and cleanup must drain. Publication atomically replaces existing
    /// regular files; source verification remains the caller's responsibility.
    pub fn finish(self) -> Result<(), FileWriteError> {
        self.finish_checked(|| false)
    }

    fn finish_checked(self, cancelled: impl Fn() -> bool) -> Result<(), FileWriteError> {
        self.finish_with(cancelled, std::fs::File::sync_all, DirectorySync::sync)
    }

    // Narrow operation seams keep durability/cleanup faults fixture-owned.
    // `sync_directory` syncs the destination's parent under the remote's
    // [`DirectorySync`] mode.
    fn finish_with(
        self,
        cancelled: impl Fn() -> bool,
        sync_file: impl FnOnce(&std::fs::File) -> io::Result<()>,
        sync_directory: impl FnOnce(DirectorySync, &Path) -> io::Result<()>,
    ) -> Result<(), FileWriteError> {
        if cancelled() {
            return Err(self.fail(
                FileWritePhase::Cancelled,
                io::Error::from(io::ErrorKind::Interrupted),
            ));
        }
        match self.state {
            CopyState::Failed => {
                return Err(self.fail(
                    FileWritePhase::Copy,
                    io::Error::other("copy previously failed"),
                ));
            }
            CopyState::Copying(0) => {}
            CopyState::Copying(_) => {
                return Err(self.fail(
                    FileWritePhase::Copy,
                    io::Error::new(io::ErrorKind::UnexpectedEof, "source shrank"),
                ));
            }
        }
        if let Err(source) = sync_file(self.temporary.as_file()) {
            return Err(self.fail(FileWritePhase::Sync, source));
        }
        if cancelled() {
            return Err(self.fail(
                FileWritePhase::Cancelled,
                io::Error::from(io::ErrorKind::Interrupted),
            ));
        }
        // Preserve rejection of non-file destinations. Rename never follows a
        // leaf symlink, even if the entry changes after this check.
        match std::fs::symlink_metadata(&self.destination) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(self.fail(
                    FileWritePhase::Publish,
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "destination is not a regular file",
                    ),
                ));
            }
            Ok(_) => {}
            Err(source) if source.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(self.fail(FileWritePhase::Publish, source)),
        }
        match crate::atomic::persist_with_retry(self.temporary, &self.destination) {
            Ok(_) => {
                let parent = self.destination.parent().expect("object parent");
                sync_directory(self.directory_sync, parent).map_err(|source| FileWriteError {
                    phase: FileWritePhase::DirectorySync,
                    source,
                    cleanup: None,
                })
            }
            Err(error) => {
                let cleanup = error.file.close().err();
                Err(FileWriteError {
                    phase: FileWritePhase::Publish,
                    source: error.error,
                    cleanup,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    // Counts capability operations, not syscalls inside std/tempfile/cache or
    // directory creation. These synchronous fixtures stay on one test thread.
    pub(super) struct WorkCounts {
        pub source_opens: usize,
        pub staging_opens: usize,
        pub metadata: usize,
        pub buffers: usize,
        pub buffer_capacity: usize,
    }

    thread_local! {
        static WORK: std::cell::Cell<WorkCounts> = const { std::cell::Cell::new(WorkCounts {
            source_opens: 0, staging_opens: 0, metadata: 0, buffers: 0, buffer_capacity: 0,
        }) };
    }

    pub(super) fn record(update: impl FnOnce(&mut WorkCounts)) {
        WORK.with(|cell| {
            let mut counts = cell.get();
            update(&mut counts);
            cell.set(counts);
        });
    }

    fn count_work<T>(work: impl FnOnce() -> T) -> (T, WorkCounts) {
        WORK.set(WorkCounts::default());
        let result = work();
        (result, WORK.take())
    }

    #[test]
    fn presence_performs_one_metadata_check_and_preserves_io_errors() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("object");
        std::fs::write(&path, b"object").unwrap();
        let (result, counts) = count_work(|| PreparedFilePresence(path.clone()).check());
        assert!(result.unwrap());
        assert_eq!(
            counts,
            WorkCounts {
                metadata: 1,
                ..WorkCounts::default()
            }
        );
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Other,
        ] {
            let (result, counts) = count_work(|| {
                PreparedFilePresence(path.clone()).check_with(|_| Err(io::Error::from(kind)))
            });
            if kind == io::ErrorKind::NotFound {
                assert!(!result.unwrap());
            } else {
                assert_eq!(result.unwrap_err().kind(), kind);
            }
            assert_eq!(
                counts,
                WorkCounts {
                    metadata: 1,
                    ..WorkCounts::default()
                }
            );
        }
    }

    #[test]
    fn file_capability_has_no_handle_clones_xattrs_or_nested_dispatch() {
        // Structural guard complements operation counters: do not add unused
        // zero counters for operations this capability deliberately cannot do.
        let production = include_str!("file.rs")
            .split("\nmod tests {")
            .next()
            .unwrap();
        for forbidden in ["try_clone(", "xattr::", "spawn_blocking(", "block_on("] {
            assert!(
                !production.contains(forbidden),
                "unexpected operation: {forbidden}"
            );
        }
    }

    #[test]
    fn fused_transfer_work_is_constant_across_buffer_boundaries() {
        let chunk = super::super::TRANSFER_CHUNK_SIZE;
        for size in [0, 7, chunk - 1, chunk, chunk + 1, 3 * chunk + 17] {
            let source_cache = tempfile::tempdir().unwrap();
            let remote = tempfile::tempdir().unwrap();
            let local = tempfile::tempdir().unwrap();
            let bytes = vec![42; size];
            let oid = Oid::from_bytes(*blake3::hash(&bytes).as_bytes());
            let source = cached(source_cache.path(), &bytes);
            let (result, counts) =
                count_work(|| prepare(remote.path(), size as u64).upload(source, || false));
            result.unwrap();
            assert_eq!(
                counts,
                WorkCounts {
                    source_opens: 1,
                    staging_opens: 1,
                    buffers: 1,
                    buffer_capacity: (size + 1).min(chunk),
                    ..WorkCounts::default()
                }
            );
            let cache =
                crate::RepositoryLayout::at(local.path().to_owned()).resolve_cache_root(None);
            let read = PreparedFileRead {
                source: remote.path().join("object"),
                oid,
            };
            let (result, counts) = count_work(|| read.receive(cache.writer(), || false));
            assert!(matches!(
                result.unwrap(),
                crate::ExpectedIngest::Published { .. }
            ));
            assert_eq!(
                counts,
                WorkCounts {
                    source_opens: 1,
                    metadata: 2,
                    buffers: 1,
                    buffer_capacity: size.max(1).min(chunk),
                    ..WorkCounts::default()
                }
            );
            assert!(cache.presence().contains(&oid));
        }
    }

    fn read_fixture(root: &Path, bytes: &[u8], oid: Oid) -> PreparedFileRead {
        let source = root.join("source");
        std::fs::write(&source, bytes).unwrap();
        PreparedFileRead { source, oid }
    }

    #[test]
    fn receive_size_hint_never_limits_eof_or_expected_oid_validation() {
        let bytes = b"more bytes than the size hint";
        for expected_full_body in [false, true] {
            let remote = tempfile::tempdir().unwrap();
            let local = tempfile::tempdir().unwrap();
            let cache =
                crate::RepositoryLayout::at(local.path().to_owned()).resolve_cache_root(None);
            let expected = if expected_full_body {
                bytes.as_slice()
            } else {
                &bytes[..1]
            };
            let oid = Oid::from_bytes(*blake3::hash(expected).as_bytes());
            let read = read_fixture(remote.path(), bytes, oid);
            let result = read
                .receive_reader(std::io::Cursor::new(bytes), cache.writer(), || false, 1)
                .unwrap();
            if expected_full_body {
                assert!(matches!(result, crate::ExpectedIngest::Published { .. }));
                assert!(cache.presence().contains(&oid));
            } else {
                assert!(matches!(result, crate::ExpectedIngest::HashMismatch { .. }));
                assert!(!cache.presence().contains(&oid));
            }
        }
    }

    #[test]
    fn fused_receive_reuses_buffer_across_short_reads_and_preserves_read_failures() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct Source {
            input: std::io::Cursor<Vec<u8>>,
            interrupted: bool,
            fail: bool,
            buffer: Option<usize>,
            closed: Arc<AtomicBool>,
        }
        impl Read for Source {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                assert_eq!(
                    *self.buffer.get_or_insert(bytes.as_ptr() as usize),
                    bytes.as_ptr() as usize
                );
                assert_eq!(bytes.len(), super::super::TRANSFER_CHUNK_SIZE);
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                if self.fail && self.input.position() > 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "READ-SECRET",
                    ));
                }
                self.input.read(&mut bytes[..8191])
            }
        }
        impl Drop for Source {
            fn drop(&mut self) {
                self.closed.store(true, Ordering::Relaxed);
            }
        }
        for fail in [false, true] {
            let remote = tempfile::tempdir().unwrap();
            let local = tempfile::tempdir().unwrap();
            let cache =
                crate::RepositoryLayout::at(local.path().to_owned()).resolve_cache_root(None);
            let bytes = vec![42; super::super::TRANSFER_CHUNK_SIZE + 17];
            let oid = Oid::from_bytes(*blake3::hash(&bytes).as_bytes());
            let read = read_fixture(remote.path(), &bytes, oid);
            let closed = Arc::new(AtomicBool::new(false));
            let source = Source {
                input: std::io::Cursor::new(bytes),
                interrupted: false,
                fail,
                buffer: None,
                closed: closed.clone(),
            };
            let result = read.receive_reader(
                source,
                cache.writer(),
                || {
                    if closed.load(Ordering::Relaxed) {
                        assert!(
                            !cache.presence().contains(&oid),
                            "source closes before publication"
                        );
                    }
                    false
                },
                super::super::TRANSFER_CHUNK_SIZE,
            );
            assert!(closed.load(Ordering::Relaxed));
            if fail {
                assert!(matches!(
                    result,
                    Err(FileReceiveError::Remote(
                        super::super::RemoteError::PermissionDenied { .. }
                    ))
                ));
                assert_eq!(std::fs::read_dir(cache.display_path()).unwrap().count(), 0);
            } else {
                assert!(matches!(
                    result.unwrap(),
                    crate::ExpectedIngest::Published { .. }
                ));
                assert_eq!(
                    cache.open_client().verify(&oid).unwrap(),
                    crate::ObjectVerification::Valid
                );
            }
        }
    }

    #[test]
    fn fused_receive_cancellation_between_chunks_discards_cache_staging() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let remote = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let cache = crate::RepositoryLayout::at(local.path().to_owned()).resolve_cache_root(None);
        let bytes = vec![42; 3 * super::super::TRANSFER_CHUNK_SIZE];
        let oid = Oid::from_bytes(*blake3::hash(&bytes).as_bytes());
        let read = read_fixture(remote.path(), &bytes, oid);
        let calls = AtomicUsize::new(0);
        let error = read
            .receive(cache.writer(), || {
                let call = calls.fetch_add(1, Ordering::Relaxed);
                if call == 4 {
                    assert_eq!(std::fs::read_dir(cache.display_path()).unwrap().count(), 1);
                }
                call >= 4
            })
            .unwrap_err();
        assert!(matches!(error, FileReceiveError::Cancelled));
        assert_eq!(std::fs::read_dir(cache.display_path()).unwrap().count(), 0);
        assert!(!cache.presence().contains(&oid));
    }

    #[test]
    fn fused_receive_mismatch_preserves_valid_cache_and_publishes_neither_oid() {
        let remote = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let cache = crate::RepositoryLayout::at(local.path().to_owned()).resolve_cache_root(None);
        let (valid, _) = cache
            .writer()
            .ingest(std::io::Cursor::new(b"valid"))
            .unwrap();
        let wrong = Oid::from_bytes(*blake3::hash(b"wrong").as_bytes());
        let result = read_fixture(remote.path(), b"wrong", valid.oid)
            .receive(cache.writer(), || false)
            .unwrap();
        assert!(
            matches!(result, crate::ExpectedIngest::HashMismatch { actual } if actual == wrong)
        );
        let mut cached = cache.open_client().object(&valid.oid).open().unwrap();
        assert_eq!(cached.read_small(32).unwrap(), b"valid");
        assert!(!cache.presence().contains(&wrong));
    }

    #[test]
    fn fused_receive_rejects_missing_directories_and_symlinks_before_cache_creation() {
        let remote = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let cache = crate::RepositoryLayout::at(local.path().to_owned()).resolve_cache_root(None);
        let oid = Oid::from_bytes([0; 32]);
        let source = remote.path().join("missing");
        let read = || PreparedFileRead {
            source: source.clone(),
            oid,
        };
        assert!(matches!(
            read().receive(cache.writer(), || false),
            Err(FileReceiveError::Remote(
                super::super::RemoteError::NotFound { .. }
            ))
        ));
        std::fs::create_dir(&source).unwrap();
        assert!(read().receive(cache.writer(), || false).is_err());
        std::fs::remove_dir(&source).unwrap();
        #[cfg(unix)]
        {
            let target = remote.path().join("target");
            std::fs::write(&target, b"valid").unwrap();
            std::os::unix::fs::symlink(&target, &source).unwrap();
            assert!(read().receive(cache.writer(), || false).is_err());
            std::fs::remove_file(&target).unwrap();
            assert!(read().receive(cache.writer(), || false).is_err());
        }
        assert!(!cache.display_path().exists());
    }

    fn cached(root: &Path, bytes: &[u8]) -> crate::CacheObject {
        let ingested = crate::cache::object::ingest(root, std::io::Cursor::new(bytes)).unwrap();
        let cache = crate::CacheClient::open(root.to_owned());
        cache.verify(&ingested.oid).unwrap();
        cache.object(&ingested.oid)
    }

    #[test]
    fn fused_upload_handles_empty_tiny_and_multiple_chunks() {
        for size in [
            0,
            7,
            super::super::TRANSFER_CHUNK_SIZE,
            3 * super::super::TRANSFER_CHUNK_SIZE + 17,
        ] {
            let cache = tempfile::tempdir().unwrap();
            let remote = tempfile::tempdir().unwrap();
            let bytes = vec![42; size];
            let source = cached(cache.path(), &bytes);
            prepare(remote.path(), size as u64)
                .upload(source, || false)
                .unwrap();
            assert_eq!(std::fs::read(remote.path().join("object")).unwrap(), bytes);
            assert_eq!(std::fs::read_dir(remote.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn fused_upload_cancellation_between_chunks_owns_cleanup() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let bytes = vec![42; 3 * super::super::TRANSFER_CHUNK_SIZE];
        let source = cached(cache.path(), &bytes);
        let calls = AtomicUsize::new(0);
        let error = prepare(remote.path(), bytes.len() as u64)
            .upload(source, || {
                let call = calls.fetch_add(1, Ordering::Relaxed);
                if call == 3 {
                    assert!(!remote.path().join("object").exists());
                    assert_eq!(std::fs::read_dir(remote.path()).unwrap().count(), 1);
                }
                call >= 3
            })
            .unwrap_err();
        assert!(matches!(
            error,
            FileUploadError::Write(FileWriteError {
                phase: FileWritePhase::Cancelled,
                cleanup: None,
                ..
            })
        ));
        assert_eq!(std::fs::read_dir(remote.path()).unwrap().count(), 0);
    }

    #[test]
    fn cancellation_after_file_sync_still_prevents_publication() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = tempfile::tempdir().unwrap();
        let writer = prepare(root.path(), 0).begin().unwrap();
        let calls = AtomicUsize::new(0);
        let error = writer
            .finish_checked(|| calls.fetch_add(1, Ordering::Relaxed) == 1)
            .unwrap_err();
        assert_eq!(error.phase, FileWritePhase::Cancelled);
        assert!(!error.is_published());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn fused_upload_rejects_changed_sizes_and_cancellation_before_open() {
        let cache = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let source = cached(cache.path(), b"data");
        for size in [3, 5] {
            assert!(
                prepare(remote.path(), size)
                    .upload(source.clone(), || false)
                    .is_err()
            );
            assert_eq!(std::fs::read_dir(remote.path()).unwrap().count(), 0);
        }
        assert!(matches!(
            prepare(remote.path(), 4).upload(source, || true),
            Err(FileUploadError::Cancelled)
        ));
        assert_eq!(std::fs::read_dir(remote.path()).unwrap().count(), 0);
    }

    #[test]
    fn metadata_presence_rejects_non_objects() {
        let present = |path: &Path| PreparedFilePresence(path.to_path_buf()).check();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("object");
        assert!(!present(&path).unwrap());
        std::fs::create_dir(&path).unwrap();
        assert!(present(&path).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"data").unwrap();
        assert!(present(&path).unwrap());
        #[cfg(unix)]
        {
            let link = root.path().join("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(present(&link).is_err());
            std::fs::remove_file(&path).unwrap();
            assert!(present(&link).is_err());
        }
    }

    /// A root that is a directory or does not exist yet is ready; a root
    /// that is a regular file fails the same way on every platform.
    #[test]
    fn file_root_check_rejects_only_a_root_that_is_not_a_directory() {
        super::super::initialize_backends();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let tmp = tempfile::tempdir().unwrap();
        let open =
            |root: &Path| RemoteClient::open_for_test(&super::super::file_url(root)).unwrap();
        open(tmp.path()).check_file_root().unwrap();
        open(&tmp.path().join("created-on-first-push"))
            .check_file_root()
            .unwrap();
        let file = tmp.path().join("regular-file");
        std::fs::write(&file, b"not a directory").unwrap();
        assert!(open(&file).check_file_root().is_err());
    }

    #[test]
    fn file_remotes_prepare_only_admitted_file_transfers() {
        super::super::initialize_backends();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let root = tempfile::tempdir().unwrap();
        let _guard = runtime.enter();
        let client = RemoteClient::open_for_test(&super::super::file_url(root.path())).unwrap();
        let oid = Oid::from_bytes([5; 32]);
        assert!(matches!(
            client.prepare_read(oid),
            super::super::PreparedObjectRead::File(_)
        ));
        assert!(matches!(
            client.prepare_write(&oid, 0, super::super::TRANSFER_CHUNK_SIZE),
            Ok(super::super::PreparedObjectWrite::File(_))
        ));
    }

    #[test]
    fn query_root_is_shared_and_unknown_file_options_are_rejected() {
        super::super::initialize_backends();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut url = url::Url::parse(&super::super::file_url(first.path())).unwrap();
        url.query_pairs_mut()
            .append_pair("root", second.path().to_str().unwrap())
            .append_pair("dir_sync", "disabled");
        runtime.block_on(async {
            let client = RemoteClient::open_for_test(url.as_str()).unwrap();
            let oid = Oid::from_bytes([5; 32]);
            client
                .prepare_file_write(&oid, 0)
                .unwrap()
                .begin()
                .unwrap()
                .finish()
                .unwrap();
            assert!(
                second
                    .path()
                    .join(crate::cache::object_key_oid(&oid))
                    .exists()
            );
            assert_eq!(std::fs::read_dir(first.path()).unwrap().count(), 0);
            assert!(client.contains_object(&oid).await.unwrap());
            assert!(client.prepare_file_presence(&oid).unwrap().check().unwrap());
            assert_eq!(client.backend.directory_sync, DirectorySync::Disabled);
            let base = super::super::file_url(first.path());
            for suffix in ["", "?dir_sync=required"] {
                let strict = RemoteClient::open_for_test(&format!("{base}{suffix}")).unwrap();
                assert_eq!(strict.backend.directory_sync, DirectorySync::Required);
            }
            for value in ["bad", "warn", "best-effort", "Disabled", ""] {
                assert!(RemoteClient::open_for_test(&format!("{base}?dir_sync={value}")).is_err());
            }
            for option in ["atomic_write_dir", "unknown", "dir_sync"] {
                let mut invalid = url.clone();
                invalid
                    .query_pairs_mut()
                    .append_pair(option, "SECRET-OPTION");
                let error = RemoteClient::open_for_test(invalid.as_str()).unwrap_err();
                assert!(!error.to_string().contains("SECRET-OPTION"));
            }
        });
    }

    fn prepare(root: &std::path::Path, size: u64) -> PreparedFileWrite {
        PreparedFileWrite {
            destination: root.join("object"),
            directory_sync: DirectorySync::Required,
            size,
        }
    }

    #[test]
    fn partial_copy_is_invisible_and_abort_removes_staging() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = prepare(root.path(), 6).begin().unwrap();
        writer.append(b"abc").unwrap();
        assert!(!root.path().join("object").exists());
        writer.abort().unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn competing_publishers_atomically_replace_complete_objects() {
        let root = tempfile::tempdir().unwrap();
        let mut first = prepare(root.path(), 3).begin().unwrap();
        let mut second = prepare(root.path(), 3).begin().unwrap();
        first.append(b"one").unwrap();
        second.append(b"two").unwrap();
        first.finish().unwrap();
        second.finish().unwrap();
        assert_eq!(std::fs::read(root.path().join("object")).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn rename_publication_replaces_an_existing_complete_object_atomically() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = prepare(root.path(), 3).begin().unwrap();
        std::fs::write(root.path().join("object"), b"old").unwrap();
        writer.append(b"new").unwrap();
        writer.finish().unwrap();
        assert_eq!(std::fs::read(root.path().join("object")).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn simultaneous_publishers_leave_one_complete_object() {
        let root = tempfile::tempdir().unwrap();
        let mut first = prepare(root.path(), 3).begin().unwrap();
        let mut second = prepare(root.path(), 3).begin().unwrap();
        first.append(b"one").unwrap();
        second.append(b"two").unwrap();
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let one = scope.spawn(|| {
                gate.wait();
                first.finish().unwrap();
            });
            let two = scope.spawn(|| {
                gate.wait();
                second.finish().unwrap();
            });
            one.join().unwrap();
            two.join().unwrap();
        });
        let winner = std::fs::read(root.path().join("object")).unwrap();
        assert!(winner == b"one" || winner == b"two");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn cleanup_failure_does_not_replace_the_primary_failure() {
        let root = tempfile::tempdir().unwrap();
        let writer = prepare(root.path(), 0).begin().unwrap();
        // Fixture-owned fault: remove staging before its explicit cleanup.
        std::fs::remove_file(writer.temporary.path()).unwrap();
        let error = writer.fail(
            FileWritePhase::Copy,
            io::Error::from(io::ErrorKind::PermissionDenied),
        );
        assert_eq!(error.source.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.cleanup.as_ref().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!error.is_published());
    }

    #[test]
    fn short_and_growing_sources_never_publish() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = prepare(root.path(), 4).begin().unwrap();
        assert!(writer.append(b"excess").is_err());
        assert!(writer.append(b"abc").is_err());
        let error = writer.finish().unwrap_err();
        assert_eq!(error.phase, FileWritePhase::Copy);
        assert!(!error.is_published());
        assert!(error.cleanup.is_none());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn file_sync_failure_cleans_staging_without_publishing() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = prepare(root.path(), 3).begin().unwrap();
        writer.append(b"new").unwrap();
        let error = writer
            .finish_with(
                || false,
                |_| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                |_, _| panic!("directory sync must not start after failed sync"),
            )
            .unwrap_err();
        assert_eq!(error.phase, FileWritePhase::Sync);
        assert!(!error.is_published());
        assert_eq!(error.source.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.cleanup.is_none());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn unsupported_file_sync_is_still_fatal() {
        for kind in [io::ErrorKind::InvalidInput, io::ErrorKind::Unsupported] {
            let root = tempfile::tempdir().unwrap();
            let mut writer = prepare(root.path(), 3).begin().unwrap();
            writer.append(b"new").unwrap();
            let error = writer
                .finish_with(
                    || false,
                    |_| Err(kind.into()),
                    |_, _| panic!("directory sync must not follow failed file sync"),
                )
                .unwrap_err();
            assert_eq!(error.phase, FileWritePhase::Sync);
            assert!(!error.is_published());
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_io_error_remains_a_published_failure() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = prepare(root.path(), 3).begin().unwrap();
        writer.append(b"new").unwrap();
        let error = writer
            .finish_with(
                || false,
                std::fs::File::sync_all,
                |_, _| Err(io::Error::from_raw_os_error(5)),
            )
            .unwrap_err();
        assert_eq!(error.phase, FileWritePhase::DirectorySync);
        assert!(error.is_published());
        assert_eq!(error.source.raw_os_error(), Some(5));
        assert_eq!(std::fs::read(root.path().join("object")).unwrap(), b"new");
    }

    /// Writes one object into a fresh remote, which must create two parent
    /// directories, recording the mode and path of every directory sync and
    /// answering each with `sync`.
    fn write_fresh_recording_directory_syncs(
        root: &Path,
        directory_sync: DirectorySync,
        sync: impl Fn() -> io::Result<()>,
    ) -> (Result<(), FileWriteError>, Vec<(DirectorySync, PathBuf)>) {
        let attempts = std::cell::RefCell::new(Vec::new());
        let record = |mode, path: &Path| {
            attempts.borrow_mut().push((mode, path.to_owned()));
            sync()
        };
        let write = PreparedFileWrite {
            directory_sync,
            destination: root.join("first").join("second").join("object"),
            size: 3,
        };
        let result = write.begin_with(record).and_then(|mut writer| {
            writer.append(b"new").unwrap();
            writer.finish_with(|| false, std::fs::File::sync_all, record)
        });
        (result, attempts.into_inner())
    }

    #[test]
    fn every_directory_sync_on_a_fresh_remote_uses_the_remote_mode() {
        for mode in [DirectorySync::Required, DirectorySync::Disabled] {
            let root = tempfile::tempdir().unwrap();
            let (result, attempts) =
                write_fresh_recording_directory_syncs(root.path(), mode, || Ok(()));
            result.unwrap();
            let first = root.path().join("first");
            let second = first.join("second");
            assert_eq!(
                attempts,
                [
                    (mode, root.path().to_owned()),
                    (mode, first),
                    (mode, second.clone()),
                ]
            );
            assert_eq!(std::fs::read(second.join("object")).unwrap(), b"new");
        }
    }

    #[test]
    fn a_failed_directory_sync_on_a_fresh_remote_fails_staging() {
        let root = tempfile::tempdir().unwrap();
        let (result, attempts) =
            write_fresh_recording_directory_syncs(root.path(), DirectorySync::Required, || {
                Err(io::Error::from_raw_os_error(5))
            });
        assert_eq!(
            attempts,
            [(DirectorySync::Required, root.path().to_owned())]
        );
        let Err(error) = result else {
            panic!("a failed directory sync must fail staging");
        };
        assert_eq!(error.phase, FileWritePhase::Stage);
        assert_eq!(error.source.raw_os_error(), Some(5));
    }

    #[test]
    fn directory_open_failure_reports_completed_publication() {
        for existing in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let destination = root.path().join("object");
            if existing {
                std::fs::write(&destination, b"old").unwrap();
            }
            let mut writer = prepare(root.path(), 3).begin().unwrap();
            writer.append(b"new").unwrap();
            let error = writer
                .finish_with(
                    || false,
                    std::fs::File::sync_all,
                    |_, _| Err(io::ErrorKind::PermissionDenied.into()),
                )
                .unwrap_err();
            assert_eq!(error.phase, FileWritePhase::DirectorySync);
            assert!(error.is_published());
            assert!(error.cleanup.is_none());
            assert_eq!(std::fs::read(&destination).unwrap(), b"new");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn directory_destination_is_not_a_successful_winner() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("object")).unwrap();
        let error = prepare(root.path(), 0)
            .begin()
            .unwrap()
            .finish()
            .unwrap_err();
        assert_eq!(error.phase, FileWritePhase::Publish);
        assert!(!error.is_published());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn short_source_is_cleaned_up() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = prepare(root.path(), 4).begin().unwrap();
        writer.append(b"abc").unwrap();
        let error = writer.finish().unwrap_err();
        assert_eq!(error.source.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_winner_is_rejected_without_touching_its_target() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::write(&target, b"original").unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("object")).unwrap();
        let error = prepare(root.path(), 0)
            .begin()
            .unwrap()
            .finish()
            .unwrap_err();
        assert!(!error.is_published());
        assert_eq!(std::fs::read(target).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn operator_root_and_inventory_agree_with_prepared_publication() {
        super::super::initialize_backends();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let root = tempfile::tempdir().unwrap();
        runtime.block_on(async {
            let client = RemoteClient::open_for_test(&super::super::file_url(root.path())).unwrap();
            let oid = Oid::from_bytes([7; 32]);
            let mut writer = client.prepare_file_write(&oid, 3).unwrap().begin().unwrap();
            writer.append(b"abc").unwrap();
            assert!(
                client
                    .enumerate_objects()
                    .await
                    .unwrap()
                    .next()
                    .await
                    .is_none()
            );
            assert!(!client.contains_object(&oid).await.unwrap());
            writer.finish().unwrap();
            assert!(client.contains_object(&oid).await.unwrap());
            let mut objects = client.enumerate_objects().await.unwrap();
            assert_eq!(objects.next().await.unwrap().unwrap().oid, oid);
            assert!(objects.next().await.is_none());
            assert_eq!(
                client
                    .delete_batch(&mut std::iter::once(oid))
                    .await
                    .unwrap(),
                1
            );
            assert!(!client.contains_object(&oid).await.unwrap());
        });
    }
}
