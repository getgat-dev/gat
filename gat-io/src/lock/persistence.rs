//! Flat/sharded on-disk persistence for `gat.lock`: shape detection,
//! full and incremental writes, atomic file publication, and the
//! `gat.lock/` shard-directory layout. The semantic model (`Entry`,
//! `Lock`, parsing/display, path scope matching) lives in
//! `gat_core::lock`; this module only knows how those values are
//! read from and written to disk.

use super::{
    DecodedShard, Entry, EntryRef, Lock, LockError, LockListing, LockShardId, LockShardLevels,
    OnDiskKind, PersistenceError, ValidatedLock,
};
use gat_core::lexical_path::GatPathRef;
use gat_core::lock::validated::{
    LockFileDecoder, OrderedEntries, SelectedLockDecoder, ValidatedLockFile,
};
use gat_core::oid::Oid;
use rayon::iter::Either;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

pub use super::Result;

mod observation;
pub(crate) use observation::{ObservedShards, observe_shards};
mod publish;
pub(crate) use publish::SparsePublication;
pub(super) use publish::{publish_flat_streaming, save_file_atomic};
mod reshape;
mod shard;
pub(crate) use shard::CheckoutPaths;

use reshape::reshape_transactional;
#[cfg(any(test, feature = "test-support"))]
pub use reshape::simulate_crash_after_first_rename;
pub(super) use reshape::{clean_disposable_reshape_scratch, recover_prepared_reshape};

/// [`LockError::CorruptShard`] for the shard file or tree at `path`,
/// retaining the typed `source` that proved it corrupt.
pub(super) fn corrupt_shard(
    path: &Path,
    source: impl std::error::Error + Send + Sync + 'static,
) -> LockError {
    LockError::CorruptShard {
        path: path.to_path_buf(),
        source: Box::new(source),
    }
}

/// The outcome of a sparse shard publication.
pub(crate) struct SparseShardPublish {
    /// The evidence of every shard written or confirmed unchanged.
    pub(crate) published: Vec<ShardEvidence>,
    /// The ids of the shards removed.
    pub(crate) removed: Vec<LockShardId>,
}

/// The kind of a managed `gat.lock` object (the flat file, the shard
/// directory, or a shard leaf or fan-out directory inside it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeafKind {
    File,
    Directory,
}

/// Classify a managed object from its no-follow file type. A symlink
/// masquerading as the managed object, and any special file (FIFO, socket,
/// device), fails as [`LockError::UnsupportedOnDiskKind`] instead of being
/// followed, read, or treated as absent.
fn leaf_kind(path: &Path, file_type: std::fs::FileType) -> Result<LeafKind> {
    let kind = if file_type.is_symlink() {
        OnDiskKind::Symlink
    } else if file_type.is_file() {
        return Ok(LeafKind::File);
    } else if file_type.is_dir() {
        return Ok(LeafKind::Directory);
    } else {
        OnDiskKind::SpecialFile
    };
    Err(LockError::UnsupportedOnDiskKind {
        path: path.to_path_buf(),
        kind,
    })
}

/// No-follow [`leaf_kind`] probe of `path`; `None` when nothing is there.
fn no_follow_leaf_kind(path: &Path) -> Result<Option<LeafKind>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => leaf_kind(path, meta.file_type()).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LockError::io("reading", path, e)),
    }
}

/// Whether anything, including a dangling symlink, exists at `path`.
pub(super) fn is_present(path: &Path) -> Result<bool> {
    crate::local_directory::entry_exists(path)
        .map_err(|source| LockError::io("reading", path, source))
}

/// Durably record the entries of `dir`.
fn sync_directory(dir: &Path) -> Result<()> {
    crate::directory_sync::DirectorySync::Required
        .sync(dir)
        .map_err(|source| LockError::io("syncing", dir, source))
}

/// Durably record every directory entry of the live lock.
pub(super) fn sync_live(root: &Path) -> Result<()> {
    let path = root.join("gat.lock");
    if no_follow_leaf_kind(&path)? == Some(LeafKind::Directory) {
        shard::sync_directories(&path)?;
    }
    sync_directory(root)
}

/// Create the empty directory `private`, which is under `.gat`, unless files
/// cannot be renamed from there into `root`: `.gat` can be a volume of its
/// own, for example in a container. Returns the directory in `root` that was
/// created instead in that case. The caller holds the repository lock.
///
/// Only a rename can tell. Two mounts of one filesystem report the same device
/// but still refuse renames between them. The worktree probe must be ours to
/// move or remove, even after an earlier publication crashed.
pub(super) fn create_private(root: &Path, private: &Path) -> Result<Option<PathBuf>> {
    if let Some(parent) = private.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|source| LockError::io("creating", parent, source))?;
    }
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    // Take over cleanup before renaming. A TempDir guard left at the old
    // name could remove an unrelated directory created there afterwards.
    // Cross-device staging can survive an interruption in the worktree.
    // Use the same namespace discovery skips for other staged content.
    let beside = builder
        .prefix(crate::worktree::STAGED_PREFIX)
        .tempdir_in(root)
        .map_err(|source| LockError::io("creating", root, source))?
        .keep();
    match crate::atomic::rename(&beside, private) {
        Ok(()) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => Ok(Some(beside)),
        Err(source) => {
            let _ = std::fs::remove_dir(&beside);
            Err(LockError::io("creating", private, source))
        }
    }
}

/// A reshape proven necessary by an unlocked shape observation and confirmed
/// while holding the repository-wide lock. Applying it retains that lock in
/// the returned capability so a caller can coherently observe the newly
/// published lock before allowing another writer to proceed.
#[must_use = "a prepared lock reshape must be applied or dropped explicitly"]
pub struct PendingLockReshape {
    root: PathBuf,
    source: LockShardLevels,
    target: LockShardLevels,
    lock: crate::atomic::RepoLock,
}

/// Proof that a reshape completed while the repository-wide lock remains
/// held. Dropping this value releases the lock.
#[must_use = "keep the completed reshape alive while observing its result"]
pub struct CompletedLockReshape {
    _lock: crate::atomic::RepoLock,
}

impl PendingLockReshape {
    /// Load the complete logical lock exactly once and transactionally
    /// publish it at the target depth.
    pub fn apply(self) -> Result<CompletedLockReshape> {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_reshape_full_load();

        // A checkout must reject an unusable row before it changes the layout.
        let lock = read_for_checkout(&self.root)?.into_lock();
        reshape_transactional(
            &self.root,
            &lock.ordered_entries(),
            self.source,
            self.target,
        )?;
        Ok(CompletedLockReshape { _lock: self.lock })
    }
}

/// Prepare a reshape only when the live representation differs from
/// `target`. The ordinary missing/matching path performs one shape
/// observation and acquires no lock. A mismatch acquires the repository-wide
/// lock and rechecks the shape before returning a capability,
/// so a concurrent reshape cannot cause an unnecessary full load.
pub(crate) fn begin_reshape(
    layout: &crate::RepositoryLayout,
    target: LockShardLevels,
) -> Result<Option<PendingLockReshape>> {
    let root = layout.root_path();
    match on_disk_shape(root)? {
        Some(source) if source != target => {}
        Some(_) | None => return Ok(None),
    }

    let lock = crate::atomic::RepoLock::acquire_repository(layout)?;
    match on_disk_shape(root)? {
        Some(source) if source != target => Ok(Some(PendingLockReshape {
            root: root.to_path_buf(),
            source,
            target,
            lock,
        })),
        Some(_) | None => Ok(None),
    }
}

/// Publish the complete logical lock at `target` and return the evidence of
/// every shard it holds. When the shape changes, the reshape transaction
/// publishes the final bytes itself and the evidence is observed from them.
pub(crate) fn publish_complete_with_evidence<'lock>(
    layout: &crate::RepositoryLayout,
    lock: OrderedEntries<'lock>,
    target: LockShardLevels,
) -> Result<Vec<FullShardEvidence<'lock>>> {
    let root = layout.root_path();
    let _guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    match on_disk_shape(root)? {
        Some(source) if source != target => {
            reshape_transactional(root, &lock, source, target)?;
            drop(lock);
            observe_full_lock_with_evidence(root)
        }
        Some(_) | None => publish::save(lock, root, target),
    }
}

/// Evidence of one shard file just published, or coherently confirmed to
/// already hold the target content: its logical id, canonical content
/// identity, and a [`crate::file_state::StatProof`] of exactly the bytes on
/// disk. A publication that cannot establish a proof fails instead.
pub(crate) struct ShardEvidence {
    shard_id: LockShardId,
    identity: super::ShardContentIdentity,
    proof: crate::file_state::StatProof,
}

impl ShardEvidence {
    /// The logical shard this evidence describes: the flat `"gat.lock"`
    /// sentinel, or a sharded `"gat.lock/../..tsv"` id.
    pub(crate) const fn shard_id(&self) -> LockShardId {
        self.shard_id
    }

    /// The published shard's canonical BLAKE3 content identity.
    pub(crate) const fn identity(&self) -> super::ShardContentIdentity {
        self.identity
    }

    /// The stat proof of exactly the bytes now on disk for this shard.
    pub(crate) const fn proof(&self) -> crate::file_state::StatProof {
        self.proof
    }
}

/// One shard's [`ShardEvidence`] with the exact rows it holds, borrowed
/// from the lock just published or owned from the certified observation,
/// so the desired-state mirror can be rebuilt without re-reading the file.
pub(crate) struct FullShardEvidence<'lock> {
    evidence: ShardEvidence,
    entries: EvidenceRows<'lock>,
}

pub(crate) enum EvidenceRows<'lock> {
    Flat(OrderedEntries<'lock>),
    Shard(Vec<&'lock Entry>),
    Validated(ValidatedLockFile<'static>),
}

impl<'lock> FullShardEvidence<'lock> {
    /// The logical shard this evidence describes.
    pub(crate) const fn shard_id(&self) -> LockShardId {
        self.evidence.shard_id()
    }

    /// The published shard's canonical content identity.
    pub(crate) const fn identity(&self) -> super::ShardContentIdentity {
        self.evidence.identity()
    }

    /// The stat-cache proof [`Self::shard_id`]'s shard file was just
    /// published/confirmed with.
    pub(crate) const fn proof(&self) -> crate::file_state::StatProof {
        self.evidence.proof()
    }

    pub(crate) fn into_rows(self) -> EvidenceRows<'lock> {
        self.entries
    }
}

impl EvidenceRows<'_> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Flat(entries) => entries.rows().count(),
            Self::Shard(entries) => entries.len(),
            Self::Validated(view) => view.len(),
        }
    }

    /// Borrow the certified rows represented by the publication or observation.
    pub(crate) fn rows(&self) -> impl Iterator<Item = (GatPathRef<'_>, Oid)> {
        let (flat, sorted, validated) = match self {
            EvidenceRows::Flat(entries) => (Some(entries), &[][..], None),
            EvidenceRows::Shard(entries) => (None, entries.as_slice(), None),
            EvidenceRows::Validated(view) => (None, &[][..], Some(view)),
        };
        flat.into_iter()
            .flat_map(OrderedEntries::rows)
            .chain(sorted.iter().copied())
            .map(|entry| (entry.path.as_borrowed(), entry.oid))
            .chain(validated.into_iter().flat_map(ValidatedLockFile::rows))
    }
}

/// Which validated interrupted-reshape candidate an explicit maintenance
/// command chose to recover. Callers decide explicitly; there is no
/// automatic recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReshapeRecoveryChoice {
    /// Restore the old representation the reshape moved aside.
    RestoreBackup,
    /// Promote the staged new representation.
    PromoteStaged,
}

/// The one shard depth of a complete set of shard ids. No ids are flat, the
/// degenerate zero-shard case.
///
/// # Errors
///
/// [`LockError::MixedShardTopology`] when the ids span more than one depth,
/// which includes the flat lock alongside sharded leaves.
pub fn shard_levels_for_ids(ids: impl IntoIterator<Item = LockShardId>) -> Result<LockShardLevels> {
    let mut depths = ids.into_iter().map(|id| id.levels());
    let Some(first) = depths.next() else {
        return Ok(LockShardLevels::FLAT);
    };
    match depths.find(|&levels| levels != first) {
        None => Ok(first),
        Some(second) => Err(LockError::MixedShardTopology {
            first_levels: first.get(),
            second_levels: second.get(),
        }),
    }
}

/// One shard file backing the current `gat.lock`. Every lock shape,
/// including the flat one-file case, is exposed uniformly as 0..N shard
/// files so observers never branch on lock shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShardFile {
    /// Logical shard identity: `"gat.lock"` for the flat case, or the
    /// shard's repository-relative path (e.g. `"gat.lock/12/34.tsv"`).
    pub(crate) shard_id: LockShardId,
    /// Absolute path to the shard file on disk.
    pub(crate) full_path: PathBuf,
}

impl ShardFile {
    fn flat(path: &Path) -> Self {
        Self {
            shard_id: LockShardId::flat(),
            full_path: path.to_path_buf(),
        }
    }
}

/// Enumerate every shard file currently backing `<root>/gat.lock`, sorted
/// by shard id. A flat `gat.lock` is the degenerate one-shard case; nothing
/// tracked yet is zero shards.
///
/// Removing the last shard can leave an empty directory. Like a missing
/// live path, it represents an empty lock only when no reshape is pending.
pub(crate) fn list_shard_files(root: &Path) -> Result<Vec<ShardFile>> {
    let files = observe_live(root, |path| {
        list_shard_files_at(path).map(|files| Some(files).filter(|files| !files.is_empty()))
    })?;
    Ok(files.unwrap_or_default())
}

/// Observe the live lock, failing closed when it looks absent while a
/// reshape is pending. A populated lock needs no transaction lookup.
fn observe_live<T>(root: &Path, observe: impl Fn(&Path) -> Result<Option<T>>) -> Result<Option<T>> {
    let path = root.join("gat.lock");
    if let Some(found) = observe(&path)? {
        return Ok(Some(found));
    }
    #[cfg(test)]
    if let Some(hook) = LOAD_MISSING_PATH_HOOK.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
    let pending = reshape::fail_if_pending_reshape(root);
    // A concurrent reshape may have promoted its replacement meanwhile,
    // whether or not it has removed its record yet.
    let found = observe(&path)?;
    if found.is_none() {
        pending?;
    }
    Ok(found)
}

fn list_shard_files_at(path: &Path) -> Result<Vec<ShardFile>> {
    match no_follow_leaf_kind(path)? {
        None => Ok(Vec::new()),
        Some(LeafKind::File) => Ok(vec![ShardFile::flat(path)]),
        Some(LeafKind::Directory) => discover_shard_files(path),
    }
}

/// Every shard file under the shard directory `dir` (the live `gat.lock/`
/// or a staged reshape destination), sorted by shard id. Rejects
/// non-canonical shard names and a tree mixing shard depths, which this
/// build's writers never produce.
fn discover_shard_files(dir: &Path) -> Result<Vec<ShardFile>> {
    let mut paths = Vec::new();
    shard::collect_files(dir, &mut paths)?;
    let mut files = paths
        .into_iter()
        .map(|full_path| {
            let mut id = String::from("gat.lock");
            for component in full_path
                .strip_prefix(dir)
                .expect("collected shard files are under their directory")
                .components()
            {
                let component =
                    component
                        .as_os_str()
                        .to_str()
                        .ok_or_else(|| LockError::NonUtf8Path {
                            path: full_path.clone(),
                        })?;
                id.push('/');
                id.push_str(component);
            }
            Ok(ShardFile {
                shard_id: LockShardId::parse_canonical(&id)
                    .map_err(|err| corrupt_shard(&full_path, err))?,
                full_path,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    files.sort_unstable_by_key(|file| file.shard_id);
    shard_levels_for_ids(files.iter().map(|file| file.shard_id))
        .map_err(|err| corrupt_shard(dir, err))?;
    Ok(files)
}

/// Observe the identity, stat proof and rows of every live shard with one
/// coherent read per shard and no filesystem mutation, for callers that
/// adopt the current on-disk lock as canonical (recovery, repair, or the
/// result of a reshape). Applies the same whole-lock validation as [`load`].
pub(super) fn observe_full_lock_with_evidence(
    root: &Path,
) -> Result<Vec<FullShardEvidence<'static>>> {
    let observed = observe_shards(root, |_| None)?;
    #[cfg(any(test, feature = "test-support"))]
    for _ in &observed.changed {
        super::test_support::record_full_shard_text_read();
        super::test_support::record_full_lock_evidence_shard_read();
    }
    Ok(observed.changed)
}

/// Equal names must set the same bit in every mask. An overlap only
/// calls for an exact ordered check. It never proves a conflict.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct NameSet {
    lengths: u64,
    endings: u64,
    middles_by_length: u64,
}

impl NameSet {
    const fn observe(&mut self, name: &str) {
        let bytes = name.as_bytes();
        let len = bytes.len();
        self.lengths |= 1 << (len % 64);
        self.endings |= 1 << (bytes[len - 1] % 64);
        // Numbered files and directories often agree in both length and
        // ending. Fold the length and middle byte into a joint mask.
        let middle = bytes[len / 2] as usize;
        self.middles_by_length |= 1 << ((len ^ middle) % 64);
    }

    const fn include(&mut self, other: Self) {
        self.lengths |= other.lengths;
        self.endings |= other.endings;
        self.middles_by_length |= other.middles_by_length;
    }

    const fn disjoint(self, other: Self) -> bool {
        self.lengths & other.lengths == 0
            || self.endings & other.endings == 0
            || self.middles_by_length & other.middles_by_length == 0
    }
}

/// Combine only across distinct IDs at one depth. Correct placement
/// then excludes duplicates across files.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct PathSummary {
    files: NameSet,
    directories: NameSet,
}

impl PathSummary {
    pub(crate) fn for_file(
        id: LockShardId,
        file: &ValidatedLockFile<'_>,
    ) -> gat_core::lock::Result<Self> {
        let mut summary = Self::default();
        if !id.is_flat() {
            let mut previous = "";
            for (path, _) in file.rows() {
                id.validate_path(path)?;
                // Later additions need the complete masks even when this
                // file already required an exact check.
                summary.observe_path(path, |dir| previous.starts_with(dir));
                previous = path.as_str();
            }
        }
        Ok(summary)
    }

    /// Once a directory (including its trailing slash) is known, every
    /// ancestor is already represented in this summary or the validated base.
    pub(crate) fn observe_path(
        &mut self,
        path: GatPathRef<'_>,
        known_directory: impl Fn(&str) -> bool,
    ) {
        let path = path.as_str();
        self.files.observe(path);
        for (end, _) in path.rmatch_indices('/') {
            if known_directory(&path[..=end]) {
                break;
            }
            self.directories.observe(&path[..end]);
        }
    }

    pub(crate) const fn include(&mut self, other: Self) {
        self.files.include(other.files);
        self.directories.include(other.directories);
    }

    pub(crate) const fn disjoint(self) -> bool {
        self.files.disjoint(self.directories)
    }

    /// The base has already passed a whole-lock check, so only names
    /// introduced by this change can create a new conflict.
    pub(crate) const fn can_extend(self, added: Self) -> bool {
        added.disjoint()
            && self.files.disjoint(added.directories)
            && self.directories.disjoint(added.files)
    }
}

/// Own coherent input until validation and consumption have both completed.
pub(crate) struct ResidentShard<E = ()> {
    id: LockShardId,
    view: ValidatedLockFile<'static>,
    evidence: E,
    summary: PathSummary,
}

pub(super) fn read_shard_bytes(path: &Path) -> Result<Vec<u8>> {
    #[cfg(any(test, feature = "test-support"))]
    super::identity::race_test_hooks::fire_before_read(path);
    std::fs::read(path).map_err(|source| LockError::io("reading", path, source))
}

const FLAT_BLOCK_BYTES: usize = 1024 * 1024;

/// Lend each raw byte exactly once so a fresh import can hash the same
/// input it decodes. Small files keep lending ordinary paths directly.
fn read_flat(
    file: &ShardFile,
    mut observe: impl FnMut(&[u8]),
) -> Result<(ValidatedLockFile<'static>, crate::file_state::StatProof)> {
    let path = &file.full_path;
    // Check the final stat even when decoding failed partway through.
    let observation = crate::file_state::coherent_observation(path, |stat| {
        if stat.size > FLAT_BLOCK_BYTES as u64 {
            return Ok::<_, LockError>(decode_flat_blocks(
                path,
                stat.size,
                |bytes| {
                    observe(bytes);
                    ControlFlow::Continue(())
                },
                LockFileDecoder::default(),
                LockFileDecoder::push,
                LockFileDecoder::finish,
            ));
        }
        let bytes = read_shard_bytes(path)?;
        observe(&bytes);
        Ok(decode_file(file, bytes))
    })?;
    Ok((observation.value?, observation.proof))
}

/// UTF-8 validation reports an index relative to the current block. The
/// diagnostic must point into the file, including lines crossing blocks.
#[derive(Debug, thiserror::Error)]
#[error("invalid UTF-8 at byte {offset}")]
struct InvalidLockEncoding {
    offset: u64,
    #[source]
    source: std::str::Utf8Error,
}

/// Extend each block through the next LF so even a split UTF-8 character,
/// CRLF or escape sequence reaches the decoder as part of a complete line.
/// The caller can hash each block or cancel before processing it.
fn decode_flat_blocks<D, T>(
    path: &Path,
    size: u64,
    mut observe: impl FnMut(&[u8]) -> ControlFlow<T>,
    decoder: D,
    push: impl Fn(D, &str) -> gat_core::lock::Result<D>,
    finish: impl FnOnce(D) -> gat_core::lock::Result<T>,
) -> Result<T> {
    use std::io::{BufRead, BufReader, Read};

    #[cfg(any(test, feature = "test-support"))]
    super::identity::race_test_hooks::fire_before_read(path);
    let failed = |source| LockError::io("reading", path, source);
    let invalid = |source| LockError::InvalidShard {
        shard: LockShardId::flat(),
        source,
    };
    let mut input = BufReader::new(std::fs::File::open(path).map_err(failed)?);
    let capacity = usize::try_from(size)
        .unwrap_or(usize::MAX)
        .saturating_add(1);
    let mut block = Vec::with_capacity(capacity.min(FLAT_BLOCK_BYTES + input.capacity()));
    let mut decoder = Ok(decoder);
    let mut offset = 0;
    loop {
        block.clear();
        input
            .by_ref()
            .take(FLAT_BLOCK_BYTES as u64)
            .read_to_end(&mut block)
            .map_err(failed)?;
        if block.is_empty() {
            break;
        }
        if !block.ends_with(b"\n") {
            input.read_until(b'\n', &mut block).map_err(failed)?;
        }
        if let ControlFlow::Break(value) = observe(&block) {
            return Ok(value);
        }
        let text = std::str::from_utf8(&block).map_err(|source| {
            corrupt_shard(
                path,
                InvalidLockEncoding {
                    offset: offset + source.valid_up_to() as u64,
                    source,
                },
            )
        })?;
        offset += block.len() as u64;
        // As with a resident file, a read or UTF-8 error anywhere takes
        // precedence over the first lock syntax error.
        decoder = decoder.and_then(|rows| push(rows, text));
    }
    decoder.and_then(finish).map_err(invalid)
}

/// Sharded inputs share a scratch buffer across each batch.
fn read_file(file: &ShardFile, buffer: &mut Vec<u8>) -> Result<ResidentShard> {
    use std::io::Read;

    let path = &file.full_path;
    if file.shard_id.is_flat() {
        let (view, _) = read_flat(file, |_| {})?;
        return ResidentShard::from_decoded((file.shard_id, view), ());
    }
    crate::file_state::coherent_observation(path, |stat| {
        #[cfg(any(test, feature = "test-support"))]
        super::identity::race_test_hooks::fire_before_read(path);
        buffer.clear();
        if let Ok(len) = usize::try_from(stat.size) {
            buffer
                .try_reserve(len.saturating_add(1))
                .map_err(|error| LockError::io("reading", path, std::io::Error::other(error)))?;
        }
        std::fs::File::open(path)
            .and_then(|mut source| source.read_to_end(buffer))
            .map_err(|source| LockError::io("reading", path, source))
    })?;
    let text = std::str::from_utf8(buffer).map_err(|error| corrupt_shard(path, error))?;
    let view =
        ValidatedLockFile::parse_compact(text).map_err(|source| LockError::InvalidShard {
            shard: file.shard_id,
            source,
        })?;
    ResidentShard::from_decoded((file.shard_id, view), ())
}

/// Read the files in parallel and certify the whole set before exposing any row.
fn read_files(files: &[ShardFile]) -> Result<ValidatedLock> {
    // A flat or empty lock needs neither a Rayon pool nor a batch of buffers.
    let shards = match files {
        [] => return Ok(ValidatedLock::default()),
        [file] => vec![read_file(file, &mut Vec::new())?],
        _ => read_batches(files)?,
    };
    #[cfg(any(test, feature = "test-support"))]
    for _ in files {
        super::test_support::record_full_shard_text_read();
    }
    ValidatedLock::from_shards(shards)
}

fn read_batches(files: &[ShardFile]) -> Result<Vec<ResidentShard>> {
    // Collect results in shard order before reporting errors. Parallel workers
    // must not make the selected diagnostic depend on scheduling.
    // Keep one input buffer per batch alive through the parallel read.
    // Releasing large buffers mid-read can leave the much smaller decoded
    // rows resident in worker arenas even after GC consumes them.
    let batch = files.len().div_ceil(rayon::current_num_threads()).max(1);
    let mut buffers = vec![Vec::new(); files.len().div_ceil(batch)];
    let results: Vec<_> = files
        .par_chunks(batch)
        .zip(buffers.par_iter_mut())
        .flat_map_iter(|(chunk, buffer)| chunk.iter().map(move |file| read_file(file, buffer)))
        .collect();
    drop(buffers);
    results.into_iter().collect()
}

impl ValidatedLock {
    /// Complete Git and filesystem snapshots share the same cross-shard checks.
    pub(crate) fn from_shards(shards: Vec<ResidentShard>) -> Result<Self> {
        certify_shards(&shards)?;
        Ok(Self {
            files: shards
                .into_iter()
                .map(|shard| (shard.id, shard.view))
                .collect(),
        })
    }
}

/// Reject file/directory conflicts between shards. Every row is already
/// placed in the one shard its path selects, so distinct shards at one depth
/// cannot repeat a path.
///
/// A partial refresh also compares changed paths with the indexed ones.
fn certify_shards<E>(shards: &[ResidentShard<E>]) -> Result<()> {
    debug_assert!(
        shards.is_sorted_by(|a, b| a.id.levels() == b.id.levels() && a.id < b.id),
        "discovery yields distinct shards at one depth in id order"
    );
    // Each view already certified its own rows.
    if shards.len() < 2 || summaries_disjoint(shards) {
        return Ok(());
    }
    certify_merged_paths(shards)
}

fn summaries_disjoint<E>(shards: &[ResidentShard<E>]) -> bool {
    let mut summary = PathSummary::default();
    for shard in shards {
        summary.include(shard.summary);
    }
    summary.disjoint()
}

fn certify_merged_paths<E>(shards: &[ResidentShard<E>]) -> Result<()> {
    let paths = merged_paths(shards.iter().map(|shard| shard.view.rows())).map(GatPathRef::as_str);
    super::validate_sorted_paths(paths).map_err(LockError::from)
}

fn decode_file(file: &ShardFile, bytes: Vec<u8>) -> Result<ValidatedLockFile<'static>> {
    let path = &file.full_path;
    let text = String::from_utf8(bytes).map_err(|err| corrupt_shard(path, err.utf8_error()))?;
    ValidatedLockFile::from_owned(text).map_err(|source| LockError::InvalidShard {
        shard: file.shard_id,
        source,
    })
}

impl<E> ResidentShard<E> {
    /// Retain a decoded shard, rejecting a row that belongs in another one.
    pub(crate) fn from_decoded((id, view): DecodedShard, evidence: E) -> Result<Self> {
        let summary = PathSummary::for_file(id, &view)?;
        Ok(Self {
            id,
            view,
            evidence,
            summary,
        })
    }
}

/// Keep a single flat input directly. Release each encoded shard before
/// combining files so the full input never has to coexist.
pub(crate) fn retain_shard(id: LockShardId, file: ValidatedLockFile<'static>) -> DecodedShard {
    if id.is_flat() {
        (id, file)
    } else {
        (id, file.into_compact(None))
    }
}

/// Merge sorted shard rows, keeping one pending head per nonempty shard.
/// The returned shard index identifies the input cursor that supplied the row.
pub(crate) fn merged_rows<'a, T>(
    rows: impl ExactSizeIterator<Item = impl Iterator<Item = (GatPathRef<'a>, T)>>,
) -> impl Iterator<Item = (GatPathRef<'a>, T, usize)> {
    // A flat lock or a one-shard refresh is already ordered.
    if rows.len() <= 1 {
        return Either::Left(rows.flatten().map(|(path, value)| (path, value, 0)));
    }
    let mut cursors: Vec<_> = rows
        .enumerate()
        .map(|(shard_idx, cursor)| {
            cursor.map(move |(path, value)| {
                Reverse(MergeHead {
                    path,
                    shard_idx,
                    value,
                })
            })
        })
        .collect();
    let mut heap: BinaryHeap<_> = cursors.iter_mut().filter_map(Iterator::next).collect();
    Either::Right(std::iter::from_fn(move || {
        let mut head = heap.peek_mut()?;
        // Replacing the minimum in place needs only one heap repair.
        let Reverse(row) = match cursors[head.0.shard_idx].next() {
            Some(next) => std::mem::replace(&mut *head, next),
            None => std::collections::binary_heap::PeekMut::pop(head),
        };
        Some((row.path, row.value, row.shard_idx))
    }))
}

/// Path-only consumers can leave the digest out of every heap entry.
pub(crate) fn merged_paths<'a>(
    rows: impl ExactSizeIterator<Item = impl Iterator<Item = (GatPathRef<'a>, Oid)>>,
) -> impl Iterator<Item = GatPathRef<'a>> {
    let paths = rows.map(|cursor| cursor.map(|(path, _)| (path, ())));
    merged_rows(paths).map(|(path, (), _)| path)
}

/// The path and shard index determine the merge order independently of the
/// value. A shard can have only one pending row.
struct MergeHead<'a, T> {
    path: GatPathRef<'a>,
    shard_idx: usize,
    value: T,
}

impl<T> PartialEq for MergeHead<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.shard_idx == other.shard_idx
    }
}
impl<T> Eq for MergeHead<'_, T> {}
impl<T> PartialOrd for MergeHead<'_, T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl<T> Ord for MergeHead<'_, T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_merge_head_comparison();
        self.path
            .cmp(&other.path)
            .then_with(|| self.shard_idx.cmp(&other.shard_idx))
    }
}

/// Reads the object IDs that one live lock tracks. A lock that did not change
/// since the last visit is not read again.
pub struct LiveLockOids {
    root: PathBuf,
    visited: Option<ShardStats>,
}

impl LiveLockOids {
    #[must_use]
    pub fn new(layout: &crate::RepositoryLayout) -> Self {
        Self::at(layout.root_path())
    }

    pub(super) fn at(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            visited: None,
        }
    }

    /// Visit every tracked object ID after whole-lock validation, or none if
    /// the last visit read the same files. Order is unspecified and paths
    /// sharing content yield the same ID repeatedly.
    ///
    /// # Errors
    /// Fails before the first visit if the lock is invalid or changes while it
    /// is read.
    pub fn visit(&mut self, visit: impl FnMut(Oid)) -> Result<()> {
        let stats = shard_stats(&self.root)?;
        if self.visited.as_ref() == Some(&stats) {
            return Ok(());
        }
        // GC must fail if a file changes. Retrying could settle on a transient
        // absence and so on a smaller keep set.
        let lock = read_generation(&self.root, &stats, || read_live_files(&self.root))?
            .ok_or_else(|| changed(&self.root))?;
        lock.into_oids().for_each(visit);
        self.visited = Some(stats);
        Ok(())
    }
}

pub(crate) fn visit_lock_rows_validated(
    root: &Path,
    exact_path: Option<GatPathRef<'_>>,
    keep: impl Fn(&str) -> bool,
    mut visit: impl FnMut(EntryRef<'_>) -> Result<()>,
) -> Result<()> {
    let mut visit = |entry: EntryRef<'_>| {
        if keep(entry.path.as_str()) {
            visit(entry)?;
        }
        Ok(())
    };
    let lock = read(root)?;
    if let Some(entry) = exact_path.and_then(|exact| lock.find(exact)) {
        return visit(entry);
    }
    // An absent exact path may be a directory selection.
    lock.ordered_entries(None).try_for_each(visit)
}

/// The shard depth `<root>/gat.lock` is actually written in, purely from disk
/// and never from configuration.
/// `None` means nothing is tracked yet. Like [`list_shard_files`], a missing
/// live path fails closed on a pending reshape.
pub(crate) fn on_disk_shape(root: &Path) -> Result<Option<LockShardLevels>> {
    observe_live(root, on_disk_shape_at)
}

/// [`on_disk_shape`] of an arbitrary lock path (the live path, a staged
/// reshape destination, or a recovery candidate) without the pending-reshape
/// check. An empty shard directory reports `None`, like a missing path.
pub(crate) fn on_disk_shape_at(path: &Path) -> Result<Option<LockShardLevels>> {
    match no_follow_leaf_kind(path)? {
        None => return Ok(None),
        Some(LeafKind::File) => return Ok(Some(LockShardLevels::FLAT)),
        Some(LeafKind::Directory) => {}
    }
    shard::first_file(path)?
        .map(|file| {
            let depth = file
                .strip_prefix(path)
                .expect("found file is under gat.lock/")
                .components()
                .count();
            let depth = u8::try_from(depth).unwrap_or(u8::MAX);
            LockShardLevels::new(depth).map_err(|err| corrupt_shard(path, err))
        })
        .transpose()
}

/// Holds the repository lock so the observed `gat.lock` shape stays stable
/// until this guard is dropped. Mutation callers use
/// [`Self::can_publish_incrementally`] to select sparse publication or a
/// complete rewrite without accessing the physical representation.
pub struct LockWriteGuard {
    // Held for the full lifetime of the shape observation.
    _guard: crate::atomic::RepoLock,
    incremental: bool,
}

impl LockWriteGuard {
    /// `true` when rewriting only the touched files is enough, because the
    /// live lock has the target shape or nothing is tracked yet. `false`
    /// means the caller must rewrite the complete lock, which reshapes it.
    #[must_use]
    pub const fn can_publish_incrementally(&self) -> bool {
        self.incremental
    }
}

/// Acquire the repository lock and observe the live shape under it, so no
/// concurrent reshape can invalidate the observation before publication.
pub(crate) fn acquire_matching_shape(
    layout: &crate::RepositoryLayout,
    target: LockShardLevels,
) -> Result<LockWriteGuard> {
    let guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    let shape = on_disk_shape(layout.root_path())?;
    Ok(LockWriteGuard {
        _guard: guard,
        incremental: shape.is_none_or(|levels| levels == target),
    })
}

/// Load a lock-format file or shard tree from `path`, validating it against
/// the on-disk depth the caller already expects there. Shared by
/// transactional reshape recovery/inspection code that needs the same parse
/// and cross-shard invariant checks [`load`] applies, but against a
/// transaction-scoped path rather than the live `<root>/gat.lock` location.
pub(super) fn read_shape_at(path: &Path, levels: LockShardLevels) -> Result<ValidatedLock> {
    if levels.is_flat() {
        read_files(&[ShardFile::flat(path)])
    } else {
        read_files(&discover_shard_files(path)?)
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only seam letting a test pause [`load`]'s missing-path
    /// branch exactly between it confirming the live path is absent and it
    /// calling [`reshape::fail_if_pending_reshape`] -- the crash/race
    /// window a concurrent reshape's second commit rename plus cleanup can
    /// land in. Lets a regression drive that race to completion
    /// deterministically instead of relying on thread-scheduling luck (see
    /// `simulate_crash_after_first_rename` for the analogous seam
    /// reproduce reshape crash windows elsewhere).
    static LOAD_MISSING_PATH_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn set_load_missing_path_hook_for_test(hook: impl FnOnce() + 'static) {
    LOAD_MISSING_PATH_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

pub(super) fn load(root: &Path) -> Result<Lock> {
    read(root).map(ValidatedLock::into_lock)
}

/// Validate one generation of the complete live lock.
pub(super) fn read(root: &Path) -> Result<ValidatedLock> {
    settled(root, || read_live_files(root))
}

/// A preview or a reshape can run before the first mirror refresh.
pub(super) fn read_for_checkout(root: &Path) -> Result<ValidatedLock> {
    let lock = read(root)?;
    for (_, file) in &lock.files {
        super::validated::check_worktree_paths(file)?;
    }
    Ok(lock)
}

/// Release unselected rows after each block of a flat file. Retry from
/// scratch if the file or layout changed before the read settled.
pub(super) fn read_listing(
    root: &Path,
    selection: &gat_core::selection::Selection,
    limit: Option<usize>,
    is_cancelled: impl Fn() -> bool,
) -> Result<Option<LockListing>> {
    settled(root, || {
        let files = list_shard_files(root)?;
        if let [file] = files.as_slice()
            && file.shard_id.is_flat()
        {
            let path = &file.full_path;
            let read = crate::file_state::coherent_observation(path, |stat| {
                Ok::<_, LockError>(decode_flat_blocks(
                    path,
                    stat.size,
                    |_| {
                        if is_cancelled() {
                            ControlFlow::Break(None)
                        } else {
                            ControlFlow::Continue(())
                        }
                    },
                    SelectedLockDecoder::new(selection, limit),
                    SelectedLockDecoder::push,
                    |decoder| decoder.finish().map(Some),
                ))
            })?;
            let Some((total, batches)) = read.value? else {
                return Ok(None);
            };
            #[cfg(any(test, feature = "test-support"))]
            super::test_support::record_full_shard_text_read();
            return Ok(Some(LockListing::Selected { total, batches }));
        }
        read_files(&files).map(|lock| Some(LockListing::Complete(lock)))
    })
}

/// The files can belong to different generations. Only call this through
/// [`read_if_unchanged`].
fn read_live_files(root: &Path) -> Result<ValidatedLock> {
    read_files(&list_shard_files(root)?)
}

/// The stat of every live shard file, in shard order.
pub(super) type ShardStats = Vec<(LockShardId, Option<crate::file_state::StatProof>)>;

pub(super) fn shard_stats(root: &Path) -> Result<ShardStats> {
    #[cfg(any(test, feature = "test-support"))]
    super::test_support::record_shard_stat_pass();
    let files = list_shard_files(root)?;
    let stat = |file: &ShardFile| {
        let proof = crate::file_state::observe_regular_file_no_follow(&file.full_path);
        (file.shard_id, proof)
    };
    Ok(match files.as_slice() {
        [file] => vec![stat(file)],
        files => files.par_iter().map(stat).collect(),
    })
}

/// Read several live lock files as one generation. Each is read coherently on
/// its own, but a writer or a checkout can replace others meanwhile, so compare
/// the complete set of files around the read. `None` if it changed.
fn read_if_unchanged<T>(root: &Path, read: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
    read_generation(root, &shard_stats(root)?, read)
}

/// As [`read_if_unchanged`], for files whose stats the caller just took.
fn read_generation<T>(
    root: &Path,
    before: &ShardStats,
    read: impl FnOnce() -> Result<T>,
) -> Result<Option<T>> {
    let result = read();
    if shard_stats(root)? == *before {
        result.map(Some)
    } else {
        Ok(None)
    }
}

/// Repeat a read of the live lock that a concurrent change made void. A change
/// still in progress after a few attempts is an error.
pub(super) fn settled<T>(root: &Path, read: impl Fn() -> Result<T>) -> Result<T> {
    const ATTEMPTS: usize = 3;
    for _ in 0..ATTEMPTS {
        match read_if_unchanged(root, &read) {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {}
            Err(error) if discovered_file_moved(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Err(changed(root))
}

fn changed(root: &Path) -> LockError {
    crate::file_state::FileStateError::Observed {
        path: root.join("gat.lock"),
    }
    .into()
}

/// Whether `error` came from a discovered lock file that a concurrent reshape
/// may have moved aside or replaced with a directory. A file that merely
/// changed in place is a coherence failure instead.
fn discovered_file_moved(error: &LockError) -> bool {
    use crate::file_state::FileStateError::{NotRegularFile, Observed};

    match error {
        LockError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound => true,
        LockError::Io { path, .. }
        | LockError::FileState(NotRegularFile { path } | Observed { path }) => {
            !std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
        }
        _ => false,
    }
}

/// Read one arbitrary lock document without parsing it.
pub(super) fn read_document(path: &Path) -> Result<String> {
    #[cfg(any(test, feature = "test-support"))]
    super::identity::race_test_hooks::fire_before_read(path);
    std::fs::read_to_string(path).map_err(|source| LockError::io("reading", path, source))
}

/// Test-only structural instrumentation for destination-side flat publication.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static FLAT_SHARD_PUBLISH_CALLS: Cell<usize> = const { Cell::new(0) };
        static FLAT_SHARD_PUBLISH_ROW_TOTAL: Cell<usize> = const { Cell::new(0) };
        static MAX_RETAINED_FLAT_PUBLISH_ROWS: Cell<usize> = const { Cell::new(0) };
    }

    /// Reset both counters below, so a test can measure just the call(s)
    /// under test.
    pub fn reset_flat_shard_publish_counters() {
        FLAT_SHARD_PUBLISH_CALLS.with(|c| c.set(0));
        FLAT_SHARD_PUBLISH_ROW_TOTAL.with(|c| c.set(0));
        MAX_RETAINED_FLAT_PUBLISH_ROWS.with(|c| c.set(0));
    }

    /// Record that `super::publish_flat_streaming` is currently
    /// retaining `count` rows at once, updating the running high-water
    /// mark if `count` exceeds it. The streaming publish path never holds
    /// more than one row in memory (it writes each straight through a
    /// bounded `BufWriter`), so a test can assert this stays at `1`
    /// regardless of the total row count replayed.
    pub fn observe_max_retained_flat_publish_rows(count: usize) {
        MAX_RETAINED_FLAT_PUBLISH_ROWS.with(|c| {
            if count > c.get() {
                c.set(count);
            }
        });
    }

    /// The peak `count` seen by [`observe_max_retained_flat_publish_rows`]
    /// since the last [`reset_flat_shard_publish_counters`].
    pub fn max_retained_flat_publish_rows() -> usize {
        MAX_RETAINED_FLAT_PUBLISH_ROWS.with(Cell::get)
    }

    pub fn record_flat_shard_publish(row_count: usize) {
        FLAT_SHARD_PUBLISH_CALLS.with(|c| c.set(c.get() + 1));
        FLAT_SHARD_PUBLISH_ROW_TOTAL.with(|c| c.set(c.get() + row_count));
    }

    /// How many times `super::publish_flat_streaming` rewrote
    /// `<root>/gat.lock` since the last reset. A
    /// bounded first/recovery mount replay must publish the flat file at
    /// most a small constant number of times regardless of how many
    /// staged row windows were replayed -- not once per window.
    pub fn flat_shard_publish_calls() -> usize {
        FLAT_SHARD_PUBLISH_CALLS.with(Cell::get)
    }

    /// The sum of `entries.len()` across every `super::publish_flat_streaming`
    /// call since the last reset -- the cumulative row volume actually
    /// serialized into the flat file. A single full publish of `N` rows
    /// contributes `N`; republishing the same growing file once per
    /// window (the O(N²/window) regression this instruments against)
    /// contributes roughly `N + 2N + 3N + ...`, so a test can assert this
    /// stays close to `N` (one full publish) rather than growing
    /// quadratically with the number of windows.
    pub fn flat_shard_publish_row_total() -> usize {
        FLAT_SHARD_PUBLISH_ROW_TOTAL.with(Cell::get)
    }

    /// A synthetic [`super::ShardEvidence`] for a test that needs to
    /// exercise a receipt-consuming API (e.g.
    /// `crate::state::DesiredStateWrite::record_published_shards`
    /// in the root `gat` crate) without going through an actual publish.
    /// The type has no public constructor outside `gat-io` itself: its
    /// fields are private and read only through
    /// `shard_id`/`identity`/`proof`), so a caller that needs one just to
    /// assert against a receipt-shaped input builds it through this
    /// instead.
    #[cfg(test)]
    pub(crate) const fn shard_evidence(
        shard_id: super::LockShardId,
        identity: super::super::ShardContentIdentity,
        proof: crate::file_state::StatProof,
    ) -> super::ShardEvidence {
        super::ShardEvidence {
            shard_id,
            identity,
            proof,
        }
    }
}

#[cfg(test)]
mod tests;
