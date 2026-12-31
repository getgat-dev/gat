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

/// Multipart part size, raised only as far as the provider's part limit
/// requires and clamped to the backend's effective bounds. The effective value also determines the payload reservation.
const NETWORK_CHUNK_SIZE: usize = 8 * 1024 * 1024;

/// Uploads at or above this size use opendal's multipart-concurrent
/// path (`NETWORK_CHUNK_SIZE` chunks, [`PART_CONCURRENCY`] parts);
/// objects below it use a single sequential stream with concurrency 1.
/// `file://` remotes are exempt from this distinction entirely (see
/// the remote capability contract, which does not require
/// `write_can_multi` for `file://`).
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

/// Select a positive chunk size that fits `size` bytes into `max_parts` parts
/// within the backend's effective bounds.
fn multipart_chunk(
    size: u64,
    cap: opendal::Capability,
    max_parts: Option<NonZeroU64>,
) -> Result<usize, super::RemoteError> {
    // A limit beyond the address space cannot constrain an in-memory chunk.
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
    Ok(NETWORK_CHUNK_SIZE.max(aligned).clamp(min, max))
}

/// Decides the [`opendal::options::WriteOptions`] gat's push path should
/// use for uploading an object of `size` bytes, given the destination
/// operator's effective capability.
///
/// Only network uploads use this policy. Objects below
/// [`LARGE_OBJECT_THRESHOLD`] get the sequential default (`concurrent: 1`):
/// object-level parallelism already runs many small objects, one stream
/// each, without paying multipart overhead. Objects at/above the threshold request
/// parts of at least `NETWORK_CHUNK_SIZE` (see `multipart_chunk`) with
/// [`PART_CONCURRENCY`] parts -- falling back to sequential if the
/// operator doesn't support multipart writes at all, rather than
/// attempting unsupported behavior. Every streaming upload receives a positive,
/// bounded chunk size; whole-object writes leave chunking unset.
/// Inconsistent backend chunk bounds return a capability error, and an object
/// too large for the provider's part count and size a payload limit.
pub(super) fn upload_write_options(
    size: u64,
    cap: opendal::Capability,
    max_parts: Option<NonZeroU64>,
) -> Result<opendal::options::WriteOptions, super::RemoteError> {
    Ok(opendal::options::WriteOptions {
        concurrent: if size >= LARGE_OBJECT_THRESHOLD && cap.write_can_multi() {
            PART_CONCURRENCY
        } else {
            1
        },
        chunk: if size > super::TRANSFER_CHUNK_SIZE as u64 {
            Some(multipart_chunk(size, cap, max_parts)?)
        } else {
            None
        },
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap_with_multi(min: Option<u64>, max: Option<u64>) -> opendal::Capability {
        opendal::Capability::new()
            .with_write(true)
            .with_write_can_multi(true)
            .with_write_multi_min_size(min)
            .with_write_multi_max_size(max)
    }

    #[test]
    fn upload_options_use_concurrency_one_below_the_large_object_threshold() {
        let cap = cap_with_multi(None, None);
        let opts = upload_write_options(LARGE_OBJECT_THRESHOLD - 1, cap, None).unwrap();
        assert_eq!(opts.concurrent, 1);
        assert_eq!(opts.chunk, Some(NETWORK_CHUNK_SIZE));
    }

    #[test]
    fn upload_options_use_multipart_at_the_large_object_threshold() {
        let cap = cap_with_multi(None, None);
        let opts = upload_write_options(LARGE_OBJECT_THRESHOLD, cap, None).unwrap();
        assert_eq!(opts.chunk, Some(NETWORK_CHUNK_SIZE));
        assert_eq!(opts.concurrent, PART_CONCURRENCY);
    }

    #[test]
    fn upload_options_fall_back_to_sequential_without_multipart_support() {
        let cap = opendal::Capability::new().with_write(true);
        let opts = upload_write_options(LARGE_OBJECT_THRESHOLD * 2, cap, None).unwrap();
        assert_eq!(
            opts.concurrent, 1,
            "must not attempt multipart writes the operator doesn't support"
        );
    }

    #[test]
    fn streaming_uploads_reject_impossible_chunk_bounds_before_reservation() {
        // A zero limit is unrepresentable: opendal reads it as "no limit".
        for cap in [cap_with_multi(Some(8), Some(4))] {
            for size in [
                super::super::TRANSFER_CHUNK_SIZE as u64 + 1,
                LARGE_OBJECT_THRESHOLD,
            ] {
                assert!(matches!(
                    upload_write_options(size, cap, None),
                    Err(super::super::RemoteError::UnsupportedCapability {
                        capability: super::super::RemoteCapability::MultipartChunkBounds
                    })
                ));
            }
            // Whole-object writes never use multipart chunk bounds.
            assert_eq!(upload_write_options(1, cap, None).unwrap().chunk, None);
        }
        assert_eq!(
            upload_write_options(
                LARGE_OBJECT_THRESHOLD,
                cap_with_multi(Some(0), Some(1)),
                None
            )
            .unwrap()
            .chunk,
            Some(1)
        );
    }

    #[test]
    fn upload_options_clamp_chunk_to_operator_capability() {
        // Operator's own max multipart chunk is smaller than gat's
        // requested NETWORK_CHUNK_SIZE.
        let small_max = NETWORK_CHUNK_SIZE / 2;
        let cap = cap_with_multi(None, Some(small_max as u64));
        let opts = upload_write_options(LARGE_OBJECT_THRESHOLD, cap, None).unwrap();
        assert_eq!(opts.chunk, Some(small_max));

        // Operator requires a minimum multipart chunk larger than gat's
        // requested NETWORK_CHUNK_SIZE.
        let large_min = NETWORK_CHUNK_SIZE * 2;
        let cap = cap_with_multi(Some(large_min as u64), None);
        let opts = upload_write_options(LARGE_OBJECT_THRESHOLD, cap, None).unwrap();
        assert_eq!(opts.chunk, Some(large_min));
    }

    #[test]
    fn upload_parts_grow_to_fit_the_provider_part_limit() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let cap = cap_with_multi(Some(5 * 1024 * 1024), Some(5 * GIB));
        for scheme in [RemoteScheme::S3, RemoteScheme::Oss, RemoteScheme::Azblob] {
            let max_parts = max_upload_parts(scheme).unwrap();
            // The largest object that fits parts of the default size.
            let default = max_parts.get() * NETWORK_CHUNK_SIZE as u64;
            for size in [LARGE_OBJECT_THRESHOLD, default, default + 1, 410 * GIB] {
                let chunk = upload_write_options(size, cap, Some(max_parts))
                    .unwrap()
                    .chunk
                    .unwrap();
                assert!(size.div_ceil(chunk as u64) <= max_parts.get(), "{size}");
                assert_eq!(chunk % (1024 * 1024), 0);
                assert_eq!(chunk == NETWORK_CHUNK_SIZE, size <= default, "{size}");
            }
        }
        assert_eq!(max_upload_parts(RemoteScheme::Gcs), None);
    }

    #[test]
    fn an_object_beyond_the_largest_part_and_part_count_fails_before_upload() {
        let max = 16 * 1024 * 1024;
        let cap = cap_with_multi(None, Some(max));
        let parts = NonZeroU64::new(10).unwrap();
        assert_eq!(
            upload_write_options(10 * max, cap, Some(parts))
                .unwrap()
                .chunk,
            usize::try_from(max).ok()
        );
        assert!(matches!(
            upload_write_options(10 * max + 1, cap, Some(parts)),
            Err(super::super::RemoteError::PayloadLimitExceeded { .. })
        ));
    }
}
