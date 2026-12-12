//! Helpers shared by gat-io integration tests that build without the
//! `test-support` feature.

use gat_core::lock::{Lock, LockShardLevels};
use gat_io::{DesiredPublicationError, RepositoryLayout, StateStore};

/// Publish through the production complete-publication path, so the desired
/// mirror describes exactly the published lock files.
pub fn publish(
    layout: &RepositoryLayout,
    lock: &Lock,
    levels: LockShardLevels,
) -> Result<(), DesiredPublicationError> {
    StateStore::open(layout)?.publish_desired_complete(layout, lock, levels)
}
