//! Availability checks for unchanged, already validated Git objects.
use std::collections::HashSet;
use std::fs;

use rayon::prelude::*;

use super::{BatchSource, LockSnapshot, LockSnapshotError, ObjectBatch, SnapshotShard};

impl LockSnapshot {
    /// A valid manifest cannot guarantee that a partial clone still has
    /// every object. Read any missing object through Git for its diagnostic.
    pub(super) fn check_shared_objects(
        &self,
        shards: &[SnapshotShard],
    ) -> Result<(), LockSnapshotError> {
        let reader = self.reader();
        let verify = |blobs: &mut ObjectBatch<'_>, batch: &[SnapshotShard]| {
            for shard in batch {
                if !blobs.repo.has_object(shard.blob) {
                    reader.read_blob(blobs, shard, None)?;
                }
            }
            Ok(())
        };
        if self.shard_levels.get() <= 1 {
            return verify(&mut ObjectBatch::new(&self.repo, None), shards);
        }
        if !all_loose(&self.repo, shards) {
            self.map_batches(shards, &BatchSource::Git, verify)?;
        }
        Ok(())
    }
}

/// For wide locks a directory listing can prove the same regular-file
/// presence as individual metadata queries. Git handles packs, alternates,
/// sparse directories, and any inconclusive listing in the usual order.
fn all_loose(repo: &gix::Repository, shards: &[SnapshotShard]) -> bool {
    const DIRECTORIES: usize = 256;
    // Avoid opening a directory for just one or two objects.
    if shards.len() < 8 * DIRECTORIES {
        return false;
    }
    let loose = gix::odb::loose::Store::at(repo.objects.store_ref().path(), repo.object_hash());
    if !loose.contains(&shards[0].blob) {
        return false;
    }
    let mut groups: [Vec<_>; DIRECTORIES] = std::array::from_fn(|_| Vec::new());
    for shard in shards {
        groups[usize::from(shard.blob.first_byte())].push(&shard.blob);
    }
    groups.par_iter().all(|ids| contains_all(&loose, ids))
}

fn contains_all(loose: &gix::odb::loose::Store, ids: &[&gix::ObjectId]) -> bool {
    let Some(first) = ids.first() else {
        return true;
    };
    let sample = loose.object_path(first);
    // Verify that this directory can be searched as well as listed.
    if !sample.is_file() {
        return false;
    }
    let Some(files) = sample.parent().and_then(|path| fs::read_dir(path).ok()) else {
        return false;
    };
    // Do not scan unrelated objects indefinitely in a large repository.
    let names: HashSet<_> = files
        .take(ids.len() * 2)
        .flatten()
        .filter(|file| file.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|file| file.file_name())
        .collect();
    ids.iter().all(|id| {
        loose
            .object_path(id)
            .file_name()
            .is_some_and(|name| names.contains(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix::ObjectId;

    #[test]
    fn loose_presence_requires_every_exact_regular_file() {
        let root = tempfile::tempdir().unwrap();
        let store = gix::odb::loose::Store::at(root.path(), gix::hash::Kind::Sha1);
        let id = |suffix| ObjectId::from_hex(format!("ab{suffix:038x}").as_bytes()).unwrap();
        let (one, two) = (id(1), id(2));
        let ids = [&one, &two];
        let first = store.object_path(&one);
        let second = store.object_path(&two);
        fs::create_dir(first.parent().unwrap()).unwrap();
        fs::write(&first, []).unwrap();
        fs::write(&second, []).unwrap();
        assert!(contains_all(&store, &ids));

        fs::rename(&second, second.with_extension("hidden")).unwrap();
        assert!(!contains_all(&store, &ids));
        fs::create_dir(&second).unwrap();
        assert!(!contains_all(&store, &ids));
    }
}
