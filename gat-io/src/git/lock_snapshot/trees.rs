//! Resolve complete Git lock manifests before reading any shard contents.

use std::collections::VecDeque;

use gat_core::git::GitRevisionSpec;
use gix::odb::pack::cache::{Object as _, object::MemoryCappedHashmap};

use super::objects::ObjectBatch;
use super::{FILES_PER_WORKER, GitReader, LockSnapshot, LockSnapshotError, SnapshotShard};

pub(in crate::git) struct TreeReader<'a> {
    reader: &'a GitReader,
    objects: ObjectBatch<'a>,
    cache: Option<MemoryCappedHashmap>,
}

impl<'a> TreeReader<'a> {
    pub(in crate::git) fn new(reader: &'a GitReader) -> Self {
        Self {
            reader,
            objects: ObjectBatch::new(&reader.repo, None),
            cache: None,
        }
    }

    /// Cache only the directory bodies for this pair of revisions. Each
    /// occurrence still has to be decoded in the context of its own path.
    pub(in crate::git) fn for_comparison(reader: &'a GitReader) -> Self {
        Self {
            cache: (!reader.repo.objects.has_object_cache())
                .then(|| MemoryCappedHashmap::new(4 * 1024 * 1024)),
            ..Self::new(reader)
        }
    }

    pub(in crate::git) fn at_rev(
        &mut self,
        revision: &GitRevisionSpec,
    ) -> Result<LockSnapshot, LockSnapshotError> {
        let root = &self.reader.root;
        let revision = revision.as_str();
        let commit =
            crate::git::resolve_commit_object(&self.reader.repo, revision).map_err(|source| {
                LockSnapshotError::revision_with_boxed_source(root, revision, source)
            })?;
        let tree = commit
            .tree()
            .map_err(|source| LockSnapshotError::revision(root, revision, source))?;
        self.at_tree(&tree, revision)
    }

    pub(in crate::git) fn at_tree(
        &mut self,
        tree: &gix::Tree<'_>,
        revision: &str,
    ) -> Result<LockSnapshot, LockSnapshotError> {
        let label = format!("gat.lock at `{revision}`");
        let shards = self.committed_shards(tree, &label)?;
        LockSnapshot::new(self.reader, Some(tree.id), shards, label)
    }

    fn find_tree(&mut self, id: gix::ObjectId) -> gix::Result<gix::Tree<'a>> {
        if let Some(cache) = &mut self.cache {
            let mut buffer = self.reader.repo.empty_reusable_buffer();
            if cache.get(&id, &mut buffer).is_some() {
                return Ok(gix::Tree::from_data(id, buffer.into(), &self.reader.repo));
            }
        }
        let tree = self.objects.find(id)?.try_into_tree()?;
        if let Some(cache) = &mut self.cache
            && tree.data.len() < cache.capacity()
        {
            cache.put(id, gix::objs::Kind::Tree, &tree.data);
        }
        Ok(tree)
    }

    fn committed_shards(
        &mut self,
        tree: &gix::Tree<'_>,
        label: &str,
    ) -> Result<Vec<SnapshotShard>, LockSnapshotError> {
        let mut shards = Vec::new();
        let entry = crate::git::find_unique_entry(tree, "gat.lock").map_err(|source| {
            LockSnapshotError::object(&self.reader.root, label, "reading commit tree", source)
        })?;
        if let Some(entry) = entry {
            if entry.mode().is_tree() {
                self.collect_shards(label, "gat.lock", entry.object_id(), &mut shards)?;
            } else {
                shards.push(SnapshotShard::from_entry(
                    &self.reader.root,
                    label,
                    "gat.lock",
                    entry.mode().into(),
                    entry.object_id(),
                )?);
            }
        }
        Ok(shards)
    }

    /// Traverse a committed lock directory or the portion of a staged lock
    /// represented by a sparse index directory.
    pub(super) fn collect_shards(
        &mut self,
        label: &str,
        prefix: &str,
        tree_id: gix::ObjectId,
        shards: &mut Vec<SnapshotShard>,
    ) -> Result<(), LockSnapshotError> {
        let root = &self.reader.root;
        // Keep one path buffer per pending directory. A wide lock can contain
        // thousands of leaves, none of which need an owned path after parsing.
        let mut pending = VecDeque::from([(tree_id, prefix.trim_end_matches('/').to_owned())]);
        while let Some((id, mut path)) = pending.pop_front() {
            let tree = self.find_tree(id).map_err(|source| {
                LockSnapshotError::object(root, label, format!("reading {label} tree"), source)
            })?;
            path.push('/');
            let base = path.len();
            for entry in tree.iter() {
                let entry = entry.map_err(|source| {
                    LockSnapshotError::object(
                        root,
                        label,
                        format!("traversing {label} tree"),
                        source,
                    )
                })?;
                let name = std::str::from_utf8(entry.filename()).map_err(|source| {
                    LockSnapshotError::invalid_with_detail(
                        root,
                        label,
                        "gat.lock path is not valid UTF-8",
                        source,
                    )
                })?;
                path.truncate(base);
                path.push_str(name);
                if entry.mode().is_tree() {
                    pending.push_back((entry.object_id(), path.clone()));
                } else {
                    shards.push(SnapshotShard::from_entry(
                        root,
                        label,
                        &path,
                        entry.mode().into(),
                        entry.object_id(),
                    )?);
                }
            }
            // Flat and one-level locks never have a batch of subtrees.
            if id == tree_id && pending.len() >= FILES_PER_WORKER {
                self.objects.use_loose_store(pending[0].0);
            }
        }
        Ok(())
    }
}
