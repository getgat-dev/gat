//! A checkout is only a possible source of bytes for a Git blob.
//! The tree or index always determines the manifest, modes, and object IDs.

use std::collections::HashSet;
use std::fs::File;
use std::path::Path;

use super::objects::can_read_local;
use super::{CheckoutHint, FILES_PER_WORKER, LockSnapshot, SnapshotShard};
use crate::file_state::{StatProof, read_bounded};
use crate::lock::CheckoutPaths;

/// A shared plan for trying local files before opening Git objects.
/// A historical revision can use the subset of blobs also present at HEAD.
pub(super) struct Checkout<'a> {
    root: &'a Path,
    candidates: Option<HashSet<gix::ObjectId>>,
    staged_flat: Option<StatProof>,
}

impl Checkout<'_> {
    fn includes(&self, shard: &SnapshotShard) -> bool {
        self.candidates
            .as_ref()
            .is_none_or(|ids| ids.contains(&shard.blob))
    }

    /// Probe within each half so that edits at the ends do not decide
    /// where to read the entire lock. One match is enough to try the
    /// checkout. Each file still has to match its own blob ID.
    fn matches_sample(&self, repo: &gix::Repository, shards: &[SnapshotShard]) -> bool {
        let mut candidates = shards.iter().filter(|shard| self.includes(shard));
        let margin = candidates.clone().count() / 4;
        let mut batch = self.batch();
        let mut matches = |shard| batch.verified_blob(repo, shard).is_some();
        candidates.nth(margin).is_some_and(&mut matches)
            || candidates.nth_back(margin).is_some_and(matches)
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
        if !can_read_local(&self.repo)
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
            staged_flat: None,
        })
    }

    /// Choose a source for the files this comparison will actually read.
    /// The requested manifest remains authoritative for every candidate.
    pub(super) fn comparison_checkout(&self, shards: &[SnapshotShard]) -> Option<Checkout<'_>> {
        let first = shards.first()?;
        if shards.len() < FILES_PER_WORKER
            && (!first.id.is_flat() || first.is_small_loose_blob(&self.repo))
        {
            return None;
        }
        let mut checkout = self.checkout(shards)?;
        if first.id.is_flat() {
            match self.hint? {
                CheckoutHint::StagedFlat(proof) => checkout.staged_flat = Some(proof),
                CheckoutHint::Tree(tree) => {
                    if self.repo.head_tree_id().ok()? != tree {
                        return None;
                    }
                }
            }
            return Some(checkout);
        }
        if self.shard_levels.get() == 1
            && let Some(CheckoutHint::Tree(tree)) = self.hint
        {
            let head = self.repo.head_tree_id().ok()?;
            if head != tree {
                checkout.candidates = Some(self.head_blobs(head)?);
            }
        }
        checkout
            .matches_sample(&self.repo, shards)
            .then_some(checkout)
    }

    /// A single level fits in one Git tree with at most 256 leaves.
    /// Never traverse a second lock or open a flat blob to build a hint.
    fn head_blobs(&self, head: gix::Id<'_>) -> Option<HashSet<gix::ObjectId>> {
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
        // Avoid reading and hashing a large working file after an edit.
        // An apparent match still needs full Git object verification below.
        if self
            .checkout
            .staged_flat
            .is_some_and(|indexed| !stat.matches(&indexed))
        {
            return None;
        }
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
        let file = File::open(path).ok()?;
        let mut buffer = repo.empty_reusable_buffer();
        if read_bounded(file, stat.size, &mut buffer)? != stat.size {
            return None;
        }
        shard.verified_blob(buffer).ok()
    }
}
