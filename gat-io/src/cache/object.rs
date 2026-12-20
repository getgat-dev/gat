//! Local object cache storage: content-addressed object paths, hashing,
//! ingest/publication of new objects, and materialization of cache objects
//! into the working tree. Verified reads live in [`crate::cache::client`].
//!
//! `.gat/objects` (`objects_dir`) is the storage/cache *root*, touched
//! with `std::fs` directly. Finalized content-addressed objects live only
//! under its `blake3/` child namespace (`.gat/objects/blake3/xx/yy/oid`,
//! see [`crate::cache::layout::object_key_oid`]); `objects_dir` itself also
//! holds sibling state that is *not* part of that namespace:
//! `cache.sqlite3` (the proof database) and `tmp-*` ingest scratch files.

use crate::cache::proof::CachePublication;
#[cfg(any(test, feature = "test-support"))]
use crate::cache::proof::CacheState;
use crate::file_state::{StatProof, observe_regular_file_no_follow, stat_proof_from_metadata};
#[cfg(test)]
use crate::remote::STREAM_BUFFER_SIZE;
use gat_core::config::{MaterializationMode, MaterializationStrategy};
use gat_core::oid::Oid;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::NamedTempFile;

/// Local, filesystem-level failures for the object cache root
/// (`objects_dir`, its `blake3/` namespace, and materialized working-tree
/// copies) -- distinct from `crate::cache::proof::CacheStateError`
/// (the `cache.sqlite3` proof store).
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// Cache storage could not be prepared: the target directory, an object's
    /// fan-out parent, or the repository's required self-ignore file failed.
    #[error("could not prepare local cache storage at `{}`", path.display())]
    DirectoryUnavailable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// A scratch file for an in-progress ingest could not be created
    /// under `objects_dir` -- also a "cache directory unavailable" case,
    /// kept as its own variant since it names no specific object path.
    #[error(
        "could not create a temporary file in the local object cache `{}`",
        path.display()
    )]
    TempFileUnavailable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// A source path being ingested/materialized from could not be read
    /// (opened, stat'd, mmap'd, or copied) -- a local filesystem failure
    /// on the *input* side, kept distinct from any failure writing into
    /// the cache itself.
    #[error("could not read `{}`", path.display())]
    PathUnreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// A streaming ingest source failed while being read. Unlike
    /// [`Self::PathUnreadable`], this source has no local filesystem path
    /// (for example, a remote object reader).
    #[error("could not read the object ingest source")]
    SourceUnreadable {
        #[source]
        source: std::io::Error,
    },
    /// A cache entry could not be written to (creating/finalizing an
    /// ingest's content, or toggling its read-only protection bit) --
    /// "cache entry unwritable".
    #[error("could not write to the local object cache entry `{}`", path.display())]
    EntryUnwritable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// A cache entry named by an existing, trusted oid could not be read
    /// back (e.g. while materializing it into the working tree) --
    /// "cache entry unreadable"/"object missing", depending on whether
    /// the underlying I/O error is `NotFound` or something else.
    #[error("could not read the cached object `{}`", path.display())]
    EntryUnreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Every configured `cache.materialization_strategy` mode failed to
    /// materialize an object into the working tree. Retains each
    /// attempted mode's own typed [`CacheError`] (not a stringified
    /// summary) so the mapper can classify/log them without ever
    /// formatting a raw filesystem error into user-facing text.
    #[error(
        "could not materialize `{}` -- every configured cache.materialization_strategy mode failed ({})",
        dest.display(),
        attempts.iter().map(|(mode, _)| mode.to_string()).collect::<Vec<_>>().join(", ")
    )]
    MaterializationFailed {
        dest: PathBuf,
        attempts: Vec<(MaterializationMode, Box<Self>)>,
    },
    /// The cache's local proof-index database (`cache.sqlite3`) failed to
    /// open, read, or write while servicing an ingest/verify/materialize
    /// call.
    #[error(transparent)]
    State(crate::cache::proof::CacheProofError),
    #[error("could not retire a disproved worktree stat before cache recovery")]
    WorktreeState(#[source] Box<crate::StateStoreError>),
    /// A `gat.lock`-adjacent atomic filesystem write (via
    /// `crate::atomic`) failed while this module updated on-disk state.
    #[error(transparent)]
    Atomic(#[from] crate::atomic::AtomicError),
}

impl CacheError {
    /// Only input failures can be resolved by choosing another source.
    pub(crate) const fn is_unreadable_source(&self) -> bool {
        matches!(
            self,
            Self::PathUnreadable { .. } | Self::SourceUnreadable { .. }
        )
    }
}

impl From<crate::cache::proof::CacheStateError> for CacheError {
    fn from(err: crate::cache::proof::CacheStateError) -> Self {
        match err {
            crate::cache::proof::CacheStateError::Cache(source) => source,
            source => Self::State(crate::cache::proof::CacheProofError::from(source)),
        }
    }
}

/// Prefix for cache ingest scratch files. Plain and ownership-free by
/// design: an ordinary `add`/`fetch` ingest just needs `NamedTempFile`'s
/// own exclusive-creation/auto-cleanup-on-drop guarantees, with no extra
/// filesystem work (a lock, a host/pid-tagged name, ...) on the hot path.
///
/// Because a live ingest's temp file is indistinguishable from an
/// abandoned one by name alone, `gat system clean cache` never removes a
/// `tmp-*` file by default -- see `commands::system::cache`, which
/// requires the explicit `--purge-temporary` opt-in (with a clear warning
/// that doing so can disrupt another process's in-progress ingest) before
/// removing any of them.
pub const TEMP_PREFIX: &str = "tmp-";

/// This module's own typed `Result` alias -- every fallible function here
/// returns a typed [`CacheError`] directly, never `anyhow::Result`, so
/// callers never need to downcast an opaque error to recover cache-specific
/// classification.
pub type Result<T> = std::result::Result<T, CacheError>;

// Exclusive creation handles concurrent ingests; dropping an unpublished file
// cleans it up on ordinary error returns. A process crash can leave staging behind.
// The directory normally exists, so it is only created after a `NotFound`.
fn create_tmp_file(objects_dir: &Path) -> Result<NamedTempFile> {
    let create = || {
        tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(objects_dir)
    };
    let created = match create() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure_cache_directory(objects_dir)?;
            create()
        }
        created => created,
    };
    created.map_err(|source| CacheError::TempFileUnavailable {
        path: objects_dir.to_path_buf(),
        source,
    })
}

/// Ensures `dir` exists, mapping any failure to
/// [`CacheError::DirectoryUnavailable`] rather than a bare `?`-propagated
/// [`std::io::Error`] -- shared by every `ingest*_to_tmp`/`publish_tmp`
/// call site that must prepare a cache directory before writing into it.
fn ensure_cache_directory(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).map_err(|source| CacheError::DirectoryUnavailable {
        path: dir.to_path_buf(),
        source,
    })
}

pub(crate) use super::layout::object_path as cache_path_oid;

/// The root of the finalized BLAKE3 object namespace under `objects_dir`
/// (`<objects_dir>/blake3`) -- the directory whose only well-formed
/// contents are `xx/yy/oid` fan-out object leaves. Directory-walking code
/// (local/remote GC, `gat system cache` maintenance) should enumerate
/// objects starting here rather than at `objects_dir` itself, so it never
/// has to reason about `objects_dir`'s other siblings (`cache.sqlite3`,
/// `tmp-*`) at all.
pub fn object_namespace_dir(objects_dir: &Path) -> PathBuf {
    objects_dir.join(crate::cache::layout::OBJECT_HASH_NAMESPACE)
}

/// Checks for an already-published
/// object directly from an already-validated [`Oid`], via
/// [`cache_path_oid`], with no [`gat_core::oid::OidFormatError`] to
/// propagate.
pub fn has_object_oid(objects_dir: &Path, oid: &Oid) -> bool {
    object_checker(objects_dir)(oid)
}

fn object_checker(objects_dir: &Path) -> impl FnMut(&Oid) -> bool + '_ {
    let mut path = PathBuf::new();
    move |oid| {
        super::layout::set_object_path(&mut path, objects_dir, oid);
        std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
    }
}

/// Proof-free local object-presence capability.
pub struct CachePresence {
    root: Arc<crate::cache::root::CacheRootInner>,
}

/// A no-follow observation of the cache leaf. A regular file still needs
/// a matching persisted proof or a content check before it can be used.
pub(crate) enum CacheProbe {
    Missing,
    Regular(StatProof),
    Unknown,
}

impl CachePresence {
    pub(crate) const fn new(root: Arc<crate::cache::root::CacheRootInner>) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn contains(&self, oid: &Oid) -> bool {
        has_object_oid(&self.root.objects_dir, oid)
    }

    /// Reuse path storage across independent checks on one worker.
    pub fn checker(&self) -> impl FnMut(&Oid) -> bool + '_ {
        object_checker(&self.root.objects_dir)
    }

    /// Recovery can create a missing object. Anything already at the
    /// destination, including a symlink, goes through normal verification
    /// so corruption and read errors retain their usual classification.
    pub(crate) fn probe(&self, oid: &Oid) -> CacheProbe {
        match regular_object(&cache_path_oid(&self.root.objects_dir, oid)) {
            Ok(Some(meta)) => {
                stat_proof_from_metadata(&meta).map_or(CacheProbe::Unknown, CacheProbe::Regular)
            }
            Ok(None) => CacheProbe::Missing,
            Err(_) => CacheProbe::Unknown,
        }
    }

    /// Fallible, proof-free inspection for add. Only regular objects qualify.
    pub fn inspect_regular(&self, oid: &Oid) -> Result<bool> {
        Ok(self.regular_size(oid)?.is_some())
    }

    pub(super) fn regular_size(&self, oid: &Oid) -> Result<Option<u64>> {
        Ok(regular_object(&cache_path_oid(&self.root.objects_dir, oid))?.map(|meta| meta.len()))
    }
}

fn regular_object(path: &Path) -> Result<Option<std::fs::Metadata>> {
    let unreadable = |source| CacheError::EntryUnreadable {
        path: path.to_owned(),
        source,
    };
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(unreadable(std::io::ErrorKind::InvalidData.into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unreadable(error)),
    }
}

/// Cloneable, worker-safe cache writer that never opens the proof database.
#[derive(Clone)]
pub struct CacheWriter {
    root: Arc<crate::cache::root::CacheRootInner>,
}

impl CacheWriter {
    pub(crate) fn prepare_write(&self) -> Result<&Path> {
        self.root.prepare_write()?;
        Ok(&self.root.objects_dir)
    }

    /// Starts an unpublished object. Dropping the handle discards its temporary file.
    pub fn begin_ingest(&self) -> Result<CacheIngest> {
        Ok(CacheIngest {
            root: Arc::clone(&self.root),
            staged: StagedObject::new(self.prepare_write()?)?,
        })
    }

    /// A working file may be an unrelated local edit. Keep hashing if the
    /// speculative write fails, so a mismatch can still be classified in
    /// one coherent read. A source error or cancellation stops the read.
    pub(crate) fn stage_candidate(
        &self,
        path: &Path,
        size: u64,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<CacheIngest>> {
        let stream = self.stage_stream(path, size, Staging::Speculative, cancelled)?;
        Ok(stream.map(|staged| CacheIngest {
            root: Arc::clone(&self.root),
            staged,
        }))
    }

    fn stage_stream(
        &self,
        path: &Path,
        size: u64,
        staging: Staging,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<StagedObject>> {
        #[cfg(any(test, feature = "test-support"))]
        if matches!(staging, Staging::Speculative) {
            race_test_hooks::fire_before_read(path);
        }
        let _permit = self.root.staging.acquire(size);
        if cancelled() {
            return Ok(None);
        }
        let file = File::open(path).map_err(|source| source_unreadable(path, source))?;
        let staged = match staging {
            Staging::Required => StagedObject::new(self.prepare_write()?)?,
            Staging::Speculative => {
                StagedObject::with_target(self.prepare_write().and_then(create_tmp_file))
            }
        };
        staged.read_from(file, Some(size), staging, cancelled)
    }

    /// Add may reuse a verified object after learning the actual digest.
    /// Keep the staged bytes private until that choice and the final source
    /// stat are both known. Large files retain the configured copy strategy.
    pub(crate) fn stage_file(
        &self,
        path: &Path,
        size: u64,
        strategy: Option<IngestStrategy>,
        staging: Staging,
    ) -> Result<HashedObject> {
        if let Some(strategy) = strategy {
            let file = LocalFile {
                path,
                size,
                budget: &self.root.staging,
            };
            let staged = self
                .prepare_write()
                .and_then(|root| file.stage(root, strategy));
            return match staged {
                Ok((tmp, oid, size)) => Ok(HashedObject {
                    tmp: Ok(tmp),
                    oid,
                    size,
                }),
                // Only an actual change requires writable staging.
                Err(error) if matches!(staging, Staging::Speculative) => {
                    let oid = hash_file_oid(path, size)?;
                    Ok(HashedObject {
                        tmp: Err(error),
                        oid,
                        size,
                    })
                }
                Err(error) => Err(error),
            };
        }
        Ok(self
            .stage_stream(path, size, staging, || false)?
            .expect("unconditional ingestion cannot be cancelled")
            .finish())
    }

    pub(crate) const fn new(root: Arc<crate::cache::root::CacheRootInner>) -> Self {
        Self { root }
    }

    pub fn ingest<R: std::io::Read>(&self, reader: R) -> Result<(Ingested, CachePublication)> {
        self.root.prepare_write()?;
        ingest_delta(&self.root.objects_dir, reader)
    }

    /// Same as [`Self::ingest`], but for a caller (e.g. `fetch`, downloading
    /// a remote object whose size the remote already reported via `stat`)
    /// that already knows the exact byte count up front: forwards
    /// `Some(size)` to the shared scratch-buffer helper so the very first
    /// read never allocates more than the object actually needs, instead
    /// of starting from the full-size scratch buffer every unknown-size
    /// caller must assume.
    pub fn ingest_sized<R: std::io::Read>(
        &self,
        reader: R,
        size: u64,
    ) -> Result<(Ingested, CachePublication)> {
        self.root.prepare_write()?;
        ingest_sized_delta(&self.root.objects_dir, reader, size)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Staging {
    Required,
    /// Remember the first write error until we know if the bytes are useful.
    Speculative,
}

/// A stream and its BLAKE3 identity stay together until the caller decides
/// whether to publish a new object (add) or require a specific digest.
struct StagedObject {
    tmp: Result<NamedTempFile>,
    hasher: blake3::Hasher,
    size: u64,
}

impl StagedObject {
    fn new(objects_dir: &Path) -> Result<Self> {
        let tmp = create_tmp_file(objects_dir)?;
        Ok(Self::with_target(Ok(tmp)))
    }

    fn with_target(tmp: Result<NamedTempFile>) -> Self {
        Self {
            tmp,
            hasher: blake3::Hasher::new(),
            size: 0,
        }
    }

    fn append(&mut self, bytes: &[u8], staging: Staging) -> Result<()> {
        if let Ok(tmp) = &mut self.tmp
            && let Err(source) = tmp.write_all(bytes)
        {
            let error = staging_unwritable(tmp, source);
            match staging {
                Staging::Required => return Err(error),
                Staging::Speculative => self.tmp = Err(error),
            }
        }
        self.hasher.update(bytes);
        self.size += bytes.len() as u64;
        Ok(())
    }

    /// Only a complete stream can reach publication. Cancellation drops
    /// the partially staged file, including its partial digest.
    fn read_from(
        mut self,
        reader: impl Read,
        size_hint: Option<u64>,
        staging: Staging,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<Self>> {
        let complete = read_stream(reader, size_hint, cancelled, |bytes| {
            self.append(bytes, staging)
        })?;
        Ok(complete.then_some(self))
    }

    fn finish(self) -> HashedObject {
        HashedObject {
            tmp: self.tmp,
            oid: Oid::from_bytes(*self.hasher.finalize().as_bytes()),
            size: self.size,
        }
    }
}

/// A complete digest and the private copy it describes. A speculative
/// staging error matters only if that copy actually needs publication.
pub(crate) struct HashedObject {
    tmp: Result<NamedTempFile>,
    oid: Oid,
    size: u64,
}

impl HashedObject {
    pub(crate) const fn oid(&self) -> Oid {
        self.oid
    }

    pub(super) fn finalize(self, objects_dir: &Path) -> Result<FinalizedObject> {
        let (tmp, oid, _) = self.durable()?;
        FinalizedObject::new(objects_dir, tmp, oid)
    }

    fn durable(self) -> Result<(NamedTempFile, Oid, u64)> {
        let tmp = self.tmp?;
        sync_staged(&tmp)?;
        Ok((tmp, self.oid, self.size))
    }
}

/// Incremental, proof-database-free ingest. All methods perform local work only.
pub struct CacheIngest {
    root: Arc<crate::cache::root::CacheRootInner>,
    staged: StagedObject,
}

pub(crate) enum CheckedIngest {
    Mismatch(Oid),
    Verified(FinalizedObject),
}

impl CacheIngest {
    pub fn append(&mut self, bytes: &[u8]) -> Result<()> {
        self.staged.append(bytes, Staging::Required)
    }

    /// Verifies identity before any publication or durability work.
    #[allow(
        clippy::missing_panics_doc,
        reason = "Unconditional publication cannot produce a cancelled result"
    )]
    pub fn finish(self, expected: Oid) -> Result<ExpectedIngest> {
        self.finish_unless_cancelled(expected, || false)
            .map(|result| result.expect("unconditional publication is never cancelled"))
    }

    /// None means cancellation before publication; dropping self removes staging.
    /// Once publication begins it runs to completion, even if cancellation arrives.
    pub(crate) fn finish_unless_cancelled(
        self,
        expected: Oid,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<ExpectedIngest>> {
        let Some(checked) = self.check_unless_cancelled(expected, cancelled)? else {
            return Ok(None);
        };
        Ok(Some(match checked {
            CheckedIngest::Mismatch(actual) => ExpectedIngest::HashMismatch { actual },
            CheckedIngest::Verified(object) => ExpectedIngest::Published {
                publication: object.publish()?,
            },
        }))
    }

    pub(crate) fn check_unless_cancelled(
        self,
        expected: Oid,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<CheckedIngest>> {
        if cancelled() {
            return Ok(None);
        }
        let object = self.staged.finish();
        if object.oid != expected {
            return Ok(Some(CheckedIngest::Mismatch(object.oid)));
        }
        let object = object.finalize(&self.root.objects_dir)?;
        if cancelled() {
            return Ok(None);
        }
        Ok(Some(CheckedIngest::Verified(object)))
    }
}

/// A preview must be interruptible just like staging. Keep the stream on
/// the current worker so an object claim never spans a nested Rayon job.
pub(crate) fn hash_candidate(
    path: &Path,
    size: u64,
    cancelled: impl Fn() -> bool,
) -> Result<Option<Oid>> {
    #[cfg(any(test, feature = "test-support"))]
    before_file_hash(path);
    let file = File::open(path).map_err(|source| source_unreadable(path, source))?;
    let mut hasher = blake3::Hasher::new();
    let complete = read_stream(file, Some(size), cancelled, |bytes| {
        hasher.update(bytes);
        Ok(())
    })?;
    Ok(complete.then(|| Oid::from_bytes(*hasher.finalize().as_bytes())))
}

fn read_stream(
    mut reader: impl Read,
    size_hint: Option<u64>,
    cancelled: impl Fn() -> bool,
    mut append: impl FnMut(&[u8]) -> Result<()>,
) -> Result<bool> {
    crate::remote::with_stream_buffer(size_hint, |buf| {
        while !cancelled() {
            let n = read_uninterrupted(&mut reader, buf)
                .map_err(|source| CacheError::SourceUnreadable { source })?;
            if n == 0 {
                return Ok(true);
            }
            append(&buf[..n])?;
        }
        Ok(false)
    })
}

pub(super) fn read_uninterrupted(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Content hash and size returned after ingesting one file into the local
/// cache. This describes only the cached object, not any `gat.lock` row or
/// other sidecar metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ingested {
    pub oid: Oid,
    pub size: u64,
}

/// Result of ingesting bytes that must replace one specific cache object.
///
/// A mismatch never publishes the downloaded bytes under either the expected
/// or actual OID, so the existing destination remains available for a later
/// repair attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedIngest {
    Published { publication: CachePublication },
    HashMismatch { actual: Oid },
}

/// Stream `reader` into the local cache, hashing as it goes, and persist the
/// publication's proof through a standalone proof-store connection.
///
/// Streaming is the only option for non-local sources; large local files
/// should use [`ingest_file`], whose strategies avoid a userspace copy loop.
#[cfg(any(test, feature = "test-support"))]
pub fn ingest<R: Read>(objects_dir: &Path, reader: R) -> Result<Ingested> {
    let (tmp, oid, size) = ingest_to_tmp(objects_dir, reader, None)?;
    finalize_tmp(objects_dir, tmp, oid, size)
}

/// Stream `reader` into the cache and publish it without touching the proof
/// store, returning the [`CachePublication`] for the operation thread to
/// persist later in one bounded batch.
fn ingest_delta<R: Read>(objects_dir: &Path, reader: R) -> Result<(Ingested, CachePublication)> {
    let (tmp, oid, size) = ingest_to_tmp(objects_dir, reader, None)?;
    publish_tmp(objects_dir, tmp, oid, size)
}

/// Same as [`ingest_delta`], for a caller that already knows `reader`'s exact
/// byte count, so the scratch buffer never over-allocates for a small object.
pub fn ingest_sized_delta<R: Read>(
    objects_dir: &Path,
    reader: R,
    size_hint: u64,
) -> Result<(Ingested, CachePublication)> {
    let (tmp, oid, size) = ingest_to_tmp(objects_dir, reader, Some(size_hint))?;
    publish_tmp(objects_dir, tmp, oid, size)
}

/// Stream `reader` into a durable cache temp file, hashing as it goes, and
/// return that temp file with its content oid and size, stopping just short of
/// publication. `size_hint` bounds the scratch buffer for small known-size
/// objects; `None` uses the full-size [`crate::remote::with_stream_buffer`]
/// buffer.
fn ingest_to_tmp<R: Read>(
    objects_dir: &Path,
    reader: R,
    size_hint: Option<u64>,
) -> Result<(NamedTempFile, Oid, u64)> {
    let staged = StagedObject::new(objects_dir)?
        .read_from(reader, size_hint, Staging::Required, || false)?
        .expect("unconditional ingestion cannot be cancelled");
    staged.finish().durable()
}

fn staging_unwritable(tmp: &NamedTempFile, source: std::io::Error) -> CacheError {
    CacheError::EntryUnwritable {
        path: tmp.path().to_path_buf(),
        source,
    }
}

/// Make a fully written temp file durable before it can be published.
fn sync_staged(tmp: &NamedTempFile) -> Result<()> {
    tmp.as_file()
        .sync_all()
        .map_err(|source| staging_unwritable(tmp, source))?;
    #[cfg(any(test, feature = "test-support"))]
    record_sync_all();
    Ok(())
}

/// Which large-file `ingest_file` implementation to use. The canonical
/// definition lives with the persisted config schema because
/// `cache.ingest_strategy` parses directly into it.
pub use gat_core::config::{DEFAULT_INGEST_STRATEGY, IngestStrategy};

/// Ingest a file that already exists on the local filesystem into the
/// cache, per `strategy` (see [`IngestStrategy`]), and persist the
/// publication's proof through a standalone proof-store connection.
#[cfg(any(test, feature = "test-support"))]
pub fn ingest_file(objects_dir: &Path, path: &Path, strategy: IngestStrategy) -> Result<Ingested> {
    let budget = super::staging::StagingBudget::default();
    let size = path
        .metadata()
        .map_err(|source| source_unreadable(path, source))?
        .len();
    let (tmp, oid, size) = LocalFile {
        path,
        size,
        budget: &budget,
    }
    .stage(objects_dir, strategy)?;
    sync_staged(&tmp)?;
    finalize_tmp(objects_dir, tmp, oid, size)
}

fn source_unreadable(path: &Path, source: std::io::Error) -> CacheError {
    CacheError::PathUnreadable {
        path: path.to_path_buf(),
        source,
    }
}

/// The large-file strategies share the same private destination and
/// scheduling budget. Only the copy competes for local write capacity.
struct LocalFile<'a> {
    path: &'a Path,
    size: u64,
    budget: &'a super::staging::StagingBudget,
}

impl LocalFile<'_> {
    fn stage(
        &self,
        objects_dir: &Path,
        strategy: IngestStrategy,
    ) -> Result<(NamedTempFile, Oid, u64)> {
        let mut tmp = create_tmp_file(objects_dir)?;
        let (oid, size) = match strategy {
            IngestStrategy::Safe => {
                // Hash exactly the bytes to be published, even if the
                // source changed during the copy.
                let size = self.copy(&tmp)?;
                (hash_file_oid(tmp.path(), size)?, size)
            }
            IngestStrategy::Hybrid => self.hybrid(&tmp)?,
            IngestStrategy::Mmap => self.mmap(&mut tmp)?,
        };
        Ok((tmp, oid, size))
    }

    fn copy(&self, tmp: &NamedTempFile) -> Result<u64> {
        let _permit = self.budget.acquire(self.size);
        std::fs::copy(self.path, tmp.path()).map_err(|source| source_unreadable(self.path, source))
    }

    /// Copies and hashes the source concurrently, then checks whether the
    /// source's size/mtime changed during the operation. Unchanged means the
    /// concurrent hash-of-source is trusted; changed (or unreadable) means the
    /// copy is re-hashed instead, as `Safe` does.
    ///
    /// The mtime/size check is a heuristic, not a proof: a source rewritten
    /// with identical size within one mtime tick can slip past it, in which
    /// case the trusted hash and the published copy can disagree. Choosing
    /// `Hybrid` over `Safe` is an explicit trade of that narrow correctness
    /// gap for speed.
    fn hybrid(&self, tmp: &NamedTempFile) -> Result<(Oid, u64)> {
        let path = self.path;
        // A no-follow size + mtime observation before and after the concurrent
        // copy+hash; a missing or non-regular observation counts as changed.
        let before = observe_regular_file_no_follow(path);
        let (copy_result, hash_result) = rayon::join(
            || self.copy(tmp),
            || -> std::io::Result<blake3::Hash> {
                let mut hasher = blake3::Hasher::new();
                hasher.update_mmap_rayon(path)?;
                Ok(hasher.finalize())
            },
        );
        let size = copy_result?;
        let unchanged = before
            .zip(observe_regular_file_no_follow(path))
            .is_some_and(|(before, after)| after.matches(&before));
        let oid = if unchanged {
            let hash = hash_result.map_err(|source| source_unreadable(path, source))?;
            Oid::from_bytes(*hash.as_bytes())
        } else {
            hash_file_oid(tmp.path(), size)?
        };
        Ok((oid, size))
    }

    /// [`IngestStrategy::Mmap`] (explicit opt-in): map the source once and have
    /// the copy and the hash both read from that single mapping, instead of two
    /// independent reads of `path`.
    ///
    /// The source file must remain stable for the lifetime of the mapping. A
    /// file-backed mmap is not an immutable snapshot, so concurrent writers,
    /// truncation, or replacing `path` while the mapping is alive are outside
    /// this strategy's safety assumptions. Choose `Safe` instead when
    /// source-file stability cannot be guaranteed.
    fn mmap(&self, tmp: &mut NamedTempFile) -> Result<(Oid, u64)> {
        let path = self.path;
        let src = File::open(path).map_err(|source| source_unreadable(path, source))?;
        let size = src
            .metadata()
            .map_err(|source| source_unreadable(path, source))?
            .len();
        if size == 0 {
            // Mapping a zero-length file is invalid; there is nothing to copy.
            return Ok((Oid::from_bytes(*blake3::hash(&[]).as_bytes()), 0));
        }
        // SAFETY: file-backed mmap requires the mapped file to remain stable for
        // the lifetime of the mapping. Callers only reach this path by
        // explicitly choosing `IngestStrategy::Mmap`, and doing so means taking
        // responsibility for ensuring `path` is not concurrently modified,
        // truncated, or replaced while `mmap` is alive.
        #[allow(unsafe_code)]
        let mmap = unsafe { memmap2::Mmap::map(&src) }
            .map_err(|source| source_unreadable(path, source))?;
        let (write_result, hash) = rayon::join(
            || {
                let _permit = self.budget.acquire(size);
                tmp.as_file_mut().write_all(&mmap)
            },
            || {
                let mut hasher = blake3::Hasher::new();
                hasher.update_rayon(&mmap);
                hasher.finalize()
            },
        );
        write_result.map_err(|source| staging_unwritable(tmp, source))?;
        Ok((Oid::from_bytes(*hash.as_bytes()), size))
    }
}

/// Publish `tmp` with a standalone proof-store connection, trusting an
/// existing destination whose recorded proof still matches its stat.
///
/// `tmp` already hashes to `oid`, so the existing destination is never read
/// or hashed: a reusable proof keeps it (and `tmp` is discarded on drop);
/// otherwise -- no destination, no proof, bit rot, tampering -- `tmp` is
/// published over it. A proof-store failure only costs a later hash.
#[cfg(any(test, feature = "test-support"))]
pub fn finalize_tmp(
    objects_dir: &Path,
    tmp: NamedTempFile,
    oid: Oid,
    size: u64,
) -> Result<Ingested> {
    let session = CacheState::open_for_test(objects_dir);
    let dest = cache_path_oid(objects_dir, &oid);
    let prior = session.lookup(&oid).ok().flatten();
    let current = observe_regular_file_no_follow(&dest);
    if let (Some(prior), Some(current)) = (prior.as_ref(), current.as_ref())
        && current.matches(prior)
    {
        return Ok(Ingested { oid, size });
    }

    let (ingested, delta) = publish_tmp(objects_dir, tmp, oid, size)?;
    let _ = session.apply_many(std::slice::from_ref(&delta));
    Ok(ingested)
}

/// Atomically publish a durable temp file that already hashes to `oid`, and
/// return the proof mutation the operation thread should persist for it.
///
/// This performs no `SQLite` I/O, so it never trusts an existing destination;
/// replacing it with already-verified bytes is a rename, never a re-hash.
/// The temp file is made read-only before the rename, so the object is never
/// visible (or hardlinkable) with write permission. The returned proof is
/// minted from the temp file itself immediately before the rename, so no
/// destination stat or content re-read is needed. A reader can never observe
/// a partially written object at the final path.
fn publish_tmp(
    objects_dir: &Path,
    tmp: NamedTempFile,
    oid: Oid,
    size: u64,
) -> Result<(Ingested, CachePublication)> {
    let receipt = FinalizedObject::new(objects_dir, tmp, oid)?.publish()?;
    Ok((Ingested { oid, size }, receipt))
}

/// Independent files publish on the worker. An object that can make a
/// sibling's stale proof usable must wait for the ledger update.
pub(crate) enum LocalPublication {
    Published(CachePublication),
    AfterValidation(FinalizedObject),
}

impl LocalPublication {
    pub(crate) const fn oid(&self) -> Oid {
        match self {
            Self::Published(receipt) => receipt.oid(),
            Self::AfterValidation(object) => object.oid,
        }
    }

    pub(crate) fn finish(self) -> Result<CachePublication> {
        match self {
            Self::Published(receipt) => Ok(receipt),
            Self::AfterValidation(object) => object.publish_local(),
        }
    }
}

/// Keep receipts for every successful worker and delay only objects
/// that could make a sibling's stale proof usable. A coordinator can
/// drain several groups before recording their proofs in a single write.
#[derive(Default)]
pub(crate) struct LocalPublications {
    published: Vec<CachePublication>,
    pending: Vec<(usize, FinalizedObject)>,
}

impl LocalPublications {
    pub(crate) fn push(&mut self, index: usize, publication: Option<LocalPublication>) {
        match publication {
            Some(LocalPublication::Published(receipt)) => self.published.push(receipt),
            Some(LocalPublication::AfterValidation(object)) => self.pending.push((index, object)),
            None => {}
        }
    }

    /// The caller has made invalidations and any required checkpoint
    /// durable. A failure at one input must not lose other receipts.
    pub(crate) fn publish_pending(&mut self, mut failed: impl FnMut(usize, CacheError)) {
        for (index, object) in self.pending.drain(..) {
            match object.publish_local() {
                Ok(receipt) => self.published.push(receipt),
                Err(error) => failed(index, error),
            }
        }
    }

    pub(crate) fn into_receipts(self) -> Vec<CachePublication> {
        self.published
    }
}

/// All filesystem work except the atomic rename is complete. A batch can
/// safely discard this object if it cannot retire a conflicting proof.
pub(crate) struct FinalizedObject {
    oid: Oid,
    dest: PathBuf,
    file: crate::atomic::FinalizedFile,
}

impl FinalizedObject {
    fn new(objects_dir: &Path, tmp: NamedTempFile, oid: Oid) -> Result<Self> {
        let dest = cache_path_oid(objects_dir, &oid);
        ensure_cache_directory(dest.parent().expect("object paths have fan-out parents"))?;
        // Protect the staged inode, leaving any existing hardlinks read-only.
        #[cfg(unix)]
        protect_staged(&tmp)?;
        let file = crate::atomic::FinalizedFile::new(tmp, &dest)?;
        Ok(Self { oid, dest, file })
    }

    pub(crate) fn prepare(self, defer: bool) -> Result<LocalPublication> {
        if defer {
            Ok(LocalPublication::AfterValidation(self))
        } else {
            self.publish_local().map(LocalPublication::Published)
        }
    }

    /// A newly ingested file can win the publication claim before any
    /// sibling probes the cache. Publish a new name in one step. Only
    /// replace an existing object after checking the leaf without following it.
    pub(crate) fn publish_local(self) -> Result<CachePublication> {
        let published = match self.file.try_publish_new(&self.dest) {
            Ok(published) => published,
            Err(file) => {
                regular_object(&self.dest)?;
                file.publish(&self.dest)?
            }
        };
        Ok(CachePublication::upsert(self.oid, published.proof))
    }

    fn publish(self) -> Result<CachePublication> {
        let published = self.file.publish(&self.dest)?;
        Ok(CachePublication::upsert(self.oid, published.proof))
    }
}

/// Test-only measurement of standalone file hashes, including cancellable
/// recovery reads. A digest computed while staging bytes is not a second
/// read and does not count here.
///
/// A plain process-wide counter would be racy under cargo test's default
/// multi-threaded runner: unrelated, concurrently-running tests also call
/// `hash_file_oid` (via `add`/`sync`), and `rayon`'s *global* thread pool is
/// shared across every test in the process, so a naive reset-run-assert
/// window (or even a lock held for that window) can be polluted, or can
/// deadlock against the measured operation's own legitimate internal
/// parallel hashing.
///
/// Instead, [`with_exclusive_hash_file_call_count`] runs the measured
/// closure inside a *dedicated* `rayon` thread pool (never the shared
/// global one) and records exactly which threads belong to it (the
/// calling thread plus that pool's workers, discovered via
/// [`rayon::ThreadPool::broadcast`]). `before_file_hash` only counts a call
/// when it runs on one of those registered threads, so calls made by
/// unrelated tests on other threads are provably excluded, without ever
/// blocking the measured operation's own hashing.
#[cfg(any(test, feature = "test-support"))]
static HASH_FILE_MEASUREMENT: std::sync::Mutex<
    Option<(std::collections::HashSet<std::thread::ThreadId>, u64)>,
> = std::sync::Mutex::new(None);

#[cfg(any(test, feature = "test-support"))]
fn before_file_hash(path: &Path) {
    race_test_hooks::fire_before_read(path);
    let mut guard = HASH_FILE_MEASUREMENT.lock().unwrap();
    if let Some((threads, count)) = guard.as_mut()
        && threads.contains(&std::thread::current().id())
    {
        *count += 1;
    }
}

/// Serializes concurrent uses of [`with_exclusive_hash_file_call_count`]
/// against each other (the single `HASH_FILE_MEASUREMENT` slot only
/// supports one active measurement at a time); does not affect unrelated
/// tests' `hash_file_oid` calls at all.
#[cfg(any(test, feature = "test-support"))]
static HASH_FILE_MEASUREMENT_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Test-only count of durability syncs of staged cache files. `sync_staged`
// always runs on its caller's thread (never inside the concurrent copy/hash
// halves of `Hybrid`/`Mmap`), so a thread-local counter is sufficient.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static SYNC_ALL_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
fn record_sync_all() {
    SYNC_ALL_CALLS.with(|c| c.set(c.get() + 1));
}

#[cfg(any(test, feature = "test-support"))]
pub fn reset_sync_all_call_count() {
    SYNC_ALL_CALLS.with(|c| c.set(0));
}

/// Durability syncs of staged cache files made on the current thread since
/// the last [`reset_sync_all_call_count`].
#[cfg(any(test, feature = "test-support"))]
pub fn sync_all_call_count() -> u64 {
    SYNC_ALL_CALLS.with(std::cell::Cell::get)
}

/// Current call count for the active [`with_exclusive_hash_file_call_count`]
/// measurement. Only meaningful while called from inside that closure.
///
/// # Panics
/// Panics if the measurement mutex is poisoned.
#[cfg(any(test, feature = "test-support"))]
pub fn hash_file_call_count() -> u64 {
    HASH_FILE_MEASUREMENT
        .lock()
        .unwrap()
        .as_ref()
        .map_or(0, |(_, count)| *count)
}

/// Runs `f` inside a freshly built, private `rayon` thread pool, counting
/// standalone file hashes made by `f`'s own thread(s) only. See
/// `HASH_FILE_MEASUREMENT` for why this is immune both to unrelated
/// concurrently-running tests' hashing and to deadlocking against `f`'s
/// own internal parallel hashing. `f`'s `rayon` calls (`par_iter`, `join`,
/// ...) pick up the dedicated pool automatically because `f` runs via
/// [`rayon::ThreadPool::install`].
///
/// # Panics
/// Panics if the measurement mutex is poisoned or the worker pool cannot be created.
#[cfg(any(test, feature = "test-support"))]
pub fn with_exclusive_hash_file_call_count<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    let pool = rayon::ThreadPoolBuilder::new().build().unwrap();
    let mut threads: std::collections::HashSet<std::thread::ThreadId> = pool
        .broadcast(|_| std::thread::current().id())
        .into_iter()
        .collect();
    threads.insert(std::thread::current().id());

    let _gate = HASH_FILE_MEASUREMENT_GATE.lock().unwrap();
    *HASH_FILE_MEASUREMENT.lock().unwrap() = Some((threads, 0));
    let result = pool.install(f);
    *HASH_FILE_MEASUREMENT.lock().unwrap() = None;
    result
}

// Verification already parallelizes across files. For small inputs, mapping
// each file and scheduling a second level of Rayon work costs more than a
// sequential read. Large individual files can still use the whole pool.
const PARALLEL_HASH_THRESHOLD: u64 = 4 * 1024 * 1024;

/// Hash the entire file. The size hint only selects a read strategy.
pub(crate) fn hash_file_oid(path: &Path, size_hint: u64) -> Result<Oid> {
    #[cfg(any(test, feature = "test-support"))]
    before_file_hash(path);
    let mut hasher = blake3::Hasher::new();
    if size_hint <= PARALLEL_HASH_THRESHOLD {
        File::open(path).and_then(|file| hasher.update_reader(file))
    } else {
        hasher.update_mmap_rayon(path)
    }
    .map_err(|source| source_unreadable(path, source))?;
    Ok(Oid::from_bytes(*hasher.finalize().as_bytes()))
}

#[cfg(any(test, feature = "test-support"))]
pub use crate::file_state::read_test_hooks as race_test_hooks;

/// Cache entries are shared by content and may be materialized through
/// hardlinks, so nothing may ever write through them in place.
#[cfg(unix)]
fn read_only() -> std::fs::Permissions {
    std::os::unix::fs::PermissionsExt::from_mode(0o444)
}

/// Make a staged cache object read-only before it is published.
#[cfg(unix)]
fn protect_staged(tmp: &NamedTempFile) -> Result<()> {
    tmp.as_file()
        .set_permissions(read_only())
        .map_err(|source| staging_unwritable(tmp, source))
}

/// Apply the published-object protection to an existing path (test fixtures).
#[cfg(test)]
#[cfg_attr(
    not(unix),
    expect(
        clippy::unnecessary_wraps,
        clippy::missing_const_for_fn,
        reason = "Shares the fallible, non-const Unix signature; Windows protection is not modeled"
    )
)]
pub(crate) fn protect(path: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::set_permissions(path, read_only()).map_err(|source| CacheError::EntryUnwritable {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// The mode of a working-tree file that owns its inode (a copy or clone).
#[cfg(unix)]
const WORKTREE_FILE_MODE: u32 = 0o644;

/// Undo the cache's read-only bit on a materialized working-tree copy.
/// Only the cache entry should stay locked; files checked out into the
/// working tree are ordinary, writable files.
#[cfg(unix)]
pub fn unprotect(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(WORKTREE_FILE_MODE)).map_err(
        |source| CacheError::EntryUnwritable {
            path: path.to_path_buf(),
            source,
        },
    )
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    clippy::missing_const_for_fn,
    reason = "Shares the fallible, non-const Unix signature; Windows protection is not modeled"
)]
pub fn unprotect(_path: &Path) -> Result<()> {
    Ok(())
}

/// What [`materialize`] did at its destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Materialized {
    /// The destination was created and holds the object.
    Created,
    /// Something already occupied the destination. It was left untouched
    /// and nothing was created.
    Occupied,
}

/// Create `dest` from a cache object by trying each mode in `modes`, in
/// order, until one succeeds: [`MaterializationMode::Reflink`]
/// (copy-on-write clone: fast, space-efficient, and isolated from the
/// cache), [`MaterializationMode::Hardlink`] (shares the read-only cache
/// inode; requires the same filesystem), [`MaterializationMode::Symlink`]
/// (works across filesystems, but exposes the cache object path), or
/// [`MaterializationMode::Copy`] (always works, but duplicates the data).
/// An unsupported mode falls through to the next one.
///
/// Every mode creates `dest` exclusively, never following or replacing
/// whatever already exists there, and a failed mode removes only what it
/// created itself.
///
/// # Errors
/// Returns [`CacheError::MaterializationFailed`] with every attempted mode's
/// own error when no mode succeeds.
pub fn materialize(
    obj: &Path,
    dest: &Path,
    modes: &MaterializationStrategy,
) -> Result<Materialized> {
    let mut attempts = Vec::new();
    for mode in modes.modes() {
        match materialize_one(obj, dest, *mode) {
            Ok(()) => return Ok(Materialized::Created),
            Err(Attempt::Occupied) => return Ok(Materialized::Occupied),
            Err(Attempt::Failed(error)) => attempts.push((*mode, Box::new(error))),
        }
    }
    Err(CacheError::MaterializationFailed {
        dest: dest.to_path_buf(),
        attempts,
    })
}

/// Why one materialization mode did not create its destination.
enum Attempt {
    Occupied,
    Failed(CacheError),
}

/// Classify the result of a call that creates `dest` exclusively.
fn create<T>(
    created: std::io::Result<T>,
    failure: impl FnOnce(std::io::Error) -> CacheError,
) -> std::result::Result<T, Attempt> {
    created.map_err(|source| match source.kind() {
        std::io::ErrorKind::AlreadyExists => Attempt::Occupied,
        _ => Attempt::Failed(failure(source)),
    })
}

fn materialize_one(
    obj: &Path,
    dest: &Path,
    mode: MaterializationMode,
) -> std::result::Result<(), Attempt> {
    match mode {
        MaterializationMode::Reflink => reflink_writable(obj, dest),
        MaterializationMode::Hardlink => create(std::fs::hard_link(obj, dest), |source| {
            CacheError::EntryUnwritable {
                path: dest.to_path_buf(),
                source,
            }
        }),
        MaterializationMode::Symlink => symlink(obj, dest),
        MaterializationMode::Copy => copy_writable(obj, dest),
    }
}

fn entry_unreadable(obj: &Path, source: std::io::Error) -> CacheError {
    CacheError::EntryUnreadable {
        path: obj.to_path_buf(),
        source,
    }
}

/// Finish a created `dest`, removing it when finishing fails.
fn finish_created(dest: &Path, finished: Result<()>) -> std::result::Result<(), Attempt> {
    finished.map_err(|error| {
        let _ = std::fs::remove_file(dest);
        Attempt::Failed(error)
    })
}

/// Claim `dest` exclusively for a copy.
fn create_copy(dest: &Path) -> std::result::Result<File, Attempt> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, WORKTREE_FILE_MODE);
    create(options.open(dest), |source| CacheError::EntryUnwritable {
        path: dest.to_path_buf(),
        source,
    })
}

/// Copy into the exclusively created file itself. `std::fs::copy` would
/// reopen it with `O_TRUNC`, after which ext4 (`auto_da_alloc`) writes the
/// file back on close, a measurable per-file cost for small files; the
/// kernel copy behind `std::io::copy` is the same `copy_file_range`. The
/// mode is set on the open file so the result does not depend on the umask.
#[cfg(target_os = "linux")]
fn copy_writable(obj: &Path, dest: &Path) -> std::result::Result<(), Attempt> {
    use std::os::unix::fs::PermissionsExt;
    let mut source =
        File::open(obj).map_err(|source| Attempt::Failed(entry_unreadable(obj, source)))?;
    let mut copy = create_copy(dest)?;
    finish_created(
        dest,
        std::io::copy(&mut source, &mut copy)
            .map_err(|source| entry_unreadable(obj, source))
            .and_then(|_| {
                copy.set_permissions(std::fs::Permissions::from_mode(WORKTREE_FILE_MODE))
                    .map_err(|source| CacheError::EntryUnwritable {
                        path: dest.to_path_buf(),
                        source,
                    })
            }),
    )
}

/// Keep the platform's native copy (`CopyFileExW`, `fcopyfile`). It
/// truncates an existing destination, so the name is claimed exclusively
/// first and the copy fills the empty file just created.
#[cfg(not(target_os = "linux"))]
fn copy_writable(obj: &Path, dest: &Path) -> std::result::Result<(), Attempt> {
    drop(create_copy(dest)?);
    finish_created(
        dest,
        std::fs::copy(obj, dest)
            .map_err(|source| entry_unreadable(obj, source))
            .and_then(|_| unprotect(dest)),
    )
}

/// A copy-on-write clone: shares storage with `obj` until either side is
/// written. The clone is its own inode, so it needs the same unprotect as a
/// plain copy. The clone creates `dest` exclusively and removes it when
/// cloning fails.
#[cfg(not(target_vendor = "apple"))]
fn reflink_writable(obj: &Path, dest: &Path) -> std::result::Result<(), Attempt> {
    create(reflink_copy::reflink(obj, dest), |source| {
        entry_unreadable(obj, source)
    })?;
    finish_created(dest, unprotect(dest))
}

/// Apple's `clonefile` follows a symlink at its destination, even a dangling
/// one, and creates the link's target. Clone to a fresh name beside `dest`
/// instead, then claim `dest` with `link`, which never follows a symlink and
/// fails when anything occupies the name. Dropping the clone removes the
/// fresh name either way.
#[cfg(target_vendor = "apple")]
fn reflink_writable(obj: &Path, dest: &Path) -> std::result::Result<(), Attempt> {
    let dir = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let clone = tempfile::Builder::new()
        .prefix(".gat-reflink-")
        .make_in(dir, |path| reflink_copy::reflink(obj, path))
        .map_err(|source| Attempt::Failed(entry_unreadable(obj, source)))?;
    unprotect(clone.path()).map_err(Attempt::Failed)?;
    create(std::fs::hard_link(clone.path(), dest), |source| {
        CacheError::EntryUnwritable {
            path: dest.to_path_buf(),
            source,
        }
    })
}

#[cfg(unix)]
fn symlink(obj: &Path, dest: &Path) -> std::result::Result<(), Attempt> {
    create(std::os::unix::fs::symlink(obj, dest), |source| {
        entry_unreadable(obj, source)
    })
}

#[cfg(not(unix))]
fn symlink(obj: &Path, dest: &Path) -> std::result::Result<(), Attempt> {
    copy_writable(obj, dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn both_hash_strategies_read_to_eof_even_with_a_stale_size_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("payload");
        let bytes = vec![37; 256 * 1024 + 3];
        std::fs::write(&path, &bytes).unwrap();
        let expected = Oid::from_bytes(*blake3::hash(&bytes).as_bytes());
        for size in [0, PARALLEL_HASH_THRESHOLD, PARALLEL_HASH_THRESHOLD + 1] {
            assert_eq!(hash_file_oid(&path, size).unwrap(), expected);
        }
    }

    #[test]
    fn ingest_retries_interruptions_between_short_reads_and_before_eof() {
        struct InterruptedReader {
            bytes: Cursor<&'static [u8]>,
            interrupt: bool,
        }

        impl Read for InterruptedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.interrupt = !self.interrupt;
                if self.interrupt {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                let limit = buf.len().min(3);
                self.bytes.read(&mut buf[..limit])
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let objects = tmp.path().join("objects");
        let payload = b"interrupted source";
        let ingested = ingest(
            &objects,
            InterruptedReader {
                bytes: Cursor::new(payload),
                interrupt: false,
            },
        )
        .unwrap();
        assert_eq!(
            ingested.oid,
            Oid::from_bytes(*blake3::hash(payload).as_bytes())
        );
        assert_eq!(ingested.size, payload.len() as u64);
        assert_eq!(
            std::fs::read(cache_path_oid(&objects, &ingested.oid)).unwrap(),
            payload
        );
    }

    #[test]
    fn interrupted_read_preserves_terminal_errors() {
        let mut attempts = 0;
        struct Reader<'a>(&'a mut usize);
        impl Read for Reader<'_> {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                *self.0 += 1;
                Err(if *self.0 < 3 {
                    std::io::ErrorKind::Interrupted
                } else {
                    std::io::ErrorKind::PermissionDenied
                }
                .into())
            }
        }
        let error = read_uninterrupted(&mut Reader(&mut attempts), &mut [0]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn cache_writer_is_worker_safe_and_never_opens_the_proof_database() {
        fn assert_send_sync_static<T: Send + Sync + 'static>() {}

        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let objects_dir = tmp.path().join("objects");
        let root = layout.resolve_cache_root(Some(
            &gat_core::cache_location::CacheLocation::try_from_path(std::path::PathBuf::from(
                objects_dir.as_os_str(),
            ))
            .expect("nonempty fixture cache path"),
        ));
        let before = crate::cache::proof::test_support::snapshot().cache_db_opens;
        let writer = root.writer();

        let (_, publication) = writer.ingest(Cursor::new(b"worker payload")).unwrap();

        assert_send_sync_static::<CacheWriter>();
        assert_eq!(
            crate::cache::proof::test_support::snapshot().cache_db_opens,
            before
        );
        assert_eq!(format!("{publication:?}"), "CachePublication(..)");
    }

    #[test]
    fn temporary_creation_recovers_when_cache_directories_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let objects = tmp.path().join("cache/objects");
        for _ in 0..2 {
            let file = create_tmp_file(&objects).unwrap();
            assert!(file.path().is_file());
            file.close().unwrap();
            std::fs::remove_dir_all(tmp.path().join("cache")).unwrap();
        }
    }

    #[test]
    fn create_tmp_file_uses_the_plain_tmp_prefix_with_no_ownership_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let file = create_tmp_file(tmp.path()).unwrap();
        let name = file.path().file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(TEMP_PREFIX));
        assert!(
            !name.contains(&std::process::id().to_string()),
            "ordinary ingest temp names must not encode the pid: {name}"
        );
    }

    #[test]
    fn cache_path_is_objects_dir_joined_with_the_blake3_namespaced_fan_out() {
        // hygiene-ok: pure path-joining logic exercised with a stand-in string; no filesystem access happens at this path.
        let dir = Path::new("/tmp/objects");
        let hex = "0123456789abcdef".repeat(4);
        let oid = Oid::from_hex(&hex).unwrap();
        gat_core::oid::test_support::take_to_hex_calls();
        let path = cache_path_oid(dir, &oid);
        assert_eq!(path, dir.join(format!("blake3/01/23/{hex}")));
        assert_eq!(
            gat_core::oid::test_support::take_to_hex_calls(),
            0,
            "typed cache paths must encode directly without allocating an OID hex string"
        );
    }

    #[test]
    fn object_namespace_dir_is_objects_dir_joined_with_blake3() {
        // hygiene-ok: pure path-joining logic exercised with a stand-in string; no filesystem access happens at this path.
        let dir = Path::new("/tmp/objects");
        assert_eq!(object_namespace_dir(dir), dir.join("blake3"));
    }

    #[test]
    fn ingested_objects_never_land_at_the_old_root_level_fan_out_path() {
        // Removing the hash namespace must never identify another path
        // written by ingestion.
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let pointer = ingest(&objects_dir, Cursor::new(b"hello world")).unwrap();
        let key = crate::cache::layout::object_key_oid(&pointer.oid);
        let legacy_path = objects_dir.join(
            key.strip_prefix(crate::cache::layout::OBJECT_HASH_NAMESPACE)
                .and_then(|path| path.strip_prefix('/'))
                .unwrap(),
        );
        assert!(
            !legacy_path.exists(),
            "no object should ever be written to the pre-namespace root-level fan-out path"
        );
        assert!(cache_path_oid(&objects_dir, &pointer.oid).is_file());
    }

    #[test]
    fn cache_sqlite3_lives_at_the_objects_dir_root_not_under_blake3() {
        use crate::cache::proof::CacheState;

        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        std::fs::create_dir_all(&objects_dir).unwrap();
        // Opening the proof database creates cache.sqlite3 lazily; force
        // that by opening it directly.
        let _cache_state = CacheState::open_for_test(&objects_dir);
        assert!(
            objects_dir.join("cache.sqlite3").is_file(),
            "cache.sqlite3 must live at the objects_dir root"
        );
        assert!(
            !object_namespace_dir(&objects_dir)
                .join("cache.sqlite3")
                .exists(),
            "cache.sqlite3 must never be created under the blake3/ object namespace"
        );
    }

    #[test]
    fn has_object_false_then_true_after_ingest() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let pointer = ingest(&objects_dir, Cursor::new(b"hello world")).unwrap();
        let mut check = object_checker(&objects_dir);
        assert!(check(&pointer.oid));
        assert!(!check(&Oid::from_bytes([0; 32])));
        assert!(check(&pointer.oid));
    }

    #[test]
    fn has_object_rejects_a_non_regular_cache_path() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let oid = Oid::from_hex(&"ab".repeat(32)).unwrap();
        let path = cache_path_oid(&objects_dir, &oid);
        std::fs::create_dir_all(&path).unwrap();
        assert!(!has_object_oid(&objects_dir, &oid));

        #[cfg(unix)]
        {
            std::fs::remove_dir(&path).unwrap();
            let target = tmp.path().join("target");
            std::fs::write(&target, b"bytes").unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(!has_object_oid(&objects_dir, &oid));
        }
    }

    #[test]
    fn ingest_hashes_and_sizes_correctly() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let content = b"hello world";
        let pointer = ingest(&objects_dir, Cursor::new(content)).unwrap();
        let expected_oid = Oid::from_bytes(*(blake3::hash(content)).as_bytes());
        assert_eq!(pointer.oid, expected_oid);
        assert_eq!(pointer.size, content.len() as u64);
        let stored = std::fs::read(cache_path_oid(&objects_dir, &pointer.oid)).unwrap();
        assert_eq!(stored, content);
    }

    #[test]
    fn ingest_streams_correctly_across_the_shared_stream_buffer_boundary() {
        // Straddle the scratch buffer by a non-round amount so an
        // off-by-one in the read loop surfaces as a hash/size mismatch.
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let size = STREAM_BUFFER_SIZE * 2 + 137;
        let content = vec![0xABu8; size];
        let pointer = ingest(&objects_dir, Cursor::new(&content)).unwrap();
        let expected_oid = Oid::from_bytes(*(blake3::hash(&content)).as_bytes());
        assert_eq!(pointer.oid, expected_oid);
        assert_eq!(pointer.size, size as u64);
        let stored = std::fs::read(cache_path_oid(&objects_dir, &pointer.oid)).unwrap();
        assert_eq!(stored, content);
    }

    #[test]
    fn incremental_ingest_checks_identity_before_publication_and_discards_temps() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let root = layout.resolve_cache_root(None);
        let writer = root.writer();
        let expected = Oid::from_bytes(*blake3::hash(b"expected").as_bytes());
        let wrong = Oid::from_bytes(*blake3::hash(b"wrong").as_bytes());
        let mut initial = writer.begin_ingest().unwrap();
        initial.append(b"expected").unwrap();
        initial.finish(expected).unwrap();
        let mut ingest = writer.begin_ingest().unwrap();
        let scratch = ingest.staged.tmp.as_ref().unwrap().path().to_path_buf();
        ingest.append(b"wrong").unwrap();
        assert!(
            matches!(ingest.finish(expected).unwrap(), ExpectedIngest::HashMismatch { actual } if actual == wrong)
        );
        assert!(!scratch.exists());
        assert!(!cache_path_oid(&writer.root.objects_dir, &wrong).exists());
        assert_eq!(
            std::fs::read(cache_path_oid(&writer.root.objects_dir, &expected)).unwrap(),
            b"expected"
        );
        let ingest = writer.begin_ingest().unwrap();
        let scratch = ingest.staged.tmp.as_ref().unwrap().path().to_path_buf();
        drop(ingest);
        assert!(!scratch.exists());
    }

    #[test]
    fn interrupted_candidate_drops_staging_before_reading_the_next_chunk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let staged = root.writer().begin_ingest().unwrap().staged;
        let scratch = staged.tmp.as_ref().unwrap().path().to_owned();
        let mut bytes = &b"firstsecond"[..];
        let cancelled = std::cell::Cell::new(false);
        let result = staged
            .read_from(&mut bytes, Some(5), Staging::Speculative, || {
                cancelled.replace(true)
            })
            .unwrap();
        assert!(result.is_none());
        assert_eq!(bytes, b"second");
        assert!(!scratch.exists());
    }

    #[test]
    fn incremental_ingest_cancellation_after_sync_preserves_existing_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let writer = root.writer();
        let oid = Oid::from_bytes(*blake3::hash(b"valid").as_bytes());
        let mut initial = writer.begin_ingest().unwrap();
        initial.append(b"valid").unwrap();
        initial.finish(oid).unwrap();
        let mut ingest = writer.begin_ingest().unwrap();
        ingest.append(b"valid").unwrap();
        let staging = ingest.staged.tmp.as_ref().unwrap().path().to_owned();
        let calls = AtomicUsize::new(0);
        assert!(
            ingest
                .finish_unless_cancelled(oid, || calls.fetch_add(1, Ordering::Relaxed) == 1)
                .unwrap()
                .is_none()
        );
        assert!(!staging.exists());
        let mut existing = root.open_client().object(&oid).open().unwrap();
        assert_eq!(existing.read_small(32).unwrap(), b"valid");
    }

    #[test]
    fn ingest_sized_with_a_small_known_size_matches_the_unknown_size_ingest() {
        // A small known-size download must produce exactly the same
        // stored bytes/oid as the unknown-size path -- only the scratch
        // buffer's initial allocation differs (right-sized instead of a
        // full STREAM_BUFFER_SIZE), never the observable ingest result.
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let objects_dir = tmp.path().join("objects");
        let root = layout.resolve_cache_root(Some(
            &gat_core::cache_location::CacheLocation::try_from_path(std::path::PathBuf::from(
                objects_dir.as_os_str(),
            ))
            .expect("nonempty fixture cache path"),
        ));
        let writer = root.writer();
        let content = b"a small known-size remote object";

        let (ingested, publication) = writer
            .ingest_sized(Cursor::new(content), content.len() as u64)
            .unwrap();

        let expected_oid = Oid::from_bytes(*(blake3::hash(content)).as_bytes());
        assert_eq!(ingested.oid, expected_oid);
        assert_eq!(ingested.size, content.len() as u64);
        assert_eq!(publication.oid(), expected_oid);
        let stored = std::fs::read(cache_path_oid(&objects_dir, &ingested.oid)).unwrap();
        assert_eq!(stored, content);
    }

    #[test]
    fn ingest_classifies_source_read_failures_separately_from_cache_writes() {
        struct FailingReader;

        impl std::io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("source-read-sentinel"))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let err = ingest_delta(&tmp.path().join("objects"), FailingReader).unwrap_err();
        assert!(matches!(
            err,
            CacheError::SourceUnreadable { ref source }
                if source.to_string() == "source-read-sentinel"
        ));
    }

    #[test]
    fn file_ingest_preserves_size_and_cleans_staging_on_read_failure() {
        for strategy in [
            IngestStrategy::Safe,
            IngestStrategy::Hybrid,
            IngestStrategy::Mmap,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let objects = tmp.path().join("objects");
            let source = tmp.path().join("source");
            std::fs::write(&source, b"content").unwrap();
            let result = ingest_file(&objects, &source, strategy).unwrap();
            assert_eq!(result.size, 7);
            assert!(ingest_file(&objects, &tmp.path().join("absent"), strategy).is_err());
            assert!(!std::fs::read_dir(&objects).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tmp-")
            }));
        }
    }

    #[test]
    fn ingest_file_matches_streaming_ingest_and_dedups() {
        for strategy in IngestStrategy::ALL {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let content = vec![9u8; 200_000]; // big enough to exercise both copy and mmap-hash paths
            let src = tmp.path().join("src.bin");
            std::fs::write(&src, &content).unwrap();

            let via_file = ingest_file(&objects_dir, &src, strategy).unwrap();
            let expected_oid = Oid::from_bytes(*(blake3::hash(&content)).as_bytes());
            assert_eq!(via_file.oid, expected_oid, "strategy {strategy:?}");
            assert_eq!(via_file.size, content.len() as u64, "strategy {strategy:?}");
            let stored = std::fs::read(cache_path_oid(&objects_dir, &via_file.oid)).unwrap();
            assert_eq!(stored, content, "strategy {strategy:?}");

            // same content via the streaming path produces the identical oid
            let via_stream = ingest(&objects_dir, Cursor::new(&content)).unwrap();
            assert_eq!(via_file, via_stream, "strategy {strategy:?}");

            // re-ingesting the same file dedups (no leftover temp files)
            ingest_file(&objects_dir, &src, strategy).unwrap();
            let leftovers: Vec<_> = std::fs::read_dir(&objects_dir)
                .unwrap()
                .filter_map(std::result::Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-"))
                .collect();
            assert!(leftovers.is_empty(), "strategy {strategy:?}");
        }
    }

    #[test]
    fn ingest_dedups_identical_content() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let p1 = ingest(&objects_dir, Cursor::new(b"same content")).unwrap();
        let p2 = ingest(&objects_dir, Cursor::new(b"same content")).unwrap();
        assert_eq!(p1, p2);
        // no leftover temp files after dedup
        let leftovers: Vec<_> = std::fs::read_dir(&objects_dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn ingest_handles_empty_content() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let pointer = ingest(&objects_dir, Cursor::new(b"")).unwrap();
        assert_eq!(pointer.size, 0);
        assert!(has_object_oid(&objects_dir, &pointer.oid));
    }

    #[test]
    fn ingest_from_concurrent_threads_is_content_addressed_correctly() {
        // Each thread ingests distinct content concurrently; every object
        // must land in the cache under its own correct oid with no
        // corruption from colliding temp filenames.
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        std::thread::scope(|s| {
            for i in 0..16 {
                let objects_dir = &objects_dir;
                s.spawn(move || {
                    let content = format!("distinct content #{i}").into_bytes();
                    let ingested = ingest(objects_dir, Cursor::new(&content)).unwrap();
                    let stored = std::fs::read(cache_path_oid(objects_dir, &ingested.oid)).unwrap();
                    assert_eq!(stored, content);
                });
            }
        });
    }

    #[test]
    fn ingest_from_concurrent_threads_dedups_identical_content_safely() {
        // Many threads race to ingest the *same* content concurrently.
        // Whichever one wins the publish race, every thread must observe
        // the same correct oid and the final on-disk bytes must match it
        // -- no torn/partial object from two publishes overlapping.
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let content = vec![7u8; 300_000];
        let oids: Vec<Oid> = std::thread::scope(|s| {
            #[allow(
                clippy::needless_collect,
                reason = "Spawn every worker before joining any of them so the test exercises concurrent execution"
            )]
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let objects_dir = &objects_dir;
                    let content = &content;
                    s.spawn(move || ingest(objects_dir, Cursor::new(content)).unwrap().oid)
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let expected_oid = Oid::from_bytes(*(blake3::hash(&content)).as_bytes());
        assert!(oids.iter().all(|oid| *oid == expected_oid));
        let stored = std::fs::read(cache_path_oid(&objects_dir, &expected_oid)).unwrap();
        assert_eq!(stored, content);
        // no leftover temp files after the race resolves
        let leftovers: Vec<_> = std::fs::read_dir(&objects_dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn ingest_file_from_concurrent_threads_is_content_addressed_correctly() {
        // Same invariant as `ingest_from_concurrent_threads_is_content_addressed_correctly`,
        // but through the large-file `ingest_file` path (safe/hybrid/mmap),
        // whose temp-file handling and finalization differ from the
        // streaming `ingest`.
        let tmp = tempfile::tempdir().unwrap();
        let srcs: Vec<(PathBuf, Vec<u8>)> = (0..8)
            .map(|i| {
                let content: Vec<u8> = (0..150_000usize)
                    .map(|b| ((b + i * 37) % 251).to_le_bytes()[0])
                    .collect();
                let src = tmp.path().join(format!("src-{i}.bin"));
                std::fs::write(&src, &content).unwrap();
                (src, content)
            })
            .collect();
        // Strategies share only immutable sources; each starts with an empty
        // cache so all workers still exercise publication and deduplication.
        for strategy in IngestStrategy::ALL {
            let objects_dir = tmp.path().join(format!("objects-{strategy:?}"));
            std::thread::scope(|s| {
                for (src, content) in &srcs {
                    let objects_dir = &objects_dir;
                    s.spawn(move || {
                        let ingested = ingest_file(objects_dir, src, strategy).unwrap();
                        let expected_oid = Oid::from_bytes(*(blake3::hash(content)).as_bytes());
                        assert_eq!(ingested.oid, expected_oid, "strategy {strategy:?}");
                        let stored =
                            std::fs::read(cache_path_oid(objects_dir, &ingested.oid)).unwrap();
                        assert_eq!(stored, *content, "strategy {strategy:?}");
                    });
                }
            });
        }
    }

    #[test]
    fn ingest_file_from_concurrent_threads_dedups_identical_content_safely() {
        // Many threads race to `ingest_file` the *same* source content
        // concurrently, each through its own independently-created temp
        // file. Whichever wins the publish race, every thread must observe
        // the same correct oid and the final on-disk bytes must match it.
        let tmp = tempfile::tempdir().unwrap();
        let content: Vec<u8> = (0..250_000usize)
            .map(|i| (i % 197).to_le_bytes()[0])
            .collect();
        let src = tmp.path().join("src.bin");
        std::fs::write(&src, &content).unwrap();
        let expected_oid = Oid::from_bytes(*(blake3::hash(&content)).as_bytes());
        // Strategies share only immutable sources; each starts with an empty
        // cache so all workers still exercise publication and deduplication.
        for strategy in IngestStrategy::ALL {
            let objects_dir = tmp.path().join(format!("objects-{strategy:?}"));
            let oids: Vec<Oid> = std::thread::scope(|s| {
                #[allow(
                    clippy::needless_collect,
                    reason = "Spawn every worker before joining any of them so the test exercises concurrent execution"
                )]
                let handles: Vec<_> = (0..8)
                    .map(|_| {
                        let objects_dir = &objects_dir;
                        let src = &src;
                        s.spawn(move || ingest_file(objects_dir, src, strategy).unwrap().oid)
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            assert!(
                oids.iter().all(|oid| *oid == expected_oid),
                "strategy {strategy:?}"
            );
            let stored = std::fs::read(cache_path_oid(&objects_dir, &expected_oid)).unwrap();
            assert_eq!(stored, content, "strategy {strategy:?}");
            // no leftover temp files after the race resolves
            let leftovers: Vec<_> = std::fs::read_dir(&objects_dir)
                .unwrap()
                .filter_map(std::result::Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-"))
                .collect();
            assert!(leftovers.is_empty(), "strategy {strategy:?}");
        }
    }

    #[test]
    fn ingest_repairs_corrupted_existing_object_instead_of_trusting_it() {
        // A pre-existing object at the destination path with the wrong
        // bytes (bit rot, manual tampering, ...) must never be trusted by
        // filename alone: since it isn't `protect`ed (plain `std::fs::write`
        // leaves ordinary, writable permissions), it's replaced by the
        // freshly verified temp file rather than re-hashed and kept.
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let content = b"the real content";
        let oid = Oid::from_bytes(*(blake3::hash(content)).as_bytes());
        let dest = cache_path_oid(&objects_dir, &oid);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"corrupted garbage bytes").unwrap();

        let ingested = ingest(&objects_dir, Cursor::new(content)).unwrap();
        assert_eq!(ingested.oid, oid);
        let stored = std::fs::read(&dest).unwrap();
        assert_eq!(stored, content);
    }

    /// Proof-based dedup replaces the old read-only-permission trust
    /// heuristic: `protect`'s read-only bit is
    /// mutation prevention, never identity proof on its own. An existing
    /// object that is `protect`ed but has no reusable
    /// [`crate::cache::proof::CacheState`] proof on record for
    /// its oid (e.g. never stamped by a prior `finalize_tmp`, or bit
    /// rot/tampering after protection) is *not* trusted by permission
    /// bits alone -- it is replaced by the already-verified `tmp` without
    /// ever being hashed.
    #[test]
    fn finalize_tmp_replaces_a_protected_but_unproven_existing_object_without_rehashing_it() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let content = b"the real content";
        let oid = Oid::from_bytes(*(blake3::hash(content)).as_bytes());
        let dest = cache_path_oid(&objects_dir, &oid);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"corrupted but protected bytes").unwrap();
        protect(&dest).unwrap();
        #[cfg(unix)]
        let linked = {
            let linked = tmp.path().join("materialized-link");
            std::fs::hard_link(&dest, &linked).unwrap();
            linked
        };

        let ingested = ingest(&objects_dir, Cursor::new(content)).unwrap();
        assert_eq!(ingested.oid, oid);
        // Replaced -- `protect`'s permission bit alone proves nothing
        // about this destination's identity without a recorded proof.
        assert_eq!(std::fs::read(&dest).unwrap(), content);
        #[cfg(unix)]
        {
            assert_eq!(
                std::fs::read(&linked).unwrap(),
                b"corrupted but protected bytes"
            );
            assert!(std::fs::metadata(&linked).unwrap().permissions().readonly());
        }
    }

    /// The proof-based counterpart of the test above: an existing
    /// destination with a reusable [`crate::cache::proof::CacheState`]
    /// proof whose stat still matches is trusted as-is -- `finalize_tmp`
    /// never re-reads/re-hashes its bytes to decide, even though `tmp`
    /// was already independently verified to hash to the same `oid`.
    /// Characterized by corrupting the destination's bytes *in place*
    /// after recording its proof, while explicitly restoring its
    /// original size and mtime (so the stat proof still matches): a
    /// rehash-based repair would still catch that and overwrite it, but
    /// the proof-trust path must leave it alone.
    #[test]
    fn finalize_tmp_trusts_a_reusable_cache_proof_without_rehashing_the_destination() {
        use crate::cache::proof::CacheState;
        use crate::file_state::coherent_observation;
        use gat_core::oid::Oid;

        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let content = b"the real content";
        let oid = Oid::from_bytes(*(blake3::hash(content)).as_bytes());
        let dest = cache_path_oid(&objects_dir, &oid);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, content).unwrap();
        protect(&dest).unwrap();

        let observed =
            coherent_observation(&dest, |_| Ok::<(), crate::file_state::FileStateError>(()))
                .unwrap();
        let proof = observed.proof;
        let state = CacheState::open_for_test(&objects_dir);
        state.upsert(&oid, &proof).unwrap();

        // Corrupt the destination's bytes without changing its size or
        // mtime, so the recorded proof still matches: if `finalize_tmp`
        // ever read/hashed this file, it would detect the mismatch and
        // repair it, but the proof-based path must trust it untouched.
        let corrupted = b"corrupted bytes!";
        assert_eq!(corrupted.len(), content.len());
        unprotect(&dest).unwrap();
        let mtime = std::fs::metadata(&dest).unwrap().modified().unwrap();
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&dest).unwrap();
            f.write_all(corrupted).unwrap();
        }
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dest)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        protect(&dest).unwrap();

        let ingested = ingest(&objects_dir, Cursor::new(content)).unwrap();
        assert_eq!(ingested.oid, oid);
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            corrupted,
            "trusted purely from the reusable proof -- never re-read/re-hashed"
        );
    }

    /// Publishing a freshly ingested cache object performs
    /// exactly one durability `sync_all` (of the temp file, before
    /// publication). [`finalize_tmp_seeds_a_reusable_proof_with_no_extra_hash`]
    /// also proves that proof
    /// creation adds no destination content read/hash --
    /// [`crate::atomic::persist_finalized_with_proof`] mints the proof
    /// from that same already-synced temp file, so proof creation is
    /// pure metadata already in hand.
    #[test]
    fn ingest_performs_exactly_one_durability_sync() {
        use crate::cache::proof::CacheState;

        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        reset_sync_all_call_count();

        let ingested = ingest(&objects_dir, Cursor::new(b"exactly once".as_slice())).unwrap();

        assert_eq!(
            sync_all_call_count(),
            1,
            "publishing a fresh object must durably sync its temp file exactly once"
        );

        let dest = cache_path_oid(&objects_dir, &ingested.oid);
        let observed = observe_regular_file_no_follow(&dest).unwrap();
        let state = CacheState::open_for_test(&objects_dir);
        let proof = state.lookup(&ingested.oid).unwrap();
        assert_eq!(proof, Some(observed));
    }

    /// A brand-new object, published for the first time, is seeded with a
    /// reusable proof immediately -- the proof describes exactly the
    /// bytes just written, and the coherent-observation model does not
    /// needs to wait out any racy window before trusting it.
    #[test]
    fn finalize_tmp_seeds_a_reusable_proof_for_a_freshly_published_object() {
        use crate::cache::proof::CacheState;

        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let content = b"fresh content";
        let ingested = ingest(&objects_dir, Cursor::new(content)).unwrap();
        let oid = ingested.oid;

        let dest = cache_path_oid(&objects_dir, &ingested.oid);
        let observed = observe_regular_file_no_follow(&dest)
            .expect("the freshly published destination must still be a regular file");

        let state = CacheState::open_for_test(&objects_dir);
        let proof = state.lookup(&oid).unwrap();
        assert_eq!(
            proof,
            Some(observed),
            "a freshly published object's proof must be seeded immediately, matching \
             the destination's actual stat"
        );
    }

    /// Publication seeds a reusable proof without ever calling
    /// `hash_file_oid` on the destination.
    #[test]
    fn finalize_tmp_seeds_a_reusable_proof_with_no_extra_hash() {
        use crate::cache::proof::CacheState;
        use gat_core::oid::Oid;

        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        std::fs::create_dir_all(&objects_dir).unwrap();
        let content = b"old enough content";
        let oid = Oid::from_bytes(*(blake3::hash(content)).as_bytes());

        let mut named = tempfile::Builder::new()
            .prefix("tmp-")
            .tempfile_in(&objects_dir)
            .unwrap();
        named.write_all(content).unwrap();
        named.as_file_mut().sync_all().unwrap();

        let (ingested, hashes) = with_exclusive_hash_file_call_count(|| {
            let ingested = finalize_tmp(&objects_dir, named, oid, content.len() as u64);
            (ingested, hash_file_call_count())
        });
        assert_eq!(ingested.unwrap().oid, oid);
        assert_eq!(hashes, 0);

        let state = CacheState::open_for_test(&objects_dir);
        let proof = state
            .lookup(&oid)
            .unwrap()
            .expect("a fresh publish should seed a reusable proof");
        let current =
            crate::file_state::observe_regular_file_no_follow(&cache_path_oid(&objects_dir, &oid))
                .unwrap();
        assert!(current.matches(&proof));
    }

    /// A `cache.sqlite3` that can't be opened/understood (here, something
    /// else occupying that filename) must never fail publication or make
    /// otherwise-valid, already-verified object bytes inaccessible -- it
    /// only costs a later redundant hash (matching the failure
    /// contract for `CacheState`/`CacheClient::verify`).
    #[test]
    fn finalize_tmp_survives_an_unusable_cache_database() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        std::fs::create_dir_all(&objects_dir).unwrap();
        // A directory where `cache.sqlite3` should be makes it unopenable
        // as a database, so `CacheState::open` degrades to disabled.
        std::fs::create_dir_all(objects_dir.join("cache.sqlite3")).unwrap();

        let content = b"still published correctly";
        let ingested = ingest(&objects_dir, Cursor::new(content)).unwrap();
        let dest = cache_path_oid(&objects_dir, &ingested.oid);
        assert_eq!(std::fs::read(&dest).unwrap(), content);
    }

    #[test]
    fn ingest_file_repairs_corrupted_existing_object() {
        for strategy in IngestStrategy::ALL {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let content = vec![3u8; 100_000];
            let src = tmp.path().join("src.bin");
            std::fs::write(&src, &content).unwrap();
            let oid = Oid::from_bytes(*(blake3::hash(&content)).as_bytes());
            let dest = cache_path_oid(&objects_dir, &oid);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(&dest, b"not the right bytes at all").unwrap();

            let ingested = ingest_file(&objects_dir, &src, strategy).unwrap();
            assert_eq!(ingested.oid, oid, "strategy {strategy:?}");
            assert_eq!(
                std::fs::read(&dest).unwrap(),
                content,
                "strategy {strategy:?}"
            );
        }
    }

    #[test]
    fn speculative_staging_requires_writable_storage_only_for_matching_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let writer = root.writer();
        let file = tmp.path().join("candidate");
        let bytes = b"unrelated local edit";
        std::fs::write(&file, bytes).unwrap();
        let actual = Oid::from_bytes(*blake3::hash(bytes).as_bytes());
        let expected = Oid::from_bytes([42; 32]);
        std::fs::create_dir_all(writer.root.objects_dir.parent().unwrap()).unwrap();
        std::fs::write(&writer.root.objects_dir, b"obstruction").unwrap();

        let stage = || {
            writer
                .stage_candidate(&file, bytes.len() as u64, || false)
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            stage().finish(expected).unwrap(),
            ExpectedIngest::HashMismatch { actual }
        );
        assert!(matches!(
            stage().finish(actual),
            Err(CacheError::DirectoryUnavailable { .. } | CacheError::TempFileUnavailable { .. })
        ));
    }

    #[test]
    fn a_speculative_write_failure_does_not_truncate_the_observed_digest() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(temp.path().to_owned()).resolve_cache_root(None);
        let writer = root.writer();
        let actual = Oid::from_bytes(*blake3::hash(b"prefix and suffix").as_bytes());
        let stage = || {
            let mut ingest = writer.begin_ingest().unwrap();
            ingest.append(b"prefix").unwrap();
            let (writable, path) = ingest.staged.tmp.unwrap().into_parts();
            drop(writable);
            let read_only = File::open(&path).unwrap();
            ingest.staged.tmp = Ok(NamedTempFile::from_parts(read_only, path));
            for part in [&b" and "[..], b"suffix"] {
                ingest.staged.append(part, Staging::Speculative).unwrap();
            }
            ingest
        };
        assert_eq!(
            stage().finish(Oid::from_bytes([0; 32])).unwrap(),
            ExpectedIngest::HashMismatch { actual }
        );
        assert!(matches!(
            stage().finish(actual),
            Err(CacheError::EntryUnwritable { .. })
        ));
    }

    #[test]
    fn deferred_recovery_checks_the_leaf_at_publication_and_repairs_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let writer = root.writer();
        let content = b"recovered";
        let oid = Oid::from_bytes(*blake3::hash(content).as_bytes());
        let dest = cache_path_oid(&writer.root.objects_dir, &oid);
        let prepare = || {
            let mut ingest = writer.begin_ingest().unwrap();
            ingest.append(content).unwrap();
            let checked = ingest.check_unless_cancelled(oid, || false).unwrap();
            let Some(CheckedIngest::Verified(object)) = checked else {
                panic!("expected matching content");
            };
            object.prepare(true).unwrap()
        };

        // A different writer can occupy the path while the coordinator
        // is retiring an invalid worktree proof.
        let pending = prepare();
        std::fs::create_dir(&dest).unwrap();
        assert!(matches!(
            pending.finish(),
            Err(CacheError::EntryUnreadable { path, .. }) if path == dest
        ));
        std::fs::remove_dir(&dest).unwrap();

        let pending = prepare();
        std::fs::write(&dest, b"corrupt").unwrap();
        let receipt = pending.finish().unwrap();
        assert_eq!(receipt.oid(), oid);
        assert_eq!(std::fs::read(dest).unwrap(), content);
    }

    #[test]
    fn expected_ingest_atomically_replaces_the_corrupted_object() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let writer = root.writer();
        let objects_dir = &writer.root.objects_dir;
        let content = b"repaired content";
        let expected = Oid::from_bytes(*(blake3::hash(content)).as_bytes());
        let dest = cache_path_oid(objects_dir, &expected);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"corrupted").unwrap();

        let mut ingest = writer.begin_ingest().unwrap();
        ingest.append(content).unwrap();
        let result = ingest.finish(expected).unwrap();

        assert!(matches!(result, ExpectedIngest::Published { .. }));
        assert_eq!(std::fs::read(dest).unwrap(), content);
    }

    #[test]
    fn expected_ingest_mismatch_preserves_the_corrupted_object() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let writer = root.writer();
        let objects_dir = &writer.root.objects_dir;
        let expected = Oid::from_bytes(*(blake3::hash(b"expected")).as_bytes());
        let actual = Oid::from_bytes(*(blake3::hash(b"unexpected")).as_bytes());
        let expected_dest = cache_path_oid(objects_dir, &expected);
        let actual_dest = cache_path_oid(objects_dir, &actual);
        std::fs::create_dir_all(expected_dest.parent().unwrap()).unwrap();
        std::fs::write(&expected_dest, b"corrupted").unwrap();

        let mut ingest = writer.begin_ingest().unwrap();
        ingest.append(b"unexpected").unwrap();
        let result = ingest.finish(expected).unwrap();

        assert_eq!(result, ExpectedIngest::HashMismatch { actual });
        assert_eq!(std::fs::read(expected_dest).unwrap(), b"corrupted");
        assert!(!actual_dest.exists());
    }

    #[test]
    fn ingest_leaves_no_orphaned_temp_file_when_reader_errors() {
        // A reader that fails partway through must not leave a leftover
        // temp file behind -- `NamedTempFile`'s `Drop` cleans it up even
        // though `ingest` returns early via `?` before ever reaching
        // `finalize_tmp`.
        struct FailingReader {
            emitted: usize,
        }
        impl std::io::Read for FailingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.emitted > 0 {
                    return Err(std::io::Error::other("simulated crash mid-read"));
                }
                let n = 4.min(buf.len());
                buf[..n].copy_from_slice(&b"part"[..n]);
                self.emitted += 1;
                Ok(n)
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let err = ingest(&objects_dir, FailingReader { emitted: 0 });
        assert!(err.is_err());
        let leftovers: Vec<_> = std::fs::read_dir(&objects_dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .collect();
        assert!(leftovers.is_empty(), "leftover entries: {leftovers:?}");
    }

    #[test]
    fn ingest_large_file_hashes_and_stores_correctly() {
        // Large enough to meaningfully exercise the mmap/rayon hashing
        // path in `ingest_file`, not just the small in-memory buffer path.
        // Deterministic pseudo-random-ish content (not all-same-byte) so a
        // hasher bug that only shows up on varied input would be caught.
        let content: Vec<u8> = (0..8_000_000usize)
            .map(|i| (i % 251).to_le_bytes()[0])
            .collect();
        let expected_oid = Oid::from_bytes(*(blake3::hash(&content)).as_bytes());
        for strategy in IngestStrategy::ALL {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let src = tmp.path().join("large.bin");
            std::fs::write(&src, &content).unwrap();

            let ingested = ingest_file(&objects_dir, &src, strategy).unwrap();
            assert_eq!(ingested.oid, expected_oid, "strategy {strategy:?}");
            assert_eq!(ingested.size, content.len() as u64, "strategy {strategy:?}");
            let stored = std::fs::read(cache_path_oid(&objects_dir, &ingested.oid)).unwrap();
            assert_eq!(stored, content, "strategy {strategy:?}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn ingest_leaves_cache_object_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let pointer = ingest(&objects_dir, Cursor::new(b"payload")).unwrap();
        let path = cache_path_oid(&objects_dir, &pointer.oid);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444);
    }

    #[test]
    fn ingest_file_hybrid_matches_hash_of_unmodified_source() {
        // The common case: nothing touches the source during the
        // concurrent copy+hash, so the optimistic hash-of-source result
        // must be trusted and match the safe hash-of-copy result exactly.
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let content: Vec<u8> = (0..500_000usize)
            .map(|i| (i % 199).to_le_bytes()[0])
            .collect();
        let src = tmp.path().join("src.bin");
        std::fs::write(&src, &content).unwrap();

        let ingested = ingest_file(&objects_dir, &src, IngestStrategy::Hybrid).unwrap();
        let expected_oid = Oid::from_bytes(*(blake3::hash(&content)).as_bytes());
        assert_eq!(ingested.oid, expected_oid);
        assert_eq!(ingested.size, content.len() as u64);
    }

    #[test]
    #[cfg(unix)]
    fn ingest_file_hybrid_rehashes_the_copy_when_the_source_is_a_symlink() {
        // A symlinked source carries no no-follow observation, so the
        // concurrent hash-of-source is never trusted.
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let target = tmp.path().join("target.bin");
        std::fs::write(&target, b"linked content").unwrap();
        let src = tmp.path().join("src.bin");
        std::os::unix::fs::symlink(&target, &src).unwrap();

        let (ingested, hashes) = with_exclusive_hash_file_call_count(|| {
            let ingested = ingest_file(&objects_dir, &src, IngestStrategy::Hybrid).unwrap();
            (ingested, hash_file_call_count())
        });
        assert_eq!(hashes, 1);
        assert_eq!(
            ingested.oid,
            Oid::from_bytes(*blake3::hash(b"linked content").as_bytes())
        );
    }

    #[test]
    fn ingest_file_mmap_matches_streaming_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let content: Vec<u8> = (0..1_000_000usize)
            .map(|i| (i % 253).to_le_bytes()[0])
            .collect();
        let src = tmp.path().join("src.bin");
        std::fs::write(&src, &content).unwrap();

        let ingested = ingest_file(&objects_dir, &src, IngestStrategy::Mmap).unwrap();
        let expected_oid = Oid::from_bytes(*(blake3::hash(&content)).as_bytes());
        assert_eq!(ingested.oid, expected_oid);
        assert_eq!(ingested.size, content.len() as u64);
        let stored = std::fs::read(cache_path_oid(&objects_dir, &ingested.oid)).unwrap();
        assert_eq!(stored, content);
    }

    #[test]
    fn ingest_file_mmap_handles_empty_file() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let src = tmp.path().join("empty.bin");
        std::fs::write(&src, b"").unwrap();

        let ingested = ingest_file(&objects_dir, &src, IngestStrategy::Mmap).unwrap();
        assert_eq!(ingested.size, 0);
        assert_eq!(ingested.oid, Oid::from_bytes(*blake3::hash(b"").as_bytes()));
    }

    #[test]
    #[cfg(unix)]
    fn unprotect_restores_writable_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        protect(&path).unwrap();
        unprotect(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    fn materialize_copy_mode_produces_writable_independent_file() {
        let tmp = tempfile::tempdir().unwrap();
        let obj = tmp.path().join("obj");
        std::fs::write(&obj, b"payload").unwrap();
        protect(&obj).unwrap();
        let dest = tmp.path().join("dest");
        assert_eq!(
            materialize(&obj, &dest, &MaterializationMode::Copy.into()).unwrap(),
            Materialized::Created
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"payload");
        std::fs::write(&dest, b"edited").unwrap(); // writable, doesn't error
        assert_eq!(std::fs::read(&obj).unwrap(), b"payload"); // cache untouched
    }

    #[test]
    #[cfg(unix)]
    fn materialize_copy_mode_sets_the_working_tree_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let obj = tmp.path().join("obj");
        std::fs::write(&obj, b"payload").unwrap();
        protect(&obj).unwrap();
        let dest = tmp.path().join("dest");
        assert_eq!(
            materialize(&obj, &dest, &MaterializationMode::Copy.into()).unwrap(),
            Materialized::Created
        );
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    #[cfg(unix)]
    fn materialize_hardlink_mode_shares_inode() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let obj = tmp.path().join("obj");
        std::fs::write(&obj, b"payload").unwrap();
        protect(&obj).unwrap();
        let dest = tmp.path().join("dest");
        assert_eq!(
            materialize(&obj, &dest, &MaterializationMode::Hardlink.into()).unwrap(),
            Materialized::Created
        );
        assert_eq!(
            std::fs::metadata(&dest).unwrap().ino(),
            std::fs::metadata(&obj).unwrap().ino()
        );
    }

    #[test]
    #[cfg(unix)]
    fn materialize_symlink_mode_links_to_object() {
        let tmp = tempfile::tempdir().unwrap();
        let obj = tmp.path().join("obj");
        std::fs::write(&obj, b"payload").unwrap();
        protect(&obj).unwrap();
        let dest = tmp.path().join("dest");
        assert_eq!(
            materialize(&obj, &dest, &MaterializationMode::Symlink.into()).unwrap(),
            Materialized::Created
        );
        assert_eq!(std::fs::read_link(&dest).unwrap(), obj);
    }

    #[test]
    fn materialize_with_a_mode_list_produces_the_object_bytes() {
        // Which mode wins depends on the filesystem; any of them must yield
        // the object's exact bytes at the destination.
        let tmp = tempfile::tempdir().unwrap();
        let obj = tmp.path().join("obj");
        std::fs::write(&obj, b"payload").unwrap();
        protect(&obj).unwrap();
        let dest = tmp.path().join("dest");
        assert_eq!(
            materialize(
                &obj,
                &dest,
                &MaterializationStrategy::from_values(&["reflink", "hardlink", "symlink", "copy"])
                    .unwrap(),
            )
            .unwrap(),
            Materialized::Created
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"payload");
    }

    /// Where the filesystem can clone (APFS, btrfs, XFS), a reflink is a
    /// writable, independent file and leaves no temporary name behind.
    #[test]
    fn materialize_reflink_mode_creates_only_the_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let obj = tmp.path().join("obj");
        std::fs::write(&obj, b"payload").unwrap();
        protect(&obj).unwrap();
        let dest = tmp.path().join("dest");
        if materialize(&obj, &dest, &MaterializationMode::Reflink.into()).is_err() {
            return; // This filesystem cannot clone.
        }
        std::fs::write(&dest, b"edited").unwrap();
        assert_eq!(std::fs::read(&obj).unwrap(), b"payload");
        let mut entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        assert_eq!(entries, ["dest", "obj"]);
    }

    #[test]
    fn materialize_reports_every_mode_failure_when_all_modes_fail() {
        let tmp = tempfile::tempdir().unwrap();
        // Object doesn't exist, so every mode ("reflink"/"hardlink"/
        // "symlink"/"copy") fails the same way -- proving the combined
        // error names each attempted mode instead of only the last one.
        let obj = tmp.path().join("missing-obj");
        let dest = tmp.path().join("dest");
        let err = materialize(
            &obj,
            &dest,
            &gat_core::config::MaterializationStrategy::from_values(&[
                "reflink", "hardlink", "copy",
            ])
            .unwrap(),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("cache.materialization_strategy"),
            "message was: {msg}"
        );
        assert!(msg.contains("reflink"), "message was: {msg}");
        assert!(msg.contains("hardlink"), "message was: {msg}");
        assert!(msg.contains("copy"), "message was: {msg}");
        assert!(!dest.exists());
    }

    /// Reflink is unsupported on some platforms, where it fails before
    /// looking at the destination; every other mode must report occupancy.
    fn assert_occupied(mode: MaterializationMode, result: Result<Materialized>) {
        match result {
            Err(_) if mode == MaterializationMode::Reflink => {}
            result => assert_eq!(result.unwrap(), Materialized::Occupied, "{mode}"),
        }
    }

    #[test]
    fn materialize_leaves_an_occupied_destination_untouched_in_every_mode() {
        for mode in MaterializationMode::ALL {
            let tmp = tempfile::tempdir().unwrap();
            let obj = tmp.path().join("obj");
            std::fs::write(&obj, b"payload").unwrap();
            protect(&obj).unwrap();
            let dest = tmp.path().join("dest");
            std::fs::write(&dest, b"user data").unwrap();
            assert_occupied(mode, materialize(&obj, &dest, &mode.into()));
            assert_eq!(std::fs::read(&dest).unwrap(), b"user data", "{mode}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn materialize_never_follows_a_symlink_occupying_the_destination() {
        for mode in MaterializationMode::ALL {
            for dangling in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let obj = tmp.path().join("obj");
                std::fs::write(&obj, b"payload").unwrap();
                protect(&obj).unwrap();
                let target = tmp.path().join("target");
                if !dangling {
                    std::fs::write(&target, b"outside").unwrap();
                }
                let dest = tmp.path().join("dest");
                std::os::unix::fs::symlink(&target, &dest).unwrap();
                assert_occupied(mode, materialize(&obj, &dest, &mode.into()));
                assert_eq!(std::fs::read_link(&dest).unwrap(), target, "{mode}");
                let mut entries: Vec<_> = std::fs::read_dir(tmp.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                entries.sort();
                let expected: &[&str] = if dangling {
                    &["dest", "obj"]
                } else {
                    &["dest", "obj", "target"]
                };
                assert_eq!(entries, expected, "{mode} leaves no temporary name");
                if dangling {
                    assert!(!target.exists(), "{mode}");
                } else {
                    assert_eq!(std::fs::read(&target).unwrap(), b"outside", "{mode}");
                }
            }
        }
    }
}
