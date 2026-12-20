//! SSE2 and AVX2 row kernels. Loads and stores are unaligned and bounded by
//! fixed-size digest arrays and path blocks.

use super::{RowScan, tail};
use crate::lock::{Result, reader::ValidatedLockFile};
use std::arch::x86_64::{
    __m128i, __m256i, _mm_add_epi8, _mm_adds_epu8, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128,
    _mm_min_epu8, _mm_movemask_epi8, _mm_or_si128, _mm_packus_epi16, _mm_set1_epi8, _mm_set1_epi16,
    _mm_slli_epi16, _mm_srli_epi16, _mm_storeu_si128, _mm_sub_epi8, _mm256_add_epi8,
    _mm256_adds_epu8, _mm256_and_si256, _mm256_cmpeq_epi8, _mm256_loadu_si256,
    _mm256_maddubs_epi16, _mm256_min_epu8, _mm256_movemask_epi8, _mm256_or_si256,
    _mm256_packus_epi16, _mm256_permute4x64_epi64, _mm256_set1_epi8, _mm256_set1_epi16,
    _mm256_storeu_si256, _mm256_sub_epi8,
};
use std::borrow::Cow;

/// # Safety
///
/// The running CPU must support AVX2.
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn decode_avx2(source: Cow<'_, str>) -> Result<ValidatedLockFile<'_>> {
    // SAFETY: AVX2 support, the only obligation of `row_avx2`, is this
    // function's own precondition and holds for every row it decodes.
    ValidatedLockFile::decode_with(source, |hash, path| unsafe { row_avx2(hash, path) })
}

/// # Safety
///
/// The running CPU must support SSE2.
#[allow(unsafe_code)]
#[target_feature(enable = "sse2")]
pub(super) unsafe fn decode_sse2(source: Cow<'_, str>) -> Result<ValidatedLockFile<'_>> {
    // SAFETY: SSE2 support, the only obligation of `row_sse2`, is this
    // function's own precondition and holds for every row it decodes.
    ValidatedLockFile::decode_with(source, |hash, path| unsafe { row_sse2(hash, path) })
}

// After wrapping subtraction, only 0..=9 and 0..=5 are valid in the
// respective ranges. Unsigned saturating addition sets the top bit for
// every value outside the range, including bytes below its lower bound.
// AND the two flags to reject bytes outside both ranges.
const DIGIT_BIAS: i8 = i8::MAX - 9;
const LETTER_BIAS: i8 = i8::MAX - 5;

#[inline]
#[target_feature(enable = "avx2")]
fn hex32(x: __m256i) -> (__m256i, __m256i) {
    let digit = _mm256_sub_epi8(x, _mm256_set1_epi8(b'0' as i8));
    let letter = _mm256_sub_epi8(x, _mm256_set1_epi8(b'a' as i8));
    let invalid = _mm256_and_si256(
        _mm256_adds_epu8(digit, _mm256_set1_epi8(DIGIT_BIAS)),
        _mm256_adds_epu8(letter, _mm256_set1_epi8(LETTER_BIAS)),
    );
    // For digits the letter offset wrapped high. For letters the digit
    // offset is at least 49. The smaller value is the decoded nibble.
    let nibbles = _mm256_min_epu8(digit, _mm256_add_epi8(letter, _mm256_set1_epi8(10)));
    (nibbles, invalid)
}

/// # Safety
///
/// The running CPU must support AVX2.
#[allow(unsafe_code)]
#[inline]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn row_avx2(hash: &[u8; 64], path: &[u8]) -> Option<RowScan> {
    // SAFETY: the two loads cover exactly the 64-byte digest, the store
    // covers the 32-byte OID, and each path load reads one complete array.
    unsafe {
        let (n0, bad0) = hex32(_mm256_loadu_si256(hash.as_ptr().cast()));
        let (n1, bad1) = hex32(_mm256_loadu_si256(hash.as_ptr().add(32).cast()));
        if _mm256_movemask_epi8(_mm256_or_si256(bad0, bad1)) != 0 {
            return None;
        }
        // Adjacent nibbles become 16*high + low. Values cannot saturate.
        let weights = _mm256_set1_epi16(0x0110);
        let packed = _mm256_packus_epi16(
            _mm256_maddubs_epi16(n0, weights),
            _mm256_maddubs_epi16(n1, weights),
        );
        // packus is lane-local. Restore groups [0, 2, 1, 3].
        let packed = _mm256_permute4x64_epi64::<0xD8>(packed);
        let mut oid = [0; 32];
        _mm256_storeu_si256(oid.as_mut_ptr().cast(), packed);
        scan(oid, path, |block: &[u8; 32]| {
            let x = _mm256_loadu_si256(block.as_ptr().cast());
            let slash = _mm256_set1_epi8(b'/' as i8);
            let mask = |v| _mm256_movemask_epi8(v).cast_unsigned();
            Masks {
                controls: mask(_mm256_cmpeq_epi8(
                    _mm256_min_epu8(x, _mm256_set1_epi8(31)),
                    x,
                )),
                backslashes: mask(_mm256_cmpeq_epi8(x, _mm256_set1_epi8(b'\\' as i8))),
                slashes: mask(_mm256_cmpeq_epi8(x, slash)),
                dots_or_slashes: mask(_mm256_cmpeq_epi8(
                    _mm256_or_si256(x, _mm256_set1_epi8(1)),
                    slash,
                )),
            }
        })
    }
}

#[inline]
#[target_feature(enable = "sse2")]
fn hex16(x: __m128i) -> (__m128i, __m128i) {
    let digit = _mm_sub_epi8(x, _mm_set1_epi8(b'0' as i8));
    let letter = _mm_sub_epi8(x, _mm_set1_epi8(b'a' as i8));
    let invalid = _mm_and_si128(
        _mm_adds_epu8(digit, _mm_set1_epi8(DIGIT_BIAS)),
        _mm_adds_epu8(letter, _mm_set1_epi8(LETTER_BIAS)),
    );
    let nibbles = _mm_min_epu8(digit, _mm_add_epi8(letter, _mm_set1_epi8(10)));
    // Even bytes hold high nibbles, odd bytes low nibbles. Convert to words
    // before packing, using SSE2 only (no SSSE3 multiply-add dependency).
    let pairs = _mm_or_si128(
        _mm_slli_epi16::<4>(_mm_and_si128(nibbles, _mm_set1_epi16(15))),
        _mm_srli_epi16::<8>(nibbles),
    );
    (pairs, invalid)
}

/// # Safety
///
/// The running CPU must support SSE2.
#[allow(unsafe_code)]
#[inline]
#[target_feature(enable = "sse2")]
pub(super) unsafe fn row_sse2(hash: &[u8; 64], path: &[u8]) -> Option<RowScan> {
    // SAFETY: the four loads cover exactly the 64-byte digest, the two stores
    // cover the 32-byte OID, and each path load reads one complete array.
    unsafe {
        let (p0, bad0) = hex16(_mm_loadu_si128(hash.as_ptr().cast()));
        let (p1, bad1) = hex16(_mm_loadu_si128(hash.as_ptr().add(16).cast()));
        let (p2, bad2) = hex16(_mm_loadu_si128(hash.as_ptr().add(32).cast()));
        let (p3, bad3) = hex16(_mm_loadu_si128(hash.as_ptr().add(48).cast()));
        let invalid = _mm_or_si128(_mm_or_si128(bad0, bad1), _mm_or_si128(bad2, bad3));
        if _mm_movemask_epi8(invalid) != 0 {
            return None;
        }
        let mut oid = [0; 32];
        _mm_storeu_si128(oid.as_mut_ptr().cast(), _mm_packus_epi16(p0, p1));
        _mm_storeu_si128(oid.as_mut_ptr().add(16).cast(), _mm_packus_epi16(p2, p3));
        scan(oid, path, |block: &[u8; 16]| {
            let x = _mm_loadu_si128(block.as_ptr().cast());
            let slash = _mm_set1_epi8(b'/' as i8);
            let mask = |v| _mm_movemask_epi8(v).cast_unsigned();
            Masks {
                controls: mask(_mm_cmpeq_epi8(_mm_min_epu8(x, _mm_set1_epi8(31)), x)),
                backslashes: mask(_mm_cmpeq_epi8(x, _mm_set1_epi8(b'\\' as i8))),
                slashes: mask(_mm_cmpeq_epi8(x, slash)),
                dots_or_slashes: mask(_mm_cmpeq_epi8(_mm_or_si128(x, _mm_set1_epi8(1)), slash)),
            }
        })
    }
}

struct Masks {
    controls: u32,
    backslashes: u32,
    slashes: u32,
    // ASCII '.' and '/' differ only in the low bit.
    dots_or_slashes: u32,
}

// Inline into the feature-enabled caller so classification stays in the loop.
#[allow(clippy::inline_always)]
#[inline(always)]
fn scan<const N: usize>(
    oid: [u8; 32],
    path: &[u8],
    classify: impl Fn(&[u8; N]) -> Masks,
) -> Option<RowScan> {
    let mut rest = path;
    let mut carry = 1;
    let mut suspect = 0;
    let mut escapes = 0;
    loop {
        let mut padded;
        let block = if let Some(block) = rest.first_chunk::<N>() {
            block
        } else {
            // Only the final fragment needs a copy. The first padded zero
            // stops the scan, and path.get below rejects a missing LF.
            padded = [0; N];
            padded[..rest.len()].copy_from_slice(rest);
            &padded
        };
        let masks = classify(block);

        // Every empty, "." or ".." component ends at a slash or terminator
        // immediately after the field start, a slash or a dot. Carry that
        // predecessor across blocks. A name ending in a dot also triggers
        // the full validator, which can accept it.
        let follows = (masks.dots_or_slashes << 1) | carry;
        let check = follows & (masks.slashes | masks.controls);
        if masks.controls != 0 {
            let at = path.len() - rest.len() + masks.controls.trailing_zeros() as usize;
            let end = match path.get(at)? {
                b'\n' => at,
                b'\r' if path.get(at + 1) == Some(&b'\n') => at + 1,
                // This raw control already forces decoding, regardless of earlier
                // backslashes. Still find the LF before reporting a path error.
                _ => return tail(oid, path, at, None),
            };
            // Include the terminator in the boundary check, but ignore all
            // lanes from subsequent rows.
            let through = masks.controls ^ (masks.controls - 1);
            return Some(RowScan {
                oid,
                end,
                has_special: (escapes | (masks.backslashes & through)) != 0,
                components_valid: (suspect | (check & through)) == 0,
            });
        }
        suspect |= check;
        escapes |= masks.backslashes;
        carry = masks.dots_or_slashes >> (N - 1);
        rest = rest.get(N..)?;
    }
}
