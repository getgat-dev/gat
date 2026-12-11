//! Flat/sharded on-disk persistence for `gat.lock`: shape detection,
//! full and incremental writes, atomic file publication, and the
//! `gat.lock/` shard-directory layout. The semantic model (`Entry`,
//! `Lock`, parsing/display, path scope matching) lives in
//! `gat_core::lock`; this module only knows how those values are
//! read from and written to disk.

use super::{
    Entry, Lock, LockDomainError, LockError, LockShardId, LockShardLevels, OnDiskKind,
    PersistenceError,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::path::{Path, PathBuf};

pub use super::Result;

mod reshape;
mod shard;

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

/// [`crate::file_state::coherent_observation`] of a text read, keeping both
/// the read's and the coherence check's failures typed as [`LockError`].
fn coherent_read_to_string(
    path: &Path,
    op: impl FnOnce() -> Result<String>,
) -> Result<crate::file_state::CoherentObservation<String>> {
    crate::file_state::coherent_observation(path, |_| op())
}

/// Shard rows grouped by shard id with each shard's file path (its fan-out
/// directories already confirmed), plus the shard-relative paths that must
/// exist after publication.
type ShardBuckets<'a> = (
    Vec<(LockShardId, PathBuf, Vec<&'a Entry>)>,
    std::collections::HashSet<std::path::PathBuf>,
);

/// A reshape proven necessary by an unlocked shape observation and confirmed
/// while holding the repository-wide lock. Applying it retains that lock in
/// the returned capability so a caller can coherently observe the newly
/// published lock before allowing another writer to proceed.
#[must_use = "a prepared lock reshape must be applied or dropped explicitly"]
pub struct PendingLockReshape {
    root: std::path::PathBuf,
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
        reshape_transactional(&self.root, &lock, self.target)?;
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

/// Publish the complete logical lock at `target`. When the shape changes,
/// the reshape transaction publishes the final bytes itself.
pub(crate) fn publish_complete(
    layout: &crate::RepositoryLayout,
    lock: &Lock,
    target: LockShardLevels,
) -> Result<()> {
    let root = layout.root_path();
    let _guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    match on_disk_shape(root)? {
        Some(shape) if shape.shard_levels() != target => reshape_transactional(root, lock, target),
        Some(shape) => save_for_shape(lock, root, shape),
        None => save(lock, root, target),
    }
}

/// Evidence-returning sibling of [`publish_complete`]. After a reshape, the
/// evidence is observed from the bytes the transaction already published.
pub(crate) fn publish_complete_with_evidence<'lock>(
    layout: &crate::RepositoryLayout,
    lock: &'lock Lock,
    target: LockShardLevels,
) -> Result<FullLockEvidence<'lock>> {
    let root = layout.root_path();
    let _guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    match on_disk_shape(root)? {
        Some(shape) if shape.shard_levels() != target => {
            reshape_transactional(root, lock, target)?;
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

enum EvidenceRows<'lock> {
    Flat(&'lock [Entry]),
    Sorted(Vec<&'lock Entry>),
    Validated(gat_core::lock::validated::ValidatedLockFile<'static>),
}

impl FullShardEvidence<'_> {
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

    /// Borrow the certified rows represented by the publication or observation.
    pub(crate) fn rows(&self) -> impl Iterator<Item = (&str, gat_core::oid::Oid)> {
        let (flat, sorted, validated) = match &self.entries {
            EvidenceRows::Flat(entries) => (*entries, &[][..], None),
            EvidenceRows::Sorted(entries) => (&[][..], entries.as_slice(), None),
            EvidenceRows::Validated(view) => (&[][..], &[][..], Some(view)),
        };
        flat.iter()
            .chain(sorted.iter().copied())
            .map(|entry| (entry.path.as_str(), entry.oid))
            .chain(
                validated
                    .into_iter()
                    .flat_map(gat_core::lock::validated::ValidatedLockFile::rows)
                    .map(|(path, oid)| (path.as_str(), oid)),
            )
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

/// Proof-agnostic [`publish_rendered_shard`] without a prior: publish
/// `rendered` at `path`, unless `!always_write` and the leaf already holds
/// exactly those bytes. Never hashes the content or stats the written file
/// for a proof the caller would discard.
fn publish_rendered_shard_content(path: &Path, rendered: &str, always_write: bool) -> Result<()> {
    if always_write || existing_content_proof(path, rendered)?.is_none() {
        crate::atomic::write_atomic(path, rendered)?;
    }
    Ok(())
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
    let observation = coherent_read_to_string(path, || {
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
    /// passed to [`save`].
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
    pub(crate) full_path: std::path::PathBuf,
}

/// Enumerate every shard file currently backing `<root>/gat.lock`, sorted
/// by shard id. A flat `gat.lock` is the degenerate one-shard case; nothing
/// tracked yet is zero shards.
///
/// A missing live path may also be the crash window between a reshape's two
/// commit renames, so that slow path fails closed on a pending reshape (see
/// [`reshape::fail_if_pending_reshape`]) instead of reporting an empty lock.
/// An existing live path is always a complete representation and pays for
/// no transaction lookup.
pub(crate) fn list_shard_files(root: &Path) -> Result<Vec<ShardFile>> {
    let path = root.join("gat.lock");
    if let Some(files) = list_shard_files_at(&path)? {
        return Ok(files);
    }
    reshape::fail_if_pending_reshape(root)?;
    Ok(list_shard_files_at(&path)?.unwrap_or_default())
}

/// `None` means nothing exists at `path`.
fn list_shard_files_at(path: &Path) -> Result<Option<Vec<ShardFile>>> {
    Ok(match no_follow_leaf_kind(path)? {
        None => None,
        Some(LeafKind::File) => Some(vec![ShardFile {
            shard_id: LockShardId::flat(),
            full_path: path.to_path_buf(),
        }]),
        Some(LeafKind::Directory) => Some(discover_shard_files(path)?),
    })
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
    let files = list_shard_files(root)?;
    let mut shards = read_resident_shards(&files, true)?;
    certify_resident_shards(&mut shards)?;
    Ok(FullLockEvidence {
        shards: shards
            .into_iter()
            .map(|shard| FullShardEvidence {
                evidence: shard.evidence.expect("evidence requested"),
                entries: EvidenceRows::Validated(shard.view),
            })
            .collect(),
    })
}

/// Own coherent input until validation and consumption have both completed.
struct ResidentShard {
    view: gat_core::lock::validated::ValidatedLockFile<'static>,
    evidence: Option<ShardEvidence>,
    placement_error: Option<gat_core::lock::LockError>,
}

fn read_resident_shards(files: &[ShardFile], with_evidence: bool) -> Result<Vec<ResidentShard>> {
    // Collect results in shard order before reporting errors; parallel workers
    // must not make the selected diagnostic depend on scheduling.
    let results: Vec<_> = files
        .par_iter()
        .map(|file| {
            let observation = coherent_read_to_string(&file.full_path, || {
                #[cfg(any(test, feature = "test-support"))]
                super::identity::race_test_hooks::fire_before_read(&file.full_path);
                std::fs::read_to_string(&file.full_path)
                    .map_err(|source| LockError::io("reading", &file.full_path, source))
            })?;
            decode_resident_shard(file, observation, with_evidence)
        })
        .collect();
    let shards = results.into_iter().collect::<Result<Vec<_>>>()?;
    #[cfg(any(test, feature = "test-support"))]
    for _ in files {
        super::test_support::record_full_shard_text_read();
        if with_evidence {
            super::test_support::record_full_lock_evidence_shard_read();
        }
    }
    Ok(shards)
}

fn decode_resident_shard(
    file: &ShardFile,
    observation: crate::file_state::CoherentObservation<String>,
    with_evidence: bool,
) -> Result<ResidentShard> {
    let evidence = with_evidence.then(|| ShardEvidence {
        shard_id: file.shard_id,
        identity: super::identity::hash_shard_bytes(observation.value.as_bytes()),
        proof: observation.proof,
    });
    let view = gat_core::lock::validated::ValidatedLockFile::from_owned(observation.value)
        .map_err(|err| corrupt_shard(&file.full_path, LockError::from(err)))?;
    let placement_error = if file.shard_id.is_flat() {
        None
    } else {
        view.rows().find_map(|(path, _)| {
            check_shard_placement(file, file.shard_id.levels(), path.as_str()).err()
        })
    };
    Ok(ResidentShard {
        view,
        evidence,
        placement_error,
    })
}

/// Merge borrowed rows, retaining only one pending head per shard. This merge
/// can be repeated for emission without reading or decoding source bytes again.
fn resident_rows(
    shards: &[ResidentShard],
) -> impl Iterator<
    Item = (
        gat_core::lexical_path::GatPathRef<'_>,
        gat_core::oid::Oid,
        usize,
    ),
> {
    let mut cursors: Vec<_> = shards.iter().map(|shard| shard.view.rows()).collect();
    let mut heap = BinaryHeap::new();
    for (owner, cursor) in cursors.iter_mut().enumerate() {
        if let Some((path, oid)) = cursor.next() {
            heap.push(Reverse(MergeHead {
                path,
                shard_idx: owner,
                oid,
            }));
        }
    }
    std::iter::from_fn(move || {
        let mut head = heap.peek_mut()?;
        let path = head.0.path;
        let oid = head.0.oid;
        let owner = head.0.shard_idx;
        if let Some((next, oid)) = cursors[owner].next() {
            // Replace the minimum in place: one heap repair instead of pop+push.
            *head = Reverse(MergeHead {
                path: next,
                shard_idx: owner,
                oid,
            });
        } else {
            std::collections::binary_heap::PeekMut::pop(head);
        }
        Some((path, oid, owner))
    })
}

fn certify_resident_shards(shards: &mut [ResidentShard]) -> Result<()> {
    if let [shard] = shards {
        // The view has already certified all single-file invariants.
        return shard
            .placement_error
            .take()
            .map_or(Ok(()), |error| Err(error.into()));
    }
    let mut previous: Option<&str> = None;
    let mut stack: Vec<&str> = Vec::new();
    let mut prefix_error = None;
    for (path, _, _) in resident_rows(shards) {
        let path = path.as_str();
        if let Some(previous) = previous {
            if previous == path {
                return Err(LockDomainError::PathInMultipleShards {
                    path: path.to_owned(),
                }
                .into());
            }
            let lcp = previous
                .bytes()
                .zip(path.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            while stack.last().is_some_and(|s| s.len() > lcp) {
                stack.pop();
            }
            if let Some(&ancestor) = stack.last()
                && path.as_bytes().get(ancestor.len()) == Some(&b'/')
                && prefix_error.is_none()
            {
                prefix_error = Some(LockDomainError::DirectoryPrefixConflict {
                    ancestor: ancestor.to_owned(),
                    descendant: path.to_owned(),
                });
            }
        }
        stack.push(path);
        previous = Some(path);
    }
    // Preserve duplicate > placement > directory-conflict precedence. Placement
    // was computed in the workers; only selecting a stored error is serial.
    for shard in shards {
        if let Some(error) = shard.placement_error.take() {
            return Err(error.into());
        }
    }
    if let Some(error) = prefix_error {
        return Err(error.into());
    }
    Ok(())
}

/// One shard's pending head row in the k-way merge below, ordered by
/// `path` first (then `shard_idx` as an arbitrary but deterministic
/// tiebreak) so a [`std::collections::BinaryHeap`] of these can select
/// the next row across every shard in `O(log shards)` instead of a
/// linear scan over every shard's head each time.
struct MergeHead<P> {
    path: P,
    oid: gat_core::oid::Oid,
    shard_idx: usize,
}

impl<P: AsRef<str>> PartialEq for MergeHead<P> {
    fn eq(&self, other: &Self) -> bool {
        self.path.as_ref() == other.path.as_ref() && self.shard_idx == other.shard_idx
    }
}
impl<P: AsRef<str>> Eq for MergeHead<P> {}
impl<P: AsRef<str>> PartialOrd for MergeHead<P> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl<P: AsRef<str>> Ord for MergeHead<P> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_merge_head_comparison();
        self.path
            .as_ref()
            .cmp(other.path.as_ref())
            .then_with(|| self.shard_idx.cmp(&other.shard_idx))
    }
}

fn check_shard_placement(
    shard: &ShardFile,
    levels: LockShardLevels,
    path: &str,
) -> gat_core::lock::Result<()> {
    // `path` comes straight from a validated row cursor/visitor, so hash the
    // borrowed canonical text without allocating a temporary `GatPath`.
    let expected_shard_id = gat_core::lock::validated::shard_id_for_path(path, levels);
    if expected_shard_id != shard.shard_id {
        return Err(LockDomainError::MisplacedShardRow {
            path: path.to_string(),
            actual: shard.shard_id.to_canonical_string(),
            expected: expected_shard_id.to_canonical_string(),
        }
        .into());
    }
    Ok(())
}

/// Certify all source bytes and cross-shard invariants before callbacks. Views remain in memory
/// until callbacks finish; this read path never creates temporary files. Memory
/// scales with source bytes, row descriptors, and decoded escape storage. Source
/// handles are closed after each worker's acquisition, before the global merge.
pub(crate) fn visit_lock_rows_validated(
    root: &Path,
    exact_path: Option<&str>,
    keep: impl Fn(&str) -> bool,
    mut visit: impl FnMut(&Entry) -> Result<()>,
) -> Result<()> {
    let shards = list_shard_files(root)?;
    let mut resident = read_resident_shards(&shards, false)?;
    certify_resident_shards(&mut resident)?;
    if let Some((path, oid)) =
        exact_path.and_then(|exact| resident.iter().find_map(|shard| shard.view.find(exact)))
    {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_selected_shard_parse();
        if keep(path.as_str()) {
            visit(&super::entry_from_validated_parts(path, oid))?;
        }
    } else {
        // An absent exact path may be a directory selection.
        for (path, oid, _) in resident_rows(&resident) {
            if keep(path.as_str()) {
                visit(&super::entry_from_validated_parts(path, oid))?;
            }
        }
    }
    Ok(())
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
pub(crate) fn load_shape_at(path: &Path, shape: OnDiskShape) -> Result<Lock> {
    match shape {
        OnDiskShape::Flat => load_file(path),
        OnDiskShape::Sharded(_) => load_sharded(path),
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
    if entries.is_sorted_by(|a, b| a.path <= b.path) {
        render_ordered_entries(entries.iter(), out);
    } else {
        let mut sorted: Vec<_> = entries.iter().collect();
        sorted.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        render_ordered_entries(sorted.into_iter(), out);
    }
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

/// Read and fully validate `<root>/gat.lock` in whatever shape is on disk;
/// an empty lock when nothing is tracked yet.
///
/// Dispatches on the live path's own kind rather than [`on_disk_shape`],
/// which would descend a shard branch only to infer a depth that
/// [`load_sharded`] does not need. Only a missing live path pays for the
/// pending-reshape check. A shard that vanishes mid-read (a concurrent
/// reshape replaced the tree) is retried once from the new live shape.
pub(super) fn load(root: &Path) -> Result<Lock> {
    let path = root.join("gat.lock");
    let load_kind = |kind| match kind {
        LeafKind::File => load_file(&path),
        LeafKind::Directory => load_sharded(&path),
    };
    for attempt in 0..2 {
        let loaded = if let Some(kind) = no_follow_leaf_kind(&path)? {
            load_kind(kind)
        } else {
            // A concurrent reshape may complete and clean up its transaction
            // before the pending-reshape check runs, so the live path must be
            // observed again after that check.
            #[cfg(test)]
            if let Some(hook) = LOAD_MISSING_PATH_HOOK.with(|cell| cell.borrow_mut().take()) {
                hook();
            }
            reshape::fail_if_pending_reshape(root)?;
            match no_follow_leaf_kind(&path)? {
                Some(kind) => load_kind(kind),
                None => return Ok(Lock::default()),
            }
        };
        match loaded {
            Ok(lock) => return Ok(lock),
            Err(err) if attempt == 0 && err.is_not_found_race() => {}
            Err(err) => return Err(err),
        }
    }
    unreachable!("two-attempt retry loop must return or continue at most once")
}

/// Replace `<root>/gat.lock` with `lock` in the shape `shard_levels` calls
/// for, rewriting every shard file and removing any other representation:
/// a flat file sorted by path, or a `gat.lock/` tree of fan-out files keyed
/// by the leading bytes of `blake3(path)`. Each file is published
/// atomically. Not a crash-safe reshape on its own; see
/// [`reshape_transactional`].
pub(super) fn save(lock: &Lock, root: &Path, shard_levels: LockShardLevels) -> Result<()> {
    let path = root.join("gat.lock");
    if shard_levels.is_flat() {
        remove_other_representation(&path, LeafKind::File)?;
        save_file_atomic(lock, &path)
    } else {
        save_sharded(lock, &path, shard_levels, false)
    }
}

/// [`save`], returning the evidence of every shard file it published.
fn save_with_publication<'lock>(
    lock: &'lock Lock,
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
/// shard files whose bytes change are rewritten. Computes no identity or
/// stat proof.
pub(crate) fn save_for_shape(lock: &Lock, root: &Path, shape: OnDiskShape) -> Result<()> {
    let path = root.join("gat.lock");
    match shape {
        OnDiskShape::Flat => save_file_atomic(lock, &path),
        OnDiskShape::Sharded(levels) => save_sharded(lock, &path, levels, true),
    }
}

/// [`save_for_shape`], returning the evidence of every shard file it
/// published or confirmed unchanged.
pub(crate) fn save_for_shape_with_publication<'lock>(
    lock: &'lock Lock,
    root: &Path,
    shape: OnDiskShape,
) -> Result<FullLockEvidence<'lock>> {
    let path = root.join("gat.lock");
    let shards = match shape {
        OnDiskShape::Flat => vec![save_file_atomic_with_publication(lock, &path)?],
        OnDiskShape::Sharded(levels) => save_sharded_with_publication(lock, &path, levels, true)?,
    };
    Ok(FullLockEvidence { shards })
}

/// Read and validate every shard file under the shard directory `dir` (the
/// live tree or a staged reshape destination). Shards are read in parallel,
/// then certified as one lock: a path tracked by two shards, a directory
/// prefix conflict across shards, and a row stored in a shard other than
/// the one its path hashes to are all rejected.
fn load_sharded(dir: &Path) -> Result<Lock> {
    let files = discover_shard_files(dir)?;
    let mut shards = read_resident_shards(&files, false).map_err(preserve_missing_shard_error)?;
    certify_resident_shards(&mut shards)?;
    // Release each source/arena as its required owned output is materialized,
    // rather than retaining every source alongside the complete owned lock.
    let mut entries = Vec::new();
    for shard in shards {
        entries.extend(
            shard
                .view
                .rows()
                .map(|(path, oid)| super::entry_from_validated_parts(path, oid)),
        );
    }
    Ok(Lock { entries })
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
/// emptied shards). With `incremental`, a shard file is rewritten only when
/// its bytes change; otherwise every shard file is written. Computes no
/// identity or stat proof.
fn save_sharded(
    lock: &Lock,
    path: &Path,
    shard_levels: LockShardLevels,
    incremental: bool,
) -> Result<()> {
    publish_shard_buckets(lock, path, shard_levels, |file, _, entries, rendered| {
        publish_ordered_shard(file, entries.iter().copied(), rendered, incremental, None)
            .map(|_| ())
    })?;
    Ok(())
}

fn publish_shard_buckets<'lock, T: Send>(
    lock: &'lock Lock,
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

fn publish_ordered_shard<'rows>(
    path: &Path,
    entries: impl Iterator<Item = &'rows Entry> + Clone,
    rendered: &mut String,
    incremental: bool,
    shard_id: Option<LockShardId>,
) -> Result<Option<ShardEvidence>> {
    if !incremental && large_shard(entries.clone()) {
        return stream_ordered_shard(path, entries, shard_id);
    }

    render_ordered_entries(entries, rendered);
    if let Some(shard_id) = shard_id {
        let identity = super::identity::hash_shard_bytes(rendered.as_bytes());
        let policy = if incremental {
            ShardPublishPolicy::SkipIfUnchanged { prior: None }
        } else {
            ShardPublishPolicy::AlwaysWrite
        };
        publish_rendered_shard(path, shard_id, rendered, identity, policy).map(Some)
    } else {
        publish_rendered_shard_content(path, rendered, !incremental)?;
        Ok(None)
    }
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
    let (tmp, identified) = stream_lock_tmp(path, shard_id, |out| {
        for entry in entries {
            gat_core::lock::encoding::write_row(out, entry).map_err(stream_write_failed(path))?;
        }
        Ok(())
    })?;
    persist_streamed(tmp, path, identified)
}

/// Bytes buffered between a streamed lock document and its temp file.
const STREAM_BUFFER_BYTES: usize = 256 * 1024;

/// The buffered, optionally hashing writer [`stream_lock_tmp`] hands to the
/// row encoder.
type StreamOut<'sink, 'file> =
    std::io::BufWriter<&'sink mut HashingWriter<&'file mut std::fs::File>>;

/// Stream a lock document destined for `path` into a synced sibling temp
/// file: the header, then whatever rows `write_rows` encodes. With a
/// `shard_id`, BLAKE3 hashes the exact bytes the file accepted in the same
/// pass, so the published identity never needs a second read.
fn stream_lock_tmp(
    path: &Path,
    shard_id: Option<LockShardId>,
    write_rows: impl FnOnce(&mut StreamOut<'_, '_>) -> Result<()>,
) -> Result<(
    tempfile::NamedTempFile,
    Option<(LockShardId, super::ShardContentIdentity)>,
)> {
    use std::io::Write as _;

    let mut tmp = crate::atomic::create_atomic_tmp(path)?;
    let mut sink = HashingWriter {
        writer: tmp.as_file_mut(),
        hasher: shard_id.map(|_| blake3::Hasher::new()),
    };
    {
        let mut out = std::io::BufWriter::with_capacity(STREAM_BUFFER_BYTES, &mut sink);
        gat_core::lock::encoding::write_header(&mut out).map_err(stream_write_failed(path))?;
        write_rows(&mut out)?;
        out.flush().map_err(stream_write_failed(path))?;
    }
    let identified = shard_id.zip(sink.hasher).map(|(shard_id, hasher)| {
        (
            shard_id,
            super::ShardContentIdentity::from_bytes(*hasher.finalize().as_bytes()),
        )
    });
    crate::atomic::sync_atomic_tmp(&tmp, path)?;
    Ok((tmp, identified))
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

/// Publish a temp file from [`stream_lock_tmp`], minting evidence only when
/// its identity was computed.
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
    lock: &'a Lock,
    path: &Path,
    shard_levels: LockShardLevels,
) -> Result<ShardBuckets<'a>> {
    remove_other_representation(path, LeafKind::Directory)?;
    let mut fan_out = shard::FanOut::open(path)?;

    let mut buckets: std::collections::BTreeMap<LockShardId, Vec<&Entry>> =
        std::collections::BTreeMap::new();
    for entry in &lock.entries {
        buckets
            .entry(LockShardId::for_path(&entry.path, shard_levels))
            .or_default()
            .push(entry);
    }
    if !lock.entries.is_sorted_by(|a, b| a.path <= b.path) {
        for bucket in buckets.values_mut() {
            bucket.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        }
    }
    let mut kept = std::collections::HashSet::with_capacity(buckets.len());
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
    lock: &'lock Lock,
    path: &Path,
    shard_levels: LockShardLevels,
    incremental: bool,
) -> Result<Vec<FullShardEvidence<'lock>>> {
    publish_shard_buckets(
        lock,
        path,
        shard_levels,
        |file, shard_id, entries, rendered| {
            let evidence = publish_ordered_shard(
                file,
                entries.iter().copied(),
                rendered,
                incremental,
                Some(shard_id),
            )?
            .expect("evidence requested");
            Ok(FullShardEvidence {
                evidence,
                entries: EvidenceRows::Sorted(entries),
            })
        },
    )
}

/// Read an arbitrary lock-format file (used for `gat.lock` itself via
/// `load`). Empty lock if the file doesn't exist yet.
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
/// each other's temp file. Used for both `gat.lock` itself (via
/// [`save`]) and the materialized sync state, which must survive
/// interruption.
///
/// Paths are validated by `GatPath` and escaped by the shared control-escape writer.
///
/// The caller receives no proof, so publication skips hashing the encoded
/// bytes and collecting a stat proof.
pub(super) fn save_file_atomic(lock: &Lock, path: &Path) -> Result<()> {
    write_flat_lock(lock, path, None).map(|_| ())
}

/// Publish a flat file and retain the exact ordered rows as borrowed evidence.
fn save_file_atomic_with_publication<'lock>(
    lock: &'lock Lock,
    path: &Path,
) -> Result<FullShardEvidence<'lock>> {
    let (evidence, entries) = write_flat_lock(lock, path, Some(LockShardId::flat()))?;
    Ok(FullShardEvidence {
        evidence: evidence.expect("evidence requested"),
        entries,
    })
}

fn write_flat_lock<'lock>(
    lock: &'lock Lock,
    path: &Path,
    shard_id: Option<LockShardId>,
) -> Result<(Option<ShardEvidence>, EvidenceRows<'lock>)> {
    let mut rendered = String::new();
    if lock
        .entries
        .is_sorted_by(|left, right| left.path <= right.path)
    {
        let evidence =
            publish_ordered_shard(path, lock.entries.iter(), &mut rendered, false, shard_id)?;
        Ok((evidence, EvidenceRows::Flat(&lock.entries)))
    } else {
        let mut sorted: Vec<_> = lock.entries.iter().collect();
        sorted.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        let evidence =
            publish_ordered_shard(path, sorted.iter().copied(), &mut rendered, false, shard_id)?;
        Ok((evidence, EvidenceRows::Sorted(sorted)))
    }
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
fn remove_empty_lock(path: &Path) -> Result<()> {
    match no_follow_leaf_kind(path)? {
        Some(kind) => remove_leaf(path, kind),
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
    let path = root.join("gat.lock");
    if entries.is_empty() {
        remove_empty_lock(&path)?;
        return Ok(None);
    }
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

/// [`publish_flat_shard`] for rows pulled one at a time from `next_row` (in
/// ascending path order, `Ok(None)` at the end), so memory is bounded by the
/// largest row plus a fixed buffer rather than the row count. The identity
/// is hashed while streaming. A failing source leaves the existing lock in
/// place.
///
/// Always writes: detecting unchanged content would require retaining the
/// previous complete content, which is what streaming avoids.
pub fn publish_flat_shard_streaming(
    layout: &crate::RepositoryLayout,
    mut next_row: impl FnMut() -> Result<Option<Entry>>,
) -> Result<Option<ShardEvidence>> {
    let root = layout.root_path();
    let _guard = crate::atomic::RepoLock::acquire_repository(layout)?;
    let path = root.join("gat.lock");
    let Some(first) = next_row()? else {
        remove_empty_lock(&path)?;
        return Ok(None);
    };
    #[cfg(any(test, feature = "test-support"))]
    let mut row_count = 0usize;
    let (tmp, identified) = stream_lock_tmp(&path, Some(LockShardId::flat()), |out| {
        let mut row = Some(first);
        while let Some(entry) = row {
            gat_core::lock::encoding::write_row(out, &entry).map_err(stream_write_failed(&path))?;
            #[cfg(any(test, feature = "test-support"))]
            {
                row_count += 1;
                test_support::observe_max_retained_flat_publish_rows(1);
            }
            // Release the current owned path before the source materializes
            // another potentially large row.
            drop(entry);
            row = next_row()?;
        }
        Ok(())
    })?;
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
    hasher: Option<blake3::Hasher>,
}

impl<W: std::io::Write> std::io::Write for HashingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.writer.write(bytes)?;
        if let Some(hasher) = &mut self.hasher {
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
