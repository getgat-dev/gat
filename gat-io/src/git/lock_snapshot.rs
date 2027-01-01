mod availability;
mod checkout;
mod comparison;
mod current;
mod objects;
mod recorded;
mod trees;
mod validation;

pub use self::current::SnapshotComparisonError;
pub use self::recorded::{IndexLockError, RecordedLockFiles};
use std::rc::Rc;

use gat_core::git::GitRevisionSpec;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{LockShardId, LockShardLevels};
use gix::index::entry::Mode;
use rayon::prelude::*;

use self::checkout::{Checkout, CheckoutBatch};
use self::objects::{LooseStore, ObjectBatch};
pub(super) use self::trees::TreeReader;
use super::{BoxedSource, GitReader};
use crate::ValidatedLock;

/// A Git handle owns decompression buffers. Amortize them over a run of files.
const FILES_PER_WORKER: usize = 64;

/// Use bounded reads when the sampled object leaves room for its header.
const SMALL_OBJECT_BYTES: usize = 8 * 1024;

const STAGED_LABEL: &str = "staged gat.lock";

/// Failure to discover or read a staged or committed `gat.lock` snapshot.
#[derive(Debug, thiserror::Error)]
pub enum LockSnapshotError {
    #[error("opening git index failed")]
    Index(#[source] BoxedSource),
    #[error("reading unmerged index entry `{path}` failed")]
    UnmergedIndex { path: gix::bstr::BString },
    #[error("could not resolve revision `{revision}`")]
    Revision {
        revision: GitRevisionSpec,
        source: BoxedSource,
    },
    #[error("{operation} failed")]
    Object {
        operation: String,
        source: BoxedSource,
    },
    #[error("{label} is not a valid gat lock file: {detail}")]
    Invalid {
        label: String,
        detail: String,
        source: BoxedSource,
    },
}

impl LockSnapshotError {
    fn object(
        operation: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Object {
            operation: operation.into(),
            source: Box::new(source),
        }
    }

    fn invalid(label: &str, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        let detail = source.to_string();
        Self::invalid_with_detail(label, detail, source)
    }

    fn invalid_with_detail(
        label: &str,
        detail: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Invalid {
            label: label.to_owned(),
            detail: detail.into(),
            source: Box::new(source),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("duplicate lock shard `{0}`")]
struct DuplicateShard(LockShardId);

/// One logical shard of a persisted snapshot.
#[derive(Clone, PartialEq, Eq)]
pub struct SnapshotShard {
    pub id: LockShardId,
    blob: gix::ObjectId,
}

impl std::fmt::Debug for SnapshotShard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SnapshotShard")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl SnapshotShard {
    fn is_small_loose_blob(&self, repo: &gix::Repository) -> bool {
        matches!(
            repo.find_header(self.blob),
            Ok(gix::odb::find::Header::Loose { size, .. }) if size <= SMALL_OBJECT_BYTES as u64
        )
    }

    fn from_entry(
        label: &str,
        path: &str,
        mode: Mode,
        blob: gix::ObjectId,
    ) -> Result<Self, LockSnapshotError> {
        require_file(label, path, mode)?;
        let id = LockShardId::parse_canonical(path)
            .map_err(|source| LockSnapshotError::invalid(label, source))?;
        Ok(Self { id, blob })
    }
}

/// A symlink also points to a Git blob. Its target bytes are never lock
/// data, even when they happen to match a validated shard.
fn require_file(label: &str, path: &str, mode: Mode) -> Result<(), LockSnapshotError> {
    if matches!(mode, Mode::FILE | Mode::FILE_EXECUTABLE) {
        return Ok(());
    }
    let kind = if mode == Mode::SYMLINK {
        crate::OnDiskKind::Symlink
    } else {
        crate::OnDiskKind::NotRegularFile
    };
    Err(LockSnapshotError::invalid(
        label,
        crate::LockError::UnsupportedOnDiskKind {
            path: path.into(),
            kind,
        },
    ))
}

/// Preferred source for a batch. All local reads can fall back to Git.
enum BatchSource<'a> {
    Git,
    SerialGit,
    Loose(LooseStore),
    Checkout(Checkout<'a>),
}

impl BatchSource<'_> {
    fn workers(&self, files: usize) -> usize {
        if matches!(self, Self::SerialGit) {
            return 1;
        }
        files
            .div_ceil(FILES_PER_WORKER)
            .min(rayon::current_num_threads())
    }

    fn objects<'repo>(&self, repo: &'repo gix::Repository) -> ObjectBatch<'repo> {
        let store = match self {
            Self::Loose(store) => Some(store.clone()),
            _ => None,
        };
        ObjectBatch::new(repo, store)
    }

    fn checkout(&self) -> Option<CheckoutBatch<'_>> {
        match self {
            Self::Checkout(checkout) => Some(checkout.batch()),
            _ => None,
        }
    }
}

/// A hint to avoid hashing unlikely checkout candidates. Only an exact
/// Git object ID match can authorize reuse of any local bytes.
#[derive(Clone, Copy)]
enum CheckoutHint {
    StagedFlat(crate::file_state::StatProof),
    Tree(gix::ObjectId),
}

/// A staged or committed `gat.lock` snapshot with all Gix state owned privately.
pub struct LockSnapshot {
    repo: Rc<gix::Repository>,
    shard_levels: LockShardLevels,
    hint: Option<CheckoutHint>,
    shards: Vec<SnapshotShard>,
    label: String,
}

impl LockSnapshot {
    pub(super) fn staged_with(reader: &GitReader) -> Result<Self, LockSnapshotError> {
        use gix::index::entry::Stage;

        let index = reader
            .repo
            .index_or_empty()
            .map_err(|source| LockSnapshotError::Index(Box::new(source)))?;
        let label = STAGED_LABEL;
        let mut hint = None;
        let mut shards = Vec::new();
        for (entry, path) in recorded::lock_entries(&index) {
            // A conflict can supply up to three versions of one shard.
            // Only stage zero represents the lock Git would commit.
            if entry.stage() != Stage::Unconflicted {
                return Err(LockSnapshotError::UnmergedIndex {
                    path: path.to_owned(),
                });
            }
            let text = std::str::from_utf8(path).map_err(|source| {
                LockSnapshotError::invalid_with_detail(
                    label,
                    "staged gat.lock path is not valid UTF-8",
                    source,
                )
            })?;
            if entry.mode.is_sparse() {
                // A sparse index can store a whole subtree in one entry.
                TreeReader::new(reader).collect_shards(label, text, entry.id, &mut shards)?;
            } else {
                let shard = SnapshotShard::from_entry(label, text, entry.mode, entry.id)?;
                if shard.id.is_flat() {
                    let stat = entry.stat;
                    hint = crate::file_state::proof_from_timestamp(
                        stat.size.into(),
                        stat.mtime.into(),
                    )
                    .map(CheckoutHint::StagedFlat);
                }
                shards.push(shard);
            }
        }
        Self::new(reader, hint, shards, label.to_owned())
    }

    /// Local projects can supply committed bytes without decompressing
    /// thousands of loose objects. The tree alone determines which files
    /// exist. Missing or edited checkout files fall back to Git individually.
    pub(super) fn read_project_lock(&self) -> Result<ValidatedLock, LockSnapshotError> {
        let shards = &self.shards;
        let source = self.batch_source(shards.len(), shards.first(), self.checkout(shards));
        self.read_lock_from(&source)
    }

    /// Validate the complete logical lock before selecting any rows.
    pub fn read_lock(&self) -> Result<ValidatedLock, LockSnapshotError> {
        self.read_lock_from(&self.comparison_source(&self.shards))
    }

    fn read_lock_from(&self, source: &BatchSource<'_>) -> Result<ValidatedLock, LockSnapshotError> {
        let batches: Vec<Vec<_>> =
            self.read_shard_batches(&self.shards, source, |reader, id, blob| {
                let file = if id.is_flat() {
                    reader.decode_owned(blob.detach().data)?
                } else {
                    reader.decode(&blob.data)?.into_compact(None)
                };
                crate::lock::ResidentShard::from_decoded((id, file), ())
                    .map_err(|error| LockSnapshotError::invalid(reader.label, error))
            })?;
        let mut files = Vec::with_capacity(self.shards.len());
        files.extend(batches.into_iter().flatten());
        ValidatedLock::from_shards(files).map_err(|error| self.invalid(error))
    }

    fn reader(&self) -> ShardReader<'_> {
        ShardReader::new(&self.label)
    }

    /// Collect each batch in shard order. Readers can retain the decoded
    /// files or fold their validation summaries into one per batch.
    fn read_shard_batches<T, B: FromIterator<T> + Send>(
        &self,
        shards: &[SnapshotShard],
        source: &BatchSource<'_>,
        decode: impl Fn(&ShardReader<'_>, LockShardId, gix::Blob<'_>) -> Result<T, LockSnapshotError>
        + Sync,
    ) -> Result<Vec<B>, LockSnapshotError> {
        let reader = self.reader();
        self.map_batches(shards, source, |blobs, batch| {
            let mut files = source.checkout();
            batch
                .iter()
                .map(|shard| {
                    let blob = reader.read_blob(blobs, shard, files.as_mut())?;
                    decode(&reader, shard.id, blob)
                })
                .collect()
        })
    }

    fn comparison_source(&self, shards: &[SnapshotShard]) -> BatchSource<'_> {
        self.batch_source(
            shards.len(),
            shards.first(),
            self.comparison_checkout(shards),
        )
    }

    /// For deeply sharded locks, one buffered object lookup can replace
    /// both a checkout read and a separate check that the blob exists.
    /// A failed probe leaves error reporting to the ordered reads.
    fn batch_source<'a>(
        &self,
        count: usize,
        sample: Option<&SnapshotShard>,
        checkout: Option<Checkout<'a>>,
    ) -> BatchSource<'a> {
        if count >= FILES_PER_WORKER
            && (checkout.is_none() || self.shard_levels.get() > 1)
            && let Some(shard) = sample
            && shard.is_small_loose_blob(&self.repo)
        {
            if let Some(store) = LooseStore::for_sample(&self.repo, shard.blob) {
                return BatchSource::Loose(store);
            }
            // Concurrent mappings of many tiny files serialize in the kernel.
            return checkout.map_or(BatchSource::SerialGit, BatchSource::Checkout);
        }
        checkout.map_or(BatchSource::Git, BatchSource::Checkout)
    }

    /// Keep one open object store. Each worker gets its own Git handle,
    /// and diagnostics follow shard order regardless of scheduling.
    fn map_batches<I: Sync, T: Send>(
        &self,
        items: &[I],
        source: &BatchSource<'_>,
        read: impl Fn(&mut ObjectBatch<'_>, &[I]) -> Result<T, LockSnapshotError> + Sync,
    ) -> Result<Vec<T>, LockSnapshotError> {
        let workers = source.workers(items.len());
        let read_batch =
            |repo: &gix::Repository, batch: &[I]| read(&mut source.objects(repo), batch);
        if workers <= 1 {
            return Ok(vec![read_batch(&self.repo, items)?]);
        }
        // Divide large one-level reads more finely when compressed blobs
        // and cheaper checkout reads may cluster. Small objects amortize
        // decoder setup over a full batch per worker.
        let batches = if workers == rayon::current_num_threads()
            && self.shard_levels.get() == 1
            && !matches!(source, BatchSource::Loose(_))
        {
            workers * 4
        } else {
            workers
        };
        let repo = self.repo.as_ref().clone().into_sync();
        let results: Vec<_> = items
            .par_chunks(items.len().div_ceil(batches))
            .map_init(
                || repo.to_thread_local(),
                |repo, batch| read_batch(repo, batch),
            )
            .collect();
        results.into_iter().collect()
    }

    fn new(
        reader: &GitReader,
        hint: Option<CheckoutHint>,
        mut shards: Vec<SnapshotShard>,
        label: String,
    ) -> Result<Self, LockSnapshotError> {
        shards.sort_unstable_by_key(|shard| shard.id);
        if let Some([a, _]) = shards.array_windows().find(|[a, b]| a.id == b.id) {
            return Err(LockSnapshotError::invalid(&label, DuplicateShard(a.id)));
        }
        let shard_levels = crate::lock::shard_levels_for_ids(shards.iter().map(|shard| shard.id))
            .map_err(|source| LockSnapshotError::invalid(&label, source))?;
        Ok(Self {
            repo: Rc::clone(&reader.repo),
            shard_levels,
            hint,
            shards,
            label,
        })
    }

    #[must_use]
    pub const fn shard_levels(&self) -> LockShardLevels {
        self.shard_levels
    }

    #[must_use]
    pub fn shards(&self) -> &[SnapshotShard] {
        &self.shards
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.shards.is_empty()
    }

    fn invalid(&self, source: impl std::error::Error + Send + Sync + 'static) -> LockSnapshotError {
        LockSnapshotError::invalid(&self.label, source)
    }
}

/// Error context shared by the independent shard readers.
struct ShardReader<'a> {
    label: &'a str,
    #[cfg(any(test, feature = "test-support"))]
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl<'a> ShardReader<'a> {
    fn new(label: &'a str) -> Self {
        Self {
            label,
            #[cfg(any(test, feature = "test-support"))]
            reads: test_support::counter(),
        }
    }
}

impl ShardReader<'_> {
    fn read_blob<'repo>(
        &self,
        blobs: &mut ObjectBatch<'repo>,
        shard: &SnapshotShard,
        checkout: Option<&mut CheckoutBatch<'_>>,
    ) -> Result<gix::Blob<'repo>, LockSnapshotError> {
        if let Some(blob) = checkout.and_then(|batch| batch.verified_blob(blobs.repo, shard)) {
            return Ok(blob);
        }
        #[cfg(any(test, feature = "test-support"))]
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        blobs.find_blob(shard).map_err(|source| {
            LockSnapshotError::object(format!("reading {} blob", self.label), source)
        })
    }

    fn invalid_utf8(&self, source: std::str::Utf8Error) -> LockSnapshotError {
        LockSnapshotError::invalid_with_detail(
            self.label,
            format!("shard blob is not valid UTF-8: {source}"),
            source,
        )
    }

    fn decode<'a>(&self, data: &'a [u8]) -> Result<ValidatedLockFile<'a>, LockSnapshotError> {
        let text = std::str::from_utf8(data).map_err(|error| self.invalid_utf8(error))?;
        ValidatedLockFile::parse(text)
            .map_err(|error| LockSnapshotError::invalid(self.label, error))
    }

    fn decode_owned(&self, data: Vec<u8>) -> Result<ValidatedLockFile<'static>, LockSnapshotError> {
        let text =
            String::from_utf8(data).map_err(|error| self.invalid_utf8(error.utf8_error()))?;
        ValidatedLockFile::from_owned(text)
            .map_err(|error| LockSnapshotError::invalid(self.label, error))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    thread_local! {
        static SHARD_BLOB_READS: Arc<AtomicUsize> = Arc::default();
    }

    pub(super) fn counter() -> Arc<AtomicUsize> {
        SHARD_BLOB_READS.with(Arc::clone)
    }

    #[must_use]
    pub fn shard_blob_reads() -> usize {
        SHARD_BLOB_READS.with(|reads| reads.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use gat_core::git::GitRevisionSpec;
    use gat_core::lexical_path::{GatPath, GatSubpath};
    use gat_core::lock::{ChangedRow, Entry, Lock, LockShardLevels};
    use gat_core::oid::Oid;
    use gat_core::selection::Selection;
    use std::path::{Path, PathBuf};

    fn layout(root: &Path) -> crate::RepositoryLayout {
        crate::RepositoryLayout::at(root.to_path_buf())
    }

    fn staged(root: &Path) -> Result<LockSnapshot, LockSnapshotError> {
        GitReader::open(&layout(root))
            .unwrap()
            .staged_lock_snapshot()
    }

    fn at_rev(root: &Path, revision: &GitRevisionSpec) -> Result<LockSnapshot, LockSnapshotError> {
        GitReader::open(&layout(root))
            .unwrap()
            .lock_snapshot_at(revision)
    }

    fn scoped_selection(path: &Path) -> Selection {
        Selection::from_scope_patterns(GatSubpath::normalize(path).unwrap(), Vec::new(), Vec::new())
    }

    fn git(root: &Path, args: &[&str]) {
        test_support_git::GitCommand::empty(root)
            .args(["-c", "core.autocrlf=false"])
            .args(args)
            .run();
    }

    fn test_repo() -> tempfile::TempDir {
        let tmp = test_support_git::empty_git_repo();
        git(tmp.path(), &["config", "user.name", "Test"]);
        git(
            tmp.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        tmp
    }

    fn commit_all(root: &Path, message: &str) {
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", message]);
    }

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    fn oid(value: String) -> Oid {
        Oid::from_hex(&value).unwrap()
    }

    fn snapshot_repo(
        shard_levels: LockShardLevels,
        paths: &[&str],
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let lock = Lock {
            entries: paths
                .iter()
                .enumerate()
                .map(|(i, path)| Entry {
                    path: gp(path),
                    oid: oid(format!("{:064x}", i + 1)),
                })
                .collect(),
        };
        crate::StateStore::publish_repository_for_test(
            &crate::RepositoryLayout::at(root.clone()),
            &lock,
            shard_levels,
        )
        .unwrap();
        commit_all(&root, "persist lock");
        (tmp, root)
    }

    #[test]
    fn duplicate_shard_ids_are_rejected_before_reusing_any_blob() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &["a", "z"]);
        let reader = GitReader::open(&layout(&root)).unwrap();
        let staged = reader.staged_lock_snapshot().unwrap();
        let mut shards = staged.shards;
        assert_eq!(shards.len(), 2);
        shards[1].id = shards[0].id;
        let error = LockSnapshot::new(&reader, None, shards, "gat.lock".into())
            .err()
            .unwrap();
        assert!(matches!(error, LockSnapshotError::Invalid { .. }));
        assert!(error.to_string().contains("duplicate lock shard"));
    }

    #[test]
    fn matching_lengths_and_endings_need_not_reopen_the_lock() {
        for paths in [
            ["build/file", "world"],
            ["data/SUMMARY-100", "data/group-00000/sample-00000000.bin"],
        ] {
            let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &paths);
            let lock = staged(&root).unwrap();
            let before = test_support::shard_blob_reads();
            let changes = lock
                .compare_to(&lock, &Selection::root(), gat_core::lock::Unchanged::Drop)
                .unwrap();
            assert!(changes.is_empty());
            assert_eq!(
                test_support::shard_blob_reads() - before,
                lock.shards().len()
            );
        }
    }

    fn compare_absent_path(lock: &LockSnapshot) -> Result<Vec<ChangedRow>, LockSnapshotError> {
        lock.compare_to(
            lock,
            &scoped_selection(Path::new("absent")),
            gat_core::lock::Unchanged::Drop,
        )
    }

    #[test]
    fn validation_evidence_binds_each_blob_to_its_shard() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &["a", "z"]);
        let reader = GitReader::open(&layout(&root)).unwrap();
        let snapshot = reader.staged_lock_snapshot().unwrap();
        assert!(compare_absent_path(&snapshot).unwrap().is_empty());
        let mut shards = snapshot.shards;
        let [a, b] = shards.as_mut_slice() else {
            panic!("expected two distinct shards")
        };
        std::mem::swap(&mut a.blob, &mut b.blob);
        let invalid = LockSnapshot::new(&reader, None, shards, "misplaced".into()).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                compare_absent_path(&invalid).unwrap_err(),
                LockSnapshotError::Invalid { .. }
            ));
        }
    }

    #[test]
    fn cached_validation_includes_every_batch_of_a_wide_lock() {
        let root = test_repo();
        let reader = GitReader::open(&layout(root.path())).unwrap();
        let empty = reader
            .repo
            .write_blob(format!("{}\n", gat_core::lock::VERSION))
            .unwrap()
            .detach();
        let invalid = reader.repo.write_blob(b"invalid").unwrap().detach();

        // One header-only blob can populate a wide manifest without
        // writing thousands of files to the working tree.
        let shards = (0..=2048_u16)
            .map(|n| {
                let [dir, file] = n.to_be_bytes();
                let path = format!("gat.lock/{dir:02x}/{file:02x}.tsv");
                SnapshotShard {
                    id: LockShardId::parse_canonical(&path).unwrap(),
                    blob: empty,
                }
            })
            .collect();
        let mut lock = LockSnapshot::new(&reader, None, shards, "gat.lock".into()).unwrap();
        assert!(compare_absent_path(&lock).unwrap().is_empty());
        let reads = test_support::shard_blob_reads();
        assert!(compare_absent_path(&lock).unwrap().is_empty());
        assert_eq!(test_support::shard_blob_reads(), reads);

        for index in [0, 1024, 2048] {
            lock.shards[index].blob = invalid;
            assert!(matches!(
                compare_absent_path(&lock).unwrap_err(),
                LockSnapshotError::Invalid { .. }
            ));
            lock.shards[index].blob = empty;
        }
    }

    #[test]
    fn missing_git_objects_are_not_hidden_by_cached_validation() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &["a", "z"]);
        let compare = || {
            let lock = staged(&root).unwrap();
            lock.compare_to(&lock, &Selection::root(), gat_core::lock::Unchanged::Drop)
        };
        assert!(compare().unwrap().is_empty());
        let snapshot = staged(&root).unwrap();
        let id = snapshot.shards[0].blob.to_string();
        let object = snapshot
            .repo
            .git_dir()
            .join("objects")
            .join(&id[..2])
            .join(&id[2..]);
        std::fs::rename(&object, object.with_extension("hidden")).unwrap();
        assert!(matches!(
            compare().unwrap_err(),
            LockSnapshotError::Object { .. }
        ));
    }

    #[test]
    fn replacing_a_validated_blob_disables_cached_and_local_reads() {
        for (_tmp, root) in [
            snapshot_repo(LockShardLevels::FLAT, &["a"]),
            numbered_snapshot(LockShardLevels::new(1).unwrap()),
        ] {
            let head = || at_rev(&root, &"HEAD".into()).unwrap();
            let compare = |lock: &LockSnapshot| {
                lock.compare_to(lock, &Selection::root(), gat_core::lock::Unchanged::Drop)
            };
            let original = head();
            assert!(compare(&original).unwrap().is_empty());

            // Leave all checkout files untouched. A later replacement
            // must also apply when the first loose object still matches.
            let last = original.shards.last().unwrap().blob;
            let invalid = original.repo.write_blob(b"invalid").unwrap();
            git(&root, &["replace", &last.to_string(), &invalid.to_string()]);
            let replaced = head();
            assert!(matches!(
                compare(&replaced).unwrap_err(),
                LockSnapshotError::Invalid { .. }
            ));
            assert!(matches!(
                replaced.read_project_lock().unwrap_err(),
                LockSnapshotError::Invalid { .. }
            ));
        }
    }

    #[test]
    fn invalid_or_unwritable_validation_cache_falls_back_to_full_reads() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &["a", "z"]);
        let lock = staged(&root).unwrap();
        let cache = lock.repo.git_dir().join(validation::CACHE_FILE);
        let compare = || {
            let before = test_support::shard_blob_reads();
            let rows = lock
                .compare_to(&lock, &Selection::root(), gat_core::lock::Unchanged::Drop)
                .unwrap();
            assert!(rows.is_empty());
            test_support::shard_blob_reads() - before
        };
        assert_eq!(compare(), 2);
        assert_eq!(compare(), 0);
        let mut bytes = std::fs::read(&cache).unwrap();
        // A payload that still parses is unsafe if a mask has changed.
        let digit = bytes.iter().rposition(u8::is_ascii_digit).unwrap();
        bytes[digit] = if bytes[digit] == b'0' { b'1' } else { b'0' };
        std::fs::write(&cache, &bytes).unwrap();
        assert_eq!(compare(), 2);
        bytes.push(0);
        std::fs::write(&cache, &bytes).unwrap();
        assert_eq!(compare(), 2);
        bytes.resize(16 * 1024, 0);
        std::fs::write(&cache, bytes).unwrap();
        assert_eq!(compare(), 2);
        std::fs::remove_file(&cache).unwrap();
        std::fs::create_dir(&cache).unwrap();
        assert_eq!(compare(), 2);
        assert_eq!(compare(), 2);
        assert!(cache.is_dir());
    }

    fn numbered_snapshot(levels: LockShardLevels) -> (tempfile::TempDir, PathBuf) {
        let names: Vec<_> = (0..300).map(|i| format!("p{i:03}")).collect();
        let paths: Vec<_> = names.iter().map(String::as_str).collect();
        snapshot_repo(levels, &paths)
    }

    #[test]
    fn reusing_a_git_tree_under_a_new_prefix_still_checks_placement() {
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(2).unwrap());
        let dir = root.join("gat.lock");
        let mut prefixes = std::fs::read_dir(&dir).unwrap();
        let old = prefixes.next().unwrap().unwrap().path();
        assert!(prefixes.count() >= FILES_PER_WORKER);
        let new = (0..=255)
            .map(|byte| dir.join(format!("{byte:02x}")))
            .find(|path| !path.exists())
            .unwrap();
        std::fs::rename(old, new).unwrap();
        commit_all(&root, "move a subtree without changing its contents");

        let reader = GitReader::open(&layout(&root)).unwrap();
        let (before, after) = reader
            .lock_snapshots_at(&"HEAD^".into(), &"HEAD".into())
            .unwrap();
        assert_eq!(before.read_lock().unwrap().len(), 300);
        let error = before
            .compare_to(&after, &Selection::root(), gat_core::lock::Unchanged::Drop)
            .unwrap_err();
        assert!(matches!(error, LockSnapshotError::Invalid { .. }));
    }

    #[test]
    fn loose_and_packed_reads_report_the_first_invalid_shard_in_order() {
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(1).unwrap());
        let valid = staged(&root).unwrap();
        assert!(valid.shards.len() >= 128);
        let first = &valid.shards[0];
        let last = valid.shards.last().unwrap();
        std::fs::write(root.join(first.id.to_string()), [0xff]).unwrap();
        std::fs::write(root.join(last.id.to_string()), "invalid").unwrap();
        commit_all(&root, "invalid shards");
        let check = || {
            let bad = staged(&root).unwrap();
            let error = bad.read_lock().unwrap_err();
            assert!(error.to_string().contains("UTF-8"));
        };
        check();
        git(&root, &["repack", "-adq"]);
        check();
    }

    #[test]
    fn a_matching_checkout_sample_cannot_hide_a_later_invalid_git_shard() {
        use gat_core::lock::Unchanged;
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(1).unwrap());
        let head = || at_rev(&root, &"HEAD".into()).unwrap();
        let valid = head();
        assert!(valid.shards.len() >= FILES_PER_WORKER);
        let last = valid.shards.last().unwrap();
        let path = root.join(last.id.to_string());
        let bytes = std::fs::read(&path).unwrap();
        let mut malformed = bytes.clone();
        *malformed.last_mut().unwrap() = b'!';
        std::fs::write(&path, malformed).unwrap();
        commit_all(&root, "corrupt the final line terminator");
        std::fs::write(&path, bytes).unwrap();

        let invalid = head();
        let absent = scoped_selection(Path::new("absent"));
        for error in [
            invalid.read_lock().unwrap_err(),
            invalid
                .compare_to(&invalid, &absent, Unchanged::Drop)
                .unwrap_err(),
            invalid
                .compare_to(&valid, &absent, Unchanged::Drop)
                .unwrap_err(),
        ] {
            assert!(matches!(error, LockSnapshotError::Invalid { .. }));
        }

        // A subsequent repair at HEAD must not change the older revision.
        commit_all(&root, "restore a valid checkout");
        let prior = at_rev(&root, &"HEAD^".into()).unwrap();
        let error = prior.read_lock().unwrap_err();
        assert!(matches!(error, LockSnapshotError::Invalid { .. }));
    }

    #[test]
    fn older_revisions_reuse_only_identical_checkout_blobs() {
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(1).unwrap());
        let original = staged(&root).unwrap();
        let expected = original.read_lock().unwrap();
        let edit = |shard: &SnapshotShard| {
            let path = root.join(shard.id.to_string());
            let mut bytes = std::fs::read(&path).unwrap();
            let first_row = bytes.iter().position(|&b| b == b'\n').unwrap() + 1;
            bytes[first_row] = b'f';
            std::fs::write(path, bytes).unwrap();
        };
        edit(&original.shards[0]);
        commit_all(&root, "edit one committed ID");
        edit(&original.shards[1]);

        // One file differs from HEAD. A second has the same size and
        // matches HEAD in the manifest, but the local bytes changed.
        let check = || {
            let prior = at_rev(&root, &"HEAD^".into()).unwrap();
            let before = test_support::shard_blob_reads();
            let lock = prior.read_lock().unwrap();
            assert!(lock.entries().eq(expected.entries()));
            assert_eq!(test_support::shard_blob_reads() - before, 2);
        };
        check();
        git(&root, &["repack", "-adq"]);
        check();
    }

    #[test]
    fn mostly_dirty_checkouts_read_directly_from_git() {
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(1).unwrap());
        let snapshot = at_rev(&root, &"HEAD".into()).unwrap();
        let expected = snapshot.read_lock().unwrap();
        // Both outer files still match. They are poor representatives
        // of a checkout that has diverged from the requested tree.
        for shard in &snapshot.shards[1..snapshot.shards.len() - 1] {
            std::fs::write(root.join(shard.id.to_string()), "dirty").unwrap();
        }
        let before = test_support::shard_blob_reads();
        let lock = snapshot.read_lock().unwrap();
        assert!(lock.entries().eq(expected.entries()));
        assert_eq!(
            test_support::shard_blob_reads() - before,
            snapshot.shards.len()
        );

        let before = test_support::shard_blob_reads();
        let changes = snapshot
            .compare_to(
                &snapshot,
                &Selection::root(),
                gat_core::lock::Unchanged::Drop,
            )
            .unwrap();
        assert!(changes.is_empty());
        assert_eq!(
            test_support::shard_blob_reads() - before,
            snapshot.shards.len()
        );
    }

    #[test]
    fn complete_git_lock_rejects_a_directory_conflict_across_valid_shards() {
        let repo = test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        std::fs::create_dir(repo.path().join("gat.lock")).unwrap();
        for path in ["weights", "weights/part"] {
            let id = LockShardId::for_path(&gp(path), levels);
            let lock = Lock {
                entries: vec![Entry {
                    path: gp(path),
                    oid: Oid::from_bytes([7; 32]),
                }],
            };
            std::fs::write(repo.path().join(id.to_string()), lock.to_string()).unwrap();
        }
        commit_all(repo.path(), "individually valid shards");
        let snapshot = at_rev(repo.path(), &"HEAD".into()).unwrap();
        assert_eq!(snapshot.shards().len(), 2);
        let error = snapshot.read_lock().unwrap_err();
        // Both conflicting paths lie outside the projection. A flat
        // destination also forces a merge across different layouts.
        let (_flat, root) = snapshot_repo(LockShardLevels::FLAT, &["other"]);
        let flat = staged(&root).unwrap();
        let scoped = snapshot
            .compare_to(
                &flat,
                &scoped_selection(Path::new("other")),
                gat_core::lock::Unchanged::Drop,
            )
            .unwrap_err();
        assert_eq!(scoped.to_string(), error.to_string());
        assert!(matches!(error, LockSnapshotError::Invalid { .. }));
        assert!(matches!(
            std::error::Error::source(&error)
                .unwrap()
                .downcast_ref::<crate::LockError>(),
            Some(crate::LockError::Domain(
                gat_core::lock::LockDomainError::DirectoryPrefixConflict { .. }
            ))
        ));
    }

    fn paths(lock: &ValidatedLock) -> Vec<&str> {
        lock.ordered_entries(None)
            .map(|row| row.path.as_str())
            .collect()
    }

    #[test]
    fn scoped_flat_diffs_validate_the_last_row_on_both_sides() {
        use gat_core::lock::Unchanged;

        let (_tmp, root) = numbered_snapshot(LockShardLevels::FLAT);
        let path = root.join("gat.lock");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, text.replace("p299", "p298")).unwrap();
        commit_all(&root, "duplicate the last path");

        let reader = GitReader::open(&layout(&root)).unwrap();
        let (valid, invalid) = reader
            .lock_snapshots_at(&"HEAD^".into(), &"HEAD".into())
            .unwrap();
        let expected = invalid.read_lock().unwrap_err();
        assert!(matches!(expected, LockSnapshotError::Invalid { .. }));
        let selection = scoped_selection(Path::new("p000"));
        for (from, to) in [(&valid, &invalid), (&invalid, &valid)] {
            let error = from
                .compare_to(to, &selection, Unchanged::Drop)
                .unwrap_err();
            assert_eq!(error.to_string(), expected.to_string());
        }
    }

    #[test]
    fn scoped_diffs_merge_paths_across_lock_layouts_in_both_directions() {
        use gat_core::lock::Unchanged;

        let (_flat, root) = snapshot_repo(
            LockShardLevels::FLAT,
            &["a", "data/a", "data/c", "data/shared", "z"],
        );
        let flat = staged(&root).unwrap();
        let (_sharded, root) = snapshot_repo(
            LockShardLevels::new(1).unwrap(),
            &["a", "data/b", "data/c", "data/shared", "z"],
        );
        let sharded = staged(&root).unwrap();
        let scope = scoped_selection(Path::new("data"));
        for (from, to) in [(&flat, &sharded), (&sharded, &flat)] {
            let compare = |unchanged| {
                from.compare_to(to, &scope, unchanged)
                    .unwrap()
                    .into_iter()
                    .map(|row| row.path)
                    .collect::<Vec<_>>()
            };
            assert_eq!(compare(Unchanged::Drop), ["data/a", "data/b"].map(gp));
            assert_eq!(
                compare(Unchanged::Keep),
                ["data/a", "data/b", "data/c", "data/shared"].map(gp)
            );
        }
    }

    #[test]
    fn scoped_layout_changes_report_the_left_error_when_both_locks_are_invalid() {
        use gat_core::lock::Unchanged;

        let repo = test_repo();
        let lock = repo.path().join("gat.lock");
        std::fs::create_dir(&lock).unwrap();
        std::fs::write(lock.join("00.tsv"), b"\xff").unwrap();
        commit_all(repo.path(), "invalid sharded lock");
        std::fs::remove_dir_all(&lock).unwrap();
        std::fs::write(&lock, "invalid\n").unwrap();
        commit_all(repo.path(), "invalid flat lock");

        let reader = GitReader::open(&layout(repo.path())).unwrap();
        let (sharded, flat) = reader
            .lock_snapshots_at(&"HEAD^".into(), &"HEAD".into())
            .unwrap();
        let scope = scoped_selection(Path::new("absent"));
        for (left, right) in [(&sharded, &flat), (&flat, &sharded)] {
            let expected = left.read_lock().unwrap_err();
            let error = left.compare_to(right, &scope, Unchanged::Drop).unwrap_err();
            assert_eq!(error.to_string(), expected.to_string());
        }
    }

    #[test]
    fn flat_diffs_accept_only_checkout_bytes_matching_the_requested_revision() {
        use gat_core::lock::{RowChange, Unchanged};

        let (_tmp, root) = numbered_snapshot(LockShardLevels::FLAT);
        let path = root.join("gat.lock");
        let before = std::fs::read_to_string(&path).unwrap();
        let old = format!("{:064x}", 1);
        let new = "a".repeat(64);
        let after = before.replacen(&old, &new, 1);
        std::fs::write(&path, &after).unwrap();
        commit_all(&root, "change one id");

        let reader = GitReader::open(&layout(&root)).unwrap();
        let (left, right) = reader
            .lock_snapshots_at(&"HEAD^".into(), &"HEAD".into())
            .unwrap();
        let changes = |from: &LockSnapshot, to: &LockSnapshot, expected: &str| {
            let start = test_support::shard_blob_reads();
            let rows = from
                .compare_to(to, &Selection::root(), Unchanged::Drop)
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].path, gp("p000"));
            assert_eq!(
                rows[0].change,
                RowChange::Modified {
                    oid: oid(expected.to_owned())
                }
            );
            test_support::shard_blob_reads() - start
        };
        assert_eq!(changes(&left, &right, &new), 1);
        assert_eq!(changes(&right, &left, &old), 1);

        // A same-size edit must not supply the current revision's rows.
        std::fs::write(&path, &before).unwrap();
        assert_eq!(changes(&left, &right, &new), 2);
        std::fs::write(&path, "invalid").unwrap();
        assert_eq!(changes(&right, &left, &old), 2);
    }

    #[test]
    fn full_status_borrows_a_matching_flat_blob_for_both_sides() {
        use gat_core::lock::{RowChange, Unchanged};

        let (_tmp, root) = numbered_snapshot(LockShardLevels::FLAT);
        let current = crate::ObservedDesired::from_mirror(&layout(&root)).unwrap();
        let mut snapshot = staged(&root).unwrap();
        let stat =
            crate::file_state::observe_regular_file_no_follow(&root.join("gat.lock")).unwrap();
        snapshot.hint = Some(CheckoutHint::StagedFlat(stat));
        let original = snapshot.read_lock().unwrap();
        let reads = test_support::shard_blob_reads;
        let hashes = crate::lock::identity_test_support::hash_shard_bytes_call_count;
        let queries = || crate::state::test_support::snapshot().row_queries;
        let before = (reads(), hashes(), queries());
        let rows = snapshot
            .compare_with_current(&current, &Selection::root(), Unchanged::Keep)
            .unwrap();
        assert!(
            rows.into_iter()
                .eq(original.entries().map(|row| ChangedRow {
                    path: row.path.to_owned(),
                    change: RowChange::Unchanged { oid: row.oid },
                }))
        );
        // A checkout hit needs neither a Git fallback nor a second
        // checkout hash or SQLite cursor for the current rows.
        assert_eq!((reads(), hashes(), queries()), before);
    }

    #[test]
    fn a_staged_flat_lock_is_reused_only_when_the_bytes_match_git() {
        let (_tmp, root) = numbered_snapshot(LockShardLevels::FLAT);
        let path = root.join("gat.lock");
        let mut snapshot = staged(&root).unwrap();
        assert!(matches!(snapshot.hint, Some(CheckoutHint::StagedFlat(_))));
        // Git may record times at a lower precision than this filesystem.
        // Exercise the matching hint even there.
        let stat = crate::file_state::observe_regular_file_no_follow(&path).unwrap();
        snapshot.hint = Some(CheckoutHint::StagedFlat(stat));
        let reads = test_support::shard_blob_reads;
        let before = reads();
        let original = snapshot.read_lock().unwrap();
        assert_eq!(reads(), before);

        // A stale hint skips the checkout even when the bytes match.
        let mut stale = stat;
        stale.size += 1;
        snapshot.hint = Some(CheckoutHint::StagedFlat(stale));
        snapshot.read_lock().unwrap();
        assert_eq!(reads(), before + 1);
        snapshot.hint = Some(CheckoutHint::StagedFlat(stat));

        let mtime = path.metadata().unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("p000", "q000")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(
            crate::file_state::observe_regular_file_no_follow(&path),
            Some(stat)
        );
        assert!(
            snapshot
                .read_lock()
                .unwrap()
                .entries()
                .eq(original.entries())
        );
        assert_eq!(reads(), before + 2);
    }

    #[test]
    fn local_projects_reuse_only_the_exact_committed_flat_blob() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::FLAT, &["a"]);
        let snapshot = at_rev(&root, &"HEAD".into()).unwrap();
        let reads = test_support::shard_blob_reads;
        let before = reads();
        assert_eq!(paths(&snapshot.read_project_lock().unwrap()), ["a"]);
        assert_eq!(reads(), before);

        // A same-size edit invalidates the candidate even when Git's
        // index has not noticed a working tree change.
        let path = root.join("gat.lock");
        let data = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, data.replace("\ta\n", "\tb\n")).unwrap();
        assert_eq!(paths(&snapshot.read_project_lock().unwrap()), ["a"]);
        assert_eq!(reads(), before + 1);
    }

    #[test]
    fn small_deep_shards_are_read_directly_even_with_a_clean_checkout() {
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(2).unwrap());
        let lock = at_rev(&root, &"HEAD".into()).unwrap();
        let reads = test_support::shard_blob_reads;
        let before = reads();
        let loaded = lock.read_project_lock().unwrap();

        assert_eq!(loaded.len(), 300);
        assert_eq!(reads() - before, lock.shards.len());

        let current = crate::ObservedDesired::read(&layout(&root)).unwrap();
        let before = reads();
        let changes = lock
            .compare_with_current(
                &current,
                &Selection::root(),
                gat_core::lock::Unchanged::Drop,
            )
            .unwrap();
        assert!(changes.is_empty());
        assert_eq!(reads() - before, lock.shards.len());
    }

    /// Files are read ahead in bounded windows. Every one of them must reach
    /// the comparison with its own current shard.
    #[test]
    fn comparing_many_changed_shards_reports_every_row_once() {
        use gat_core::lock::{RowChange, Unchanged};

        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(2).unwrap());
        // One worker makes the window as small as it can be.
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build();
        pool.unwrap().install(|| {
            let snapshot = at_rev(&root, &"HEAD".into()).unwrap();
            assert!(snapshot.shards.len() > 2 * FILES_PER_WORKER);
            for shard in &snapshot.shards {
                let file = root.join(shard.id.to_string());
                let text = std::fs::read_to_string(&file).unwrap();
                let (header, rows) = text.split_once('\n').unwrap();
                let edited: String = rows
                    .lines()
                    .map(|row| ["f".repeat(64).as_str(), &row[64..], "\n"].concat())
                    .collect();
                std::fs::write(file, format!("{header}\n{edited}")).unwrap();
            }
            let current = crate::ObservedDesired::read(&layout(&root)).unwrap();
            let changes = snapshot
                .compare_with_current(&current, &Selection::root(), Unchanged::Drop)
                .unwrap();
            let names: Vec<_> = (0..300).map(|i| format!("p{i:03}")).collect();
            assert!(changes.iter().map(|row| row.path.as_str()).eq(&names));
            assert!(
                changes
                    .iter()
                    .all(|row| matches!(row.change, RowChange::Modified { .. }))
            );
        });
    }

    #[test]
    fn local_projects_fall_back_per_shard_and_never_adopt_untracked_rows() {
        let names: Vec<_> = (0..300).map(|i| format!("p{i:03}")).collect();
        let paths: Vec<_> = names.iter().map(String::as_str).collect();
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(2).unwrap(), &paths);
        let mut lock = at_rev(&root, &"HEAD".into()).unwrap();
        // An explicit Git object cache disables direct loose reads. The
        // checkout can still supply individual verified files.
        Rc::make_mut(&mut lock.repo).object_cache_size(8192);
        let reads = test_support::shard_blob_reads;
        let before = reads();
        assert_eq!(lock.read_project_lock().unwrap().len(), paths.len());
        assert_eq!(reads(), before);

        // A sparse checkout can omit a whole fan-out directory. Only
        // the missing directory's files should require decompression.
        let first = lock.shards[0].id.prefix_bytes()[0];
        let omitted = lock
            .shards
            .iter()
            .filter(|shard| shard.id.prefix_bytes()[0] == first)
            .count();
        let directory = root.join(format!("gat.lock/{first:02x}"));
        let spare = root.join("omitted");
        std::fs::rename(&directory, &spare).unwrap();
        assert_eq!(lock.read_project_lock().unwrap().len(), paths.len());
        assert_eq!(reads() - before, omitted);
        std::fs::rename(spare, directory).unwrap();

        let before = reads();
        std::fs::write(root.join(lock.shards[0].id.to_string()), "invalid").unwrap();
        std::fs::remove_file(root.join(lock.shards[1].id.to_string())).unwrap();
        std::fs::write(root.join("gat.lock/untracked"), "invalid").unwrap();
        let loaded = lock.read_project_lock().unwrap();
        assert!(
            loaded
                .ordered_paths()
                .map(gat_core::lexical_path::GatPathRef::as_str)
                .eq(paths)
        );
        assert_eq!(reads() - before, 2);

        // A dirty first file must not disqualify the entire HEAD checkout.
        let before = reads();
        assert_eq!(lock.read_lock().unwrap().len(), loaded.len());
        assert_eq!(reads() - before, 2);
    }

    #[cfg(unix)]
    #[test]
    fn project_checkout_never_reuses_bytes_through_a_symlinked_directory() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &["a", "z"]);
        let lock = at_rev(&root, &"HEAD".into()).unwrap();
        std::fs::rename(root.join("gat.lock"), root.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink("elsewhere", root.join("gat.lock")).unwrap();
        let reads = test_support::shard_blob_reads;
        let before = reads();
        assert_eq!(paths(&lock.read_project_lock().unwrap()), ["a", "z"]);
        assert_eq!(reads() - before, lock.shards.len());
    }

    #[test]
    fn flat_snapshot_is_one_logical_shard() {
        let (_tmp, gix_repo) = snapshot_repo(LockShardLevels::FLAT, &["a.bin", "data/b.bin"]);
        let snapshot = at_rev(&gix_repo, &GitRevisionSpec::from("HEAD")).unwrap();
        assert!(snapshot.shard_levels().is_flat());
        assert_eq!(snapshot.shards().len(), 1);
        assert_eq!(snapshot.shards()[0].id, LockShardId::flat());
        assert_eq!(
            paths(&snapshot.read_lock().unwrap()),
            ["a.bin", "data/b.bin"]
        );
    }

    #[test]
    fn packed_snapshots_preserve_shard_depth_and_path_order() {
        let paths: Vec<_> = (0..40).map(|i| format!("data/f{i:03}.bin")).collect();
        let refs: Vec<_> = paths.iter().map(String::as_str).collect();
        let depth = LockShardLevels::new(2).unwrap();
        let (_tmp, root) = snapshot_repo(depth, &refs);
        git(&root, &["repack", "-adq"]);
        let layout = layout(&root);

        // A staged read may open the first packed blob without first
        // resolving a commit or a tree in the object database.
        let staged = GitReader::open(&layout)
            .unwrap()
            .staged_lock_snapshot()
            .unwrap();
        assert_eq!(staged.shard_levels(), depth);
        assert!(staged.shards().len() > 1);
        let loaded = staged.read_lock().unwrap();
        assert!(
            loaded
                .ordered_entries(None)
                .map(|row| row.path.as_str())
                .eq(refs.iter().copied())
        );

        let committed = GitReader::open(&layout)
            .unwrap()
            .lock_snapshot_at(&GitRevisionSpec::from("HEAD"))
            .unwrap();
        assert_eq!(committed.shards(), staged.shards());
        let lock = committed.read_lock().unwrap();
        assert!(
            lock.ordered_entries(None)
                .map(|row| row.path.as_str())
                .eq(refs)
        );
    }

    #[test]
    fn committed_snapshot_rejects_a_tree_mixing_the_flat_sentinel_with_sharded_leaves() {
        // A committed `gat.lock` tree that somehow has *both* a flat
        // blob leaf directly under `gat.lock/` (not the flat sentinel,
        // which is a plain `gat.lock` blob -- this is a nested single
        // hex-pair leaf, still depth 1) and a deeper depth-2 leaf is a
        // mixed-topology tree: reject it via
        // `gat_core::lock::shard_levels_for_ids`, never derive a shape
        // from whichever leaf `detect_shape` sees first.
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let dir = root.join("gat.lock");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("00.tsv"),
            format!("{0}\n{1}\tfoo\n", gat_core::lock::VERSION, "a".repeat(64)),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("11")).unwrap();
        std::fs::write(
            dir.join("11").join("22.tsv"),
            format!("{0}\n{1}\tbar\n", gat_core::lock::VERSION, "b".repeat(64)),
        )
        .unwrap();
        git(&root, &["add", "-A"]);
        commit_all(&root, "mixed depth lock");
        let gix_repo = root;

        let err = at_rev(&gix_repo, &GitRevisionSpec::from("HEAD"))
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("more than one shard depth"),
            "expected a mixed-shard-topology error, got {err:#}"
        );
    }

    #[test]
    fn staged_snapshot_rejects_a_tree_mixing_the_flat_sentinel_with_sharded_leaves() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let dir = root.join("gat.lock");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("00.tsv"),
            format!("{0}\n{1}\tfoo\n", gat_core::lock::VERSION, "a".repeat(64)),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("11")).unwrap();
        std::fs::write(
            dir.join("11").join("22.tsv"),
            format!("{0}\n{1}\tbar\n", gat_core::lock::VERSION, "b".repeat(64)),
        )
        .unwrap();
        git(&root, &["add", "-A"]);
        let gix_repo = root;

        let err = staged(&gix_repo).err().unwrap();
        assert!(
            format!("{err:#}").contains("more than one shard depth"),
            "expected a mixed-shard-topology error, got {err:#}"
        );
    }

    #[test]
    fn scoped_and_exact_lookups_borrow_the_same_certified_names() {
        let paths = ["a.bin", "data/b.bin", "data/c.bin", "z.bin"];
        let selection = scoped_selection(Path::new("data"));
        for (_tmp, root) in [
            snapshot_repo(LockShardLevels::FLAT, &paths),
            snapshot_repo(LockShardLevels::new(1).unwrap(), &paths),
            crlf_snapshot_repo(&paths),
        ] {
            let snapshot = at_rev(&root, &GitRevisionSpec::from("HEAD")).unwrap();
            let parses = crate::lock::test_support::file_validation_parses;
            let before = parses();
            let loaded = snapshot.read_lock().unwrap();
            assert!(
                loaded
                    .ordered_entries(Some(&selection))
                    .map(|row| row.path.as_str())
                    .eq(["data/b.bin", "data/c.bin"])
            );
            let (id, mut first) = loaded.selected_shards(None).next().unwrap();
            let entry = first.next().unwrap();
            assert_eq!(
                LockShardId::for_path(entry.path, snapshot.shard_levels()),
                id
            );
            for row in loaded.entries() {
                assert_eq!(loaded.find(row.path), Some(row));
            }
            assert_eq!(loaded.find(gp("data/absent").as_borrowed()), None);
            assert_eq!(parses() - before, snapshot.shards().len());
        }
    }

    #[test]
    fn exact_path_lookups_reuse_the_certified_git_shards() {
        let paths: Vec<String> = (0..40).map(|i| format!("data/f{i:03}.bin")).collect();
        let refs: Vec<_> = paths.iter().map(String::as_str).collect();
        let levels = LockShardLevels::new(2).unwrap();
        let (_tmp, root) = snapshot_repo(levels, &refs);
        let snapshot = at_rev(&root, &"HEAD".into()).unwrap();
        let before = test_support::shard_blob_reads();
        let loaded = snapshot.read_lock().unwrap();
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(
                loaded.find(gp(path).as_borrowed()).unwrap().oid,
                oid(format!("{:064x}", i + 1))
            );
        }
        assert_eq!(loaded.find(gp("data/absent.bin").as_borrowed()), None);
        assert_eq!(
            test_support::shard_blob_reads() - before,
            snapshot.shards().len()
        );
    }

    /// A committed `gat.lock` blob containing invalid UTF-8 must be
    /// reported as a typed invalid-snapshot error, never
    /// silently repaired via lossy replacement-character substitution
    /// (which would corrupt paths/oids instead of failing loudly).
    #[test]
    fn committed_lock_blob_with_invalid_utf8_is_reported_not_lossily_repaired() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let mut bytes = format!("{}\n", gat_core::lock::VERSION).into_bytes();
        bytes.extend_from_slice("a".repeat(64).as_bytes());
        bytes.extend_from_slice(b"\t\xffbad.bin\n");
        std::fs::write(root.join("gat.lock"), &bytes).unwrap();
        git(&root, &["add", "-A"]);
        commit_all(&root, "invalid utf8 lock");
        let gix_repo = root;
        let snapshot = at_rev(&gix_repo, &GitRevisionSpec::from("HEAD")).unwrap();
        let error = snapshot.read_lock().unwrap_err();
        assert!(matches!(error, LockSnapshotError::Invalid { .. }));
        assert!(format!("{error:#}").contains("not valid UTF-8"));
    }

    #[test]
    fn missing_persisted_lock_is_an_empty_snapshot() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("readme.txt"), b"hi").unwrap();
        commit_all(&root, "no lock");
        let gix_repo = root;
        let snapshot = at_rev(&gix_repo, &GitRevisionSpec::from("HEAD")).unwrap();
        assert!(snapshot.is_empty());
        assert!(snapshot.shard_levels().is_flat());
        assert!(snapshot.read_lock().unwrap().is_empty());
    }

    #[test]
    fn staged_snapshot_sees_staged_but_uncommitted_shards() {
        let (tmp, _committed) =
            snapshot_repo(LockShardLevels::new(1).unwrap(), &["a.bin", "data/b.bin"]);
        let root = tmp.path().to_path_buf();

        let mut lock = crate::LockStore::load_all(&root).unwrap();
        lock.upsert(gp("c.bin"), oid(format!("{:064x}", 99)));
        crate::StateStore::publish_repository_for_test(
            &crate::RepositoryLayout::at(root.clone()),
            &lock,
            gat_core::lock::LockShardLevels::new(1).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("gat.lock.backup"), b"not a shard").unwrap();
        git(&root, &["add", "-A"]);

        let gix_repo = root;
        let staged = staged(&gix_repo).unwrap();
        assert_eq!(
            staged.shard_levels(),
            gat_core::lock::LockShardLevels::new(1).unwrap()
        );
        let loaded = staged.read_lock().unwrap();
        assert_eq!(paths(&loaded), ["a.bin", "c.bin", "data/b.bin"]);
        assert_eq!(
            loaded.find(gp("c.bin").as_borrowed()).unwrap().oid,
            gat_core::oid::Oid::from_hex(&format!("{:064x}", 99)).unwrap()
        );
    }

    /// A flat snapshot whose committed `gat.lock` blob is itself CRLF
    /// (not merely checkout-converted -- the blob bytes actually stored
    /// in git are `\r\n`-terminated), the same shape a real
    /// `core.autocrlf=true` `git add` would produce. Every persisted-
    /// state read path (exact, scoped, streaming/merge-walk, and a plain
    /// full traversal) must parse it identically to the canonical LF
    /// case.
    fn crlf_snapshot_repo(paths: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
        let (tmp, _committed) = snapshot_repo(LockShardLevels::FLAT, paths);
        let root = tmp.path().to_path_buf();
        let lf = std::fs::read_to_string(root.join("gat.lock")).unwrap();
        let crlf = lf.replace('\n', "\r\n");
        std::fs::write(root.join("gat.lock"), &crlf).unwrap();
        git(&root, &["add", "-A"]);
        commit_all(&root, "crlf lock");
        (tmp, root)
    }

    #[test]
    fn committed_crlf_snapshot_parses_the_same_as_the_lf_committed_one() {
        let (_tmp, gix_repo) = crlf_snapshot_repo(&["a.bin", "data/b.bin", "data/c.bin", "z.bin"]);
        let snapshot = at_rev(&gix_repo, &GitRevisionSpec::from("HEAD")).unwrap();
        let loaded = snapshot.read_lock().unwrap();
        assert_eq!(
            paths(&loaded),
            ["a.bin", "data/b.bin", "data/c.bin", "z.bin"]
        );
    }

    #[test]
    fn staged_crlf_snapshot_parses_the_same_as_the_lf_staged_one() {
        let (tmp, _committed) = crlf_snapshot_repo(&["a.bin", "data/b.bin"]);
        let root = tmp.path().to_path_buf();

        let mut lock = crate::LockStore::load_all(&root).unwrap();
        lock.upsert(gp("c.bin"), oid(format!("{:064x}", 99)));
        crate::StateStore::publish_repository_for_test(
            &crate::RepositoryLayout::at(root.clone()),
            &lock,
            gat_core::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();
        let lf = std::fs::read_to_string(root.join("gat.lock")).unwrap();
        std::fs::write(root.join("gat.lock"), lf.replace('\n', "\r\n")).unwrap();
        git(&root, &["add", "-A"]);

        let gix_repo = root;
        let staged = staged(&gix_repo).unwrap();
        let loaded = staged.read_lock().unwrap();
        assert_eq!(paths(&loaded), ["a.bin", "c.bin", "data/b.bin"]);
    }

    #[test]
    fn invalid_persisted_shard_reports_the_snapshot_label() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("gat.lock"), "not a lock file\n").unwrap();
        git(&root, &["add", "-A"]);
        commit_all(&root, "bad lock");
        let gix_repo = root;

        let err = at_rev(&gix_repo, &GitRevisionSpec::from("HEAD"))
            .unwrap()
            .read_lock()
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("gat.lock at `HEAD` is not a valid gat lock file"),
            "{err:#}"
        );
        let err = staged(&gix_repo).unwrap().read_lock().unwrap_err();
        assert!(
            format!("{err:#}").contains("staged gat.lock is not a valid gat lock file"),
            "{err:#}"
        );
    }
}
