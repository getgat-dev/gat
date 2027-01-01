//! Bounded lowercase-hex decoding and path scanning through the first LF.

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod simd;
#[cfg(test)]
mod tests;
#[cfg(target_arch = "x86_64")]
mod x86;

use super::{Input, LockFileDecoder, ValidatedLockFile};
use crate::lock::Result;
use std::borrow::Cow;
use std::ops::Range;

pub(super) struct RowScan {
    pub(super) oid: [u8; 32],
    /// Byte range of the LF or CRLF immediately after the path field.
    pub(super) terminator: Range<usize>,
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
/// Invariant: a SIMD kernel exists only where its target feature is part of
/// the architecture's baseline or was detected on the running CPU. `Backend`
/// is private, so only this module and its children can construct a kernel.
#[derive(Clone, Copy)]
pub(super) struct Kernel(Backend);

#[derive(Clone, Copy)]
enum Backend {
    #[cfg(any(test, not(target_arch = "x86_64")))]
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
            Self(if std::is_x86_feature_detected!("avx2") {
                Backend::Avx2
            } else {
                Backend::Sse2
            })
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            #[cfg(target_arch = "aarch64")]
            if std::arch::is_aarch64_feature_detected!("neon") {
                return Self(Backend::Neon);
            }
            Self(Backend::Scalar)
        }
    }

    pub(super) fn decode(self, source: Cow<'_, str>) -> Result<ValidatedLockFile<'_>> {
        let mut decoder = LockFileDecoder::default();
        self.append(&mut decoder, Input::Retained(&source))?;
        decoder.into_file(source)
    }

    /// Dispatch once per input block, outside the monomorphized row loop.
    #[allow(unsafe_code)]
    pub(super) fn append(self, decoder: &mut LockFileDecoder, input: Input<'_>) -> Result<()> {
        match self.0 {
            #[cfg(any(test, not(target_arch = "x86_64")))]
            Backend::Scalar => decoder.append_with(input, scalar),
            #[cfg(target_arch = "x86_64")]
            // SAFETY: SSE2 is part of the x86_64 baseline.
            Backend::Sse2 => unsafe { x86::decode_sse2(decoder, input) },
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the `Kernel` invariant guarantees AVX2 was detected.
            Backend::Avx2 => unsafe { x86::decode_avx2(decoder, input) },
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the `Kernel` invariant guarantees NEON was detected.
            Backend::Neon => unsafe { aarch64::decode_neon(decoder, input) },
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
            // SAFETY: SSE2 is part of the x86_64 baseline.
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

#[cfg(any(test, not(target_arch = "x86_64")))]
fn scalar(hash: &[u8; 64], path: &[u8]) -> Option<RowScan> {
    let oid = crate::hex::decode::<32>(hash)?;
    // LF is a control. On plain rows the first scan reaches the LF or
    // framing CR, so the second search only inspects the line ending.
    let first = path.iter().position(|&b| b < 32 || b == b'\\')?;
    let end = first + path[first..].iter().position(|&b| b == b'\n')?;
    Some(finish(oid, path, end, first))
}

/// With only the first special byte known, the field end bounds the search.
/// A framing CR or LF alone gives an empty range.
#[inline]
fn finish(oid: [u8; 32], path: &[u8], end: usize, first_special: usize) -> RowScan {
    let len = end - usize::from(path[..end].ends_with(b"\r"));
    RowScan {
        oid,
        terminator: len..end + 1,
        specials: first_special..len,
        components_valid: false,
    }
}
