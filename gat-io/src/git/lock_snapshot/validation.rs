//! Bounded, disposable evidence of complete Git lock validation.
//!
//! The key covers the entire sorted shard manifest. No individual shard
//! can establish that a path is compatible with every other file. Change
//! the domain whenever the lock validation rules change.

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use gat_core::lock::LockShardId;
use gat_core::lock::validated::ValidatedLockFile;

use super::{LockSnapshot, LockSnapshotError};
use crate::lock::{DecodedShard, PathSummary};

/// A comparison can release a decoded file as soon as it has contributed
/// its rows and path summary. Uncertain placement or overlapping names
/// defer to the complete ordered check, including its diagnostic priority.
#[derive(Clone, Copy, Default)]
pub(super) struct Validation {
    summary: PathSummary,
    misplaced: bool,
}

impl FromIterator<Self> for Validation {
    fn from_iter<I: IntoIterator<Item = Self>>(checks: I) -> Self {
        let mut combined = Self::default();
        for check in checks {
            combined.include(check);
        }
        combined
    }
}

impl Validation {
    pub(super) fn for_file(id: LockShardId, file: &ValidatedLockFile<'_>) -> Self {
        let summary = PathSummary::for_file(id, file);
        Self {
            misplaced: summary.is_err(),
            summary: summary.unwrap_or_default(),
        }
    }

    /// Equal paths in the same shard already passed placement and
    /// cross-file checks. Since names below a directory are contiguous,
    /// either neighbor can also establish that a prefix already exists.
    pub(super) fn observe_changes(
        &mut self,
        candidate: &DecodedShard,
        known: Option<&DecodedShard>,
    ) {
        let (id, file) = candidate;
        let Some((_, prior)) = known else {
            return self.include(Self::for_file(*id, file));
        };
        let mut old = prior.entries().peekable();
        let mut previous = "";
        for row in file.entries() {
            while let Some(entry) = old.next_if(|entry| entry.path < row.path) {
                previous = entry.path.as_str();
            }
            let next = old.peek().map_or("", |entry| entry.path.as_str());
            if row.path == next {
                continue;
            }
            if id.validate_path(row.path).is_err() {
                self.misplaced = true;
                return;
            }
            self.summary.observe_path(row.path, |dir| {
                previous.starts_with(dir) || next.starts_with(dir)
            });
        }
    }

    pub(super) const fn include(&mut self, other: Self) {
        self.summary.include(other.summary);
        self.misplaced |= other.misplaced;
    }

    /// Reusing a superset is conservative. Removed names may cause an
    /// unnecessary merge later but can never mask a real conflict.
    pub(super) fn with_base(
        self,
        mut base: PathSummary,
        snapshot: &LockSnapshot,
    ) -> Result<PathSummary, LockSnapshotError> {
        if self.misplaced || !base.can_extend(self.summary) {
            snapshot.read_lock()?;
        }
        base.include(self.summary);
        Ok(base)
    }

    pub(super) fn finish(self, snapshot: &LockSnapshot) -> Result<PathSummary, LockSnapshotError> {
        if self.misplaced || !self.summary.disjoint() {
            snapshot.read_lock()?;
        }
        Ok(self.summary)
    }
}

pub(super) const CACHE_FILE: &str = "gat-validated-locks";
type Key = [u8; blake3::OUT_LEN];
const CAPACITY: usize = 16;
const MAX_BYTES: usize = 8192;

#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    manifest: Key,
    paths: PathSummary,
}

impl LockSnapshot {
    fn validation_key(&self) -> Key {
        const SHARDS_PER_BATCH: usize = 1024;

        let depth = self.shard_levels.get();
        let hash = self.repo.object_hash();
        let mut key = blake3::Hasher::new();
        key.update(b"gat:validated-lock:v2\0");
        key.update(&[depth, hash as u8]);

        // Each record has a fixed-width prefix and Git object ID. Feed
        // BLAKE3 several chunks at once without copying the whole manifest.
        let width = usize::from(depth) + hash.len_in_bytes();
        let mut bytes = Vec::with_capacity(self.shards.len().min(SHARDS_PER_BATCH) * width);
        for batch in self.shards.chunks(SHARDS_PER_BATCH) {
            bytes.clear();
            for shard in batch {
                bytes.extend_from_slice(shard.id.prefix_bytes());
                bytes.extend_from_slice(shard.blob.as_slice());
            }
            key.update(&bytes);
        }
        *key.finalize().as_bytes()
    }
}

/// Only the local Git directory holds evidence. A failed read or concurrent
/// replacement can cost a validation pass, never a successful comparison.
pub(super) struct ValidationCache<'a> {
    dir: &'a Path,
    records: Vec<Record>,
}

impl<'a> ValidationCache<'a> {
    pub(super) fn open(snapshot: &'a LockSnapshot) -> Self {
        let dir = snapshot.repo.git_dir();
        let records = read_records(&dir.join(CACHE_FILE)).unwrap_or_default();
        Self { dir, records }
    }

    pub(super) fn lookup(&self, snapshot: &LockSnapshot) -> Option<PathSummary> {
        if self.records.is_empty() {
            return None;
        }
        let key = snapshot.validation_key();
        self.records
            .iter()
            .find(|r| r.manifest == key)
            .map(|r| r.paths)
    }

    /// Publish only after every input passed whole-lock validation. A
    /// read-only checkout works without ever creating the file.
    pub(super) fn remember(mut self, snapshots: &[(&LockSnapshot, PathSummary)]) {
        for &(snapshot, paths) in snapshots {
            let manifest = snapshot.validation_key();
            self.records.retain(|prior| prior.manifest != manifest);
            self.records.push(Record { manifest, paths });
        }
        self.records
            .drain(..self.records.len().saturating_sub(CAPACITY));
        let _ = self.write();
    }

    fn write(&self) -> io::Result<()> {
        let path = self.dir.join(CACHE_FILE);
        if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&self.records)?;
        let mut file = tempfile::NamedTempFile::new_in(self.dir)?;
        file.write_all(blake3::hash(&bytes).as_bytes())?;
        file.write_all(&bytes)?;
        file.persist(path)?;
        Ok(())
    }
}

fn read_records(path: &Path) -> io::Result<Vec<Record>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let Some((checksum, records)) = bytes.split_first_chunk::<{ blake3::OUT_LEN }>() else {
        return Ok(Vec::new());
    };
    if bytes.len() > MAX_BYTES || blake3::hash(records).as_bytes() != checksum {
        return Ok(Vec::new());
    }
    let records: Vec<Record> = serde_json::from_slice(records)?;
    Ok(if records.len() <= CAPACITY {
        records
    } else {
        Vec::new()
    })
}
