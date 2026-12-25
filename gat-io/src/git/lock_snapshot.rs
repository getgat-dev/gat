mod availability;
mod checkout;
mod comparison;
mod current;
mod objects;
mod trees;
mod validation;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gat_core::git::GitRevisionSpec;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{LockShardId, LockShardLevels};
use gix::bstr::ByteSlice;
use gix::index::entry::Mode;
use rayon::prelude::*;

use self::checkout::{Checkout, CheckoutBatch};
use self::objects::{LooseStore, ObjectBatch};
pub(super) use self::trees::TreeReader;
use super::{BoxedSource, GitReader};
use crate::{RepositoryLayout, ValidatedLock};

/// A Git handle owns decompression buffers. Amortize those over a run
/// of files and bound concurrent memory on a one-level lock.
const FILES_PER_WORKER: usize = 64;

/// Use bounded reads when the sampled object leaves room for its header.
const SMALL_OBJECT_BYTES: usize = 8 * 1024;

/// Semantic stage at which a persisted Git lock snapshot could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockSnapshotErrorKind {
    OpenRepository,
    IndexLookup,
    UnmergedIndex,
    RevisionResolution,
    ObjectRead,
    InvalidSnapshot,
}

/// Failure to discover or read a staged or committed `gat.lock` snapshot.
#[derive(Debug)]
pub struct LockSnapshotError {
    kind: LockSnapshotErrorKind,
    // `Box<Path>` rather than `PathBuf`: the error is immutable, and `PathBuf`
    // is 8 bytes larger on Windows (`Wtf8Buf`), which pushes this error past
    // clippy's `result_large_err` threshold on that target only.
    root: Box<Path>,
    label: String,
    operation: String,
    detail: Option<String>,
    source: Option<BoxedSource>,
}

impl LockSnapshotError {
    #[must_use]
    pub const fn kind(&self) -> LockSnapshotErrorKind {
        self.kind
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn operation(&self) -> &str {
        &self.operation
    }

    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    fn open(root: &Path, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            kind: LockSnapshotErrorKind::OpenRepository,
            root: root.into(),
            label: "gat.lock".to_string(),
            operation: "opening git repository".to_string(),
            detail: None,
            source: Some(Box::new(source)),
        }
    }

    fn index(
        root: &Path,
        operation: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind: LockSnapshotErrorKind::IndexLookup,
            root: root.into(),
            label: "gat.lock".to_string(),
            operation: operation.into(),
            detail: None,
            source: Some(Box::new(source)),
        }
    }

    fn unmerged_index(root: &Path, path: &gix::bstr::BStr) -> Self {
        Self {
            kind: LockSnapshotErrorKind::UnmergedIndex,
            root: root.into(),
            label: "gat.lock".to_string(),
            operation: format!("reading unmerged index entry `{path}`"),
            detail: None,
            source: None,
        }
    }

    fn revision(
        root: &Path,
        revision: &str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::revision_with_boxed_source(root, revision, Box::new(source))
    }

    fn revision_with_boxed_source(root: &Path, revision: &str, source: BoxedSource) -> Self {
        Self {
            kind: LockSnapshotErrorKind::RevisionResolution,
            root: root.into(),
            label: format!("gat.lock at `{revision}`"),
            operation: revision.to_string(),
            detail: None,
            source: Some(source),
        }
    }

    fn object(
        root: &Path,
        label: &str,
        operation: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind: LockSnapshotErrorKind::ObjectRead,
            root: root.into(),
            label: label.to_string(),
            operation: operation.into(),
            detail: None,
            source: Some(Box::new(source)),
        }
    }

    fn invalid(
        root: &Path,
        label: &str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        let detail = source.to_string();
        Self::invalid_with_detail(root, label, detail, source)
    }

    fn invalid_with_detail(
        root: &Path,
        label: &str,
        detail: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind: LockSnapshotErrorKind::InvalidSnapshot,
            root: root.into(),
            label: label.to_string(),
            operation: "validating persisted lock snapshot".to_string(),
            detail: Some(detail.into()),
            source: Some(Box::new(source)),
        }
    }
}

impl std::fmt::Display for LockSnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            LockSnapshotErrorKind::OpenRepository => {
                write!(
                    f,
                    "could not open the git repository at `{}`",
                    self.root.display()
                )
            }
            LockSnapshotErrorKind::IndexLookup
            | LockSnapshotErrorKind::UnmergedIndex
            | LockSnapshotErrorKind::ObjectRead => {
                write!(f, "{} failed", self.operation)
            }
            LockSnapshotErrorKind::RevisionResolution => {
                write!(f, "could not resolve revision `{}`", self.operation)
            }
            LockSnapshotErrorKind::InvalidSnapshot => write!(
                f,
                "{} is not a valid gat lock file: {}",
                self.label,
                self.detail.as_deref().unwrap_or("invalid snapshot")
            ),
        }
    }
}

impl std::error::Error for LockSnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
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
        root: &Path,
        label: &str,
        path: &str,
        mode: Mode,
        blob: gix::ObjectId,
    ) -> Result<Self, LockSnapshotError> {
        // A symlink also points to a Git blob. Its target bytes are never
        // lock data, even when they happen to match a validated shard.
        if !matches!(mode, Mode::FILE | Mode::FILE_EXECUTABLE) {
            let kind = if mode == Mode::SYMLINK {
                crate::OnDiskKind::Symlink
            } else {
                crate::OnDiskKind::NotRegularFile
            };
            return Err(LockSnapshotError::invalid(
                root,
                label,
                crate::LockError::UnsupportedOnDiskKind {
                    path: path.into(),
                    kind,
                },
            ));
        }
        let id = LockShardId::parse_canonical(path)
            .map_err(|source| LockSnapshotError::invalid(root, label, source))?;
        Ok(Self { id, blob })
    }
}

/// Preferred source for a batch. All local reads can fall back to Git.
enum BatchSource<'a> {
    Git,
    SerialGit,
    Loose(LooseStore),
    Checkout(Checkout<'a>),
}

impl BatchSource<'_> {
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

/// A staged or committed `gat.lock` snapshot with all Gix state owned privately.
pub struct LockSnapshot {
    repo: Rc<gix::Repository>,
    root: PathBuf,
    shard_levels: LockShardLevels,
    // A staged snapshot has no commit tree to compare against HEAD.
    tree: Option<gix::ObjectId>,
    shards: Vec<SnapshotShard>,
    label: String,
}

impl LockSnapshot {
    pub fn staged(layout: &RepositoryLayout) -> Result<Self, LockSnapshotError> {
        let root = layout.root_path();
        let reader = super::GitReader::open(layout)
            .map_err(|source| LockSnapshotError::open(root, source))?;
        reader.staged_lock_snapshot()
    }

    pub(super) fn staged_with(reader: &GitReader) -> Result<Self, LockSnapshotError> {
        use gix::index::entry::{Flags, Stage};

        let GitReader { repo, root } = reader;
        let index = repo
            .index_or_empty()
            .map_err(|source| LockSnapshotError::index(root, "opening git index", source))?;
        let label = "staged gat.lock";
        let mut shards = Vec::new();
        let candidates = index
            .prefixed_entries(b"gat.lock".as_bstr())
            .unwrap_or_default();
        for entry in candidates {
            let path = entry.path(&index);
            if path == "gat.lock" || path.starts_with(b"gat.lock/") {
                // A conflict can supply up to three versions of one shard.
                // Only stage zero represents the lock Git would commit.
                if entry.stage() != Stage::Unconflicted {
                    return Err(LockSnapshotError::unmerged_index(root, path));
                }
                // Git omits intent-to-add placeholders from the staged tree.
                if entry.flags.contains(Flags::INTENT_TO_ADD) {
                    continue;
                }
                let text = std::str::from_utf8(path).map_err(|source| {
                    LockSnapshotError::invalid_with_detail(
                        root,
                        label,
                        "staged gat.lock path is not valid UTF-8",
                        source,
                    )
                })?;
                if entry.mode.is_sparse() {
                    // A sparse index can store a whole subtree in one entry.
                    TreeReader::new(reader).collect_shards(label, text, entry.id, &mut shards)?;
                } else {
                    shards.push(SnapshotShard::from_entry(
                        root, label, text, entry.mode, entry.id,
                    )?);
                }
            }
        }
        Self::new(reader, None, shards, label.to_owned())
    }

    pub fn at_rev(
        layout: &RepositoryLayout,
        revision: &GitRevisionSpec,
    ) -> Result<Self, LockSnapshotError> {
        let root = layout.root_path();
        let reader = super::GitReader::open(layout)
            .map_err(|source| LockSnapshotError::open(root, source))?;
        reader.lock_snapshot_at(revision)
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
                Ok(crate::lock::ResidentShard::from_decoded((id, file), ()))
            })?;
        let mut files = Vec::with_capacity(self.shards.len());
        files.extend(batches.into_iter().flatten());
        ValidatedLock::from_shards(files).map_err(|error| self.invalid(error))
    }

    fn reader(&self) -> ShardReader<'_> {
        ShardReader {
            root: &self.root,
            label: &self.label,
            #[cfg(any(test, feature = "test-support"))]
            reads: test_support::counter(),
        }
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
        let threads = rayon::current_num_threads();
        let workers = items.len().div_ceil(FILES_PER_WORKER).min(threads);
        let read_batch =
            |repo: &gix::Repository, batch: &[I]| read(&mut source.objects(repo), batch);
        if workers <= 1 || matches!(source, BatchSource::SerialGit) {
            return Ok(vec![read_batch(&self.repo, items)?]);
        }
        // Divide large one-level reads more finely when compressed blobs
        // and cheaper checkout reads may cluster. Small objects amortize
        // decoder setup over a full batch per worker.
        let batches = if workers == threads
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
        tree: Option<gix::ObjectId>,
        mut shards: Vec<SnapshotShard>,
        label: String,
    ) -> Result<Self, LockSnapshotError> {
        shards.sort_unstable_by_key(|shard| shard.id);
        if let Some([a, _]) = shards.array_windows().find(|[a, b]| a.id == b.id) {
            return Err(LockSnapshotError::invalid(
                &reader.root,
                &label,
                DuplicateShard(a.id),
            ));
        }
        let shard_levels =
            crate::lock::shard_levels_for_ids(shards.iter().map(|shard| shard.id))
                .map_err(|source| LockSnapshotError::invalid(&reader.root, &label, source))?;
        Ok(Self {
            repo: Rc::clone(&reader.repo),
            root: reader.root.clone(),
            shard_levels,
            tree,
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
        LockSnapshotError::invalid(&self.root, &self.label, source)
    }
}

/// Error context shared by the independent shard readers.
struct ShardReader<'a> {
    root: &'a Path,
    label: &'a str,
    #[cfg(any(test, feature = "test-support"))]
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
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
            LockSnapshotError::object(
                self.root,
                self.label,
                format!("reading {} blob", self.label),
                source,
            )
        })
    }

    fn invalid_utf8(&self, source: std::str::Utf8Error) -> LockSnapshotError {
        LockSnapshotError::invalid_with_detail(
            self.root,
            self.label,
            format!("shard blob is not valid UTF-8: {source}"),
            source,
        )
    }

    fn decode<'a>(&self, data: &'a [u8]) -> Result<ValidatedLockFile<'a>, LockSnapshotError> {
        let text = std::str::from_utf8(data).map_err(|error| self.invalid_utf8(error))?;
        ValidatedLockFile::parse(text)
            .map_err(|error| LockSnapshotError::invalid(self.root, self.label, error))
    }

    fn decode_owned(&self, data: Vec<u8>) -> Result<ValidatedLockFile<'static>, LockSnapshotError> {
        let text =
            String::from_utf8(data).map_err(|error| self.invalid_utf8(error.utf8_error()))?;
        ValidatedLockFile::from_owned(text)
            .map_err(|error| LockSnapshotError::invalid(self.root, self.label, error))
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

    fn layout(root: &Path) -> crate::RepositoryLayout {
        crate::RepositoryLayout::at(root.to_path_buf())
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
        assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
        assert!(error.detail().unwrap().contains("duplicate lock shard"));
    }

    #[test]
    fn matching_lengths_and_endings_need_not_reopen_the_lock() {
        for paths in [
            ["build/file", "world"],
            ["data/SUMMARY-100", "data/group-00000/sample-00000000.bin"],
        ] {
            let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &paths);
            let lock = LockSnapshot::staged(&layout(&root)).unwrap();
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
            assert_eq!(
                compare_absent_path(&invalid).unwrap_err().kind(),
                LockSnapshotErrorKind::InvalidSnapshot
            );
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
            assert_eq!(
                compare_absent_path(&lock).unwrap_err().kind(),
                LockSnapshotErrorKind::InvalidSnapshot
            );
            lock.shards[index].blob = empty;
        }
    }

    #[test]
    fn missing_git_objects_are_not_hidden_by_cached_validation() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &["a", "z"]);
        let compare = || {
            let lock = LockSnapshot::staged(&layout(&root)).unwrap();
            lock.compare_to(&lock, &Selection::root(), gat_core::lock::Unchanged::Drop)
        };
        assert!(compare().unwrap().is_empty());
        let snapshot = LockSnapshot::staged(&layout(&root)).unwrap();
        let id = snapshot.shards[0].blob.to_string();
        let object = snapshot
            .repo
            .git_dir()
            .join("objects")
            .join(&id[..2])
            .join(&id[2..]);
        std::fs::rename(&object, object.with_extension("hidden")).unwrap();
        assert_eq!(
            compare().unwrap_err().kind(),
            LockSnapshotErrorKind::ObjectRead
        );
    }

    #[test]
    fn replacing_a_validated_blob_disables_cached_and_local_reads() {
        for (_tmp, root) in [
            snapshot_repo(LockShardLevels::FLAT, &["a"]),
            numbered_snapshot(LockShardLevels::new(1).unwrap()),
        ] {
            let head = || LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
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
            assert_eq!(
                compare(&replaced).unwrap_err().kind(),
                LockSnapshotErrorKind::InvalidSnapshot
            );
            assert_eq!(
                replaced.read_project_lock().unwrap_err().kind(),
                LockSnapshotErrorKind::InvalidSnapshot
            );
        }
    }

    #[test]
    fn invalid_or_unwritable_validation_cache_falls_back_to_full_reads() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &["a", "z"]);
        let lock = LockSnapshot::staged(&layout(&root)).unwrap();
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
        assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
    }

    #[test]
    fn loose_and_packed_reads_report_the_first_invalid_shard_in_order() {
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(1).unwrap());
        let valid = LockSnapshot::staged(&layout(&root)).unwrap();
        assert!(valid.shards.len() >= 128);
        let first = &valid.shards[0];
        let last = valid.shards.last().unwrap();
        std::fs::write(root.join(first.id.to_canonical_string()), [0xff]).unwrap();
        std::fs::write(root.join(last.id.to_canonical_string()), "invalid").unwrap();
        commit_all(&root, "invalid shards");
        let check = || {
            let bad = LockSnapshot::staged(&layout(&root)).unwrap();
            let error = bad.read_lock().unwrap_err();
            assert!(error.detail().unwrap().contains("UTF-8"));
        };
        check();
        git(&root, &["repack", "-adq"]);
        check();
    }

    #[test]
    fn a_matching_checkout_sample_cannot_hide_a_later_invalid_git_shard() {
        use gat_core::lock::Unchanged;
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(1).unwrap());
        let head = || LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
        let valid = head();
        assert!(valid.shards.len() >= FILES_PER_WORKER);
        let last = valid.shards.last().unwrap();
        let path = root.join(last.id.to_canonical_string());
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
            assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
        }

        // A subsequent repair at HEAD must not change the older revision.
        commit_all(&root, "restore a valid checkout");
        let prior = LockSnapshot::at_rev(&layout(&root), &"HEAD^".into()).unwrap();
        let error = prior.read_lock().unwrap_err();
        assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
    }

    #[test]
    fn older_revisions_reuse_only_identical_checkout_blobs() {
        let (_tmp, root) = numbered_snapshot(LockShardLevels::new(1).unwrap());
        let original = LockSnapshot::staged(&layout(&root)).unwrap();
        let expected = original.read_lock().unwrap();
        let edit = |shard: &SnapshotShard| {
            let path = root.join(shard.id.to_canonical_string());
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
            let prior = LockSnapshot::at_rev(&layout(&root), &"HEAD^".into()).unwrap();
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
        let snapshot = LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
        let expected = snapshot.read_lock().unwrap();
        // Both outer files still match. They are poor representatives
        // of a checkout that has diverged from the requested tree.
        for shard in &snapshot.shards[1..snapshot.shards.len() - 1] {
            std::fs::write(root.join(shard.id.to_canonical_string()), "dirty").unwrap();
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
            std::fs::write(repo.path().join(id.to_canonical_string()), lock.to_string()).unwrap();
        }
        commit_all(repo.path(), "individually valid shards");
        let snapshot = LockSnapshot::at_rev(&layout(repo.path()), &"HEAD".into()).unwrap();
        assert_eq!(snapshot.shards().len(), 2);
        let error = snapshot.read_lock().unwrap_err();
        // Both conflicting paths lie outside the projection. A flat
        // destination also forces a merge across different layouts.
        let (_flat, root) = snapshot_repo(LockShardLevels::FLAT, &["other"]);
        let flat = LockSnapshot::staged(&layout(&root)).unwrap();
        let scoped = snapshot
            .compare_to(
                &flat,
                &scoped_selection(Path::new("other")),
                gat_core::lock::Unchanged::Drop,
            )
            .unwrap_err();
        assert_eq!(scoped.detail(), error.detail());
        assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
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
        assert_eq!(expected.kind(), LockSnapshotErrorKind::InvalidSnapshot);
        let selection = scoped_selection(Path::new("p000"));
        for (from, to) in [(&valid, &invalid), (&invalid, &valid)] {
            let error = from
                .compare_to(to, &selection, Unchanged::Drop)
                .unwrap_err();
            assert_eq!(error.label(), invalid.label);
            assert_eq!(error.detail(), expected.detail());
        }
    }

    #[test]
    fn scoped_diffs_merge_paths_across_lock_layouts_in_both_directions() {
        use gat_core::lock::Unchanged;

        let (_flat, root) = snapshot_repo(
            LockShardLevels::FLAT,
            &["a", "data/a", "data/c", "data/shared", "z"],
        );
        let flat = LockSnapshot::staged(&layout(&root)).unwrap();
        let (_sharded, root) = snapshot_repo(
            LockShardLevels::new(1).unwrap(),
            &["a", "data/b", "data/c", "data/shared", "z"],
        );
        let sharded = LockSnapshot::staged(&layout(&root)).unwrap();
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
            assert_eq!(error.label(), left.label);
            assert_eq!(error.detail(), expected.detail());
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
    fn local_projects_reuse_only_the_exact_committed_flat_blob() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::FLAT, &["a"]);
        let snapshot = LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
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
        let lock = LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
        let reads = test_support::shard_blob_reads;
        let before = reads();
        let loaded = lock.read_project_lock().unwrap();

        assert_eq!(loaded.len(), 300);
        assert_eq!(reads() - before, lock.shards.len());

        let current = crate::PinnedDesired::open(&layout(&root)).unwrap();
        let before = reads();
        let changes = lock
            .compare_with_current::<Box<dyn std::error::Error>>(
                &current,
                &Selection::root(),
                gat_core::lock::Unchanged::Drop,
            )
            .unwrap();
        assert!(changes.is_empty());
        assert_eq!(reads() - before, lock.shards.len());
    }

    #[test]
    fn local_projects_fall_back_per_shard_and_never_adopt_untracked_rows() {
        let names: Vec<_> = (0..300).map(|i| format!("p{i:03}")).collect();
        let paths: Vec<_> = names.iter().map(String::as_str).collect();
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(2).unwrap(), &paths);
        let mut lock = LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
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
        std::fs::write(
            root.join(lock.shards[0].id.to_canonical_string()),
            "invalid",
        )
        .unwrap();
        std::fs::remove_file(root.join(lock.shards[1].id.to_canonical_string())).unwrap();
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
        let lock = LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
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
        let snapshot =
            LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD")).unwrap();
        assert!(snapshot.shard_levels().is_flat());
        assert_eq!(snapshot.shards().len(), 1);
        assert_eq!(snapshot.shards()[0].id, "gat.lock");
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
        let staged = LockSnapshot::staged(&layout).unwrap();
        assert_eq!(staged.shard_levels(), depth);
        assert!(staged.shards().len() > 1);
        let loaded = staged.read_lock().unwrap();
        assert!(
            loaded
                .ordered_entries(None)
                .map(|row| row.path.as_str())
                .eq(refs.iter().copied())
        );

        let committed = LockSnapshot::at_rev(&layout, &GitRevisionSpec::from("HEAD")).unwrap();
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

        let err = LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD"))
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

        let err = LockSnapshot::staged(&layout(&gix_repo)).err().unwrap();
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
            let snapshot =
                LockSnapshot::at_rev(&layout(&root), &GitRevisionSpec::from("HEAD")).unwrap();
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
                LockShardId::for_path(&entry.path.to_owned(), snapshot.shard_levels()),
                id
            );
            for row in loaded.entries() {
                assert_eq!(loaded.find(row.path.as_str()), Some(row));
            }
            assert_eq!(loaded.find("data/absent"), None);
            assert_eq!(parses() - before, snapshot.shards().len());
        }
    }

    #[test]
    fn exact_path_lookups_reuse_the_certified_git_shards() {
        let paths: Vec<String> = (0..40).map(|i| format!("data/f{i:03}.bin")).collect();
        let refs: Vec<_> = paths.iter().map(String::as_str).collect();
        let levels = LockShardLevels::new(2).unwrap();
        let (_tmp, root) = snapshot_repo(levels, &refs);
        let snapshot = LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
        let before = test_support::shard_blob_reads();
        let loaded = snapshot.read_lock().unwrap();
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(
                loaded.find(path).unwrap().oid,
                oid(format!("{:064x}", i + 1))
            );
        }
        assert_eq!(loaded.find("data/absent.bin"), None);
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
        let snapshot =
            LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD")).unwrap();
        let error = snapshot.read_lock().unwrap_err();
        assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
        assert!(format!("{error:#}").contains("not valid UTF-8"));
    }

    #[test]
    fn missing_persisted_lock_is_an_empty_snapshot() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("readme.txt"), b"hi").unwrap();
        commit_all(&root, "no lock");
        let gix_repo = root;
        let snapshot =
            LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD")).unwrap();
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
        let staged = LockSnapshot::staged(&layout(&gix_repo)).unwrap();
        assert_eq!(
            staged.shard_levels(),
            gat_core::lock::LockShardLevels::new(1).unwrap()
        );
        let loaded = staged.read_lock().unwrap();
        assert_eq!(paths(&loaded), ["a.bin", "c.bin", "data/b.bin"]);
        assert_eq!(
            loaded.find("c.bin").unwrap().oid,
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
        let snapshot =
            LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD")).unwrap();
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
        let staged = LockSnapshot::staged(&layout(&gix_repo)).unwrap();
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

        let err = LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD"))
            .unwrap()
            .read_lock()
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("gat.lock at `HEAD` is not a valid gat lock file"),
            "{err:#}"
        );
        let err = LockSnapshot::staged(&layout(&gix_repo))
            .unwrap()
            .read_lock()
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("staged gat.lock is not a valid gat lock file"),
            "{err:#}"
        );
    }
}

#[cfg(test)]
mod error_tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn invalid_snapshot_retains_typed_source_and_repository_context() {
        let root = Path::new("/repo");
        let source = LockShardId::parse_canonical("gat.lock/not-a-shard").unwrap_err();
        let error = LockSnapshotError::invalid(root, "gat.lock at `HEAD`", source);

        assert_eq!(error.root(), root);
        assert_eq!(error.label(), "gat.lock at `HEAD`");
        assert!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<gat_core::lock::LockShardIdError>())
                .is_some()
        );
    }
}
