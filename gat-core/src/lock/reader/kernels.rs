//! Bounded lowercase-hex decoding and path scanning through the first LF.

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(test)]
mod tests;
#[cfg(target_arch = "x86_64")]
mod x86;

use super::ValidatedLockFile;
use crate::lock::Result;
use std::borrow::Cow;
use std::ops::Range;

pub(super) struct RowScan {
    pub(super) oid: [u8; 32],
    /// Offset of the first LF, including any preceding framing CR in the field.
    pub(super) end: usize,
    /// Empty for a plain field. Otherwise starts at the first backslash or
    /// raw control and includes all such bytes, excluding the framing CR.
    pub(super) specials: Range<usize>,
    /// If true, the field has no raw controls and no empty, `.` or `..`
    /// components. Escape spelling still needs checking. A valid escape
    /// decodes to one control byte and cannot change the component structure.
    pub(super) components_valid: bool,
}

/// Feature-checked capability.
///
/// Invariant: a SIMD kernel exists only after runtime detection confirmed
/// its target feature on the running CPU. `Backend` is private, so only this
/// module and its children can construct a kernel, and each does so only
/// after the matching detection macro succeeds.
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
    pub(super) fn row(self, hash: &[u8; 64], path: &[u8]) -> Option<RowScan> {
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
fn scalar(hash: &[u8; 64], path: &[u8]) -> Option<RowScan> {
    let oid = crate::hex::decode::<32>(hash)?;
    let end = path.iter().position(|&b| b == b'\n')?;
    let field = path[..end].strip_suffix(b"\r").unwrap_or(&path[..end]);
    let first_special = field.iter().position(|&b| b < 32 || b == b'\\');
    Some(RowScan {
        oid,
        end,
        specials: first_special.unwrap_or(field.len())..field.len(),
        components_valid: false,
    })
}

/// With only the first special byte known, the field end bounds the search.
/// A framing CR alone gives an empty range.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
fn finish(oid: [u8; 32], path: &[u8], end: usize, first_special: Option<usize>) -> RowScan {
    let len = end - usize::from(path[..end].ends_with(b"\r"));
    RowScan {
        oid,
        end,
        specials: first_special.unwrap_or(len)..len,
        components_valid: false,
    }
}

/// Finish a vector scan bytewise from `pos`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
fn tail(
    oid: [u8; 32],
    path: &[u8],
    mut pos: usize,
    mut first_special: Option<usize>,
) -> Option<RowScan> {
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
