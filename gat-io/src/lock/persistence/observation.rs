//! Stat-first observation for the desired mirror. Only changed files enter
//! the same decoder and cross-file validation as a full repository read.

use super::{
    EvidenceRows, FullShardEvidence, LockError, LockShardId, ResidentShard, Result, ShardEvidence,
    ShardFile, certify_shards, corrupt_shard, decode_resident_shard, list_shard_files,
};
use crate::file_state::StatProof;
use crate::lock::{ShardContentIdentity, ShardIdentityResolution, identity};
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::Path;

pub(crate) struct ObservedShards {
    pub current_ids: HashSet<LockShardId>,
    pub changed: Vec<FullShardEvidence<'static>>,
    pub stat_only: Vec<(LockShardId, Option<StatProof>)>,
}

enum Change {
    StatOnly(LockShardId, StatProof),
    Content(ResidentShard<ShardEvidence>),
}

pub(crate) fn observe_shards(
    root: &Path,
    prior_for: impl Fn(LockShardId) -> Option<(ShardContentIdentity, Option<StatProof>)> + Sync,
) -> Result<ObservedShards> {
    let files = list_shard_files(root)?;
    // Preserve discovery order for deterministic error selection. Unchanged
    // files need only their catalog entry, never a row buffer.
    let results: Vec<_> = files
        .par_iter()
        .filter_map(|file| observe(file, prior_for(file.shard_id)).transpose())
        .collect();
    let mut stat_only = Vec::new();
    let mut changed = Vec::new();
    for result in results {
        match result? {
            Change::StatOnly(id, proof) => stat_only.push((id, Some(proof))),
            Change::Content(shard) => changed.push(shard),
        }
    }
    certify_shards(&files, &mut changed)?;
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
    let path = &file.full_path;
    let resolution = identity::resolve_shard_identity(path, prior, || {
        #[cfg(any(test, feature = "test-support"))]
        identity::race_test_hooks::fire_before_read(path);
        std::fs::read(path).map_err(|source| LockError::io("reading", path, source))
    })?;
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
    let text = String::from_utf8(bytes).map_err(|err| corrupt_shard(path, err.utf8_error()))?;
    let evidence = ShardEvidence {
        shard_id: file.shard_id,
        identity,
        proof,
    };
    decode_resident_shard(file, text, evidence)
        .map(Change::Content)
        .map(Some)
}
