//! A checkout is only a possible source of bytes for a committed blob.
//! The Git tree always determines the manifest, modes, and object IDs.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use super::{FILES_PER_WORKER, LockSnapshot, SnapshotShard};
use crate::lock::CheckoutPaths;

/// A shared plan for trying local files before opening Git objects.
/// A historical revision can use the subset of blobs also present at HEAD.
pub(super) struct Checkout<'a> {
    root: &'a Path,
    candidates: Option<HashSet<gix::ObjectId>>,
}

impl Checkout<'_> {
    fn includes(&self, shard: &SnapshotShard) -> bool {
        self.candidates
            .as_ref()
            .is_none_or(|ids| ids.contains(&shard.blob))
    }

    /// Avoid reading a mostly dirty checkout twice. If the ends disagree,
    /// use a middle candidate to break the tie. A sample only selects a
    /// source to try. Every file still has to match its own blob ID.
    fn matches_sample(&self, repo: &gix::Repository, shards: &[SnapshotShard]) -> bool {
        let mut candidates = shards.iter().filter(|shard| self.includes(shard));
        let Some(first) = candidates.next() else {
            return false;
        };
        let mut batch = self.batch();
        let mut matches = |shard| batch.verified_blob(repo, shard).is_some();
        let clean = matches(first);
        if let Some(last) = candidates.next_back()
            && matches(last) != clean
        {
            let middle = candidates.clone().count() / 2;
            return candidates.nth(middle).is_none_or(matches);
        }
        clean
    }

    pub(super) fn batch(&self) -> CheckoutBatch<'_> {
        CheckoutBatch {
            paths: CheckoutPaths::new(self.root),
            checkout: self,
        }
    }
}

/// Each reader reuses its own buffers for constructing candidate paths.
pub(super) struct CheckoutBatch<'a> {
    paths: CheckoutPaths,
    checkout: &'a Checkout<'a>,
}

impl LockSnapshot {
    pub(super) fn checkout(&self, shards: &[SnapshotShard]) -> Option<Checkout<'_>> {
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
        Some(Checkout {
            root,
            candidates: None,
        })
    }

    /// Prefer verified checkout files for large reads when the local
    /// lock appears close to the requested tree.
    pub(super) fn comparison_checkout(&self) -> Option<Checkout<'_>> {
        let tree = self.tree?;
        let first = self.shards.first()?;
        if self.shards.len() < FILES_PER_WORKER
            && (!first.id.is_flat() || first.is_small_loose_blob(&self.repo))
        {
            return None;
        }
        let mut checkout = self.checkout(&self.shards)?;
        let head = self.repo.head_tree_id().ok()?;
        if head != tree {
            checkout.candidates = Some(self.head_blobs(head)?);
        }
        if !first.id.is_flat() && !checkout.matches_sample(&self.repo, &self.shards) {
            return None;
        }
        Some(checkout)
    }

    /// A single level fits in one Git tree with at most 256 leaves.
    /// Never traverse a second lock or open a flat blob to build a hint.
    fn head_blobs(&self, head: gix::Id<'_>) -> Option<HashSet<gix::ObjectId>> {
        if self.shard_levels.get() != 1 {
            return None;
        }
        let root = self.repo.find_tree(head).ok()?;
        let entry = root.find_entry("gat.lock")?;
        if !entry.mode().is_tree() {
            return None;
        }
        let lock = self.repo.find_tree(entry.object_id()).ok()?;
        lock.iter()
            .take(256)
            .map(|entry| entry.ok().map(|file| file.object_id()))
            .collect()
    }
}

impl CheckoutBatch<'_> {
    /// Git hashes include the object kind and length. Use only the exact
    /// verified bytes, even if the checkout changes during the read.
    pub(super) fn verified_blob<'repo>(
        &mut self,
        repo: &'repo gix::Repository,
        shard: &SnapshotShard,
    ) -> Option<gix::Blob<'repo>> {
        if !self.checkout.includes(shard) {
            return None;
        }
        let path = self.paths.candidate(shard.id)?;
        let stat = crate::file_state::observe_regular_file_no_follow(path)?;
        // Check the header before allocating for a large local edit. Opening
        // thousands of tiny loose objects just for their size defeats reuse.
        if stat.size > 1024 * 1024 {
            let header = repo.find_header(shard.blob).ok()?;
            if header.kind() != gix::objs::Kind::Blob || header.size() != stat.size {
                return None;
            }
        } else if !repo.has_object(shard.blob) {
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
        if id != shard.blob {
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
