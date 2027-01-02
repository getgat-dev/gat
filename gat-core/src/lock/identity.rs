//! Pure canonical desired-state identity types. Only the fixed-width,
//! deterministic BLAKE3-based value types and their pure combination
//! algebra live here -- the stat-first/coherent-read
//! observation protocol, live filesystem shard enumeration, and any
//! `StatProof`-carrying types live in `gat-io`, since they require
//! filesystem access.

use crate::lock::VERSION;
use crate::lock::shard::LockShardId;

/// One shard file's content identity: the BLAKE3 digest of its raw bytes.
/// Decides whether a shard's desired rows need reparsing, and folds into a
/// [`CanonicalDesiredIdentity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShardContentIdentity([u8; 32]);

impl ShardContentIdentity {
    /// Wraps an already-computed digest without hashing.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Hashes a shard file's bytes, exactly as read or rendered.
    #[must_use]
    pub fn hash(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    /// Decodes a persisted byte slice, rejecting any length but 32 bytes.
    /// Storage callers must fail closed on a malformed row; how the failure
    /// is classified is theirs to decide.
    ///
    /// # Errors
    ///
    /// Returns [`ShardContentIdentityDecodeError::InvalidLength`] unless
    /// `bytes` is exactly 32 bytes long.
    pub fn decode(bytes: &[u8]) -> Result<Self, ShardContentIdentityDecodeError> {
        let array: [u8; 32] =
            bytes
                .try_into()
                .map_err(|_| ShardContentIdentityDecodeError::InvalidLength {
                    actual: bytes.len(),
                })?;
        Ok(Self(array))
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// A persisted [`ShardContentIdentity`] byte slice was not exactly 32
/// bytes long.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ShardContentIdentityDecodeError {
    #[error("invalid shard identity length: {actual} bytes, expected 32")]
    InvalidLength { actual: usize },
}

/// Identity of a whole desired state: the XOR of one domain-separated BLAKE3
/// component per `(shard, content identity)` pair, over the lock format
/// version.
///
/// Because XOR commutes and inverts itself, the value does not depend on the
/// order in which shards are visited, and a change to `k` shards updates it
/// with `k` pairs of [`Self::toggle_shard`] calls. Two states that differ by
/// accident have equal identities with negligible probability. The XOR of many
/// components is not collision resistant, so equality proves nothing about a
/// lock that was crafted to collide.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CanonicalDesiredIdentity([u8; 32]);

impl CanonicalDesiredIdentity {
    /// The identity of a desired state without shards. All zero bytes, which
    /// is also what a freshly created state database stores.
    #[must_use]
    pub const fn empty() -> Self {
        Self([0u8; 32])
    }

    /// Wraps an already-computed identity, such as a persisted fingerprint.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Combines the identities of two disjoint sets of shards, in any order or
    /// grouping.
    #[must_use]
    pub fn xor(self, other: Self) -> Self {
        let mut out = [0u8; 32];
        for (o, (a, b)) in out.iter_mut().zip(self.0.iter().zip(other.0.iter())) {
            *o = a ^ b;
        }
        Self(out)
    }

    /// Adds one shard's contribution, or removes it if already present: an
    /// update toggles the old content identity out and the new one in.
    #[must_use]
    pub fn toggle_shard(self, shard_id: LockShardId, identity: &ShardContentIdentity) -> Self {
        self.xor(Self(shard_identity_component(shard_id, identity)))
    }
}

impl std::fmt::Debug for CanonicalDesiredIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CanonicalDesiredIdentity({})",
            &blake3::Hash::from(self.0).to_hex()[..12]
        )
    }
}

/// One shard's contribution to a [`CanonicalDesiredIdentity`]:
/// `BLAKE3(domain || version || 0 || framed shard_id || content identity)`.
///
/// Only `shard_id` varies in length, and it is framed by its length prefix.
/// These input bytes define every persisted desired fingerprint; any change
/// must come with a lock format version bump.
fn shard_identity_component(shard_id: LockShardId, identity: &ShardContentIdentity) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gat.lock canonical desired identity shard component blake3 v1");
    hasher.update(VERSION.as_bytes());
    hasher.update(&[0u8]);
    shard_id.hash_into(&mut hasher);
    hasher.update(identity.as_bytes());
    *hasher.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::LockShardLevels;

    fn shard(path: &str) -> LockShardId {
        LockShardId::for_path(
            crate::lexical_path::GatPathRef::parse_canonical(path).unwrap(),
            LockShardLevels::new(1).unwrap(),
        )
    }

    #[test]
    fn toggling_is_order_independent_and_self_inverse() {
        let a = (shard("a"), ShardContentIdentity::hash(b"a rows"));
        let b = (shard("b"), ShardContentIdentity::hash(b"b rows"));
        let empty = CanonicalDesiredIdentity::empty();
        let ab = empty.toggle_shard(a.0, &a.1).toggle_shard(b.0, &b.1);
        let ba = empty.toggle_shard(b.0, &b.1).toggle_shard(a.0, &a.1);
        assert_eq!(ab, ba);
        assert_ne!(ab, empty);
        assert_eq!(ab.toggle_shard(a.0, &a.1).toggle_shard(b.0, &b.1), empty);
    }

    #[test]
    fn shard_contributions_bind_both_shard_and_content() {
        let content = ShardContentIdentity::hash(b"rows");
        let empty = CanonicalDesiredIdentity::empty();
        let here = empty.toggle_shard(shard("a"), &content);
        let elsewhere = empty.toggle_shard(shard("b"), &content);
        assert_ne!(shard("a"), shard("b"));
        assert_ne!(here, elsewhere);
        let changed = empty.toggle_shard(shard("a"), &ShardContentIdentity::hash(b"other"));
        assert_ne!(here, changed);
    }

    #[test]
    fn decode_accepts_exactly_32_bytes() {
        let identity = ShardContentIdentity::hash(b"rows");
        assert_eq!(
            ShardContentIdentity::decode(identity.as_bytes()),
            Ok(identity)
        );
        for len in [0, 31, 33] {
            assert_eq!(
                ShardContentIdentity::decode(&vec![0; len]),
                Err(ShardContentIdentityDecodeError::InvalidLength { actual: len })
            );
        }
    }
}
