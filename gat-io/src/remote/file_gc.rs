//! Bounded synchronous file inventory/deletion, driven by admitted GC workers.

use super::file::UPLOAD_PREFIX;
use super::{RemoteClient, RemoteError, classify_file_io_error};
use crate::cache::layout::{ObjectFanout, parse_fanout_segment, set_object_path};
use gat_core::oid::Oid;
use std::sync::Arc;
use std::{
    fs::ReadDir,
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const FILE_GC_BATCH_SIZE: usize = 128;

/// How long an upload's staging file must go unmodified before it counts as
/// abandoned. Generous, because a live upload on another host is known only by
/// its writes, and clocks can differ.
const ABANDONED_UPLOAD_AGE: Duration = Duration::from_hours(7 * 24);

pub struct FileObjectScan {
    state: ScanState,
    now: SystemTime,
    abandoned: Vec<PathBuf>,
}

/// Staging files left behind by interrupted pushes. No object refers to them,
/// so they can be deleted whatever the keep set.
#[derive(Default)]
pub struct AbandonedUploads(Vec<PathBuf>);

enum ScanState {
    Pending(PathBuf),
    // Namespace plus two fan-out directories: at most three live handles.
    // An empty stack is exhausted and must never reopen the namespace.
    Active(Vec<(ReadDir, ScanLevel)>),
}

#[derive(Clone, Copy)]
enum ScanLevel {
    Namespace,
    First(u8),
    Objects(ObjectFanout),
}

pub struct FileDeleteBatch {
    root: Arc<Path>,
    oids: Vec<Oid>,
}

#[derive(Default)]
pub struct FileDeleteOutcome {
    pub confirmed: usize,
    pub error: Option<RemoteError>,
}

fn remote_error(error: io::Error) -> RemoteError {
    classify_file_io_error(error, "file GC failed")
}

/// File-backed inventory and deletion authority, resolved once from a remote.
/// Constructing it performs no filesystem work.
pub struct FileGc {
    root: Arc<Path>,
}

impl RemoteClient {
    #[must_use]
    pub fn file_gc(&self) -> Option<FileGc> {
        self.file().map(|file| FileGc {
            root: Arc::clone(&file.root),
        })
    }
}

impl FileGc {
    #[must_use]
    pub fn listing(&self) -> FileObjectScan {
        FileObjectScan {
            state: ScanState::Pending(self.root.join(crate::cache::OBJECT_HASH_NAMESPACE)),
            now: SystemTime::now(),
            abandoned: Vec::new(),
        }
    }

    /// Prepare one bounded owned batch without touching the filesystem.
    /// An exhausted input produces no batch.
    pub fn prepare_delete_batch(
        &self,
        oids: &mut impl Iterator<Item = Oid>,
    ) -> Option<FileDeleteBatch> {
        let oids: Vec<_> = oids.take(FILE_GC_BATCH_SIZE).collect();
        (!oids.is_empty()).then(|| FileDeleteBatch {
            root: Arc::clone(&self.root),
            oids,
        })
    }
}

impl FileObjectScan {
    /// No object stats, timestamps or content opens; only staging files are
    /// checked for their age. Only canonical fan-out
    /// directories are traversed; symlinks and non-object names are ignored.
    /// Parent substitution by another process remains outside the contract.
    /// An empty batch is not EOF: invalid entries also consume the work budget.
    pub fn next_batch(&mut self) -> Result<Option<Vec<Oid>>, RemoteError> {
        self.read_batch().map_err(remote_error)
    }

    /// The abandoned uploads seen by the batches read so far.
    #[must_use]
    pub fn into_abandoned_uploads(self) -> AbandonedUploads {
        AbandonedUploads(self.abandoned)
    }

    fn read_batch(&mut self) -> io::Result<Option<Vec<Oid>>> {
        if let ScanState::Pending(root) = &self.state {
            // Commit initialization only after opening succeeds. A failed open
            // must not turn a subsequent attempt into a false empty inventory.
            let directory = crate::local_directory::read_directory_if_present(root)?;
            self.state = ScanState::Active(
                directory
                    .map(|directory| (directory, ScanLevel::Namespace))
                    .into_iter()
                    .collect(),
            );
        }
        let ScanState::Active(stack) = &mut self.state else {
            unreachable!("successful initialization activates the scan");
        };
        let mut objects = Vec::new();
        let mut visited = 0;
        while let Some((directory, level)) = stack.last_mut() {
            if visited == FILE_GC_BATCH_SIZE {
                return Ok(Some(objects));
            }
            let Some(entry) = directory.next() else {
                stack.pop();
                continue;
            };
            let entry = entry?;
            visited += 1;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let level = *level;
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let child = match level {
                ScanLevel::Namespace if kind.is_dir() => {
                    parse_fanout_segment(name).map(ScanLevel::First)
                }
                ScanLevel::First(first) if kind.is_dir() => parse_fanout_segment(name)
                    .map(|second| ScanLevel::Objects(ObjectFanout::new(first, second))),
                ScanLevel::Objects(fanout) if kind.is_file() => {
                    if let Some(oid) = fanout.parse_leaf(name) {
                        if objects.capacity() == 0 {
                            objects.reserve_exact(FILE_GC_BATCH_SIZE);
                        }
                        objects.push(oid);
                    } else if name.starts_with(UPLOAD_PREFIX) && is_abandoned(&entry, self.now) {
                        self.abandoned.push(entry.path());
                    }
                    None
                }
                _ => None,
            };
            if let Some(child) = child {
                match std::fs::read_dir(entry.path()) {
                    Ok(directory) => stack.push((directory, child)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok((visited != 0).then_some(objects))
    }
}

/// A file that vanished or whose age is unknown is left alone.
fn is_abandoned(entry: &std::fs::DirEntry, now: SystemTime) -> bool {
    entry
        .metadata()
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|modified| {
            now.duration_since(modified)
                .is_ok_and(|age| age > ABANDONED_UPLOAD_AGE)
        })
}

impl AbandonedUploads {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Stops at the first failure, like [`FileDeleteBatch::delete`].
    #[must_use]
    pub fn delete(self) -> FileDeleteOutcome {
        let mut outcome = FileDeleteOutcome::default();
        for path in self.0 {
            if !outcome.unlink(&path) {
                break;
            }
        }
        outcome
    }
}

impl FileDeleteOutcome {
    /// Whether `path` is confirmed gone; a failure is recorded.
    fn unlink(&mut self, path: &Path) -> bool {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                self.error = Some(remote_error(error));
                false
            }
            _ => {
                self.confirmed += 1;
                true
            }
        }
    }
}

impl FileDeleteBatch {
    /// Each successful unlink (or already-missing object) is confirmed. The
    /// first failure stops the batch; later paths are untouched. `remove_file`
    /// cannot recursively remove a directory and never follows a leaf symlink.
    #[must_use]
    pub fn delete(self) -> FileDeleteOutcome {
        let mut outcome = FileDeleteOutcome::default();
        let mut path = PathBuf::new();
        for oid in self.oids {
            set_object_path(&mut path, &self.root, &oid);
            if !outcome.unlink(&path) {
                break;
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, RemoteClient) {
        let root = tempfile::tempdir().unwrap();
        let client =
            RemoteClient::open_for_test(&test_support_git::file_remote_url(root.path())).unwrap();
        (root, client)
    }

    fn oid(index: u16) -> Oid {
        let mut bytes = [0; 32];
        bytes[30..].copy_from_slice(&index.to_be_bytes());
        Oid::from_bytes(bytes)
    }

    fn object(root: &std::path::Path, index: u16) -> PathBuf {
        let path = root.join(crate::cache::object_key_oid(&oid(index)));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"object").unwrap();
        path
    }

    #[test]
    fn deletion_capability_bounds_batches_and_preserves_input_order() {
        let (_root, client) = fixture();
        let gc = client.file_gc().unwrap();
        for size in [
            0,
            1,
            FILE_GC_BATCH_SIZE,
            FILE_GC_BATCH_SIZE + 1,
            2 * FILE_GC_BATCH_SIZE + 1,
        ] {
            let oids: Vec<_> = (0..size)
                .map(|index| oid(u16::try_from(index).unwrap()))
                .collect();
            let mut input = oids.iter().copied();
            let mut observed = Vec::new();
            while let Some(batch) = gc.prepare_delete_batch(&mut input) {
                assert!(!batch.oids.is_empty());
                assert!(batch.oids.len() <= FILE_GC_BATCH_SIZE);
                observed.extend(batch.oids);
                assert_eq!(input.len(), size - observed.len());
            }
            assert_eq!(observed, oids);
        }
    }

    #[test]
    fn listing_bounds_pages_and_handles_and_ignores_invalid_names() {
        let (root, client) = fixture();
        let mut expected = Vec::new();
        let first = object(root.path(), 0);
        for index in 0..260 {
            object(root.path(), index);
            expected.push(oid(index));
            std::fs::write(
                first.parent().unwrap().join(format!(".gat-upload-{index}")),
                b"stage",
            )
            .unwrap();
        }
        let invalid = root.path().join("blake3/zz/00");
        std::fs::create_dir_all(&invalid).unwrap();
        std::fs::write(invalid.join(oid(999).to_string()), b"invalid").unwrap();
        let mut scan = client.file_gc().unwrap().listing();
        let mut seen = Vec::new();
        let mut pages = 0;
        while let Some(batch) = scan.next_batch().unwrap() {
            assert!(batch.len() <= FILE_GC_BATCH_SIZE);
            assert!(matches!(&scan.state, ScanState::Active(stack) if stack.len() <= 3));
            seen.extend(batch);
            pages += 1;
        }
        assert!(
            pages >= 5,
            "invalid entries also consume the batch work budget"
        );
        seen.sort();
        expected.sort();
        assert_eq!(seen, expected);
        assert!(matches!(&scan.state, ScanState::Active(stack) if stack.is_empty()));
        assert!(scan.next_batch().unwrap().is_none());
    }

    #[test]
    fn only_old_staging_files_are_reclaimed_as_abandoned_uploads() {
        let (root, client) = fixture();
        let kept = object(root.path(), 1);
        let shard = kept.parent().unwrap();
        let now = SystemTime::now();
        let age = |name: &str, age: Duration| {
            let path = shard.join(name);
            let file = std::fs::File::create(&path).unwrap();
            file.set_modified(now - age).unwrap();
            path
        };
        let old = 2 * ABANDONED_UPLOAD_AGE;
        let abandoned = age(".gat-upload-old", old);
        let others = [
            age(".gat-upload-live", Duration::ZERO),
            age(".gat-upload-paused", ABANDONED_UPLOAD_AGE / 2),
            age("unrelated", old),
            kept.clone(),
        ];
        let mut scan = client.file_gc().unwrap().listing();
        while scan.next_batch().unwrap().is_some() {}
        let uploads = scan.into_abandoned_uploads();
        assert_eq!(uploads.0, std::slice::from_ref(&abandoned));
        let outcome = uploads.delete();
        assert_eq!(outcome.confirmed, 1);
        assert!(outcome.error.is_none());
        assert!(!abandoned.exists());
        assert!(others.iter().all(|path| path.exists()));
    }

    #[test]
    fn listing_matches_each_leaf_to_its_own_fanout() {
        let (root, client) = fixture();
        let expected: Vec<_> = [(0x01, 0x23), (0x01, 0xab), (0xab, 0x23), (0xab, 0xcd)]
            .into_iter()
            .map(|(first, second)| {
                let mut bytes = [0; 32];
                bytes[0] = first;
                bytes[1] = second;
                Oid::from_bytes(bytes)
            })
            .collect();
        for oid in &expected {
            let path = root.path().join(crate::cache::object_key_oid(oid));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"object").unwrap();
        }
        std::fs::write(
            root.path().join("blake3/01/23").join(expected[1].to_hex()),
            b"wrong fanout",
        )
        .unwrap();
        let uppercase = root.path().join("blake3/AB/cd");
        std::fs::create_dir_all(&uppercase).unwrap();
        std::fs::write(uppercase.join(expected[3].to_hex()), b"noncanonical").unwrap();
        let mut scan = client.file_gc().unwrap().listing();
        let mut seen = Vec::new();
        while let Some(batch) = scan.next_batch().unwrap() {
            seen.extend(batch);
        }
        seen.sort();
        assert_eq!(seen, expected);
    }

    #[test]
    fn missing_namespace_is_empty_but_invalid_namespace_fails_closed() {
        let (root, client) = fixture();
        assert!(
            client
                .file_gc()
                .unwrap()
                .listing()
                .next_batch()
                .unwrap()
                .is_none()
        );
        std::fs::write(root.path().join("blake3"), b"invalid").unwrap();
        assert!(client.file_gc().unwrap().listing().next_batch().is_err());
    }

    #[test]
    fn failed_namespace_open_remains_retryable_and_exhaustion_is_stable() {
        let (root, client) = fixture();
        let namespace = root.path().join("blake3");
        std::fs::write(&namespace, b"obstruction").unwrap();
        let mut scan = client.file_gc().unwrap().listing();
        for _ in 0..2 {
            assert!(scan.next_batch().is_err());
        }
        std::fs::remove_file(&namespace).unwrap();
        object(root.path(), 1);
        let mut seen = Vec::new();
        while let Some(batch) = scan.next_batch().unwrap() {
            seen.extend(batch);
        }
        assert_eq!(seen, [oid(1)]);
        object(root.path(), 2);
        assert!(scan.next_batch().unwrap().is_none());
    }

    #[test]
    fn deletion_stops_at_invalid_target_and_confirms_prior_unlinks_and_absence() {
        let (root, client) = fixture();
        let first = object(root.path(), 0);
        let invalid = object(root.path(), 2);
        std::fs::remove_file(&invalid).unwrap();
        std::fs::create_dir(&invalid).unwrap();
        let later = object(root.path(), 3);
        let result = client
            .file_gc()
            .unwrap()
            .prepare_delete_batch(&mut [oid(0), oid(1), oid(2), oid(3)].into_iter())
            .unwrap()
            .delete();
        assert_eq!(result.confirmed, 2);
        assert!(result.error.is_some());
        assert!(!first.exists());
        assert!(invalid.is_dir());
        assert!(later.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn listing_never_traverses_symlinks_and_deletion_never_follows_them() {
        use std::os::unix::fs::symlink;
        let (root, client) = fixture();
        let outside = tempfile::tempdir().unwrap();
        let target = object(outside.path(), 1);
        let leaf = object(root.path(), 1);
        std::fs::remove_file(&leaf).unwrap();
        symlink(&target, &leaf).unwrap();
        symlink(
            outside.path().join("blake3/00"),
            root.path().join("blake3/aa"),
        )
        .unwrap();
        let mut scan = client.file_gc().unwrap().listing();
        while let Some(batch) = scan.next_batch().unwrap() {
            assert!(batch.is_empty());
        }
        let result = client
            .file_gc()
            .unwrap()
            .prepare_delete_batch(&mut std::iter::once(oid(1)))
            .unwrap()
            .delete();
        assert_eq!(result.confirmed, 1);
        assert!(result.error.is_none());
        assert!(target.is_file());
        assert!(std::fs::symlink_metadata(&leaf).is_err());
    }
}
