//! Bounded, disposable evidence of complete Git lock validation.
//!
//! The key covers the entire sorted shard manifest. No individual shard
//! can establish that a path is compatible with every other file. Change
//! the domain whenever the lock validation rules change.

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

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

impl Validation {
    pub(super) fn observe(&mut self, (id, file): &DecodedShard) {
        match PathSummary::for_file(*id, file) {
            Ok(summary) => self.summary.include(summary),
            Err(_) => self.misplaced = true,
        }
    }

    pub(super) const fn include(&mut self, other: Self) {
        self.summary.include(other.summary);
        self.misplaced |= other.misplaced;
    }

    pub(super) fn finish(self, snapshot: &LockSnapshot) -> Result<(), LockSnapshotError> {
        if self.misplaced || !self.summary.disjoint() {
            snapshot.read_lock()?;
        }
        Ok(())
    }
}

pub(super) const CACHE_FILE: &str = "gat-validated-locks";
type Key = [u8; blake3::OUT_LEN];
const CAPACITY: usize = 16;
const MAX_BYTES: usize = CAPACITY * blake3::OUT_LEN;

impl LockSnapshot {
    pub(super) fn has_replacements(&self) -> bool {
        self.repo
            .objects
            .store_ref()
            .replacements()
            .next()
            .is_some()
    }

    fn validation_key(&self) -> Key {
        let mut key = blake3::Hasher::new();
        key.update(b"gat:validated-lock:v1\0");
        key.update(&[self.shard_levels.get(), self.repo.object_hash() as u8]);
        // The layout fixes the prefix width, and one repository uses
        // a single Git object hash algorithm.
        for shard in &self.shards {
            key.update(shard.id.prefix_bytes());
            key.update(shard.blob.as_slice());
        }
        *key.finalize().as_bytes()
    }
}

/// Only the local Git directory holds evidence. A failed read or concurrent
/// replacement can cost a validation pass, never a successful comparison.
pub(super) struct ValidationCache<'a> {
    dir: &'a Path,
    keys: Vec<Key>,
}

impl<'a> ValidationCache<'a> {
    pub(super) fn open(snapshot: &'a LockSnapshot) -> Self {
        let dir = snapshot.repo.git_dir();
        let keys = read_keys(&dir.join(CACHE_FILE)).unwrap_or_default();
        Self { dir, keys }
    }

    pub(super) fn contains(&self, snapshot: &LockSnapshot) -> bool {
        self.keys.contains(&snapshot.validation_key())
    }

    /// Publish only after every input passed whole-lock validation. A
    /// read-only checkout works without ever creating the file.
    pub(super) fn remember(mut self, snapshots: &[&LockSnapshot]) {
        for snapshot in snapshots {
            let key = snapshot.validation_key();
            self.keys.retain(|prior| *prior != key);
            self.keys.push(key);
        }
        self.keys.drain(..self.keys.len().saturating_sub(CAPACITY));
        let _ = self.write();
    }

    fn write(&self) -> io::Result<()> {
        let path = self.dir.join(CACHE_FILE);
        if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
            return Ok(());
        }
        let mut file = tempfile::NamedTempFile::new_in(self.dir)?;
        file.write_all(self.keys.as_flattened())?;
        file.persist(path)?;
        Ok(())
    }
}

fn read_keys(path: &Path) -> io::Result<Vec<Key>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let (keys, remainder) = bytes.as_chunks::<{ blake3::OUT_LEN }>();
    Ok(if remainder.is_empty() {
        keys.to_vec()
    } else {
        Vec::new()
    })
}
