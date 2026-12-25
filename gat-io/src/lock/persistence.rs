//! Flat/sharded on-disk persistence for `gat.lock`: shape detection,
//! full and incremental writes, atomic file publication, and the
//! `gat.lock/` shard-directory layout. The semantic model (`Entry`,
//! `Lock`, parsing/display, path scope matching) lives in
//! `gat_core::lock`; this module only knows how those values are
//! read from and written to disk.

use super::{
    DecodedShard, Entry, EntryRef, Lock, LockDomainError, LockError, LockShardId, LockShardLevels,
    OnDiskKind, PersistenceError, ValidatedLock,
};
use gat_core::lexical_path::GatPathRef;
use gat_core::lock::validated::{OrderedEntries, ValidatedLockFile};
use gat_core::oid::Oid;
use rayon::iter::Either;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet};
use std::path::{Path, PathBuf};

pub use super::Result;

mod observation;
pub(crate) use observation::{ObservedShards, observe_shards};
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

impl SparseShardPublish {
    /// The outcome of a flat publication: its one shard, or the removed flat
    /// shard when the lock became empty.
    pub(crate) fn flat(published: Option<ShardEvidence>) -> Self {
        match published {
            Some(shard) => Self {
                published: vec![shard],
                removed: Vec::new(),
            },
            None => Self {
                published: Vec::new(),
                removed: vec![LockShardId::flat()],
            },
        }
    }
}

/// A sharded shard's file path relative to the `gat.lock/` directory, or
/// `None` for the flat sentinel, which is `gat.lock` itself. Mapping ids to
/// paths stays at this I/O boundary rather than on [`LockShardId`].
fn relative_shard_path(shard_id: &LockShardId) -> Option<PathBuf> {
    let prefix = shard_id.prefix_bytes();
    let (last, leading) = prefix.split_last()?;
    let mut rel = PathBuf::new();
    for byte in leading {
        rel.push(format!("{byte:02x}"));
    }
    rel.push(format!("{last:02x}.tsv"));
    Some(rel)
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

pub(crate) fn live_lock_present(root: &Path) -> Result<bool> {
    let path = root.join("gat.lock");
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(LockError::io("reading", &path, e)),
    }
}

/// Remove the managed object of `kind` at `path` without following links.
fn remove_leaf(path: &Path, kind: LeafKind) -> Result<()> {
    match kind {
        LeafKind::File => std::fs::remove_file(path),
        LeafKind::Directory => std::fs::remove_dir_all(path),
    }
    .map_err(|source| LockError::io("removing", path, source))
}

/// Remove whatever representation exists at `path` unless it already has
/// the `kind` about to be published there. A symlink or special file fails
/// instead of being removed.
fn remove_other_representation(path: &Path, kind: LeafKind) -> Result<()> {
    match no_follow_leaf_kind(path)? {
        Some(existing) if existing != kind => remove_leaf(path, existing),
        _ => Ok(()),
    }
}

/// Shard rows grouped by shard id with each shard's file path (its fan-out
/// directories already confirmed), plus the shard-relative paths that must
/// exist after publication.
type ShardBuckets<'a> = (
    Vec<(LockShardId, PathBuf, Vec<&'a Entry>)>,
    HashSet<PathBuf>,
);

/// A reshape proven necessary by an unlocked shape observation and confirmed
/// while holding the repository-wide lock. Applying it retains that lock in
/// the returned capability so a caller can coherently observe the newly
/// published lock before allowing another writer to proceed.
#[must_use = "a prepared lock reshape must be applied or dropped explicitly"]
pub struct PendingLockReshape {
    root: PathBuf,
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

        let lock = load(&self.root)?;
        reshape_transactional(&self.root, &lock.ordered_entries(), self.target)?;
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
        Some(shape) if shape.shard_levels() != target => {}
        Some(_) | None => return Ok(None),
    }

    let lock = crate::atomic::RepoLock::acquire_repository(layout)?;
    match on_disk_shape(root)? {
        Some(shape) if shape.shard_levels() != target => Ok(Some(PendingLockReshape {
            root: root.to_path_buf(),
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
) -> Result<FullLockEvidence<'lock>> {
    let root = layout.root_path();
    let _guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    match on_disk_shape(root)? {
        Some(shape) if shape.shard_levels() != target => {
            reshape_transactional(root, &lock, target)?;
            drop(lock);
            observe_full_lock_with_evidence(root)
        }
        Some(shape) => save_for_shape_with_publication(lock, root, shape),
        None => save_with_publication(lock, root, target),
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

/// The [`FullShardEvidence`] of every shard in a complete `gat.lock`
/// publication or observation.
pub(crate) struct FullLockEvidence<'lock> {
    shards: Vec<FullShardEvidence<'lock>>,
}

impl<'lock> FullLockEvidence<'lock> {
    /// Take ownership of every shard this save published or confirmed.
    pub(crate) fn into_shards(self) -> Vec<FullShardEvidence<'lock>> {
        self.shards
    }
}

/// Which write behavior [`publish_rendered_shard`] uses for one shard
/// leaf.
enum ShardPublishPolicy {
    /// Unconditionally publish, as a complete rewrite does. Never pays for
    /// a stat, read, or comparison of the existing leaf.
    AlwaysWrite,
    /// Skip the write when the leaf provably already holds the rendered
    /// bytes, accelerated by the caller's recorded `(identity, proof)` for
    /// the shard, as sparse publication does.
    SkipIfUnchanged {
        prior: Option<(super::ShardContentIdentity, crate::file_state::StatProof)>,
    },
}

/// Publish one already-rendered shard file at `path` and return its
/// evidence: the write-side mirror of [`super::identity::resolve_shard_identity`],
/// sharing its stat-first, coherent-read policy.
///
/// With [`ShardPublishPolicy::SkipIfUnchanged`]:
/// 1. A `prior` proof that still matches the leaf's no-follow stat proves
///    the current bytes are the prior identity's content, with no read. An
///    equal identity returns the prior proof; a different one writes.
/// 2. Otherwise [`existing_content_proof`] compares the leaf with
///    `rendered` using at most one coherent read.
/// 3. Anything else atomically writes `rendered`.
///
/// A concurrent mutation observed by the coherent read fails the call
/// rather than retrying.
fn publish_rendered_shard(
    path: &Path,
    shard_id: LockShardId,
    rendered: &str,
    identity: super::ShardContentIdentity,
    policy: ShardPublishPolicy,
) -> Result<ShardEvidence> {
    let evidence = |proof| ShardEvidence {
        shard_id,
        identity,
        proof,
    };
    if let ShardPublishPolicy::SkipIfUnchanged { prior } = policy {
        if let Some((prior_identity, prior_proof)) = prior
            && crate::file_state::observe_regular_file_no_follow(path)
                .is_some_and(|current| current.matches(&prior_proof))
        {
            if prior_identity == identity {
                return Ok(evidence(prior_proof));
            }
        } else if let Some(proof) = existing_content_proof(path, rendered)? {
            return Ok(evidence(proof));
        }
    }
    let published = crate::atomic::write_atomic_with_proof(path, rendered)?;
    Ok(evidence(published.proof))
}

/// The stat proof of the existing leaf at `path` when it is a regular file
/// holding exactly `rendered`, or `None` when it is missing or differs. A
/// size mismatch proves inequality without a read; an equal size costs one
/// coherent read, whose proof is paired with the compared bytes. A symlink,
/// directory, or special leaf is a structural error rather than something
/// to overwrite: explicit shape transitions remove the expected
/// representation before publishing.
fn existing_content_proof(
    path: &Path,
    rendered: &str,
) -> Result<Option<crate::file_state::StatProof>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(LockError::io("stat'ing", path, e)),
    };
    if !meta.is_file() {
        return Err(LockError::UnsupportedOnDiskKind {
            path: path.to_path_buf(),
            kind: OnDiskKind::NotRegularFile,
        });
    }
    if meta.len() != rendered.len() as u64 {
        return Ok(None);
    }
    let observation = crate::file_state::coherent_observation(path, |_| {
        #[cfg(test)]
        race_test_hooks::fire_before_read(path);
        #[cfg(any(test, feature = "test-support"))]
        super::identity::race_test_hooks::fire_before_read(path);
        std::fs::read_to_string(path).map_err(|source| LockError::io("reading", path, source))
    })?;
    Ok((observation.value == rendered).then_some(observation.proof))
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

/// The physical shape a lock representation is written in, which may differ
/// from the configured `lock.shard_levels` until a reshape runs. Also the
/// shape encoding of durable reshape transaction records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum OnDiskShape {
    Flat,
    Sharded(LockShardLevels),
}

impl OnDiskShape {
    /// The `shard_levels` value that would leave this shape unchanged if
    /// passed to [`publish_complete_with_evidence`].
    pub const fn shard_levels(self) -> LockShardLevels {
        match self {
            Self::Flat => LockShardLevels::FLAT,
            Self::Sharded(levels) => levels,
        }
    }

    /// The shape a `lock.shard_levels` of `levels` calls for; the inverse
    /// of [`Self::shard_levels`].
    pub const fn for_levels(levels: LockShardLevels) -> Self {
        if levels.is_flat() {
            Self::Flat
        } else {
            Self::Sharded(levels)
        }
    }
}

/// The single semantic classifier for "what shape is this *complete*
/// discovered set of [`LockShardId`]s written in" -- shared by every
/// persisted-boundary reader (Git's `LockSnapshot`, live filesystem
/// discovery's [`observe_full_lock_with_evidence`]) instead of each
/// deriving its own notion of shape from a maximum depth or an arbitrary
/// single id.
///
/// A completed `gat.lock` tree is always uniform: every
/// tracked path lives at the flat sentinel, or every tracked path lives
/// at the exact same sharded fan-out depth. This rejects both ways a
/// discovered set can fail that invariant -- the flat sentinel alongside
/// sharded leaves, and sharded leaves at more than one depth -- as
/// [`LockError::MixedShardTopology`] rather than silently picking a
/// shape from whichever id happened to be seen first or the maximum
/// depth present. An empty set (nothing tracked yet) reports
/// [`OnDiskShape::Flat`], the degenerate zero-shard case.
fn shard_topology(ids: impl IntoIterator<Item = LockShardId>) -> Result<OnDiskShape> {
    let mut seen: Option<LockShardLevels> = None;
    for id in ids {
        let levels = id.levels();
        match seen {
            None => seen = Some(levels),
            Some(first) if first == levels => {}
            Some(first) => {
                return Err(LockError::MixedShardTopology {
                    first_levels: first.get(),
                    second_levels: levels.get(),
                });
            }
        }
    }
    Ok(OnDiskShape::for_levels(
        seen.unwrap_or(LockShardLevels::FLAT),
    ))
}

/// The shard depth of a complete set of logical shard ids; an empty set is
/// flat.
///
/// # Errors
///
/// [`LockError::MixedShardTopology`] when the ids span more than one depth.
pub fn shard_levels_for_ids(ids: impl IntoIterator<Item = LockShardId>) -> Result<LockShardLevels> {
    shard_topology(ids).map(OnDiskShape::shard_levels)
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
/// A populated lock needs no transaction lookup.
pub(crate) fn list_shard_files(root: &Path) -> Result<Vec<ShardFile>> {
    let path = root.join("gat.lock");
    let files = list_shard_files_at(&path)?;
    if !files.is_empty() {
        return Ok(files);
    }
    #[cfg(test)]
    if let Some(hook) = LOAD_MISSING_PATH_HOOK.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
    reshape::fail_if_pending_reshape(root)?;
    // A concurrent reshape may have completed and cleared its transaction.
    list_shard_files_at(&path)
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
    shard_topology(files.iter().map(|file| file.shard_id))
        .map_err(|err| corrupt_shard(dir, err))?;
    Ok(files)
}

/// Observe the identity, stat proof and rows of every live shard with one
/// coherent read per shard and no filesystem mutation, for callers that
/// adopt the current on-disk lock as canonical (recovery, repair, or the
/// result of a reshape). Applies the same whole-lock validation as [`load`].
pub(super) fn observe_full_lock_with_evidence(root: &Path) -> Result<FullLockEvidence<'static>> {
    let observed = observe_shards(root, |_| None)?;
    #[cfg(any(test, feature = "test-support"))]
    for _ in &observed.changed {
        super::test_support::record_full_shard_text_read();
        super::test_support::record_full_lock_evidence_shard_read();
    }
    Ok(FullLockEvidence {
        shards: observed.changed,
    })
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
    // A cross-shard duplicate takes precedence. Only malformed shards
    // need storage for the deferred path and placement diagnostic.
    placement_error: Option<Box<gat_core::lock::LockError>>,
    summary: PathSummary,
}

fn read_shard_bytes(path: &Path) -> Result<Vec<u8>> {
    #[cfg(any(test, feature = "test-support"))]
    super::identity::race_test_hooks::fire_before_read(path);
    std::fs::read(path).map_err(|source| LockError::io("reading", path, source))
}

/// Read each batch into one reusable buffer. A flat file owns its
/// source directly. Sharded inputs only retain decoded paths and IDs.
fn read_file(file: &ShardFile, buffer: &mut Vec<u8>) -> Result<ResidentShard> {
    use std::io::Read;

    let path = &file.full_path;
    if file.shard_id.is_flat() {
        let observation =
            crate::file_state::coherent_observation(path, |_| read_shard_bytes(path))?;
        return decode_resident_shard(file, observation.value, ());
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
    let view = ValidatedLockFile::parse_compact(text)
        .map_err(|error| corrupt_shard(path, LockError::from(error)))?;
    Ok(ResidentShard::from_decoded((file.shard_id, view), ()))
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
    pub(crate) fn from_shards(mut shards: Vec<ResidentShard>) -> Result<Self> {
        certify_shards(&mut shards)?;
        debug_assert!(shards.is_sorted_by_key(|s| s.id));
        Ok(Self {
            files: shards
                .into_iter()
                .map(|shard| (shard.id, shard.view))
                .collect(),
        })
    }
}

/// A partial refresh also compares changed paths with the indexed ones.
fn certify_shards<E>(shards: &mut [ResidentShard<E>]) -> Result<()> {
    if shards.len() > 1 && can_skip_merge(shards) {
        return Ok(());
    }
    certify_resident_shards(shards)
}

fn can_skip_merge<E>(shards: &[ResidentShard<E>]) -> bool {
    // At a uniform depth a correctly placed path can occur in only one
    // shard, provided the sorted IDs are distinct.
    if !shards.is_sorted_by(|a, b| a.id.levels() == b.id.levels() && a.id < b.id) {
        return false;
    }
    let mut summary = PathSummary::default();
    for shard in shards {
        // A duplicate must still outrank a misplaced row.
        if shard.placement_error.is_some() {
            return false;
        }
        summary.include(shard.summary);
    }
    summary.disjoint()
}

fn decode_resident_shard<E>(
    file: &ShardFile,
    bytes: Vec<u8>,
    evidence: E,
) -> Result<ResidentShard<E>> {
    let path = &file.full_path;
    let text = String::from_utf8(bytes).map_err(|err| corrupt_shard(path, err.utf8_error()))?;
    ResidentShard::parse(file.shard_id, text, evidence)
        .map_err(|err| corrupt_shard(path, LockError::from(err)))
}

impl<E> ResidentShard<E> {
    fn parse(id: LockShardId, text: String, evidence: E) -> gat_core::lock::Result<Self> {
        let file = ValidatedLockFile::from_owned(text)?;
        Ok(Self::from_decoded(retain_shard(id, file), evidence))
    }

    pub(crate) fn from_decoded((id, view): DecodedShard, evidence: E) -> Self {
        let (summary, placement_error) = match PathSummary::for_file(id, &view) {
            Ok(summary) => (summary, None),
            Err(error) => (PathSummary::default(), Some(Box::new(error))),
        };
        Self {
            id,
            view,
            evidence,
            placement_error,
            summary,
        }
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

fn certify_resident_shards<E>(shards: &mut [ResidentShard<E>]) -> Result<()> {
    // Results are in shard order even when workers finish out of order.
    // Only a duplicate across files outranks the first placement error.
    let placement = shards
        .iter_mut()
        .find_map(|shard| shard.placement_error.take())
        .map_or(Ok(()), |error| Err((*error).into()));
    if shards.len() < 2 {
        // Each view already certified its own rows.
        return placement;
    }

    let mut paths =
        merged_paths(shards.iter().map(|shard| shard.view.rows())).map(GatPathRef::as_str);
    let order = super::validate_sorted_paths(paths.by_ref()).map_err(LockError::from);
    match order {
        Err(LockError::Domain(LockDomainError::DuplicatePath { path, .. })) => {
            return Err(LockDomainError::PathInMultipleShards { path }.into());
        }
        Err(LockError::Domain(LockDomainError::DirectoryPrefixConflict {
            ref descendant, ..
        })) => {
            // Resume at the first conflict. Its descendant may itself
            // be duplicated by the very next row.
            let mut previous = descendant.as_str();
            for path in paths {
                if previous == path {
                    return Err(LockDomainError::PathInMultipleShards {
                        path: path.to_owned(),
                    }
                    .into());
                }
                previous = path;
            }
        }
        _ => {}
    }
    placement.and(order)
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

/// No path lookup or ordered traversal is needed after certification.
pub(super) fn visit_oids(root: &Path, visit: impl FnMut(Oid)) -> Result<()> {
    // GC must fail if a discovered shard disappears. Retrying discovery
    // could turn a transient absence into a smaller keep set.
    let lock = read_files(&list_shard_files(root)?)?;
    lock.into_oids().for_each(visit);
    Ok(())
}

pub(crate) fn visit_lock_rows_validated(
    root: &Path,
    exact_path: Option<&str>,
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

/// The shape (and, if sharded, the fan-out depth) `<root>/gat.lock` is
/// actually written in, purely from disk and never from configuration.
/// `None` means nothing is tracked yet. Like [`list_shard_files`], a missing
/// live path fails closed on a pending reshape.
pub(crate) fn on_disk_shape(root: &Path) -> Result<Option<OnDiskShape>> {
    let live_path = root.join("gat.lock");
    if let Some(shape) = on_disk_shape_at(&live_path)? {
        return Ok(Some(shape));
    }
    reshape::fail_if_pending_reshape(root)?;
    on_disk_shape_at(&live_path)
}

/// [`on_disk_shape`] of an arbitrary lock path (the live path, a staged
/// reshape destination, or a recovery candidate) without the pending-reshape
/// check. An empty shard directory reports `None`, like a missing path.
pub(crate) fn on_disk_shape_at(path: &Path) -> Result<Option<OnDiskShape>> {
    match no_follow_leaf_kind(path)? {
        None => return Ok(None),
        Some(LeafKind::File) => return Ok(Some(OnDiskShape::Flat)),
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
            LockShardLevels::new(depth)
                .map(OnDiskShape::Sharded)
                .map_err(|err| corrupt_shard(path, err))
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
    shape: Option<OnDiskShape>,
}

impl LockWriteGuard {
    /// `true` when the sparse, touched-shard-scoped publication pipeline
    /// applies (a matching on-disk shape, or -- for
    /// `LockStore::acquire_current_or_target_shape` -- nothing tracked
    /// yet, including the flat shape). `false` means the caller must fall
    /// back to the full-`Lock` rewrite (which also performs any pending
    /// reshape as a side effect).
    #[must_use]
    pub const fn can_publish_incrementally(&self) -> bool {
        self.shape.is_some()
    }

    /// `true` when the sparse pipeline applies *and* the resolved shape is
    /// specifically the flat, single-`gat.lock`-file shape (as opposed to
    /// a genuinely sharded `gat.lock/` tree) -- used only where a caller's
    /// publication strategy itself differs between flat and sharded.
    pub(crate) const fn is_flat(&self) -> bool {
        matches!(self.shape, Some(OnDiskShape::Flat))
    }

    /// The resolved shape's `shard_levels`, or `None` when
    /// [`Self::can_publish_incrementally`] is `false`. Lets a caller
    /// destructure the incremental-vs-full-rewrite decision in one step
    /// (`let Some(levels) = shape_lock.shard_levels() else { /* full
    /// rewrite */ }`) instead of checking a separate boolean before
    /// unwrapping.
    pub(crate) fn shard_levels(&self) -> Option<LockShardLevels> {
        self.shape.map(OnDiskShape::shard_levels)
    }
}

/// Acquire the repository lock and observe the live shape under it, so no
/// concurrent reshape can invalidate the observation before publication.
/// The sparse pipeline applies only when the live shape already matches
/// `target`; a mismatch (or nothing tracked yet) selects the complete
/// rewrite, which also reshapes.
pub(crate) fn acquire_matching_shape(
    layout: &crate::RepositoryLayout,
    target: LockShardLevels,
) -> Result<LockWriteGuard> {
    let guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    let shape = on_disk_shape(layout.root_path())?.filter(|shape| shape.shard_levels() == target);
    Ok(LockWriteGuard {
        _guard: guard,
        shape,
    })
}

/// As [`acquire_matching_shape`], but nothing tracked yet also selects the
/// sparse pipeline, in the shape `target` calls for: there is no existing
/// representation to conflict with.
pub(crate) fn acquire_current_or_target_shape(
    layout: &crate::RepositoryLayout,
    target: LockShardLevels,
) -> Result<LockWriteGuard> {
    let guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    let shape = match on_disk_shape(layout.root_path())? {
        Some(shape) => (shape.shard_levels() == target).then_some(shape),
        None => Some(OnDiskShape::for_levels(target)),
    };
    Ok(LockWriteGuard {
        _guard: guard,
        shape,
    })
}

/// Load a lock-format file or shard tree from `path`, validating it against
/// the concrete on-disk `shape` the caller already expects there. Shared by
/// transactional reshape recovery/inspection code that needs the same parse
/// and cross-shard invariant checks [`load`] applies, but against a
/// transaction-scoped path rather than the live `<root>/gat.lock` location.
pub(super) fn read_shape_at(path: &Path, shape: OnDiskShape) -> Result<ValidatedLock> {
    match shape {
        OnDiskShape::Flat => read_files(&[ShardFile::flat(path)]),
        OnDiskShape::Sharded(_) => read_files(&discover_shard_files(path)?),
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

/// Render canonical digest-first rows in decoded-path order.
/// Already-ordered entries are borrowed directly; unordered inputs sort a
/// vector of references without cloning paths. Callers establish uniqueness
/// and file/directory-prefix invariants before rendering.
fn render_entries(entries: &[Entry]) -> String {
    let mut out = String::new();
    render_entries_into(entries, &mut out);
    out
}

fn render_entries_into(entries: &[Entry], out: &mut String) {
    render_ordered_entries(OrderedEntries::new(entries).rows(), out);
}

/// Reuse ordinary worker/job buffers, but release an oversized allocation before
/// the next shard.
fn render_ordered_entries<'a>(entries: impl Iterator<Item = &'a Entry>, out: &mut String) {
    #[cfg(any(test, feature = "test-support"))]
    super::test_support::record_render_entries_call();
    if out.capacity() > 1024 * 1024 {
        *out = String::new();
    } else {
        out.clear();
    }
    out.push_str(super::VERSION);
    out.push('\n');
    for entry in entries {
        gat_core::lock::encoding::append_row(out, entry);
    }
}

pub(super) fn load(root: &Path) -> Result<Lock> {
    read(root).map(ValidatedLock::into_lock)
}

pub(super) fn read(root: &Path) -> Result<ValidatedLock> {
    read_with_levels(root).map(|(_, lock)| lock)
}

/// Report the depth of the same files that supplied the rows. No files
/// means no physical depth, even though the logical lock is empty.
pub(super) fn read_with_levels(root: &Path) -> Result<(Option<LockShardLevels>, ValidatedLock)> {
    let read_once = || {
        let files = list_shard_files(root)?;
        // Discovery has already rejected mixed depths.
        let levels = files.first().map(|file| file.shard_id.levels());
        read_files(&files)
            .map_err(preserve_missing_shard_error)
            .map(|lock| (levels, lock))
    };
    // A reshape can move a file after discovery. Retry the whole observation.
    match read_once() {
        Err(err) if err.is_not_found_race() => read_once(),
        result => result,
    }
}

/// Publishes `lock` at `<root>/gat.lock` in the shape `shard_levels` calls
/// for and returns the evidence of every shard file it published.
///
/// The shape is either a flat file sorted by path or a `gat.lock/` tree of
/// fan-out files keyed by the leading bytes of `blake3(path)`. Every shard
/// file is rewritten and any other representation is removed. Each file is
/// published atomically, but switching shape is not crash-safe on its own;
/// [`reshape_transactional`] provides that.
fn save_with_publication<'lock>(
    lock: OrderedEntries<'lock>,
    root: &Path,
    shard_levels: LockShardLevels,
) -> Result<FullLockEvidence<'lock>> {
    let path = root.join("gat.lock");
    let shards = if shard_levels.is_flat() {
        remove_other_representation(&path, LeafKind::File)?;
        vec![save_file_atomic_with_publication(lock, &path)?]
    } else {
        save_sharded_with_publication(lock, &path, shard_levels, false)?
    };
    Ok(FullLockEvidence { shards })
}

/// Publish `lock` in the existing on-disk `shape`. In a sharded tree, only
/// shard files whose bytes change are rewritten. Returns the evidence of
/// every shard file it published or confirmed unchanged.
pub(crate) fn save_for_shape_with_publication<'lock>(
    lock: OrderedEntries<'lock>,
    root: &Path,
    shape: OnDiskShape,
) -> Result<FullLockEvidence<'lock>> {
    let path = root.join("gat.lock");
    let shards = match shape {
        OnDiskShape::Flat => vec![save_file_atomic_with_publication(lock, &path)?],
        OnDiskShape::Sharded(levels) => {
            if lock.rows().next().is_none() {
                reshape::cleanup_completed_reshape(root)?;
            }
            save_sharded_with_publication(lock, &path, levels, true)?
        }
    };
    Ok(FullLockEvidence { shards })
}

/// Coherent observation deliberately abstracts failed stat calls. Recover a
/// genuine disappearance on this cold path so `load` can retain its existing
/// one-time live-shape retry after a concurrent reshape. Other coherence and
/// non-regular-file failures must remain failures, not missing-file shortcuts.
fn preserve_missing_shard_error(error: LockError) -> LockError {
    if let LockError::FileState(
        crate::file_state::FileStateError::NotRegularFile { path }
        | crate::file_state::FileStateError::Observed { path },
    ) = &error
        && let Err(source) = std::fs::symlink_metadata(path)
        && source.kind() == std::io::ErrorKind::NotFound
    {
        return LockError::io("reading", path, source);
    }
    error
}

/// Publish `lock` as a `gat.lock/` tree at `shard_levels`, in parallel, then
/// remove every shard file outside the new target set (stale depths and
/// emptied shards). Every shard file is written; no identity or stat proof
/// is computed.
fn save_sharded(
    lock: &OrderedEntries<'_>,
    path: &Path,
    shard_levels: LockShardLevels,
) -> Result<()> {
    publish_shard_buckets(lock, path, shard_levels, |file, _, entries, rendered| {
        publish_ordered_shard(
            file,
            entries.iter().copied(),
            rendered,
            ShardWrite::Unproven,
        )
        .map(|_| ())
    })?;
    Ok(())
}

fn publish_shard_buckets<'lock, T: Send>(
    lock: &OrderedEntries<'lock>,
    path: &Path,
    shard_levels: LockShardLevels,
    publish: impl Fn(&Path, LockShardId, Vec<&'lock Entry>, &mut String) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let (buckets, kept) = prepare_sharded_buckets(lock, path, shard_levels)?;
    let published = buckets
        .into_par_iter()
        .map_init(String::new, |rendered, (shard_id, file_path, entries)| {
            publish(&file_path, shard_id, entries, rendered)
        })
        .collect::<Result<Vec<_>>>()?;
    shard::remove_stale(path, &kept)?;
    Ok(published)
}

/// How a complete publication writes one shard file.
#[derive(Clone, Copy)]
enum ShardWrite {
    /// Unconditionally replace the file without minting evidence.
    Unproven,
    /// Mint evidence for `shard_id`. With `incremental`, a file already
    /// holding the rendered bytes is confirmed rather than rewritten.
    Evidence {
        shard_id: LockShardId,
        incremental: bool,
    },
}

fn publish_ordered_shard<'rows>(
    path: &Path,
    entries: impl Iterator<Item = &'rows Entry> + Clone,
    rendered: &mut String,
    write: ShardWrite,
) -> Result<Option<ShardEvidence>> {
    let (shard_id, incremental) = match write {
        ShardWrite::Unproven => (None, false),
        ShardWrite::Evidence {
            shard_id,
            incremental,
        } => (Some(shard_id), incremental),
    };
    if !incremental && large_shard(entries.clone()) {
        return stream_ordered_shard(path, entries, shard_id);
    }

    render_ordered_entries(entries, rendered);
    let Some(shard_id) = shard_id else {
        crate::atomic::write_atomic(path, rendered)?;
        return Ok(None);
    };
    let identity = super::identity::hash_shard_bytes(rendered.as_bytes());
    let policy = if incremental {
        ShardPublishPolicy::SkipIfUnchanged { prior: None }
    } else {
        ShardPublishPolicy::AlwaysWrite
    };
    publish_rendered_shard(path, shard_id, rendered, identity, policy).map(Some)
}

/// Only unconditional replacement may stream before content identity is known.
/// Incremental publication retains resident comparison and its no-write path.
fn large_shard<'rows>(entries: impl Iterator<Item = &'rows Entry>) -> bool {
    let mut bytes = 0usize;
    for entry in entries {
        bytes = bytes
            .saturating_add(entry.path.as_str().len())
            .saturating_add(66);
        if bytes >= 1024 * 1024 {
            return true;
        }
    }
    false
}

fn stream_ordered_shard<'rows>(
    path: &Path,
    entries: impl Iterator<Item = &'rows Entry>,
    shard_id: Option<LockShardId>,
) -> Result<Option<ShardEvidence>> {
    let mut stream = LockStream::new(path, shard_id)?;
    for entry in entries {
        stream.write(entry.as_borrowed())?;
    }
    let (tmp, identified) = stream.finish()?;
    persist_streamed(tmp, path, identified)
}

/// Bytes buffered between a streamed lock document and its temp file.
const STREAM_BUFFER_BYTES: usize = 256 * 1024;

/// An unpublished lock document. Dropping it discards the temporary file,
/// including when a borrowed row source fails partway through publication.
struct LockStream<'path> {
    path: &'path Path,
    out: std::io::BufWriter<HashingWriter<tempfile::NamedTempFile>>,
}

impl<'path> LockStream<'path> {
    fn new(path: &'path Path, shard_id: Option<LockShardId>) -> Result<Self> {
        let sink = HashingWriter {
            writer: crate::atomic::create_atomic_tmp(path)?,
            shard: shard_id.map(|id| (id, blake3::Hasher::new())),
        };
        let mut out = std::io::BufWriter::with_capacity(STREAM_BUFFER_BYTES, sink);
        gat_core::lock::encoding::write_header(&mut out).map_err(stream_write_failed(path))?;
        Ok(Self { path, out })
    }

    fn write(&mut self, entry: EntryRef<'_>) -> Result<()> {
        gat_core::lock::encoding::write_row(&mut self.out, entry)
            .map_err(stream_write_failed(self.path))
    }

    fn finish(
        self,
    ) -> Result<(
        tempfile::NamedTempFile,
        Option<(LockShardId, super::ShardContentIdentity)>,
    )> {
        let Self { path, out } = self;
        // Flush the buffer before hashing the last block and syncing its file.
        let HashingWriter { writer: tmp, shard } = out
            .into_inner()
            .map_err(|error| stream_write_failed(path)(error.into_error()))?;
        crate::atomic::sync_atomic_tmp(&tmp, path)?;
        let identified = shard.map(|(shard_id, hasher)| {
            (
                shard_id,
                super::ShardContentIdentity::from_bytes(*hasher.finalize().as_bytes()),
            )
        });
        Ok((tmp, identified))
    }
}

fn stream_write_failed(path: &Path) -> impl Fn(std::io::Error) -> LockError + '_ {
    move |source| {
        crate::atomic::AtomicError::WriteFailed {
            path: path.to_path_buf(),
            source,
        }
        .into()
    }
}

/// Publish a synced temp file, minting evidence only when its identity was
/// computed.
fn persist_streamed(
    tmp: tempfile::NamedTempFile,
    path: &Path,
    identified: Option<(LockShardId, super::ShardContentIdentity)>,
) -> Result<Option<ShardEvidence>> {
    let Some((shard_id, identity)) = identified else {
        crate::atomic::persist_finalized(tmp, path)?;
        return Ok(None);
    };
    let published = crate::atomic::persist_finalized_with_proof(tmp, path)?;
    Ok(Some(ShardEvidence {
        shard_id,
        identity,
        proof: published.proof,
    }))
}

/// Prepare the shard directory and group entries by shard in path order.
/// Every fan-out directory the buckets publish into is confirmed (or
/// created) without following links before any shard file changes.
/// Return the buckets and the relative paths to keep after publication.
fn prepare_sharded_buckets<'a>(
    lock: &OrderedEntries<'a>,
    path: &Path,
    shard_levels: LockShardLevels,
) -> Result<ShardBuckets<'a>> {
    remove_other_representation(path, LeafKind::Directory)?;
    let mut fan_out = shard::FanOut::open(path)?;

    let mut buckets: std::collections::BTreeMap<LockShardId, Vec<&Entry>> =
        std::collections::BTreeMap::new();
    // Bucketing preserves the already validated path order within every shard.
    for entry in lock.rows() {
        buckets
            .entry(LockShardId::for_path(&entry.path, shard_levels))
            .or_default()
            .push(entry);
    }
    let mut kept = HashSet::with_capacity(buckets.len());
    let mut targets = Vec::with_capacity(buckets.len());
    for (shard_id, entries) in buckets {
        let rel = relative_shard_path(&shard_id)
            .expect("sharded bucket keys are never the flat sentinel");
        targets.push((shard_id, fan_out.create_parents(&rel)?, entries));
        kept.insert(rel);
    }
    Ok((targets, kept))
}

/// Publish each shard and retain its identity, proof and ordered rows.
fn save_sharded_with_publication<'lock>(
    lock: OrderedEntries<'lock>,
    path: &Path,
    shard_levels: LockShardLevels,
    incremental: bool,
) -> Result<Vec<FullShardEvidence<'lock>>> {
    publish_shard_buckets(
        &lock,
        path,
        shard_levels,
        |file, shard_id, entries, rendered| {
            let evidence = publish_ordered_shard(
                file,
                entries.iter().copied(),
                rendered,
                ShardWrite::Evidence {
                    shard_id,
                    incremental,
                },
            )?
            .expect("evidence requested");
            Ok(FullShardEvidence {
                evidence,
                entries: EvidenceRows::Shard(entries),
            })
        },
    )
}

/// Read a self-contained document. A missing file represents the empty lock.
pub(super) fn load_file(path: &Path) -> Result<Lock> {
    let Some(text) = read_file_if_present(path)? else {
        return Ok(Lock::default());
    };
    Lock::parse(&text).map_err(|err| corrupt_shard(path, LockError::from(err)))
}

/// Read one arbitrary lock document without parsing it. Missing files are
/// represented explicitly so protocol layers can apply their own semantics
/// without a separate existence probe.
pub(super) fn read_file_if_present(path: &Path) -> Result<Option<String>> {
    #[cfg(any(test, feature = "test-support"))]
    super::identity::race_test_hooks::fire_before_read(path);
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(LockError::io("reading", path, source)),
    }
}

/// Write an arbitrary lock-format file atomically (write to a
/// collision-safe sibling temp file, then rename into place), so a
/// process interrupted mid-write never leaves a truncated/corrupt file
/// at `path`, and concurrent writers to the same path never clobber
/// each other's temp file. Used for self-contained lock documents such as
/// the merge driver's output and reshape staging.
///
/// Paths are validated by `GatPath` and escaped by the shared control-escape writer.
///
/// The caller receives no proof, so publication skips hashing the encoded
/// bytes and collecting a stat proof.
pub(super) fn save_file_atomic(ordered: &OrderedEntries<'_>, path: &Path) -> Result<()> {
    publish_ordered_shard(
        path,
        ordered.rows(),
        &mut String::new(),
        ShardWrite::Unproven,
    )
    .map(drop)
}

/// The complete logical lock has already passed validation. Keep the ordering
/// used for publication as borrowed evidence for the desired-state mirror.
fn save_file_atomic_with_publication<'lock>(
    ordered: OrderedEntries<'lock>,
    path: &Path,
) -> Result<FullShardEvidence<'lock>> {
    let evidence = publish_ordered_shard(
        path,
        ordered.rows(),
        &mut String::new(),
        ShardWrite::Evidence {
            shard_id: LockShardId::flat(),
            incremental: false,
        },
    )?;
    Ok(FullShardEvidence {
        evidence: evidence.expect("evidence requested"),
        entries: EvidenceRows::Flat(ordered),
    })
}

/// Rewrite only the touched shard files of an already-sharded `gat.lock/`
/// tree; untouched shard files are neither read nor written.
///
/// `rows_by_shard` holds the complete post-mutation rows of each touched
/// shard that still has rows; a touched shard without rows is deleted and
/// its emptied parent directories pruned. A shard whose rendered bytes are
/// unchanged is not rewritten, and `priors` (the caller's recorded identity
/// and proof per shard) lets that check succeed from one stat. Returns the
/// evidence of the published shards and the ids of the removed ones.
pub fn save_sparse_shards(
    layout: &crate::RepositoryLayout,
    touched_shard_ids: &BTreeSet<LockShardId>,
    rows_by_shard: &BTreeMap<LockShardId, Vec<Entry>>,
    priors: &BTreeMap<LockShardId, (super::ShardContentIdentity, crate::file_state::StatProof)>,
) -> Result<SparseShardPublish> {
    let root = layout.root_path();
    let _guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    let base = root.join("gat.lock");
    // Confirm every touched shard's fan-out directories before changing any
    // shard file, so a symlinked component fails with the tree unchanged.
    let mut fan_out = shard::FanOut::open(&base)?;
    let mut removed = Vec::new();
    let mut doomed = Vec::new();
    let mut non_empty = Vec::new();
    for shard_id in touched_shard_ids {
        let rel = relative_shard_path(shard_id).ok_or_else(|| {
            corrupt_shard(
                Path::new(&shard_id.to_canonical_string()),
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "the flat shard id in a sharded publication",
                ),
            )
        })?;
        match rows_by_shard.get(shard_id) {
            Some(entries) if !entries.is_empty() => {
                non_empty.push((*shard_id, fan_out.create_parents(&rel)?));
            }
            _ => {
                doomed.extend(fan_out.existing_parents(&rel)?);
                removed.push(*shard_id);
            }
        }
    }
    // Even a move can remove the last shard before its replacement lands.
    // Retire completed records while the live lock still proves completion.
    if !doomed.is_empty() {
        reshape::cleanup_completed_reshape(root)?;
    }
    for file in &doomed {
        shard::remove_file(file)?;
    }
    let published: Vec<Result<ShardEvidence>> = non_empty
        .par_iter()
        .map_init(
            String::new,
            |rendered, (shard_id, file_path)| -> Result<ShardEvidence> {
                let entries = rows_by_shard
                    .get(shard_id)
                    .expect("non-empty shard ids always have rows");
                render_entries_into(entries, rendered);
                let identity = super::identity::hash_shard_bytes(rendered.as_bytes());
                publish_rendered_shard(
                    file_path,
                    *shard_id,
                    rendered,
                    identity,
                    ShardPublishPolicy::SkipIfUnchanged {
                        prior: priors.get(shard_id).copied(),
                    },
                )
            },
        )
        .collect();
    let published = published.into_iter().collect::<Result<_>>()?;
    // Pruned only after publication, so a directory a removed shard
    // emptied but a published shard needs is never removed and recreated.
    for file in &doomed {
        fan_out.prune_empty_parents(file)?;
    }
    Ok(SparseShardPublish { published, removed })
}

/// Remove an emptied lock in either shape, without following links.
fn remove_empty_lock(root: &Path) -> Result<()> {
    reshape::cleanup_completed_reshape(root)?;
    let path = root.join("gat.lock");
    match no_follow_leaf_kind(&path)? {
        Some(kind) => remove_leaf(&path, kind),
        None => Ok(()),
    }
}

/// The flat counterpart of [`save_sparse_shards`]: publish `<root>/gat.lock`
/// as a single file directly from the complete flat row set, without
/// building a [`Lock`], replacing a stale shard directory. The write is
/// skipped when the rendered bytes already match the file; `prior`, the
/// caller's recorded identity and proof for the flat shard, lets that check
/// succeed from one stat.
///
/// An empty `entries` removes the lock and returns `None`.
pub fn publish_flat_shard(
    layout: &crate::RepositoryLayout,
    entries: &[Entry],
    prior: Option<(super::ShardContentIdentity, crate::file_state::StatProof)>,
) -> Result<Option<ShardEvidence>> {
    let root = layout.root_path();
    let _guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    if entries.is_empty() {
        remove_empty_lock(root)?;
        return Ok(None);
    }
    let path = root.join("gat.lock");
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_flat_shard_publish(entries.len());
    let rendered = render_entries(entries);
    let identity = super::identity::hash_shard_bytes(rendered.as_bytes());
    remove_other_representation(&path, LeafKind::File)?;
    Ok(Some(publish_rendered_shard(
        &path,
        LockShardId::flat(),
        &rendered,
        identity,
        ShardPublishPolicy::SkipIfUnchanged { prior },
    )?))
}

/// Write rows borrowed from the ordered desired cursor while each one is
/// live. The first row opens the stream so an empty result needs no scratch
/// file. A failing source leaves the existing lock in place.
///
/// Always writes: detecting unchanged content would require retaining the
/// previous complete content, which is what streaming avoids.
pub fn publish_flat_shard_streaming(
    layout: &crate::RepositoryLayout,
    visit_rows: impl FnOnce(&mut dyn FnMut(EntryRef<'_>) -> Result<()>) -> Result<()>,
) -> Result<Option<ShardEvidence>> {
    let root = layout.root_path();
    let _guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    let path = root.join("gat.lock");
    #[cfg(any(test, feature = "test-support"))]
    let mut row_count = 0usize;
    let mut stream = None;
    visit_rows(&mut |entry| {
        let out = match &mut stream {
            Some(out) => out,
            None => stream.insert(LockStream::new(&path, Some(LockShardId::flat()))?),
        };
        #[cfg(any(test, feature = "test-support"))]
        {
            row_count += 1;
            test_support::observe_max_retained_flat_publish_rows(1);
        }
        out.write(entry)
    })?;
    let Some(stream) = stream else {
        remove_empty_lock(root)?;
        return Ok(None);
    };
    let (tmp, identified) = stream.finish()?;
    remove_other_representation(&path, LeafKind::File)?;
    let published = persist_streamed(tmp, &path, identified)?;
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_flat_shard_publish(row_count);
    Ok(published)
}

/// Sits below the output buffer so BLAKE3 receives the same large blocks as
/// the file. Only bytes accepted by the destination contribute to its identity.
struct HashingWriter<W> {
    writer: W,
    shard: Option<(LockShardId, blake3::Hasher)>,
}

impl<W: std::io::Write> std::io::Write for HashingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.writer.write(bytes)?;
        if let Some((_, hasher)) = &mut self.shard {
            hasher.update(&bytes[..written]);
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

/// Test-only deterministic race injection for [`existing_content_proof`]'s
/// tier-2 coherent read. Tests can prove a shard mutation landing between
/// the tier-2 comparison read's pre/post stats fails that publish
/// closed, and so tests can count exactly how many times this read runs
/// per publish call without depending on a real, inherently flaky
/// thread-timing race.
#[cfg(test)]
pub mod race_test_hooks {
    use std::path::Path;
    use std::sync::Mutex;

    type Hook = Box<dyn FnMut(&Path) + Send>;

    // Process-wide (not thread-local): `existing_content_proof` may run on
    // any Rayon worker thread during a sharded save, not necessarily the
    // test's own thread.
    static BEFORE_READ: Mutex<Option<Hook>> = Mutex::new(None);

    /// Serializes every test that installs a hook here against every
    /// other one, since [`BEFORE_READ`] is a single process-wide slot:
    /// without this, two tests running concurrently (cargo test's
    /// default multi-threaded runner) could overwrite each other's hook
    /// mid-measurement. Acquire this (a guard is recommended, e.g.
    /// `RaceHookGuard`) for the entire install-measure-clear window.
    pub static GATE: Mutex<()> = Mutex::new(());

    /// Install a hook that runs immediately before the tier-2 comparison
    /// read. Tests must pair this with [`clear`] (a guard is recommended)
    /// so the hook never leaks into an unrelated test running later in
    /// the same process. Because this hook is process-wide, callers must
    /// filter on the exact path they expect inside their closure.
    pub fn set(hook: impl FnMut(&Path) + Send + 'static) {
        *BEFORE_READ.lock().unwrap() = Some(Box::new(hook));
    }

    /// Remove any installed hook.
    pub fn clear() {
        *BEFORE_READ.lock().unwrap() = None;
    }

    pub fn fire_before_read(path: &Path) {
        if let Some(hook) = BEFORE_READ.lock().unwrap().as_mut() {
            hook(path);
        }
    }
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

    /// Record that `super::publish_flat_shard_streaming` is currently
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

    /// How many times `super::publish_flat_shard` actually rendered and
    /// (potentially) rewrote `<root>/gat.lock` since the last reset. A
    /// bounded first/recovery mount replay must publish the flat file at
    /// most a small constant number of times regardless of how many
    /// staged row windows were replayed -- not once per window.
    pub fn flat_shard_publish_calls() -> usize {
        FLAT_SHARD_PUBLISH_CALLS.with(Cell::get)
    }

    /// The sum of `entries.len()` across every `super::publish_flat_shard`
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
