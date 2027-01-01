//! Track membership against the immutable Git index, leaving sparse
//! directories collapsed until a candidate actually falls below one.

use std::hash::{DefaultHasher, Hasher};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use gix::bstr::{BStr, ByteSlice as _};
use gix::hashtable::hash_table::HashTable;

use super::{GitDiscoveryError, GitDiscoveryErrorKind};

pub(super) struct TrackedIndex {
    index: gix::worktree::Index,
    sparse: Option<Box<Mutex<SparseTrees>>>,
    // Only ignoreCase repositories need a second lookup. Build it on the
    // first exact miss and share it across all selectors.
    folded: Option<OnceLock<HashTable<usize>>>,
}

impl TrackedIndex {
    pub(super) fn open(root: &Path) -> Result<Self, GitDiscoveryError> {
        let repo = gix::open(root).map_err(|source| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::OpenRepository,
                "opening git repository",
                source,
            )
        })?;
        let index = repo.index_or_empty().map_err(|source| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::ReadIndex,
                "opening git index",
                source,
            )
        })?;
        let ignore_case = repo
            .config_snapshot()
            .try_boolean("core.ignoreCase")
            .map_err(|source| {
                GitDiscoveryError::new(
                    GitDiscoveryErrorKind::OpenRepository,
                    "reading core.ignoreCase",
                    source,
                )
            })?
            .unwrap_or(false);
        let sparse = index.is_sparse().then(|| {
            Box::new(Mutex::new(SparseTrees {
                repo,
                levels: Vec::new(),
            }))
        });
        Ok(Self {
            index,
            sparse,
            folded: ignore_case.then(OnceLock::new),
        })
    }

    pub(super) fn contains(&self, path: &BStr) -> Result<bool, GitDiscoveryError> {
        if let Some(folded) = &self.folded {
            return self.contains_folded(path, folded);
        }
        let Err(next) = self.index.entry_index_by_path(path) else {
            return Ok(true);
        };
        // A collapsed entry ends in '/' and has no indexed descendants,
        // so it immediately precedes any path beneath it in index order.
        if let Some(trees) = &self.sparse
            && let Some(entry) = self.index.entries()[..next].last()
            && entry.mode.is_sparse()
            && path.starts_with(entry.path(&self.index))
        {
            return self.below(trees, entry, path);
        }
        Ok(false)
    }

    fn contains_folded(
        &self,
        path: &BStr,
        folded: &OnceLock<HashTable<usize>>,
    ) -> Result<bool, GitDiscoveryError> {
        let entries = self.index.entries();
        if folded.get().is_none() && self.index.entry_index_by_path(path).is_ok() {
            return Ok(true);
        }

        let name = |i: usize| entries[i].path(&self.index);
        let table = folded.get_or_init(|| {
            let mut table = HashTable::with_capacity(entries.len());
            let hash = |i: &usize| folded_hash(name(*i));
            for i in 0..entries.len() {
                table.insert_unique(hash(&i), i, hash);
            }
            table
        });
        if table
            .find(folded_hash(path), |&i| name(i).eq_ignore_ascii_case(path))
            .is_some()
        {
            return Ok(true);
        }
        // Case folding changes the sort order. Probe each directory prefix
        // in the same table used for file names, including its trailing '/'.
        if let Some(trees) = &self.sparse {
            for slash in path.find_iter(b"/") {
                let prefix = &path[..=slash];
                for &i in table.iter_hash(folded_hash(prefix)) {
                    if entries[i].mode.is_sparse()
                        && name(i).eq_ignore_ascii_case(prefix)
                        && self.below(trees, &entries[i], path)?
                    {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn below(
        &self,
        trees: &Mutex<SparseTrees>,
        entry: &gix::index::Entry,
        path: &BStr,
    ) -> Result<bool, GitDiscoveryError> {
        let rest = &path[entry.path(&self.index).len()..];
        trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tracks(entry.id, rest, self.folded.is_some())
            .map_err(|source| {
                GitDiscoveryError::new(
                    GitDiscoveryErrorKind::ReadIndex,
                    "reading sparse index tree",
                    source,
                )
            })
    }
}

// Git folds ASCII bytes only. Keep positions in the immutable index so
// neither building the table nor querying it allocates path strings. Hashing
// folded chunks is several times faster than hashing single bytes.
fn folded_hash(path: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut buffer = [0; 64];
    for chunk in path.chunks(buffer.len()) {
        let folded = &mut buffer[..chunk.len()];
        folded.copy_from_slice(chunk);
        folded.make_ascii_lowercase();
        hasher.write(folded);
    }
    hasher.finish()
}

/// Keep one decoded tree per path component. A walk can reuse the parent
/// for every sibling without retaining all the directories it has visited.
struct SparseTrees {
    repo: gix::Repository,
    levels: Vec<(gix::ObjectId, HashTable<gix::objs::tree::Entry>)>,
}

impl SparseTrees {
    fn entries(
        &mut self,
        depth: usize,
        id: gix::ObjectId,
    ) -> gix::Result<&HashTable<gix::objs::tree::Entry>> {
        if self
            .levels
            .get(depth)
            .is_none_or(|(cached, _)| *cached != id)
        {
            self.levels.truncate(depth);
            let mut entries = HashTable::new();
            let hash = |entry: &gix::objs::tree::Entry| folded_hash(&entry.filename);
            for entry in self.repo.find_tree(id)?.iter() {
                let entry = entry?.detach().into();
                entries.insert_unique(hash(&entry), entry, hash);
            }
            self.levels.push((id, entries));
        }
        Ok(&self.levels[depth].1)
    }

    fn tracks(&mut self, tree: gix::ObjectId, path: &[u8], ignore_case: bool) -> gix::Result<bool> {
        // Distinct trees can have the same folded name. Any matching
        // branch can contain the file.
        let mut next = Some((tree, path, 0));
        let mut alternatives = Vec::new();
        while let Some((id, path, depth)) = next.take().or_else(|| alternatives.pop()) {
            let mut parts = path.splitn(2, |&byte| byte == b'/');
            let name = parts.next().expect("split always yields a component");
            let rest = parts.next();
            for entry in self.entries(depth, id)?.iter_hash(folded_hash(name)) {
                if entry.filename != name
                    && !(ignore_case && entry.filename.eq_ignore_ascii_case(name))
                {
                    continue;
                }
                match rest {
                    Some(rest) if entry.mode.is_tree() => {
                        if let Some(other) = next.replace((entry.oid, rest, depth + 1)) {
                            alternatives.push(other);
                        }
                    }
                    None if !entry.mode.is_tree() => return Ok(true),
                    _ => {}
                }
            }
        }
        Ok(false)
    }
}
