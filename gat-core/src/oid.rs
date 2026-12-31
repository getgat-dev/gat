//! The pure content-oid value type: canonical hex parsing/formatting,
//! serde, ordering, and hashing semantics, with zero dependency on
//! filesystem state, cache layout, remote storage, rusqlite, or `OpenDAL`.
//! Fan-out/object-key layout (how an [`Oid`] maps onto a directory
//! structure or storage key) is a storage/I/O concern and lives in
//! `gat-io` instead.

/// Malformed content-ID text: not exactly 64 lowercase hexadecimal bytes.
/// This is a value-format error, independent of storage or filesystem state.
#[derive(Debug, thiserror::Error)]
pub enum OidFormatError {
    #[error("invalid oid `{hex}`: expected 64 hex characters, got {actual}")]
    WrongHexLength { hex: String, actual: usize },
    #[error("invalid oid `{hex}`: expected 64 lowercase hex characters")]
    NotLowercaseHex { hex: String },
}

/// A BLAKE3 content ID stored as 32 raw bytes. It is `Copy` and compact
/// enough for object sets used by garbage collection and transfers.
/// Ordering agrees with canonical lowercase hexadecimal ordering; hashing
/// uses the raw bytes, not their textual encoding.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Oid([u8; 32]);

impl Oid {
    /// Parses exactly 64 lowercase hexadecimal characters, the only textual
    /// form of an oid. Nothing is trimmed or case-folded; a caller reading
    /// lenient input must normalize it first.
    ///
    /// # Errors
    ///
    /// Returns [`OidFormatError`] for any other text.
    pub fn from_hex(hex: &str) -> Result<Self, OidFormatError> {
        let bytes = hex.as_bytes();
        if bytes.len() != 64 {
            return Err(OidFormatError::WrongHexLength {
                hex: hex.to_string(),
                actual: bytes.len(),
            });
        }
        crate::hex::decode(bytes)
            .map(Self)
            .ok_or_else(|| OidFormatError::NotLowercaseHex {
                hex: hex.to_string(),
            })
    }

    /// Wraps a raw 32-byte digest.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The raw 32-byte digest.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Shared allocation-free encoding for owned strings, formatting, and serde.
    pub(crate) fn encode_hex<'b>(&self, buf: &'b mut [u8; 64]) -> &'b str {
        crate::hex::encode_into(&self.0, buf);
        std::str::from_utf8(buf).expect("hex digits are always valid UTF-8")
    }

    /// The canonical hexadecimal text as an owned string. Formatting with
    /// [`std::fmt::Display`] or serializing encodes without allocating.
    #[must_use]
    pub fn to_hex(self) -> String {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_to_hex_call();
        self.encode_hex(&mut [0; 64]).to_owned()
    }
}

/// Counts [`Oid::to_hex`] calls, so a structural test can prove that a path
/// compares native oids without hex-encoding them. Behind the `test-support`
/// feature because other crates cannot see this crate's `cfg(test)` items.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static TO_HEX_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub fn record_to_hex_call() {
        TO_HEX_CALLS.with(|c| c.set(c.get() + 1));
    }

    /// Resets the counter and returns the count observed since the
    /// previous reset.
    #[allow(
        clippy::must_use_candidate,
        reason = "Reading also resets the test counter"
    )]
    pub fn take_to_hex_calls() -> usize {
        TO_HEX_CALLS.with(|c| c.replace(0))
    }
}

impl std::fmt::Display for Oid {
    /// Encodes straight into a stack buffer and writes the resulting
    /// `&str` -- unlike [`Self::to_hex`], this never allocates an owned
    /// `String` merely to hand it to the `Formatter`, since every hot
    /// serialization path (`gat.lock` row writing, in particular) formats
    /// an `Oid` this way once per row.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.encode_hex(&mut [0; 64]))
    }
}

/// Serializes as the same canonical, lowercase 64-character hex text
/// [`Oid::to_hex`] produces.
impl serde::Serialize for Oid {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.encode_hex(&mut [0; 64]))
    }
}

/// Deserializes via strict [`Oid::from_hex`], so malformed persisted text
/// (wrong length, non-hex, uppercase) fails deserialization instead of
/// being silently accepted or requiring a later unwrap/expect at the call
/// site.
impl<'de> serde::Deserialize<'de> for Oid {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        crate::serde_text::parse(deserializer, Self::from_hex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oid_hex_round_trips() {
        let hex = "0123456789abcdef".repeat(4);
        let oid = Oid::from_hex(&hex).unwrap();
        assert_eq!(oid.to_hex(), hex);
        assert_eq!(oid.to_string(), hex);
    }

    #[test]
    fn oid_from_hex_rejects_the_wrong_length() {
        assert!(Oid::from_hex("00").is_err());
        assert!(Oid::from_hex(&"0".repeat(63)).is_err());
        assert!(Oid::from_hex(&"0".repeat(65)).is_err());
    }

    #[test]
    fn oid_ordering_matches_hex_string_ordering() {
        let a = Oid::from_hex(&"00".repeat(32)).unwrap();
        let b = Oid::from_hex(&format!("01{}", "00".repeat(31))).unwrap();
        let ff = Oid::from_hex(&"ff".repeat(32)).unwrap();
        assert!(a < b);
        assert!(b < ff);
        let mut hexes = vec![ff.to_hex(), a.to_hex(), b.to_hex()];
        hexes.sort();
        let mut oids = [ff, a, b];
        oids.sort();
        assert_eq!(hexes, oids.iter().map(|o| o.to_hex()).collect::<Vec<_>>());
    }

    #[test]
    fn oid_from_hex_rejects_multibyte_unicode_without_panicking() {
        // 61 ASCII bytes + a 2-byte 'é' + 1 ASCII byte = 64 bytes total,
        // but only 63 chars, with non-hexadecimal content near the expected
        // length boundary.
        let mut hex = "0".repeat(61);
        hex.push('é');
        hex.push('0');
        assert_eq!(hex.len(), 64);
        assert!(Oid::from_hex(&hex).is_err());

        // A multibyte char right at the very start of the string.
        let mut hex2 = String::from("é");
        hex2.push_str(&"0".repeat(62));
        assert_eq!(hex2.len(), 64);
        assert!(Oid::from_hex(&hex2).is_err());

        // A multibyte char right at the very end of the string.
        let mut hex3 = "0".repeat(62);
        hex3.push('é');
        assert_eq!(hex3.len(), 64);
        assert!(Oid::from_hex(&hex3).is_err());
    }

    #[test]
    fn oid_from_hex_rejects_non_hex_and_uppercase() {
        // Non-hex ASCII characters.
        assert!(Oid::from_hex(&"g".repeat(64)).is_err());
        assert!(Oid::from_hex(&"z".repeat(64)).is_err());
        // Uppercase hex is not the canonical form and is rejected.
        assert!(Oid::from_hex(&"ABCDEF01".repeat(8)).is_err());
        assert!(Oid::from_hex(&format!("A{}", "0".repeat(63))).is_err());
    }
}
