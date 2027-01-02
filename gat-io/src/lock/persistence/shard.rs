//! On-disk fan-out layout for a sharded `gat.lock/` directory: which shard
//! file a given tracked path's row belongs in, and how to enumerate /
//! clean up shard files, all keyed by `blake3(path)` just as typed cache OIDs
//! are placed into their content-addressed fan-out layout.

use super::{LeafKind, LockError, LockShardId, Result, leaf_kind};
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The path of `shard_id`'s file relative to the `gat.lock/` directory: one
/// hex-encoded directory per leading hash byte, with the last byte naming the
/// `.tsv` file. `None` for the flat sentinel, which is `gat.lock` itself.
pub fn relative_path(shard_id: &LockShardId) -> Option<PathBuf> {
    let canonical = shard_id.canonical();
    canonical.as_str().strip_prefix("gat.lock/").map(Into::into)
}

/// Path, relative to the `gat.lock/` directory, of the shard file that
/// `path`'s row belongs in at `levels` fan-out levels.
#[cfg(test)]
pub fn rel_path(
    path: &gat_core::lexical_path::GatPath,
    levels: gat_core::lock::LockShardLevels,
) -> PathBuf {
    relative_path(&LockShardId::for_path(path, levels)).expect("non-flat shard has a relative path")
}

/// The entries of the shard (sub)directory `dir`, classified without
/// following links: a symlink or special file fails instead of being
/// followed, read, or deleted.
fn entries(dir: &Path) -> Result<impl Iterator<Item = Result<(PathBuf, LeafKind)>> + '_> {
    let entries = std::fs::read_dir(dir).map_err(|source| LockError::io("reading", dir, source))?;
    Ok(entries.map(move |entry| {
        let entry = entry.map_err(|source| LockError::io("reading", dir, source))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|source| LockError::io("reading", &path, source))?;
        let kind = leaf_kind(&path, file_type)?;
        Ok((path, kind))
    }))
}

/// Every shard file under `dir` (any depth), collected as absolute paths in
/// directory-read order.
pub fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in entries(dir)? {
        match entry? {
            (path, LeafKind::Directory) => collect_files(&path, out)?,
            (path, LeafKind::File) => out.push(path),
        }
    }
    Ok(())
}

/// One arbitrary shard file under `dir`, descending only as far as needed
/// to find it, for callers that only need the tree's depth. `None` when the
/// tree holds no file.
pub fn first_file(dir: &Path) -> Result<Option<PathBuf>> {
    for entry in entries(dir)? {
        match entry? {
            (path, LeafKind::Directory) => {
                if let Some(found) = first_file(&path)? {
                    return Ok(Some(found));
                }
            }
            (path, LeafKind::File) => return Ok(Some(path)),
        }
    }
    Ok(None)
}

/// Remove every file under `dir` whose `dir`-relative path is not in
/// `keep`, and prune subdirectories left empty, so a depth change or an
/// emptied shard never leaves a stale file behind.
pub fn remove_stale(dir: &Path, keep: &HashSet<PathBuf>) -> Result<()> {
    fn walk(base: &Path, dir: &Path, keep: &HashSet<PathBuf>) -> Result<()> {
        for entry in entries(dir)? {
            match entry? {
                (path, LeafKind::Directory) => {
                    walk(base, &path, keep)?;
                    remove_dir_if_empty(&path)?;
                }
                (path, LeafKind::File) => {
                    let rel = path.strip_prefix(base).expect("walked path is under base");
                    if !keep.contains(rel) {
                        std::fs::remove_file(&path)
                            .map_err(|source| LockError::io("removing", &path, source))?;
                    }
                }
            }
        }
        Ok(())
    }
    walk(dir, dir, keep)
}

/// Remove the shard tree `dir`, which holds no file. A populated tree keeps
/// its files and fails.
pub fn remove_empty_tree(dir: &Path) -> Result<()> {
    for entry in entries(dir)? {
        if let (path, LeafKind::Directory) = entry? {
            remove_empty_tree(&path)?;
        }
    }
    std::fs::remove_dir(dir).map_err(|source| LockError::io("removing", dir, source))
}

/// Durably record the entries of `dir` and every directory below it. Their
/// files must already be synced.
pub fn sync_directories(dir: &Path) -> Result<()> {
    fn collect(dir: PathBuf, out: &mut Vec<PathBuf>) -> Result<()> {
        for entry in entries(&dir)? {
            if let (path, LeafKind::Directory) = entry? {
                collect(path, out)?;
            }
        }
        out.push(dir);
        Ok(())
    }
    let mut directories = Vec::new();
    collect(dir.to_path_buf(), &mut directories)?;
    directories
        .par_iter()
        .try_for_each(|directory| super::sync_directory(directory))
}

/// Remove `dir` if it is empty; `false` when it still has entries or is
/// already gone (pruned along with an earlier sibling).
fn remove_dir_if_empty(dir: &Path) -> Result<bool> {
    crate::local_directory::remove_dir_if_empty(dir)
        .map_err(|source| LockError::io("removing", dir, source))
}

/// The `gat.lock/` directory and the fan-out directories beneath it, each
/// confirmed to be a real directory without following links, so no shard
/// file is ever written or deleted through a symlinked component.
///
/// Callers confirm every parent a publication touches before changing any
/// shard file, so a symlink or special file fails as
/// [`LockError::UnsupportedOnDiskKind`] with the tree unchanged.
/// Confirmations are cached, so shards sharing a fan-out directory probe it
/// once.
pub struct FanOut {
    base: PathBuf,
    confirmed: HashSet<PathBuf>,
}

/// Candidate paths under a repository root. Each reader reuses its
/// buffers and the directory checks for its own batch of shards.
pub(crate) struct CheckoutPaths {
    tree: FanOut,
    path: PathBuf,
}

impl CheckoutPaths {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            tree: FanOut {
                base: root.to_owned(),
                confirmed: HashSet::new(),
            },
            path: PathBuf::new(),
        }
    }

    /// Missing or symlinked parents only disqualify the affected files.
    pub(crate) fn candidate(&mut self, id: super::LockShardId) -> Option<&Path> {
        let canonical = id.canonical();
        let relative = Path::new(canonical.as_str());
        if !self.tree.confirm_parents(relative, false).ok()? {
            return None;
        }
        self.path.clone_from(&self.tree.base);
        self.path.push(relative);
        Some(&self.path)
    }
}

impl FanOut {
    /// Confirm `base` is a real directory, creating it when missing.
    pub fn open(base: &Path) -> Result<Self> {
        confirm_directory(base, true)?;
        Ok(Self {
            base: base.to_path_buf(),
            confirmed: HashSet::new(),
        })
    }

    /// Confirm every fan-out directory above the shard file `rel`,
    /// creating missing ones, and return the shard file's path.
    pub fn create_parents(&mut self, rel: &Path) -> Result<PathBuf> {
        self.confirm_parents(rel, true)?;
        Ok(self.base.join(rel))
    }

    /// Confirm every fan-out directory above the shard file `rel` without
    /// creating any, and return the shard file's path; `None` when a
    /// directory is missing, so the shard file cannot exist either.
    pub fn existing_parents(&mut self, rel: &Path) -> Result<Option<PathBuf>> {
        Ok(self
            .confirm_parents(rel, false)?
            .then(|| self.base.join(rel)))
    }

    fn confirm_parents(&mut self, rel: &Path, create: bool) -> Result<bool> {
        let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Ok(true);
        };
        if self.confirmed.contains(parent) {
            return Ok(true);
        }
        let mut prefix = PathBuf::new();
        for component in parent.components() {
            prefix.push(component);
            if self.confirmed.contains(&prefix) {
                continue;
            }
            if !confirm_directory(&self.base.join(&prefix), create)? {
                return Ok(false);
            }
            self.confirmed.insert(prefix.clone());
        }
        Ok(true)
    }

    /// Prune the fan-out directories above `file` (a path returned by this
    /// fan-out) that are empty, back up toward the base. Pair with
    /// [`remove_file`] for sparse removal: sparse publication already knows
    /// exactly which touched shard emptied out, so it removes only that file
    /// instead of rescanning the whole tree like [`remove_stale`].
    pub fn prune_empty_parents(&mut self, file: &Path) -> Result<()> {
        let mut cur = file.parent();
        while let Some(dir) = cur
            && dir != self.base
            && remove_dir_if_empty(dir)?
        {
            self.confirmed
                .remove(dir.strip_prefix(&self.base).expect("pruned under base"));
            cur = dir.parent();
        }
        Ok(())
    }
}

/// Delete the shard file at `file` (whose parents a [`FanOut`] confirmed)
/// if it exists. A symlinked leaf is unlinked, never followed.
pub fn remove_file(file: &Path) -> Result<()> {
    crate::local_directory::remove_file_if_present(file)
        .map(drop)
        .map_err(|source| LockError::io("removing", file, source))
}

/// Confirm `dir` is a real directory without following links; `false` when
/// it is missing and not `create`d. Creates only `dir` itself, never a
/// parent. A symlink, special file, or regular file there fails as
/// [`LockError::UnsupportedOnDiskKind`].
fn confirm_directory(dir: &Path, create: bool) -> Result<bool> {
    match super::no_follow_leaf_kind(dir)? {
        Some(LeafKind::Directory) => Ok(true),
        Some(LeafKind::File) => Err(LockError::UnsupportedOnDiskKind {
            path: dir.to_path_buf(),
            kind: super::OnDiskKind::NotDirectory,
        }),
        None if !create => Ok(false),
        None => match std::fs::create_dir(dir) {
            Ok(()) => Ok(true),
            // Lost a creation race: classify whatever won it.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if confirm_directory(dir, false)? {
                    Ok(true)
                } else {
                    Err(LockError::io("creating", dir, e))
                }
            }
            Err(e) => Err(LockError::io("creating", dir, e)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gp(s: &str) -> gat_core::lexical_path::GatPath {
        gat_core::lexical_path::GatPath::parse_canonical(s).unwrap()
    }

    #[test]
    fn pruning_stops_at_siblings_and_preserves_the_base_directory() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        std::fs::create_dir_all(base.join("aa/bb")).unwrap();
        std::fs::write(base.join("aa/bb/removed.tsv"), b"shard").unwrap();
        std::fs::write(base.join("aa/kept.tsv"), b"sibling").unwrap();
        let mut fan_out = FanOut::open(base).unwrap();
        for rel in ["aa/bb/removed.tsv", "aa/kept.tsv"] {
            let file = fan_out.existing_parents(Path::new(rel)).unwrap().unwrap();
            remove_file(&file).unwrap();
            fan_out.prune_empty_parents(&file).unwrap();
            if rel == "aa/bb/removed.tsv" {
                assert!(!base.join("aa/bb").exists());
                assert!(base.join("aa/kept.tsv").is_file());
            }
        }
        assert!(!base.join("aa").exists());
        assert!(base.is_dir());
    }

    #[test]
    fn existing_parents_reports_a_missing_fan_out_directory_without_creating_it() {
        let temp = tempfile::tempdir().unwrap();
        let mut fan_out = FanOut::open(temp.path()).unwrap();
        assert_eq!(
            fan_out.existing_parents(Path::new("aa/bb.tsv")).unwrap(),
            None
        );
        assert!(!temp.path().join("aa").exists());
    }

    #[test]
    fn a_regular_file_where_a_fan_out_directory_belongs_is_unsupported() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("aa"), b"not a directory").unwrap();
        let mut fan_out = FanOut::open(temp.path()).unwrap();
        for result in [
            fan_out.create_parents(Path::new("aa/bb.tsv")),
            fan_out
                .existing_parents(Path::new("aa/bb.tsv"))
                .map(Option::unwrap_or_default),
        ] {
            assert!(matches!(
                result,
                Err(LockError::UnsupportedOnDiskKind {
                    kind: super::super::OnDiskKind::NotDirectory,
                    ..
                })
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn fan_out_never_creates_or_confirms_through_a_symlinked_directory() {
        let temp = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(external.path(), temp.path().join("aa")).unwrap();
        let mut fan_out = FanOut::open(temp.path()).unwrap();
        for result in [
            fan_out.create_parents(Path::new("aa/bb/cc.tsv")),
            fan_out
                .existing_parents(Path::new("aa/bb/cc.tsv"))
                .map(Option::unwrap_or_default),
        ] {
            assert!(matches!(
                result,
                Err(LockError::UnsupportedOnDiskKind {
                    kind: super::super::OnDiskKind::Symlink,
                    ..
                })
            ));
        }
        assert!(!external.path().join("bb").exists());
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(external.path(), &link).unwrap();
        assert!(matches!(
            FanOut::open(&link),
            Err(LockError::UnsupportedOnDiskKind {
                kind: super::super::OnDiskKind::Symlink,
                ..
            })
        ));
    }

    #[test]
    fn rel_path_matches_documented_shape() {
        let hash = blake3::hash(b"data/a.bin");
        let b = hash.as_bytes();
        assert_eq!(
            rel_path(
                &gp("data/a.bin"),
                gat_core::lock::LockShardLevels::new(1).unwrap(),
            ),
            PathBuf::from(format!("{:02x}.tsv", b[0]))
        );
        assert_eq!(
            rel_path(
                &gp("data/a.bin"),
                gat_core::lock::LockShardLevels::new(2).unwrap(),
            ),
            PathBuf::from(format!("{:02x}/{:02x}.tsv", b[0], b[1]))
        );
    }

    #[test]
    fn rel_path_is_deterministic_for_the_same_path_and_levels() {
        let levels = gat_core::lock::LockShardLevels::new(2).unwrap();
        assert_eq!(
            rel_path(&gp("a.bin"), levels),
            rel_path(&gp("a.bin"), levels)
        );
    }
}
