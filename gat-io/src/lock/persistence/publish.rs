//! Writing lock files: complete and sparse publication of the live lock,
//! and self-contained documents such as merge results and reshape staging.
//!
//! Everything one publication changes is staged and synced outside the live
//! lock first, so readers, which take no lock, never see scratch files there
//! and a failed write leaves the lock as it was. The staged files are then
//! renamed into place, and only afterwards are emptied shards removed.
//!
//! A flat lock changes in one rename. The renames of several shards are not
//! atomic together: the state store puts the previous files back if one of
//! them fails, but a process killed between them leaves some shards new and
//! others old. A row moving between two rewritten shards can then be in
//! both of them or in neither.

use super::reshape::cleanup_completed_reshape;
use super::{
    EvidenceRows, FullShardEvidence, LeafKind, ShardEvidence, SparseShardPublish, corrupt_shard,
    create_private, no_follow_leaf_kind, read_shard_bytes, shard, sync_directory,
};
use crate::atomic::{AtomicError, FinalizedFile, RepoLock};
use crate::file_state::StatProof;
use crate::lock::{
    Entry, EntryRef, LockError, LockShardId, LockShardLevels, OnDiskKind, Result,
    ShardContentIdentity, VERSION, identity,
};
use gat_core::lock::EntryBuffer;
use gat_core::lock::validated::OrderedEntries;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

/// The directory staging files for the live lock, outside `gat.lock/` but where
/// publishing is a rename. The caller holds the repository lock.
struct Staging {
    dir: PathBuf,
}

impl Staging {
    fn open(root: &Path) -> Result<Self> {
        let private = root.join(".gat").join("lock-staging");
        clear_crashed_staging(&private)
            .map_err(|source| LockError::io("clearing", &private, source))?;
        let dir = create_private(root, &private)?.unwrap_or(private);
        Ok(Self { dir })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Staged files clean themselves up. Never remove other entries.
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// Only the reserved directory under `.gat` can be swept after a crash.
/// Leave unexpected entries intact and fail if they prevent its removal.
fn clear_crashed_staging(private: &Path) -> std::io::Result<()> {
    let Some(entries) = crate::local_directory::read_directory_if_present(private)? else {
        return Ok(());
    };
    let prefix = crate::atomic::TEMP_PREFIX.as_bytes();
    for entry in entries {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(prefix) && entry.file_type()?.is_file()
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    std::fs::remove_dir(private)
}

/// When [`stage_shard`] writes one shard file.
#[derive(Clone, Copy)]
pub(super) enum ShardPublishPolicy {
    /// Always replace the file, without looking at the existing one.
    Replace,
    /// Skip the write when the file provably already holds the target bytes,
    /// accelerated by the caller's recorded `(identity, proof)` for the shard.
    SkipIfUnchanged {
        prior: Option<(ShardContentIdentity, StatProof)>,
    },
}

/// One shard ready to publish. Dropping it discards the staged bytes.
pub(super) struct StagedShard {
    evidence: ShardEvidence,
    /// `None` when the destination already holds the target bytes.
    file: Option<FinalizedFile>,
}

impl StagedShard {
    fn replacing(
        shard_id: LockShardId,
        identity: ShardContentIdentity,
        file: FinalizedFile,
    ) -> Self {
        Self {
            evidence: ShardEvidence {
                shard_id,
                identity,
                proof: file.proof(),
            },
            file: Some(file),
        }
    }

    pub(super) fn publish(self, path: &Path) -> Result<ShardEvidence> {
        #[cfg(any(test, feature = "test-support"))]
        publish_fault("publishing", &self.evidence.shard_id.to_string(), path)?;
        if let Some(file) = self.file {
            file.publish(path)?;
        }
        Ok(self.evidence)
    }
}

/// Fails once at the point [`gat_core::fault::armed`] names on this thread.
#[cfg(any(test, feature = "test-support"))]
fn publish_fault(operation: &'static str, name: &str, path: &Path) -> Result<()> {
    gat_core::fault::hit(&format!("{operation} {name}"))
        .map_err(|fault| LockError::io(operation, path, std::io::Error::other(fault)))
}

/// Render canonical digest-first rows. Reuse ordinary worker buffers, but
/// release an oversized allocation before the next shard.
pub(super) fn render_rows<'a>(entries: impl Iterator<Item = EntryRef<'a>>, out: &mut String) {
    #[cfg(any(test, feature = "test-support"))]
    crate::lock::test_support::record_render_entries_call();
    if out.capacity() > 1024 * 1024 {
        *out = String::new();
    } else {
        out.clear();
    }
    out.push_str(VERSION);
    out.push('\n');
    for entry in entries {
        gat_core::lock::encoding::append_row(out, entry);
    }
}

/// Stage one shard's ordered rows in `staging` for publication at `path`.
fn stage_shard<'rows>(
    staging: &Path,
    path: &Path,
    shard_id: LockShardId,
    entries: impl Iterator<Item = EntryRef<'rows>> + Clone,
    rendered: &mut String,
    policy: ShardPublishPolicy,
) -> Result<StagedShard> {
    // Comparing with the existing file needs the complete rendered bytes.
    if matches!(policy, ShardPublishPolicy::Replace) && is_large(entries.clone()) {
        let mut stream = LockStream::new(staging, path)?;
        for entry in entries {
            stream.write(entry)?;
        }
        return stream.finish(shard_id);
    }
    render_rows(entries, rendered);
    stage_rendered_shard(staging, path, shard_id, rendered, policy)
}

fn is_large<'rows>(entries: impl Iterator<Item = EntryRef<'rows>>) -> bool {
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

/// Stage one rendered shard file: the write-side mirror of
/// [`identity::resolve_shard_identity`], sharing its stat-first,
/// coherent-read policy.
///
/// With [`ShardPublishPolicy::SkipIfUnchanged`]:
/// 1. A `prior` proof that still matches the leaf's no-follow stat proves
///    the current bytes are the prior identity's content, with no read. An
///    equal identity returns the prior proof; a different one writes.
/// 2. Otherwise [`existing_content_proof`] compares the leaf with
///    `rendered` using at most one coherent read.
/// 3. Anything else stages `rendered`.
///
/// A concurrent mutation observed by the coherent read fails the call
/// rather than retrying.
pub(super) fn stage_rendered_shard(
    staging: &Path,
    path: &Path,
    shard_id: LockShardId,
    rendered: &str,
    policy: ShardPublishPolicy,
) -> Result<StagedShard> {
    let identity = identity::hash_shard_bytes(rendered.as_bytes());
    let unchanged = |proof| StagedShard {
        evidence: ShardEvidence {
            shard_id,
            identity,
            proof,
        },
        file: None,
    };
    if let ShardPublishPolicy::SkipIfUnchanged { prior } = policy {
        if let Some((prior_identity, prior_proof)) = prior
            && crate::file_state::observe_regular_file_no_follow(path)
                .is_some_and(|current| current.matches(&prior_proof))
        {
            if prior_identity == identity {
                return Ok(unchanged(prior_proof));
            }
        } else if let Some(proof) = existing_content_proof(path, rendered)? {
            return Ok(unchanged(proof));
        }
    }
    let file = crate::atomic::stage_atomic(staging, path, rendered)?;
    Ok(StagedShard::replacing(shard_id, identity, file))
}

/// The stat proof of the existing leaf at `path` when it is a regular file
/// holding exactly `rendered`, or `None` when it is missing or differs. A
/// size mismatch proves inequality without a read; an equal size costs one
/// coherent read, whose proof is paired with the compared bytes. A symlink,
/// directory, or special leaf is a structural error rather than something
/// to overwrite.
fn existing_content_proof(path: &Path, rendered: &str) -> Result<Option<StatProof>> {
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
    let observation = crate::file_state::coherent_observation(path, |_| read_shard_bytes(path))?;
    Ok((observation.value == rendered.as_bytes()).then_some(observation.proof))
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
    fn new(staging: &Path, path: &'path Path) -> Result<Self> {
        let sink = HashingWriter {
            writer: crate::atomic::create_atomic_tmp(staging, path)?,
            hasher: blake3::Hasher::new(),
        };
        let mut out = std::io::BufWriter::with_capacity(STREAM_BUFFER_BYTES, sink);
        gat_core::lock::encoding::write_header(&mut out).map_err(stream_write_failed(path))?;
        Ok(Self { path, out })
    }

    fn write(&mut self, entry: EntryRef<'_>) -> Result<()> {
        gat_core::lock::encoding::write_row(&mut self.out, entry)
            .map_err(stream_write_failed(self.path))
    }

    fn finish(self, shard_id: LockShardId) -> Result<StagedShard> {
        let Self { path, out } = self;
        // Flush the buffer before hashing the last block and syncing its file.
        let HashingWriter { writer, hasher } = out
            .into_inner()
            .map_err(|error| stream_write_failed(path)(error.into_error()))?;
        Ok(StagedShard::replacing(
            shard_id,
            ShardContentIdentity::from_bytes(*hasher.finalize().as_bytes()),
            FinalizedFile::sync(writer, path)?,
        ))
    }
}

fn stream_write_failed(path: &Path) -> impl Fn(std::io::Error) -> LockError + '_ {
    move |source| {
        AtomicError::WriteFailed {
            path: path.to_path_buf(),
            source,
        }
        .into()
    }
}

/// Sits below the output buffer so BLAKE3 receives the same large blocks as
/// the file. Only bytes accepted by the destination contribute to its identity.
pub(super) struct HashingWriter<W> {
    pub(super) writer: W,
    pub(super) hasher: blake3::Hasher,
}

impl<W: std::io::Write> std::io::Write for HashingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.writer.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

/// Publish the complete `lock` at `<root>/gat.lock` in the shape
/// `shard_levels` calls for and return the evidence of every shard file.
/// A flat file is always rewritten. In a sharded tree, only files whose bytes
/// change are written, and files outside the new set are removed.
///
/// The live lock must be absent or already have that shape; changing the
/// shape of a populated lock is [`super::reshape_transactional`]'s job, so
/// another representation fails instead of being removed.
pub(super) fn save<'lock>(
    lock: OrderedEntries<'lock>,
    root: &Path,
    shard_levels: LockShardLevels,
) -> Result<Vec<FullShardEvidence<'lock>>> {
    let path = root.join("gat.lock");
    let staging = Staging::open(root)?;
    if shard_levels.is_flat() {
        let staged = stage_shard(
            &staging.dir,
            &path,
            LockShardId::flat(),
            lock.rows().map(Entry::as_borrowed),
            &mut String::new(),
            ShardPublishPolicy::Replace,
        )?;
        clear_empty_shard_tree(&path)?;
        Ok(vec![FullShardEvidence {
            evidence: staged.publish(&path)?,
            entries: EvidenceRows::Flat(lock),
        }])
    } else {
        if lock.rows().next().is_none() {
            cleanup_completed_reshape(root)?;
        }
        publish_shard_tree(
            &staging.dir,
            &lock,
            &path,
            shard_levels,
            ShardPublishPolicy::SkipIfUnchanged { prior: None },
        )
    }
}

/// Remove a leftover shard directory that holds no file, so a flat lock can
/// take its place. A populated tree or a symlink fails.
fn clear_empty_shard_tree(path: &Path) -> Result<()> {
    match no_follow_leaf_kind(path)? {
        Some(LeafKind::Directory) => shard::remove_empty_tree(path),
        Some(LeafKind::File) | None => Ok(()),
    }
}

/// Write `lock` as a new shard tree at `path`, outside the live lock.
/// Temporary files are staged beside `path`.
pub(super) fn save_shard_tree(
    lock: &OrderedEntries<'_>,
    path: &Path,
    shard_levels: LockShardLevels,
) -> Result<()> {
    let staging = crate::atomic::staging_beside(path)?;
    publish_shard_tree(
        staging,
        lock,
        path,
        shard_levels,
        ShardPublishPolicy::Replace,
    )
    .map(drop)
}

/// Stage every shard in parallel, publish them, then remove every shard file
/// outside the new set.
fn publish_shard_tree<'lock>(
    staging: &Path,
    lock: &OrderedEntries<'lock>,
    path: &Path,
    shard_levels: LockShardLevels,
    policy: ShardPublishPolicy,
) -> Result<Vec<FullShardEvidence<'lock>>> {
    let (buckets, kept) = prepare_shard_buckets(lock, path, shard_levels)?;
    let staged = buckets
        .into_par_iter()
        .map_init(String::new, |rendered, (shard_id, file, entries)| {
            let rows = entries.iter().copied().map(Entry::as_borrowed);
            let staged = stage_shard(staging, &file, shard_id, rows, rendered, policy)?;
            Ok((file, staged, entries))
        })
        .collect::<Result<Vec<_>>>()?;
    let published = staged
        .into_par_iter()
        .map(|(file, staged, entries)| {
            Ok(FullShardEvidence {
                evidence: staged.publish(&file)?,
                entries: EvidenceRows::Shard(entries),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    shard::remove_stale(path, &kept)?;
    Ok(published)
}

/// Shard rows grouped by shard id with each shard's file path (its fan-out
/// directories already confirmed), plus the shard-relative paths that must
/// exist after publication.
type ShardBuckets<'a> = (
    Vec<(LockShardId, PathBuf, Vec<&'a Entry>)>,
    HashSet<PathBuf>,
);

/// Prepare the shard directory and group entries by shard in path order.
/// Every fan-out directory the buckets publish into is confirmed (or
/// created) without following links before any shard file changes.
fn prepare_shard_buckets<'a>(
    lock: &OrderedEntries<'a>,
    path: &Path,
    shard_levels: LockShardLevels,
) -> Result<ShardBuckets<'a>> {
    let mut fan_out = shard::FanOut::open(path)?;
    let mut buckets: BTreeMap<LockShardId, Vec<&Entry>> = BTreeMap::new();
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
        let rel = shard::relative_path(&shard_id)
            .expect("sharded bucket keys are never the flat sentinel");
        targets.push((shard_id, fan_out.create_parents(&rel)?, entries));
        kept.insert(rel);
    }
    Ok((targets, kept))
}

/// Atomically write a self-contained lock document outside the live lock,
/// such as the merge driver's output or a staged flat reshape. The temporary
/// file sits beside `path`.
pub(in crate::lock) fn save_file_atomic(ordered: &OrderedEntries<'_>, path: &Path) -> Result<()> {
    let staged = stage_shard(
        crate::atomic::staging_beside(path)?,
        path,
        LockShardId::flat(),
        ordered.rows().map(Entry::as_borrowed),
        &mut String::new(),
        ShardPublishPolicy::Replace,
    )?;
    staged.publish(path).map(drop)
}

/// A rewrite of only the touched shard files of an already-sharded
/// `gat.lock/` tree; untouched shard files are neither read nor written.
///
/// Rows can be staged in groups to bound the memory they need, but the live
/// lock only changes in [`Self::publish`], once every group is on disk. A
/// row moving between groups therefore survives a failure to stage either.
pub(crate) struct SparsePublication {
    root: PathBuf,
    fan_out: shard::FanOut,
    staged: Vec<(PathBuf, StagedShard)>,
    removed: Vec<LockShardId>,
    doomed: Vec<PathBuf>,
    // Drop unpublished files before trying to remove their directory.
    staging: Staging,
    // Dropped last: clearing the staging directory needs the lock.
    _guard: RepoLock,
}

impl SparsePublication {
    pub(crate) fn begin(layout: &crate::RepositoryLayout) -> Result<Self> {
        let root = layout.root_path();
        let guard = RepoLock::acquire_repository(layout)?;
        Ok(Self {
            _guard: guard,
            staging: Staging::open(root)?,
            fan_out: shard::FanOut::open(&root.join("gat.lock"))?,
            root: root.to_path_buf(),
            staged: Vec::new(),
            removed: Vec::new(),
            doomed: Vec::new(),
        })
    }

    /// Stage the touched shards in the path order supplied by the ledger.
    /// A shard without rows is removed. One whose rendered bytes are unchanged
    /// is not rewritten, and `priors` (the caller's recorded identity and
    /// proof per shard) lets that check succeed from one stat.
    pub(crate) fn stage(
        &mut self,
        rows_by_shard: &BTreeMap<LockShardId, EntryBuffer>,
        priors: &BTreeMap<LockShardId, (ShardContentIdentity, StatProof)>,
    ) -> Result<()> {
        let mut targets = Vec::new();
        for (&shard_id, entries) in rows_by_shard {
            let rel = shard::relative_path(&shard_id).ok_or_else(|| {
                corrupt_shard(
                    Path::new(&shard_id.to_string()),
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "the flat shard id in a sharded publication",
                    ),
                )
            })?;
            // A symlinked fan-out directory fails here, before any shard
            // file changes.
            if entries.is_empty() {
                self.doomed.extend(self.fan_out.existing_parents(&rel)?);
                self.removed.push(shard_id);
            } else {
                targets.push((shard_id, self.fan_out.create_parents(&rel)?, entries));
            }
        }
        let staging = &self.staging.dir;
        let staged = targets
            .into_par_iter()
            .map_init(String::new, |rendered, (shard_id, file, entries)| {
                let policy = ShardPublishPolicy::SkipIfUnchanged {
                    prior: priors.get(&shard_id).copied(),
                };
                debug_assert!(entries.entries().is_sorted_by(|a, b| a.path < b.path));
                let staged = stage_shard(
                    staging,
                    &file,
                    shard_id,
                    entries.entries(),
                    rendered,
                    policy,
                )?;
                Ok((file, staged))
            })
            .collect::<Result<Vec<_>>>()?;
        self.staged.extend(staged);
        Ok(())
    }

    /// Move every staged shard into place, then remove the emptied ones and
    /// prune their directories. On failure any of the shards can be changed.
    pub(crate) fn publish(mut self) -> Result<SparseShardPublish> {
        let renamed_into = if self.doomed.is_empty() {
            BTreeSet::new()
        } else {
            // Removing the last shard would make a completed reshape record
            // look interrupted. Retire such records while the live lock
            // proves completion.
            cleanup_completed_reshape(&self.root)?;
            self.renamed_directories()
        };
        let published = self
            .staged
            .into_par_iter()
            .map(|(file, staged)| staged.publish(&file))
            .collect::<Result<Vec<_>>>()?;
        // A moved row must be durable at its destination before its source
        // goes, or a power loss could keep only the removal.
        #[cfg(any(test, feature = "test-support"))]
        publish_fault("syncing", "gat.lock", &self.root)?;
        renamed_into
            .par_iter()
            .try_for_each(|directory| sync_directory(directory))?;
        for file in &self.doomed {
            shard::remove_file(file)?;
        }
        for file in &self.doomed {
            self.fan_out.prune_empty_parents(file)?;
        }
        Ok(SparseShardPublish {
            published,
            removed: self.removed,
        })
    }

    /// The directories whose entries lead to the files about to be renamed.
    fn renamed_directories(&self) -> BTreeSet<PathBuf> {
        let lock = self.root.join("gat.lock");
        self.staged
            .iter()
            .filter(|(_, staged)| staged.file.is_some())
            .flat_map(|(file, _)| {
                file.ancestors()
                    .skip(1)
                    .take_while(|directory| directory.starts_with(&lock))
            })
            .map(Path::to_path_buf)
            .collect()
    }
}

/// Publish `<root>/gat.lock` as a single file from rows borrowed one at a
/// time. The first row opens the stream; without rows the lock is removed. A
/// failing source leaves the existing lock in place. A populated shard tree
/// at the live path fails.
///
/// Always writes: detecting unchanged content would require retaining the
/// previous complete content, which is what streaming avoids.
pub(in crate::lock) fn publish_flat_streaming(
    layout: &crate::RepositoryLayout,
    visit_rows: impl FnOnce(&mut dyn FnMut(EntryRef<'_>) -> Result<()>) -> Result<()>,
) -> Result<SparseShardPublish> {
    let root = layout.root_path();
    let _guard = RepoLock::acquire_repository(layout)?;
    let path = root.join("gat.lock");
    let staging = Staging::open(root)?;
    #[cfg(any(test, feature = "test-support"))]
    let mut row_count = 0usize;
    let mut stream = None;
    visit_rows(&mut |entry| {
        let out = match &mut stream {
            Some(out) => out,
            None => stream.insert(LockStream::new(&staging.dir, &path)?),
        };
        #[cfg(any(test, feature = "test-support"))]
        {
            row_count += 1;
            super::test_support::observe_max_retained_flat_publish_rows(1);
        }
        out.write(entry)
    })?;
    let Some(stream) = stream else {
        remove_empty_lock(root)?;
        return Ok(SparseShardPublish {
            published: Vec::new(),
            removed: vec![LockShardId::flat()],
        });
    };
    let staged = stream.finish(LockShardId::flat())?;
    clear_empty_shard_tree(&path)?;
    let evidence = staged.publish(&path)?;
    #[cfg(any(test, feature = "test-support"))]
    super::test_support::record_flat_shard_publish(row_count);
    Ok(SparseShardPublish {
        published: vec![evidence],
        removed: Vec::new(),
    })
}

/// Remove a flat lock that has lost its last row.
fn remove_empty_lock(root: &Path) -> Result<()> {
    cleanup_completed_reshape(root)?;
    let path = root.join("gat.lock");
    match no_follow_leaf_kind(&path)? {
        Some(LeafKind::File) => shard::remove_file(&path),
        Some(LeafKind::Directory) => shard::remove_empty_tree(&path),
        None => Ok(()),
    }
}
