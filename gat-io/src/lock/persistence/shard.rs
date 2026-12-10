//! On-disk fan-out layout for a sharded `gat.lock/` directory: which shard
//! file a given tracked path's row belongs in, and how to enumerate /
//! clean up shard files, all keyed by `blake3(path)` just as typed cache OIDs
//! are placed into their content-addressed fan-out layout.

use super::{LeafKind, LockError, Result, leaf_kind};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Path, relative to the `gat.lock/` directory, of the shard file that
/// `path`'s row belongs in at `levels` fan-out levels:
/// the first `levels` bytes of `blake3(path)`, hex-encoded two
/// characters per level, nested one directory per level except the
/// last, which is the `.tsv` file itself. E.g. `levels=1` ->
/// `xx.tsv`, `levels=2` -> `xx/yy.tsv`.
#[cfg(test)]
pub fn rel_path(
    path: &gat_core::lexical_path::GatPath,
    levels: gat_core::lock::LockShardLevels,
) -> PathBuf {
    let shard_id = gat_core::lock::LockShardId::for_path(path, levels);
    super::relative_shard_path(&shard_id).expect("non-flat shard has a relative path")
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

/// Remove `dir` if it is empty; `false` when it still has entries.
fn remove_dir_if_empty(dir: &Path) -> Result<bool> {
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(source) => Err(LockError::io("removing", dir, source)),
    }
}

/// Delete one known shard file (relative to the `gat.lock/` directory) if
/// it exists, then prune any now-empty parent directories back up toward
/// `base`. This is the sparse-write counterpart of [`remove_stale`]:
/// sparse publication already knows exactly which touched shard emptied
/// out, so it should remove only that one file instead of rescanning the
/// whole shard tree to rediscover it.
pub fn remove_file_and_empty_parents(base: &Path, rel: &Path) -> Result<()> {
    let file = base.join(rel);
    match std::fs::remove_file(&file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(LockError::io("removing", file, e)),
    }
    let mut cur = file.parent();
    while let Some(dir) = cur
        && dir != base
        && remove_dir_if_empty(dir)?
    {
        cur = dir.parent();
    }
    Ok(())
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
        remove_file_and_empty_parents(base, Path::new("aa/bb/removed.tsv")).unwrap();
        assert!(!base.join("aa/bb").exists());
        assert!(base.join("aa/kept.tsv").is_file());
        remove_file_and_empty_parents(base, Path::new("aa/kept.tsv")).unwrap();
        assert!(!base.join("aa").exists());
        assert!(base.is_dir());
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
