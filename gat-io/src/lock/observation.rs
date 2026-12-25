use super::persistence::corrupt_shard;
use super::{LockError, LockShardId, Result, ShardContentIdentity, ShardIdentityResolution};
use crate::file_state::StatProof;
use gat_core::lock::validated::ValidatedLockFile;
use rayon::prelude::*;
use std::path::Path;

/// One live shard's state relative to the caller's prior record for it.
#[derive(Debug)]
pub struct ShardObservation {
    pub shard_id: LockShardId,
    pub change: ShardObservationChange,
}

/// How a live shard differs from the caller's prior identity and proof.
#[derive(Debug)]
pub enum ShardObservationChange {
    /// The prior identity and proof still describe the shard.
    Unchanged,
    /// The content identity is unchanged but the file has a new stat proof.
    StatOnly(StatProof),
    /// The content changed (or had no prior record); `entries` are its
    /// parsed rows.
    Content {
        prior_identity: Option<ShardContentIdentity>,
        identity: ShardContentIdentity,
        proof: StatProof,
        entries: ValidatedLockFile<'static>,
    },
}

/// Observe every live lock shard against an optional prior identity/proof
/// catalog without exposing shard filesystem paths to the caller.
pub(super) fn observe_shards(
    root: &Path,
    prior_for: impl Fn(LockShardId) -> Option<(ShardContentIdentity, Option<StatProof>)> + Sync,
) -> Result<Vec<ShardObservation>> {
    let shard_files = super::persistence::list_shard_files(root)?;
    shard_files
        .par_iter()
        .map(|shard| {
            let prior = prior_for(shard.shard_id);
            let resolution =
                super::identity::resolve_shard_identity(&shard.full_path, prior, || {
                    #[cfg(any(test, feature = "test-support"))]
                    super::identity::race_test_hooks::fire_before_read(&shard.full_path);
                    std::fs::read(&shard.full_path)
                        .map_err(|source| LockError::io("reading", &shard.full_path, source))
                })?;
            let change = match resolution {
                // A stat-only resolution reuses the prior identity and proof.
                ShardIdentityResolution::StatOnly { .. } => ShardObservationChange::Unchanged,
                ShardIdentityResolution::Coherent {
                    identity, proof, ..
                } if prior.is_some_and(|(prior_identity, _)| prior_identity == identity) => {
                    ShardObservationChange::StatOnly(proof)
                }
                ShardIdentityResolution::Coherent {
                    identity,
                    proof,
                    bytes,
                } => ShardObservationChange::Content {
                    prior_identity: prior.map(|(identity, _)| identity),
                    identity,
                    proof,
                    entries: parse_shard_bytes(bytes, &shard.full_path)?,
                },
            };
            Ok(ShardObservation {
                shard_id: shard.shard_id,
                change,
            })
        })
        .collect()
}

fn parse_shard_bytes(bytes: Vec<u8>, full_path: &Path) -> Result<ValidatedLockFile<'static>> {
    let text =
        String::from_utf8(bytes).map_err(|err| corrupt_shard(full_path, err.utf8_error()))?;
    ValidatedLockFile::from_owned(text).map_err(|err| corrupt_shard(full_path, err))
}
