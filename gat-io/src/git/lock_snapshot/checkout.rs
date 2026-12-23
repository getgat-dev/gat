//! A checkout is only a possible source of bytes for a committed blob.
//! The Git tree always determines the manifest, modes, and object IDs.

use std::io::Read;
use std::path::Path;

use super::{FILES_PER_JOB, LockSnapshot, SnapshotShard};
use crate::lock::CheckoutPaths;

impl LockSnapshot {
    pub(super) fn checkout_root(&self, shards: &[SnapshotShard]) -> Option<&Path> {
        let root = self.repo.workdir()?;
        let first = shards.first()?;
        // For many tiny files, a pack avoids thousands of checkout opens.
        if self.has_replacements()
            || (first.id.levels().get() > 1
                && matches!(
                    self.repo.find_header(first.blob).ok()?,
                    gix::odb::find::Header::Packed(_)
                ))
        {
            return None;
        }
        Some(root)
    }

    /// Prefer the checkout for large reads of HEAD. Probe the ends of
    /// a sharded lock to avoid reading every file twice on a dirty tree.
    /// Each candidate still has to match its own object ID.
    pub(super) fn head_checkout(&self) -> Option<&Path> {
        let tree = self.tree?;
        let first = self.shards.first()?;
        if self.shards.len() < FILES_PER_JOB
            && (!first.id.is_flat() || first.is_small_loose_blob(&self.repo))
        {
            return None;
        }
        let root = self.checkout_root(&self.shards)?;
        if self.repo.head_tree_id().ok()? != tree {
            return None;
        }
        if let [first, .., last] = self.shards.as_slice() {
            let mut paths = CheckoutPaths::new(root);
            [first, last]
                .into_iter()
                .find_map(|shard| shard.checkout_blob(&self.repo, &mut paths))?;
        }
        Some(root)
    }
}

impl SnapshotShard {
    /// Git hashes include the object kind and length. Use only the exact
    /// verified bytes, even if the checkout changes during the read.
    pub(super) fn checkout_blob<'a>(
        &self,
        repo: &'a gix::Repository,
        paths: &mut CheckoutPaths,
    ) -> Option<gix::Blob<'a>> {
        let path = paths.candidate(self.id)?;
        let stat = crate::file_state::observe_regular_file_no_follow(path)?;
        // Check the header before allocating for a large local edit. Opening
        // thousands of tiny loose objects just for their size defeats reuse.
        if stat.size > 1024 * 1024 {
            let header = repo.find_header(self.blob).ok()?;
            if header.kind() != gix::objs::Kind::Blob || header.size() != stat.size {
                return None;
            }
        } else if !repo.has_object(self.blob) {
            return None;
        }
        // Read one extra byte to detect growth without following an
        // unbounded local edit. The observed size also avoids a second stat.
        let limit = stat.size.checked_add(1)?;
        let mut buffer = repo.empty_reusable_buffer();
        buffer.try_reserve(usize::try_from(limit).ok()?).ok()?;
        std::fs::File::open(path)
            .ok()?
            .take(limit)
            .read_to_end(&mut buffer)
            .ok()?;
        if buffer.len() as u64 != stat.size {
            return None;
        }
        let kind = gix::objs::Kind::Blob;
        let id = gix::objs::compute_hash(repo.object_hash(), kind, &buffer).ok()?;
        if id != self.blob {
            return None;
        }
        // Return the buffer to the same pool as a decompressed Git blob.
        let verified = gix::ObjectDetached {
            id,
            kind,
            data: buffer.into(),
        };
        Some(verified.attach(repo).into_blob())
    }
}
