//! NEON row kernel. Loads and stores are bounded by fixed-size byte arrays.

use super::RowScan;
use super::simd::{Masks, scan};
use crate::lock::{Result, reader::ValidatedLockFile};
use std::arch::aarch64::{
    uint8x16_t, uint8x16x4_t, vandq_u8, vceqq_u8, vcltq_u8, vdupq_n_u8, vld1q_u8, vminvq_u8,
    vorrq_u8, vpaddq_u8, vqtbl4q_u8, vsliq_n_u8, vst1q_u8, vsubq_u8, vuzp1q_u8, vuzp2q_u8,
};
use std::borrow::Cow;

#[target_feature(enable = "neon")]
pub(super) fn decode_neon(source: Cow<'_, str>) -> Result<ValidatedLockFile<'_>> {
    ValidatedLockFile::decode_with(source, |hash, path| row_neon(hash, path))
}

#[allow(unsafe_code)]
#[inline]
#[target_feature(enable = "neon")]
fn load(bytes: &[u8; 16]) -> uint8x16_t {
    // SAFETY: vld1q_u8 needs only byte alignment and reads exactly the array.
    unsafe { vld1q_u8(bytes.as_ptr()) }
}

// A table index is the input byte minus '0'. TBL returns zero for every
// out-of-range index, including wrapped values. Mark valid nibbles in bit 7
// so an invalid byte is distinguishable from the digit '0'.
const HEX: [[u8; 16]; 4] = {
    let mut table = [[0; 16]; 4];
    let mut i = 0u8;
    while i < 64 {
        if let Some(value) = crate::hex::digit_value(b'0' + i) {
            table[i as usize / 16][i as usize % 16] = 0x80 | value;
        }
        i += 1;
    }
    table
};

#[inline]
#[target_feature(enable = "neon")]
fn pack(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
    // Insert the high nibbles into the odd bytes, discarding both markers.
    vsliq_n_u8::<4>(vuzp2q_u8(a, b), vuzp1q_u8(a, b))
}

#[allow(unsafe_code)]
#[inline]
#[target_feature(enable = "neon")]
pub(super) fn row_neon(hash: &[u8; 64], path: &[u8]) -> Option<RowScan> {
    let table = uint8x16x4_t(load(&HEX[0]), load(&HEX[1]), load(&HEX[2]), load(&HEX[3]));
    let decode = |block| vqtbl4q_u8(table, vsubq_u8(load(block), vdupq_n_u8(b'0')));
    let (blocks, _) = hash.as_chunks::<16>();
    let a = decode(&blocks[0]);
    let b = decode(&blocks[1]);
    let c = decode(&blocks[2]);
    let d = decode(&blocks[3]);
    if vminvq_u8(vandq_u8(vandq_u8(a, b), vandq_u8(c, d))) < 0x80 {
        return None;
    }
    let mut oid = [0; 32];
    let (halves, _) = oid.as_chunks_mut::<16>();
    // SAFETY: each byte-aligned store covers a distinct 16-byte half of the OID.
    unsafe {
        vst1q_u8(halves[0].as_mut_ptr(), pack(a, b));
        vst1q_u8(halves[1].as_mut_ptr(), pack(c, d));
    }
    scan(oid, path, |block: &[u8; 32]| {
        let (halves, _) = block.as_chunks::<16>();
        classify(load(&halves[0]), load(&halves[1]))
    })
}

#[allow(unsafe_code)]
#[inline]
#[target_feature(enable = "neon")]
fn classify(lo: uint8x16_t, hi: uint8x16_t) -> Masks {
    // NEON has no movemask. Assign each lane its bit within a group of
    // eight, then sum adjacent pairs three times for all four masks together.
    let bits = load(&[1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128]);
    let mask = |a, b| vpaddq_u8(vandq_u8(a, bits), vandq_u8(b, bits));
    let slash = vdupq_n_u8(b'/');
    let control = |x| vcltq_u8(x, vdupq_n_u8(32));
    let escape = |x| vceqq_u8(x, vdupq_n_u8(b'\\'));
    let separator = |x| vceqq_u8(x, slash);
    let dot_or_slash = |x| separator(vorrq_u8(x, vdupq_n_u8(1)));
    let escapes = vpaddq_u8(mask(control(lo), control(hi)), mask(escape(lo), escape(hi)));
    let components = vpaddq_u8(
        mask(separator(lo), separator(hi)),
        mask(dot_or_slash(lo), dot_or_slash(hi)),
    );
    let packed = vpaddq_u8(escapes, components);
    let mut masks = [[0; 4]; 4];
    // SAFETY: the four contiguous byte arrays hold exactly 16 lanes.
    unsafe { vst1q_u8(masks.as_mut_ptr().cast(), packed) };
    let [controls, backslashes, slashes, dots_or_slashes] = masks.map(u32::from_le_bytes);
    Masks {
        controls,
        backslashes,
        slashes,
        dots_or_slashes,
    }
}
