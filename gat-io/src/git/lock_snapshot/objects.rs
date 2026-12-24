//! Small loose objects use a bounded buffer per reader to avoid a new
//! memory mapping for each tree or blob. Git handles all other objects.

use std::fs::File;
use std::io::Read;
#[cfg(target_os = "linux")]
use std::sync::Arc;

use gix::objs::Kind;
use gix::odb::loose::Store;
use gix::repository::freelist::Buffer;
use gix::zlib::{Inflate, Status};

use super::{LockSnapshot, SMALL_OBJECT_BYTES, SnapshotShard};

/// Respect Git's replacement objects and any explicit allocation policy
/// when choosing a source of bytes outside the normal object lookup.
pub(super) fn can_read_local(repo: &gix::Repository) -> bool {
    let config = repo.config_snapshot();
    !has_replacements(repo)
        && config.string("gitoxide.objects.allocLimit").is_none()
        && config
            .string("gitoxide.objects.allocLimitIfReducedTrust")
            .is_none()
}

fn has_replacements(repo: &gix::Repository) -> bool {
    repo.objects.store_ref().replacements().next().is_some()
}

impl LockSnapshot {
    pub(super) fn has_replacements(&self) -> bool {
        has_replacements(&self.repo)
    }
}

/// On Linux the workers share a directory handle so each lookup walks
/// only the two components of a loose object path.
#[derive(Clone)]
pub(super) struct LooseStore {
    paths: Store,
    #[cfg(target_os = "linux")]
    directory: Arc<File>,
}

impl LooseStore {
    /// Limit direct reads to the primary store. Leave packs, alternates
    /// and explicitly configured object caches to Git.
    pub(super) fn for_sample(repo: &gix::Repository, sample: gix::ObjectId) -> Option<Self> {
        if repo.objects.has_object_cache() || !can_read_local(repo) {
            return None;
        }
        let paths = Store::at(repo.objects.store_ref().path(), repo.object_hash());
        if !paths.contains(&sample) {
            return None;
        }
        #[cfg(target_os = "linux")]
        let (directory, paths) = (
            Arc::new(File::open(paths.path()).ok()?),
            Store::at("", repo.object_hash()),
        );
        Some(Self {
            paths,
            #[cfg(target_os = "linux")]
            directory,
        })
    }

    #[cfg(target_os = "linux")]
    fn open(&self, id: &gix::ObjectId) -> Option<File> {
        use rustix::fs::{Mode, OFlags, openat};
        use rustix::io::Errno;

        // Avoid updating access times on thousands of new objects.
        // Shared repositories can contain files owned by other users.
        let path = self.paths.object_path(id);
        let flags = OFlags::RDONLY | OFlags::CLOEXEC;
        let open = |flags| openat(self.directory.as_ref(), &path, flags, Mode::empty());
        let fd = match open(flags | OFlags::NOATIME) {
            Err(Errno::PERM) => open(flags),
            result => result,
        };
        fd.ok().map(File::from)
    }

    #[cfg(not(target_os = "linux"))]
    fn open(&self, id: &gix::ObjectId) -> Option<File> {
        File::open(self.paths.object_path(id)).ok()
    }
}

/// A Git handle and optional scratch space for a batch of trees or blobs.
pub(super) struct ObjectBatch<'a> {
    pub(super) repo: &'a gix::Repository,
    loose: Option<LooseObjects>,
}

impl<'a> ObjectBatch<'a> {
    pub(super) fn new(repo: &'a gix::Repository, store: Option<LooseStore>) -> Self {
        Self {
            repo,
            loose: store.map(LooseObjects::new),
        }
    }

    pub(super) fn use_loose_store(&mut self, sample: gix::ObjectId) {
        if self.loose.is_none() {
            self.loose = LooseStore::for_sample(self.repo, sample).map(LooseObjects::new);
        }
    }

    pub(super) fn find_blob(&mut self, shard: &SnapshotShard) -> gix::Result<gix::Blob<'a>> {
        self.find(shard.blob)?.try_into_blob()
    }

    pub(super) fn find(&mut self, id: gix::ObjectId) -> gix::Result<gix::Object<'a>> {
        let Some((kind, data)) = self.loose.as_mut().and_then(|store| store.read(id)) else {
            return self.repo.find_object(id);
        };
        let mut buffer = self.repo.empty_reusable_buffer();
        buffer.extend_from_slice(data);
        verified_object(buffer, id, kind)
    }
}

struct LooseObjects {
    store: LooseStore,
    compressed: Vec<u8>,
    decoded: Vec<u8>,
    inflate: Inflate,
}

impl LooseObjects {
    // Leave room for the Git header and compression overhead. Neither
    // the file on disk nor its declared size controls our allocations.
    const LIMIT: usize = 2 * SMALL_OBJECT_BYTES;

    fn new(store: LooseStore) -> Self {
        Self {
            store,
            compressed: Vec::with_capacity(Self::LIMIT + 1),
            decoded: vec![0; Self::LIMIT],
            inflate: Inflate::default(),
        }
    }

    fn read(&mut self, id: gix::ObjectId) -> Option<(Kind, &[u8])> {
        let file = self.store.open(&id)?;
        read_bounded(file, Self::LIMIT as u64, &mut self.compressed)?;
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
        (size == body.len() as u64).then_some((kind, body))
    }
}

/// Both local sources must match the complete Git object ID. Return
/// verified bytes to the same buffer pool as ordinary Git objects.
fn verified_object(
    buffer: Buffer<'_>,
    expected: gix::ObjectId,
    kind: Kind,
) -> gix::Result<gix::Object<'_>> {
    let repo = buffer.repo();
    let id = gix::objs::Data::new(&buffer, kind, repo.object_hash()).verify_checksum(&expected)?;
    Ok(gix::ObjectDetached {
        id,
        kind,
        data: buffer.into(),
    }
    .attach(repo))
}

impl SnapshotShard {
    pub(super) fn verified_blob<'repo>(
        &self,
        buffer: Buffer<'repo>,
    ) -> gix::Result<gix::Blob<'repo>> {
        verified_object(buffer, self.blob, Kind::Blob)?.try_into_blob()
    }
}

/// Accept at most `max` bytes. A one-byte lookahead distinguishes a
/// complete file at the limit from a truncated read of a larger one.
pub(super) fn read_bounded(file: File, max: u64, buffer: &mut Vec<u8>) -> Option<u64> {
    let limit = max.checked_add(1)?;
    buffer.clear();
    buffer.try_reserve(usize::try_from(limit).ok()?).ok()?;
    let size = file.take(limit).read_to_end(buffer).ok()? as u64;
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

    #[cfg(target_os = "linux")]
    #[test]
    fn owned_loose_objects_open_without_access_time_updates() {
        use rustix::fs::{OFlags, fcntl_getfl};

        let root = test_support_git::empty_git_repo();
        let repo = gix::open(root.path()).unwrap();
        let id = repo.write_blob(b"small").unwrap().detach();
        let store = LooseStore::for_sample(&repo, id).unwrap();
        let file = store.open(&id).unwrap();

        assert!(fcntl_getfl(&file).unwrap().contains(OFlags::NOATIME));
    }

    #[test]
    fn explicit_object_policies_use_the_configured_git_reader() {
        use gix::open::Options;

        let root = test_support_git::empty_git_repo();
        let mut repo = gix::open_opts(root.path(), Options::isolated()).unwrap();
        let id = repo.write_blob(b"small").unwrap().detach();
        assert!(LooseStore::for_sample(&repo, id).is_some());
        repo.object_cache_size(8192);
        assert!(LooseStore::for_sample(&repo, id).is_none());

        for key in ["allocLimit", "allocLimitIfReducedTrust"] {
            let options =
                Options::isolated().config_overrides([format!("gitoxide.objects.{key}=8192")]);
            let limited = gix::open_opts(root.path(), options).unwrap();
            assert!(!can_read_local(&limited), "{key}");
            assert!(LooseStore::for_sample(&limited, id).is_none(), "{key}");
        }
    }

    #[test]
    fn oversized_output_falls_back_without_affecting_the_next_read() {
        let root = test_support_git::empty_git_repo();
        let repo = gix::open(root.path()).unwrap();
        let large = vec![b'x'; LooseObjects::LIMIT + 1];
        let first = shard(repo.write_blob(&large).unwrap().detach());
        let next = shard(repo.write_blob(b"small").unwrap().detach());
        let mut batch = ObjectBatch::new(&repo, LooseStore::for_sample(&repo, first.blob));

        // The compressed file fits in the input buffer. Its body does not.
        let loose = batch.loose.as_mut().unwrap();
        assert!(loose.read(first.blob).is_none());
        assert_eq!(loose.read(next.blob).unwrap().1, b"small");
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

        let mut batch = ObjectBatch::new(&repo, LooseStore::for_sample(&repo, expected));
        assert!(batch.find_blob(&shard(expected)).is_err());
    }
}
