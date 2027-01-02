//! Canonical lowercase hexadecimal, the only digest spelling Gat persists.
//! Uppercase digits are rejected so every value has exactly one spelling.

/// The value of one lowercase hexadecimal digit.
pub(crate) const fn digit_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Decodes one lowercase digit pair into its byte.
#[must_use]
pub const fn decode_pair(hi: u8, lo: u8) -> Option<u8> {
    match (digit_value(hi), digit_value(lo)) {
        (Some(hi), Some(lo)) => Some((hi << 4) | lo),
        _ => None,
    }
}

/// Decodes exactly `2 * N` lowercase hexadecimal bytes.
#[must_use]
pub fn decode<const N: usize>(hex: &[u8]) -> Option<[u8; N]> {
    let (pairs, []) = hex.as_chunks::<2>() else {
        return None;
    };
    if pairs.len() != N {
        return None;
    }
    let mut out = [0; N];
    for (byte, &[hi, lo]) in out.iter_mut().zip(pairs) {
        *byte = decode_pair(hi, lo)?;
    }
    Some(out)
}

/// The two lowercase digits spelling `byte`.
#[must_use]
pub const fn encode_byte(byte: u8) -> [u8; 2] {
    // Arithmetic on the two nibbles lets the compiler vectorize encode_into.
    const fn digit(n: u8) -> u8 {
        if n < 10 { b'0' + n } else { b'a' + (n - 10) }
    }
    [digit(byte >> 4), digit(byte & 15)]
}

/// Writes the ASCII spelling of `bytes` into the first `2 * bytes.len()`
/// bytes of `out`.
///
/// # Panics
///
/// Panics if `out` is shorter than `2 * bytes.len()`.
pub fn encode_into(bytes: &[u8], out: &mut [u8]) {
    let pairs = out[..2 * bytes.len()].as_chunks_mut::<2>().0;
    for (pair, &byte) in pairs.iter_mut().zip(bytes) {
        *pair = encode_byte(byte);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_round_trips_through_its_lowercase_spelling() {
        for byte in 0..=u8::MAX {
            let [hi, lo] = encode_byte(byte);
            assert_eq!([hi, lo], *format!("{byte:02x}").as_bytes(), "byte {byte}");
            assert_eq!(decode_pair(hi, lo), Some(byte));
        }
    }

    #[test]
    fn decode_rejects_uppercase_non_hex_and_wrong_lengths() {
        assert_eq!(decode::<2>(b"0aff"), Some([0x0a, 0xff]));
        for invalid in [&b"0AFF"[..], b"0gff", b"0af", b"0affee", b""] {
            assert_eq!(decode::<2>(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn encode_into_writes_only_the_spelled_prefix() {
        let mut out = [b'-'; 6];
        encode_into(&[0x01, 0xab], &mut out);
        assert_eq!(&out, b"01ab--");
    }
}
