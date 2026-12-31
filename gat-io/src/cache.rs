//! Local content-addressed object cache and shared proof persistence.

pub(crate) mod client;
pub(crate) mod enumeration;
pub(crate) mod layout;
pub(crate) mod lease;
pub(crate) mod maintenance;
pub(crate) mod object;
pub(crate) mod proof;
pub(crate) mod root;
mod staging;
mod stream_buffer;

pub use root::CacheRoot;
pub(crate) use staging::StagingWindow;

pub use client::{
    CacheClient, CacheObjectOpenError, CacheObjectReader, CacheVerificationFailure,
    CompletedCacheVerification, FreshVerification, PreparedCacheVerification,
    PreparedFreshVerification, VERIFY_WINDOW, VerifiedCacheEntry, VerifiedCacheObject,
};
pub use enumeration::{CacheEnumerationError, CacheSweepDecision, CacheSweepStats};
pub(crate) use layout::object_at;
pub use layout::{OBJECT_HASH_NAMESPACE, object_key_oid, parse_object_key};
pub use lease::{CacheClaim, CacheLease};
pub use maintenance::{CacheDatabaseHealth, CacheMaintenance, CacheMaintenanceError};
pub use object::{
    CacheError, CacheIngest, CachePresenceChecker, CacheWriter, ExpectedIngest, IngestStrategy,
    Result,
};
pub use proof::{CacheProofError, CachePublication, ObjectVerification};

#[cfg(any(test, feature = "test-support"))]
pub use client::test_support as object_test_support;
#[cfg(any(test, feature = "test-support"))]
pub use lease::test_support as lease_test_support;
#[cfg(any(test, feature = "test-support"))]
pub use object::{
    Ingested, hash_file_call_count, race_test_hooks, reset_sync_all_call_count,
    sync_all_call_count, with_exclusive_hash_file_call_count,
};

#[cfg(any(test, feature = "test-support"))]
pub use proof::test_support as proof_test_support;

#[cfg(any(test, feature = "test-support"))]
pub use enumeration::test_support as enumeration_test_support;

#[cfg(test)]
pub(crate) fn seed_cache_proof_for_test(
    objects_dir: &std::path::Path,
    oid: &gat_core::oid::Oid,
    proof: &crate::file_state::StatProof,
) {
    let state = proof::CacheState::open_for_test(objects_dir);
    state.upsert(oid, proof).expect("cache proof is seeded");
}

#[cfg(test)]
pub(crate) fn cache_has_proof_for_test(
    objects_dir: &std::path::Path,
    oid: &gat_core::oid::Oid,
) -> bool {
    let state = proof::CacheState::open_for_test(objects_dir);
    state
        .lookup(oid)
        .expect("cache proof lookup succeeds")
        .is_some()
}
