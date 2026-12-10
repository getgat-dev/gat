//! Bounded lowercase-hex decoding and first-LF scanning.
//!
//! The flag reports controls/backslashes before LF, except a single framing CR
//! immediately before LF. It does not certify UTF-8 or canonical path segments.

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(test)]
mod tests;
#[cfg(target_arch = "x86_64")]
mod x86;

use super::ValidatedLockFile;
use crate::lock::Result;
use std::borrow::Cow;

type DecodedRow = Option<([u8; 32], usize, bool)>;

/// Feature-checked capability.
///
/// Invariant: a SIMD backend exists only after runtime detection confirmed
/// its target feature on the running CPU. `Backend` is private, so only this
/// module and its children can construct one, and each does so solely behind
/// the matching detection macro.
#[derive(Clone, Copy)]
pub(super) struct Kernel(Backend);

#[derive(Clone, Copy)]
enum Backend {
    Scalar,
    #[cfg(target_arch = "x86_64")]
    Sse2,
    #[cfg(target_arch = "x86_64")]
    Avx2,
    #[cfg(target_arch = "aarch64")]
    Neon,
}

impl Kernel {
    pub(super) fn selected() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") {
                return Self(Backend::Avx2);
            }
            if std::is_x86_feature_detected!("sse2") {
                return Self(Backend::Sse2);
            }
        }
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("neon") {
            return Self(Backend::Neon);
        }
        Self(Backend::Scalar)
    }

    /// Decode a whole document with this backend. Dispatch happens once per
    /// document, outside the monomorphized row loop.
    #[allow(unsafe_code)]
    pub(super) fn decode(self, source: Cow<'_, str>) -> Result<ValidatedLockFile<'_>> {
        match self.0 {
            Backend::Scalar => ValidatedLockFile::decode_with(source, scalar),
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the `Kernel` invariant guarantees SSE2 was detected.
            Backend::Sse2 => unsafe { x86::decode_sse2(source) },
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the `Kernel` invariant guarantees AVX2 was detected.
            Backend::Avx2 => unsafe { x86::decode_avx2(source) },
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the `Kernel` invariant guarantees NEON was detected.
            Backend::Neon => unsafe { aarch64::decode_neon(source) },
        }
    }

    #[cfg(test)]
    pub(super) const fn scalar() -> Self {
        Self(Backend::Scalar)
    }

    #[cfg(test)]
    #[allow(unsafe_code)]
    pub(super) fn row(self, hash: &[u8; 64], path: &[u8]) -> DecodedRow {
        match self.0 {
            Backend::Scalar => scalar(hash, path),
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the `Kernel` invariant guarantees SSE2 was detected.
            Backend::Sse2 => unsafe { x86::row_sse2(hash, path) },
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the `Kernel` invariant guarantees AVX2 was detected.
            Backend::Avx2 => unsafe { x86::row_avx2(hash, path) },
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the `Kernel` invariant guarantees NEON was detected.
            Backend::Neon => unsafe { aarch64::row_neon(hash, path) },
        }
    }
}

/// Independent scalar oracle: decode the digest, then inspect exactly the current row.
fn scalar(hash: &[u8; 64], path: &[u8]) -> DecodedRow {
    let oid = crate::hex::decode::<32>(hash)?;
    let end = path.iter().position(|&b| b == b'\n')?;
    let field = path[..end].strip_suffix(b"\r").unwrap_or(&path[..end]);
    Some((oid, end, field.iter().any(|&b| b < 32 || b == b'\\')))
}

/// Build the row result for the first LF at `end`, given the index of the
/// first control or backslash before it. A lone CR at `end - 1` is the
/// framing CR the scalar oracle strips, so it alone does not count.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
fn finish(
    oid: [u8; 32],
    path: &[u8],
    end: usize,
    first_special: Option<usize>,
) -> ([u8; 32], usize, bool) {
    let has_special = first_special.is_some_and(|i| i + 1 != end || path[i] != b'\r');
    (oid, end, has_special)
}

/// Finish a vector scan bytewise from `pos`, where fewer than one vector of
/// `path` remains.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
fn tail(
    oid: [u8; 32],
    path: &[u8],
    mut pos: usize,
    mut first_special: Option<usize>,
) -> DecodedRow {
    while pos < path.len() {
        let byte = path[pos];
        if byte == b'\n' {
            return Some(finish(oid, path, pos, first_special));
        }
        if first_special.is_none() && (byte < 32 || byte == b'\\') {
            first_special = Some(pos);
        }
        pos += 1;
    }
    None
}
