//! Pure `gat.lock` domain values and operations.
//!
//! Physical persistence, reshape, and coherent observation live in
//! `gat-io`. This module exposes semantic lock values directly and keeps
//! implementation modules private; storage readers that must validate
//! borrowed rows without materializing a whole lock use the deliberately
//! narrow [`validated`] facade.

mod codec;
mod diff;
/// Canonical byte serialization for resident and streaming destinations.
pub mod encoding;
mod error;
mod identity;
mod merge;
mod reader;
mod shard;

pub use codec::{Entry, EntryBuffer, EntryRef, Lock, LockEntry, VERSION};
pub use diff::{ChangedRow, LockDiff, RowChange, Unchanged};
pub use error::{LockDomainError, MalformedRowReason, Result};
pub use identity::{
    CanonicalDesiredIdentity, ShardContentIdentity, ShardContentIdentityDecodeError,
};
pub use merge::{Conflict, MergeConflict};
pub use shard::{
    CanonicalShardId, LockShardId, LockShardIdError, LockShardLevels, LockShardLevelsError,
};

/// Validated, allocation-conscious row access for storage implementations.
///
/// These operations expose semantic rows and validation state only. The TSV
/// codec implementation remains private, while `gat-io` can stream or select
/// validated rows without reparsing OIDs or allocating paths it will discard.
///
/// Codec helpers are intentionally not flattened into [`crate::lock`]:
///
/// ```compile_fail
/// use gat_core::lock::ValidatedLockFile;
/// ```
pub mod validated {
    pub use super::codec::{
        OrderedEntries, exceeds_directory_upper_bound, is_directory_prefix, validate_entry_windows,
        validate_sorted_paths,
    };
    pub use super::merge::merge_validated_files;
    pub use super::reader::{LockFileDecoder, SelectedLockDecoder, ValidatedLockFile};
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use reader::test_probes;
