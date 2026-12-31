//! Stat-first observation of the canonical desired-state identity.
//!
//! Each shard is identified by [`ShardContentIdentity`] (`BLAKE3` of its raw
//! bytes) and the whole lock by the XOR set accumulator
//! [`CanonicalDesiredIdentity`], so a sparse k-shard mutation updates it in
//! O(k) and a full recomputation is an embarrassingly parallel pass over
//! the live shards that hashes content only on stat-cache misses. The pure
//! identity algebra lives in `gat_core::lock`; this module owns the
//! filesystem observation protocol shared by state refresh and
//! current-revision observation.

use super::{LockError, LockShardId, Result};
use crate::file_state::{StatProof, coherent_observation, observe_regular_file_no_follow};
use gat_core::lock::{CanonicalDesiredIdentity, ShardContentIdentity};
use std::path::Path;

/// The canonical content identity of one shard's exact bytes. Every
/// publication and observation path hashes through this function, so
/// identical bytes always produce the identical identity.
#[must_use]
pub fn hash_shard_bytes(bytes: &[u8]) -> ShardContentIdentity {
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_hash_shard_bytes_call();
    ShardContentIdentity::hash(bytes)
}

/// Test-only call counters for identity hashing and content reads.
/// Thread-local so concurrently running tests cannot share counts.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static HASH_SHARD_BYTES_CALLS: Cell<usize> = const { Cell::new(0) };
        static CURRENT_IDENTITY_CONTENT_READ_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub fn record_hash_shard_bytes_call() {
        HASH_SHARD_BYTES_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub fn hash_shard_bytes_call_count() -> usize {
        HASH_SHARD_BYTES_CALLS.with(Cell::get)
    }

    pub fn record_current_identity_content_read_call() {
        CURRENT_IDENTITY_CONTENT_READ_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub fn current_identity_content_read_call_count() -> usize {
        CURRENT_IDENTITY_CONTENT_READ_CALLS.with(Cell::get)
    }
}

/// The result of [`resolve_shard_identity`] resolving one shard file's
/// current canonical content identity against an optional prior
/// `(identity, proof)` record.
#[derive(Debug)]
pub enum ShardIdentityResolution {
    /// The prior proof exactly matched the shard's current stat: the
    /// prior identity and proof still describe it, with no content read.
    StatOnly { identity: ShardContentIdentity },
    /// A coherent content read (see
    /// [`crate::file_state::coherent_observation`]): `identity` may equal
    /// the prior one (nothing to reparse) or be new/changed. Carries the
    /// exact bytes read so a caller that needs parsed rows for a new/
    /// changed identity can derive them from this same buffer, never a
    /// second read.
    Coherent {
        identity: ShardContentIdentity,
        proof: StatProof,
        bytes: Vec<u8>,
    },
}

/// Resolve one shard file's current canonical [`ShardContentIdentity`]
/// against an optional `(identity, proof)` prior record. State
/// reconciliation and [`current_desired_identity_with_prior`] share this one
/// stat-first policy:
///
/// - **Stat-only**: a prior proof that exactly matches the shard's current
///   no-follow stat reuses the prior identity with no content read
///   ([`ShardIdentityResolution::StatOnly`]). This inherits the known limit
///   of [`StatProof::matches`]: a shard rewritten at the same size and
///   modification time keeps its prior identity, so every command reading
///   the desired mirror sees the old rows until the shard's stat changes.
/// - **Content read**: otherwise `read` runs exactly once inside
///   [`crate::file_state::coherent_observation`] and the bytes are hashed
///   once ([`ShardIdentityResolution::Coherent`]). A concurrent mutation
///   observed during the read fails the call instead of retrying.
pub fn resolve_shard_identity(
    full_path: &Path,
    prior: Option<(ShardContentIdentity, Option<StatProof>)>,
    read: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<ShardIdentityResolution> {
    if let Some((prior_identity, Some(prior_proof))) = prior
        && let Some(current) = observe_regular_file_no_follow(full_path)
        && current.matches(&prior_proof)
    {
        return Ok(ShardIdentityResolution::StatOnly {
            identity: prior_identity,
        });
    }

    let observation = coherent_observation(full_path, |_| read())?;
    let identity = hash_shard_bytes(&observation.value);
    Ok(ShardIdentityResolution::Coherent {
        identity,
        proof: observation.proof,
        bytes: observation.value,
    })
}

/// The canonical identity of the live lock, reading and hashing every
/// shard.
///
/// # Errors
///
/// Fails on a pending reshape, a malformed shard tree, a read failure, or a
/// shard mutated while it was read.
pub fn current_desired_identity(root: &Path) -> Result<CanonicalDesiredIdentity> {
    current_desired_identity_with_prior(root, |_shard_id: LockShardId| None)
}

/// As [`current_desired_identity`], but each shard is first resolved
/// against the caller's recorded `(identity, proof)` from
/// `prior_for_shard` through [`resolve_shard_identity`], so an exact stat
/// hit costs no read. A closure that always returns `None` disables the
/// accelerator. The live shard set on disk is the only source of truth.
///
/// Shards resolve independently in parallel and their components are
/// XOR-combined by an associative, commutative reduction, so nothing
/// serializes on shard count.
///
/// # Errors
///
/// As [`current_desired_identity`].
pub fn current_desired_identity_with_prior(
    root: &Path,
    prior_for_shard: impl Fn(LockShardId) -> Option<(ShardContentIdentity, Option<StatProof>)> + Sync,
) -> Result<CanonicalDesiredIdentity> {
    use rayon::prelude::*;

    let shard_files = super::persistence::list_shard_files(root)?;

    let contribution = |shard: &super::persistence::ShardFile| {
        let resolution =
            resolve_shard_identity(&shard.full_path, prior_for_shard(shard.shard_id), || {
                #[cfg(any(test, feature = "test-support"))]
                race_test_hooks::fire_before_read(&shard.full_path);
                #[cfg(any(test, feature = "test-support"))]
                test_support::record_current_identity_content_read_call();
                std::fs::read(&shard.full_path)
                    .map_err(|source| LockError::io("reading", &shard.full_path, source))
            })?;
        let identity = match resolution {
            ShardIdentityResolution::StatOnly { identity }
            | ShardIdentityResolution::Coherent { identity, .. } => identity,
        };
        Ok(CanonicalDesiredIdentity::empty().toggle_shard(shard.shard_id, &identity))
    };
    match shard_files.as_slice() {
        [] => Ok(CanonicalDesiredIdentity::empty()),
        [file] => contribution(file),
        _ => shard_files
            .par_iter()
            .map(contribution)
            .try_reduce(CanonicalDesiredIdentity::empty, |a, b| Ok(a.xor(b))),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use crate::file_state::read_test_hooks as race_test_hooks;

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse a canonical shard-id literal used throughout these
    /// fixtures.
    fn sid(raw: &str) -> LockShardId {
        LockShardId::parse_canonical(raw).unwrap()
    }

    /// Identical raw
    /// shard bytes must always produce the identical
    /// [`ShardContentIdentity`] no matter which production path computed
    /// it -- [`hash_shard_bytes`] called directly (as publication does),
    /// or reached indirectly through
    /// `current_desired_identity_with_prior`'s full live observation
    /// (which falls back to exactly the same function on a cache miss).
    #[test]
    fn identical_shard_bytes_produce_the_identical_leaf_identity_from_every_path() {
        let tmp = tempfile::tempdir().unwrap();
        let oid = "a".repeat(64);
        let bytes = format!("{0}\n{oid}\ta.bin\n", crate::lock::VERSION);
        let path = tmp.path().join("gat.lock");
        std::fs::write(&path, &bytes).unwrap();
        // With no prior identity to compare against, this shard's proof
        // miss simply performs one coherent read/hash and accepts the
        // resulting identity immediately -- no wait or retry is needed
        // for a freshly written shard under the coherent-observation
        // model.

        let direct = hash_shard_bytes(bytes.as_bytes());
        let observed = current_desired_identity_with_prior(tmp.path(), |_| None).unwrap();
        let expected = CanonicalDesiredIdentity::empty().toggle_shard(sid("gat.lock"), &direct);
        assert_eq!(observed, expected);
    }
}
