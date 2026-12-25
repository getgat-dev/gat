//! A bounded Bloom filter for content IDs. A hit can require more work,
//! but only an exact identity check can authorize reuse.

use gat_core::oid::Oid;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OidFilter<const BYTES: usize> {
    bits: Vec<u8>,
}

impl<const BYTES: usize> OidFilter<BYTES> {
    // BLAKE3 already supplies independent, uniformly distributed bits.
    // The byte order and number of words also define the recovery checkpoint.
    fn positions(oid: &Oid) -> impl Iterator<Item = (usize, u8)> {
        let (words, _) = oid.as_bytes().as_chunks::<4>();
        words.iter().take(4).map(|word| {
            let bit = u32::from_le_bytes(*word) as usize;
            ((bit / 8) % BYTES, 1 << (bit % 8))
        })
    }

    /// Returns true only for a definitely new ID.
    pub(crate) fn insert(&mut self, oid: &Oid) -> bool {
        if self.bits.is_empty() {
            self.bits = vec![0; BYTES];
        }
        let mut new = false;
        for (byte, mask) in Self::positions(oid) {
            new |= self.bits[byte] & mask == 0;
            self.bits[byte] |= mask;
        }
        new
    }

    pub(crate) fn may_contain(&self, oid: &Oid) -> bool {
        !self.bits.is_empty()
            && Self::positions(oid).all(|(byte, mask)| self.bits[byte] & mask != 0)
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.bits.is_empty()
    }

    pub(crate) fn merge(&mut self, other: Self) {
        if self.is_empty() {
            *self = other;
        } else {
            for (byte, more) in self.bits.iter_mut().zip(other.bits) {
                *byte |= more;
            }
        }
    }

    /// The length and tag protect negative results against stale or
    /// malformed metadata. Callers must fall back when decoding fails.
    pub(crate) fn encode(&self, domain: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(32 + self.bits.len());
        bytes.extend_from_slice(tag(domain, &self.bits).as_bytes());
        bytes.extend_from_slice(&self.bits);
        bytes
    }

    pub(crate) fn decode(bytes: &[u8], domain: &[u8]) -> Option<Self> {
        let (stored, bits) = bytes.split_at_checked(32)?;
        ((bits.is_empty() || bits.len() == BYTES) && stored == tag(domain, bits).as_bytes()).then(
            || Self {
                bits: bits.to_vec(),
            },
        )
    }
}

fn tag(domain: &[u8], bits: &[u8]) -> blake3::Hash {
    blake3::Hasher::new()
        .update(b"gat oid filter v1")
        .update(domain)
        .update(bits)
        .finalize()
}
