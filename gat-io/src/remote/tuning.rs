//! Tuning constants for size-aware network uploads.
//!
//! These are internal constants, not user-facing configuration: no `gat.yaml`
//! field or CLI flag changes any of them.
//!
//! The per-object concurrency rule is deliberately fixed rather than
//! computed from how many objects happen to be active: large objects request
//! [`PART_CONCURRENCY`] parts, falling back to sequential execution when the
//! complete retained-buffer envelope cannot fit. The operation-scoped physical
//! request budget in `gat_engine::remote_executor` separately caps aggregate
//! HTTP requests across all operators, while the logical object-job budget
//! caps how many transfer jobs may be active.

use gat_core::endpoint::RemoteScheme;
use std::num::NonZeroU64;

/// Bound upload buffers while retaining a byte to detect growth of tiny sources.
pub(crate) fn upload_buffer_bytes(size: u64) -> usize {
    usize::try_from(size.saturating_add(1))
        .unwrap_or(usize::MAX)
        .min(super::TRANSFER_CHUNK_SIZE)
}

/// Part size, raised only as far as the provider's part limit requires and
/// clamped to the backend's effective bounds. An object that fits in one part
/// is written in one request. The effective value also determines the payload
/// reservation.
const NETWORK_PART_SIZE: usize = 8 * 1024 * 1024;

/// Uploads at or above this size send [`PART_CONCURRENCY`] parts at once.
/// Smaller ones send one after another: object-level parallelism already runs
/// many of them.
const LARGE_OBJECT_THRESHOLD: u64 = 64 * 1024 * 1024;

/// The fixed intra-object part concurrency every large object
/// upload requests, subject to the operation's payload-buffer reservation.
/// The aggregate physical HTTP request ceiling is owned separately by the
/// operation-scoped remote request budget.
const PART_CONCURRENCY: usize = 4;

/// The most parts `scheme` accepts in one upload. Gat's conditional GCS writes
/// use a resumable upload, which has no part limit.
pub(super) const fn max_upload_parts(scheme: RemoteScheme) -> Option<NonZeroU64> {
    match scheme {
        RemoteScheme::S3 | RemoteScheme::Oss => NonZeroU64::new(10_000),
        RemoteScheme::Azblob => NonZeroU64::new(50_000),
        RemoteScheme::Gcs | RemoteScheme::File => None,
    }
}

/// Select a positive part size that fits `size` bytes into `max_parts` parts
/// within the backend's effective bounds.
///
/// # Errors
/// A capability error for inconsistent backend bounds, and a payload limit for
/// an object too large for the provider's part count and size.
pub(super) fn part_size(
    size: u64,
    cap: opendal::Capability,
    max_parts: Option<NonZeroU64>,
) -> Result<usize, super::RemoteError> {
    // A limit beyond the address space cannot constrain an in-memory part.
    let bytes = |bytes: u64| usize::try_from(bytes).unwrap_or(usize::MAX);
    let min = cap.write_multi_min_size().map_or(1, bytes);
    let max = cap.write_multi_max_size().map_or(usize::MAX, bytes);
    if min > max {
        return Err(super::RemoteError::UnsupportedCapability {
            capability: super::RemoteCapability::MultipartChunkBounds,
        });
    }
    let required = max_parts.map_or(1, |parts| bytes(size.div_ceil(parts.get())));
    if required > max {
        return Err(super::RemoteError::PayloadLimitExceeded {
            required_bytes: required,
            limit_bytes: max,
        });
    }
    // Some providers accept only parts of whole 256 KiB units.
    let aligned = required
        .checked_next_multiple_of(super::TRANSFER_CHUNK_SIZE)
        .unwrap_or(usize::MAX);
    Ok(NETWORK_PART_SIZE.max(aligned).clamp(min, max))
}

/// How many parts of one `size`-byte object to send at once. A resumable
/// upload, the only kind without a part limit, is sequential.
pub(super) const fn part_concurrency(size: u64, max_parts: Option<NonZeroU64>) -> usize {
    if size >= LARGE_OBJECT_THRESHOLD && max_parts.is_some() {
        PART_CONCURRENCY
    } else {
        1
    }
}

/// The payload retained while uploading `size` bytes in parts of `part` bytes.
///
/// Each part is one contiguous buffer that every layer shares. At once there
/// are at most the parts in flight, the part `OpenDAL` holds back until more
/// data follows, the part being handed to it, and the part read ahead. A
/// sequential multipart upload sends the held-back part itself, while a
/// resumable one keeps two. The object bounds them all, with one byte to
/// detect that it grew.
pub(super) fn upload_reservation(
    size: u64,
    part: usize,
    concurrent: usize,
    max_parts: Option<NonZeroU64>,
) -> usize {
    let parts = match (concurrent, max_parts) {
        (1, Some(_)) => 3,
        (1, None) => 4,
        _ => concurrent + 3,
    };
    part.saturating_mul(parts)
        .min(usize::try_from(size.saturating_add(1)).unwrap_or(usize::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const S3_PARTS: Option<NonZeroU64> = max_upload_parts(RemoteScheme::S3);

    fn bounds(min: Option<u64>, max: Option<u64>) -> opendal::Capability {
        opendal::Capability::new()
            .with_write_multi_min_size(min)
            .with_write_multi_max_size(max)
    }

    #[test]
    fn only_large_multipart_uploads_send_parts_concurrently() {
        for (size, max_parts, expected) in [
            (LARGE_OBJECT_THRESHOLD - 1, S3_PARTS, 1),
            (LARGE_OBJECT_THRESHOLD, S3_PARTS, PART_CONCURRENCY),
            (LARGE_OBJECT_THRESHOLD, None, 1),
        ] {
            assert_eq!(part_concurrency(size, max_parts), expected);
        }
    }

    #[test]
    fn a_reservation_never_exceeds_the_object() {
        for (size, concurrent, max_parts, expected) in [
            (0, 1, S3_PARTS, 1),
            (2 * MIB, 1, S3_PARTS, 2 * MIB + 1),
            (9 * MIB, 1, S3_PARTS, 9 * MIB + 1),
            (63 * MIB, 1, S3_PARTS, 24 * MIB),
            (63 * MIB, 1, None, 32 * MIB),
            (1024 * MIB, 4, S3_PARTS, 56 * MIB),
        ] {
            assert_eq!(
                upload_reservation(size, NETWORK_PART_SIZE, concurrent, max_parts) as u64,
                expected
            );
        }
    }

    #[test]
    fn part_size_respects_the_backend_bounds() {
        let default = NETWORK_PART_SIZE as u64;
        for (min, max, expected) in [
            (None, None, default),
            (None, Some(default / 2), default / 2),
            (Some(2 * default), None, 2 * default),
            (Some(0), Some(1), 1),
        ] {
            assert_eq!(
                part_size(LARGE_OBJECT_THRESHOLD, bounds(min, max), None).unwrap() as u64,
                expected
            );
        }
        assert!(matches!(
            part_size(1, bounds(Some(8), Some(4)), None),
            Err(super::super::RemoteError::UnsupportedCapability {
                capability: super::super::RemoteCapability::MultipartChunkBounds
            })
        ));
    }

    #[test]
    fn upload_parts_grow_to_fit_the_provider_part_limit() {
        const GIB: u64 = 1024 * MIB;
        let cap = bounds(Some(5 * MIB), Some(5 * GIB));
        for scheme in [RemoteScheme::S3, RemoteScheme::Oss, RemoteScheme::Azblob] {
            let max_parts = max_upload_parts(scheme).unwrap();
            // The largest object that fits parts of the default size.
            let default = max_parts.get() * NETWORK_PART_SIZE as u64;
            for size in [LARGE_OBJECT_THRESHOLD, default, default + 1, 410 * GIB] {
                let part = part_size(size, cap, Some(max_parts)).unwrap();
                assert!(size.div_ceil(part as u64) <= max_parts.get(), "{size}");
                assert_eq!(part as u64 % MIB, 0);
                assert_eq!(part == NETWORK_PART_SIZE, size <= default, "{size}");
            }
        }
        assert_eq!(max_upload_parts(RemoteScheme::Gcs), None);
    }

    #[test]
    fn an_object_beyond_the_largest_part_and_part_count_fails_before_upload() {
        let max = 16 * MIB;
        let cap = bounds(None, Some(max));
        let parts = NonZeroU64::new(10);
        assert_eq!(part_size(10 * max, cap, parts).unwrap() as u64, max);
        assert!(matches!(
            part_size(10 * max + 1, cap, parts),
            Err(super::super::RemoteError::PayloadLimitExceeded { .. })
        ));
    }
}
