//! Shared path grammar for SIMD backends. Each mask uses bit i for byte i
//! in a 16- or 32-byte block, with unused bits cleared.

use super::{RowScan, finish};
use std::ops::Range;

pub(super) struct Masks {
    pub(super) controls: u32,
    pub(super) backslashes: u32,
    pub(super) slashes: u32,
    // ASCII '.' and '/' differ only in the low bit.
    pub(super) dots_or_slashes: u32,
}

// Only a separator immediately after the field start, a slash or a dot
// needs a closer look. Inspect at most three preceding bytes, including
// across block boundaries, so names like "clip.../" stay on the fast path.
#[inline]
fn valid_component_ends(path: &[u8], offset: usize, mut ends: u32) -> bool {
    while ends != 0 {
        let end = offset + ends.trailing_zeros() as usize;
        // Removing at most two dots leaves a nonempty name for both
        // "..." and "clip.", but empties "." and "..".
        let head = match &path[..end] {
            [prefix @ .., b'.', b'.'] | [prefix @ .., b'.'] => prefix,
            prefix => prefix,
        };
        if head.is_empty() || head.ends_with(b"/") {
            return false;
        }
        ends &= ends - 1;
    }
    true
}

// Keep only the first and last escape markers, regardless of the path length.
#[inline]
fn include_escapes(specials: &mut Range<usize>, offset: usize, escapes: u32) {
    if escapes == 0 {
        return;
    }
    if Range::is_empty(specials) {
        specials.start = offset + escapes.trailing_zeros() as usize;
    }
    specials.end = offset + (u32::BITS - escapes.leading_zeros()) as usize;
}

// Inline into the feature-enabled caller so classification stays in the loop.
#[allow(clippy::inline_always)]
#[inline(always)]
pub(super) fn scan<const N: usize>(
    oid: [u8; 32],
    path: &[u8],
    classify: impl Fn(&[u8; N]) -> Masks,
) -> Option<RowScan> {
    let mut rest = path;
    let mut carry = 1;
    let mut components_valid = true;
    let mut specials = 0..0;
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

        // Carry the last lane into the next block. Treat the field start
        // as a virtual slash and the first control as a separator.
        let follows = (masks.dots_or_slashes << 1) | carry;
        let candidates = follows & (masks.slashes | masks.controls);
        let offset = path.len() - rest.len();
        if candidates | masks.backslashes != 0 {
            // Include the first control but ignore all later lanes. With
            // no controls the wrapping subtraction selects every lane.
            let through = masks.controls ^ masks.controls.wrapping_sub(1);
            components_valid &= valid_component_ends(path, offset, candidates & through);
            include_escapes(&mut specials, offset, masks.backslashes & through);
        }
        if masks.controls != 0 {
            let at = offset + masks.controls.trailing_zeros() as usize;
            let terminator = match path.get(at)? {
                b'\n' => at..at + 1,
                b'\r' if path.get(at + 1) == Some(&b'\n') => at..at + 2,
                // Still find the LF before reporting a raw control. Preserve
                // any earlier backslash as the first special byte.
                _ => {
                    let first = if specials.is_empty() {
                        at
                    } else {
                        specials.start
                    };
                    let end = at + path[at..].iter().position(|&b| b == b'\n')?;
                    return Some(finish(oid, path, end, first));
                }
            };
            return Some(RowScan {
                oid,
                terminator,
                specials,
                components_valid,
            });
        }
        carry = masks.dots_or_slashes >> (N - 1);
        rest = rest.get(N..)?;
    }
}
