//! Git blob reads for a batch of shards. Small loose objects use a bounded
//! buffer per worker to avoid a new memory mapping for each file.

use std::io::Read;
use std::path::Path;

use gix::odb::loose::Store;
use gix::repository::freelist::Buffer;
use gix::zlib::{Inflate, Status};

use super::{LockSnapshot, SMALL_LOOSE_BLOB_BYTES, SnapshotShard};

impl LockSnapshot {
    /// Only try the primary loose store. Git resolves replacements, packed
    /// objects and alternates through its usual lookup.
    pub(super) fn loose_store(&self, sample: &SnapshotShard) -> Option<Store> {
        // Leave explicit object allocation policies to Git.
        let config = self.repo.config_snapshot();
        if self.has_replacements()
            || config.integer("gitoxide.objects.allocLimit").is_some()
            || config
                .integer("gitoxide.objects.allocLimitIfReducedTrust")
                .is_some()
        {
            return None;
        }
        let store = Store::at(
            self.repo.objects.store_ref().path(),
            self.repo.object_hash(),
        );
        store.contains(&sample.blob).then_some(store)
    }
}

/// A worker's object database handle and optional scratch space.
pub(super) struct BlobBatch<'a> {
    pub(super) repo: &'a gix::Repository,
    loose: Option<LooseBlobs<'a>>,
}

impl<'a> BlobBatch<'a> {
    pub(super) fn new(repo: &'a gix::Repository, store: Option<&'a Store>) -> Self {
        Self {
            repo,
            loose: store.map(LooseBlobs::new),
        }
    }

    /// A missing, packed or oversized object is a normal Git lookup.
    /// A complete loose blob must match the requested ID.
    pub(super) fn find_blob(&mut self, shard: &SnapshotShard) -> gix::Result<gix::Blob<'a>> {
        let Some(data) = self.loose.as_mut().and_then(|store| store.read(shard.blob)) else {
            return self.repo.find_blob(shard.blob);
        };
        let mut buffer = self.repo.empty_reusable_buffer();
        buffer.extend_from_slice(data);
        shard.verified_blob(buffer)
    }
}

struct LooseBlobs<'a> {
    store: &'a Store,
    compressed: Vec<u8>,
    decoded: Vec<u8>,
    inflate: Inflate,
}

impl<'a> LooseBlobs<'a> {
    // Leave room for the Git header and compression overhead. Neither
    // the file on disk nor its declared size controls our allocations.
    const LIMIT: usize = 2 * SMALL_LOOSE_BLOB_BYTES;

    fn new(store: &'a Store) -> Self {
        Self {
            store,
            compressed: Vec::with_capacity(Self::LIMIT + 1),
            decoded: vec![0; Self::LIMIT],
            inflate: Inflate::default(),
        }
    }

    fn read(&mut self, id: gix::ObjectId) -> Option<&[u8]> {
        let path = self.store.object_path(&id);
        read_bounded(&path, Self::LIMIT as u64, &mut self.compressed)?;
        self.inflate.reset();
        let (status, used, len) = self
            .inflate
            .once(&self.compressed, &mut self.decoded)
            .ok()?;
        if status != Status::StreamEnd || used != self.compressed.len() {
            return None;
        }
        let data = &self.decoded[..len];
        let (kind, size, offset) = gix::objs::decode::loose_header(data).ok()?;
        let body = &data[offset..];
        (kind == gix::objs::Kind::Blob && size == body.len() as u64).then_some(body)
    }
}

impl SnapshotShard {
    /// Both local sources must match the complete Git blob ID. Return
    /// verified bytes to the same buffer pool as ordinary Git objects.
    pub(super) fn verified_blob<'repo>(
        &self,
        buffer: Buffer<'repo>,
    ) -> gix::Result<gix::Blob<'repo>> {
        let repo = buffer.repo();
        let kind = gix::objs::Kind::Blob;
        let id =
            gix::objs::Data::new(&buffer, kind, repo.object_hash()).verify_checksum(&self.blob)?;
        let verified = gix::ObjectDetached {
            id,
            kind,
            data: buffer.into(),
        };
        Ok(verified.attach(repo).into_blob())
    }
}

/// Accept at most `max` bytes. A one-byte lookahead distinguishes a
/// complete file at the limit from a truncated read of a larger one.
pub(super) fn read_bounded(path: &Path, max: u64, buffer: &mut Vec<u8>) -> Option<u64> {
    let limit = max.checked_add(1)?;
    buffer.clear();
    buffer.try_reserve(usize::try_from(limit).ok()?).ok()?;
    let size = std::fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(buffer)
        .ok()? as u64;
    (size <= max).then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lock::LockShardId;

    fn shard(blob: gix::ObjectId) -> SnapshotShard {
        SnapshotShard {
            id: LockShardId::flat(),
            blob,
        }
    }

    #[test]
    fn oversized_output_falls_back_without_affecting_the_next_read() {
        let root = test_support_git::empty_git_repo();
        let repo = gix::open(root.path()).unwrap();
        let large = vec![b'x'; LooseBlobs::LIMIT + 1];
        let first = shard(repo.write_blob(&large).unwrap().detach());
        let next = shard(repo.write_blob(b"small").unwrap().detach());
        let store = Store::at(repo.objects.store_ref().path(), repo.object_hash());
        let mut batch = BlobBatch::new(&repo, Some(&store));

        // The compressed file fits in the input buffer. Its body does not.
        let loose = batch.loose.as_mut().unwrap();
        assert!(loose.read(first.blob).is_none());
        assert_eq!(loose.read(next.blob).unwrap(), b"small");
        assert_eq!(batch.find_blob(&first).unwrap().data, large);
        assert_eq!(batch.find_blob(&next).unwrap().data, b"small");
    }

    #[test]
    fn a_valid_loose_stream_under_the_wrong_blob_id_is_rejected() {
        let root = test_support_git::empty_git_repo();
        let repo = gix::open(root.path()).unwrap();
        let stored = repo.write_blob(b"stored").unwrap().detach();
        let expected =
            gix::objs::compute_hash(repo.object_hash(), gix::objs::Kind::Blob, b"wanted").unwrap();
        let store = Store::at(repo.objects.store_ref().path(), repo.object_hash());
        let target = store.object_path(&expected);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(store.object_path(&stored), target).unwrap();

        let mut batch = BlobBatch::new(&repo, Some(&store));
        assert!(batch.find_blob(&shard(expected)).is_err());
    }
}
