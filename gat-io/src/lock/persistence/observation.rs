//! Stat-first observation for the desired mirror. Only changed files enter
//! the same decoder and cross-file validation as a full repository read.

use super::{
    EvidenceRows, FullShardEvidence, LockShardId, ResidentShard, Result, ShardEvidence, ShardFile,
    certify_shards, decode_file, list_shard_files, read_flat, retain_shard,
};
use crate::file_state::StatProof;
use crate::lock::{
    LockError, ShardContentIdentity, ShardIdentityResolution, ValidatedLock, identity,
};
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::Path;

pub(crate) struct ObservedShards {
    pub current_ids: HashSet<LockShardId>,
    pub changed: Vec<FullShardEvidence<'static>>,
    pub stat_only: Vec<(LockShardId, StatProof)>,
}

impl ObservedShards {
    /// The complete lock, for an observation without prior evidence.
    pub(crate) fn into_lock(self) -> (Vec<ShardEvidence>, ValidatedLock) {
        let mut files = Vec::with_capacity(self.changed.len());
        let evidence = self.changed.into_iter().map(|shard| {
            let EvidenceRows::Validated(view) = shard.entries else {
                unreachable!("an observation decodes the files it reads");
            };
            files.push((shard.evidence.shard_id, view));
            shard.evidence
        });
        let evidence = evidence.collect();
        (evidence, ValidatedLock { files })
    }
}

enum Change {
    StatOnly(LockShardId, StatProof),
    Content(ResidentShard<ShardEvidence>),
}

pub(crate) fn observe_shards(
    root: &Path,
    prior_for: impl Fn(LockShardId) -> Option<(ShardContentIdentity, Option<StatProof>)> + Sync,
) -> Result<ObservedShards> {
    #[cfg(any(test, feature = "test-support"))]
    super::super::test_support::record_shard_stat_pass();
    let files = list_shard_files(root)?;
    // Preserve discovery order for deterministic error selection. Unchanged
    // files need only their catalog entry, never a row buffer.
    let read = |file: &ShardFile| observe(file, prior_for(file.shard_id)).transpose();
    let results: Vec<_> = match files.as_slice() {
        [] => Vec::new(),
        [file] => read(file).into_iter().collect(),
        _ => files.par_iter().filter_map(read).collect(),
    };
    let mut stat_only = Vec::new();
    let mut changed = Vec::new();
    for result in results {
        match result? {
            Change::StatOnly(id, proof) => stat_only.push((id, proof)),
            Change::Content(shard) => changed.push(shard),
        }
    }
    certify_shards(&changed)?;
    Ok(ObservedShards {
        current_ids: files.into_iter().map(|file| file.shard_id).collect(),
        changed: changed
            .into_iter()
            .map(|shard| FullShardEvidence {
                evidence: shard.evidence,
                entries: EvidenceRows::Validated(shard.view),
            })
            .collect(),
        stat_only,
    })
}

fn observe(
    file: &ShardFile,
    prior: Option<(ShardContentIdentity, Option<StatProof>)>,
) -> Result<Option<Change>> {
    // Without a prior identity we always need the rows. Hash and decode
    // the same blocks instead of retaining the entire encoded flat lock.
    let (view, identity, proof) = if file.shard_id.is_flat() && prior.is_none() {
        let mut hasher = blake3::Hasher::new();
        let (view, proof) = read_flat(file, |block| {
            hasher.update(block);
        })?;
        let identity = ShardContentIdentity::from_bytes(*hasher.finalize().as_bytes());
        (view, identity, proof)
    } else {
        // A stat-only change can still avoid decoding the file entirely.
        let resolution = identity::resolve_shard_identity(&file.full_path, prior)?;
        let ShardIdentityResolution::Coherent {
            identity,
            proof,
            bytes,
        } = resolution
        else {
            return Ok(None);
        };
        if prior.is_some_and(|(previous, _)| previous == identity) {
            return Ok(Some(Change::StatOnly(file.shard_id, proof)));
        }
        (decode_file(file, bytes)?, identity, proof)
    };
    let evidence = ShardEvidence {
        shard_id: file.shard_id,
        identity,
        proof,
    };
    let shard = ResidentShard::from_decoded(retain_shard(file.shard_id, view), evidence)?;
    // Refuse the whole refresh, before an operation can act on the other rows.
    // Adjacent paths often share a whole parent. Only the name check is
    // reusable, and only for exactly the same decoded directory text.
    let mut checked_parent = "";
    for (path, _) in shard.view.rows() {
        let path = path.as_str();
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if (parent != checked_parent && crate::worktree::enters_git_directory(parent))
            || crate::worktree::is_git_directory_name(name)
        {
            return Err(LockError::GitDirectoryPath {
                path: path.to_owned(),
            });
        }
        checked_parent = parent;
    }
    Ok(Some(Change::Content(shard)))
}
