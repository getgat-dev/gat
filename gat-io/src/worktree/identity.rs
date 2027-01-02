//! A folded spelling is a search key. Only the filesystem can establish
//! that the two paths name the very same directory entry.

#[cfg(unix)]
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization as _;

/// An intentionally broad candidate key, shared with the state index.
pub(crate) fn spelling_key(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    // Some volumes compare uppercase characters, others use Unicode
    // case folding. Full folding unifies both forms of Greek sigma.
    fold_decomposed(name.nfd())
}

/// Terminate a complete name at a component boundary. Shortening this
/// key to fit a directory sample safely turns it into a broader prefix.
pub(crate) fn spelling_literal(name: &str) -> String {
    let mut key = spelling_key(name);
    key.push('/');
    key
}

/// A glob may continue a Unicode combining sequence. Only the part
/// through its last starter is guaranteed to remain a prefix under NFD.
pub(crate) fn spelling_prefix(prefix: &str) -> String {
    if prefix.is_ascii() || prefix.ends_with('/') {
        return spelling_key(prefix);
    }
    let decomposed: String = prefix.nfd().collect();
    let stable = decomposed
        .trim_end_matches(|c| unicode_normalization::char::canonical_combining_class(c) != 0);
    fold_decomposed(stable.chars())
}

fn fold_decomposed(chars: impl Iterator<Item = char>) -> String {
    let upper: String = chars.flat_map(char::to_uppercase).collect();
    unicase::UniCase::unicode(upper).to_folded_case()
}

/// One ordered checkout. Retirement and publication keep its directory
/// listing current. Physical identities are always checked afresh.
pub struct WorktreeCheckout<'root> {
    pub(super) root: &'root Path,
    // A directory may have children in several validation or commit
    // windows. Conflicting requests for its spelling block the rename.
    parents: BTreeMap<PathBuf, Option<PathBuf>>,
    pub(super) spellings: Option<&'root crate::CheckoutSpellings<'root>>,
    #[cfg(unix)]
    links: RefCell<Vec<DirectoryLinks>>,
    #[cfg(all(unix, test))]
    scans: std::cell::Cell<usize>,
}

impl<'root> WorktreeCheckout<'root> {
    pub(super) const fn new(root: &'root Path) -> Self {
        Self {
            root,
            parents: BTreeMap::new(),
            spellings: None,
            #[cfg(unix)]
            links: RefCell::new(Vec::new()),
            #[cfg(all(unix, test))]
            scans: std::cell::Cell::new(0),
        }
    }

    pub(super) fn claim_parents(&mut self, old: &Path, new: &Path) {
        for (from, to) in old.ancestors().zip(new.ancestors()).skip(1) {
            if from == to {
                break;
            }
            if from.file_name() == to.file_name() {
                continue;
            }
            self.parents
                .entry(from.to_owned())
                .and_modify(|name| {
                    if name.as_deref() != Some(to) {
                        *name = None;
                    }
                })
                .or_insert_with(|| Some(to.to_owned()));
        }
    }

    /// Check the final, committed spelling of every child before changing
    /// its parent. Descendants sort after ancestors, so visit in reverse.
    /// No list of sibling files needs to survive a commit boundary.
    pub fn finish_aliases<E>(self, committed: &crate::StateStore) -> Result<(), E>
    where
        E: From<super::WorktreeMutationError>
            + From<super::WorktreePathError>
            + From<crate::StateStoreError>,
    {
        let Some(spellings) = self.spellings else {
            return Ok(());
        };
        for (from, destination) in self.parents.into_iter().rev() {
            let Some(to) = destination else {
                continue;
            };
            let relative = |path: &Path| {
                let path = path.strip_prefix(self.root).ok()?;
                super::GatPath::normalize(path).ok()
            };
            let (Some(source), Some(target)) = (relative(&from), relative(&to)) else {
                continue;
            };
            if super::check_ancestors(self.root, &source, super::Access::Mutate)?
                != super::Ancestry::Directories
                || super::entry_kind(&from, &source)? != super::EntryKind::Directory
                || !same_directory(&from, &to).unwrap_or(false)
                || !super::directory_matches::<E>(&from, &target, &mut |path, kind| {
                    Ok(spellings.owns_child(committed, path, kind.is_dir())?)
                })?
            {
                continue;
            }
            super::moves::rename_spelling(&from, &to, &source)?;
        }
        Ok(())
    }

    /// Limit spelling changes and physical name lookups to this checkout.
    #[must_use]
    pub fn with_spellings(self, spellings: &'root crate::CheckoutSpellings<'root>) -> Self {
        Self {
            spellings: Some(spellings),
            ..self
        }
    }

    /// The location of `other` if it names the very entry at `path`, which
    /// is already confined. Descend into `other` only for as long as its
    /// parents are the very same directories. An unrelated subtree may be
    /// inaccessible, unselected, or contain a symlink.
    pub(super) fn alias(
        &self,
        path: &super::GatPath,
        other: &super::GatPath,
    ) -> super::PathResult<Option<PathBuf>> {
        let selected = super::resolve_worktree_path(self.root, path)?;
        let candidate = super::resolve_worktree_path(self.root, other)?;
        let same = compare_entries(&selected, &candidate).and_then(|comparison| match comparison {
            Comparison::Distinct => Ok(false),
            Comparison::Same => Ok(true),
            #[cfg(windows)]
            Comparison::Linked => same_link(&selected, &candidate),
            #[cfg(unix)]
            Comparison::Linked { inode } => self.same_link(&selected, &candidate, inode),
        });
        Ok(same.map_err(comparison_failed(path))?.then_some(candidate))
    }

    /// Whether `other` is a different spelling of the very entry at `path`,
    /// be it a file, a symlink or a directory, so that renaming one to the
    /// other replaces nothing. Both paths are already confined.
    pub(super) fn respells(
        &self,
        path: &super::GatPath,
        other: &super::GatPath,
    ) -> super::PathResult<bool> {
        // Hard links are only told apart among equivalent spellings.
        if path == other || spelling_key(path.as_str()) != spelling_key(other.as_str()) {
            return Ok(false);
        }
        let selected = super::resolve_worktree_path(self.root, path)?;
        let candidate = super::resolve_worktree_path(self.root, other)?;
        Ok(
            same_directory(&selected, &candidate).map_err(comparison_failed(path))?
                || self.alias(path, other)?.is_some(),
        )
    }

    /// A child move cannot rename a shared ancestor. Only inspect the
    /// physical spelling when both names actually reach the same directory.
    pub(super) fn changes_parent_spelling(
        &self,
        src: &super::GatPath,
        dst: &super::GatPath,
    ) -> super::PathResult<bool> {
        fn parents(path: &super::GatPath) -> impl Iterator<Item = &str> {
            let mut parts = path.as_str().split('/');
            parts.next_back();
            parts
        }

        let mut parent = self.root.to_owned();
        for (old, new) in parents(src).zip(parents(dst)) {
            if old != new {
                if spelling_key(old) != spelling_key(new)
                    || !same_directory_entry(&parent.join(old), &parent.join(new))
                        .map_err(comparison_failed(dst))?
                {
                    break;
                }
                if !lists_name(&parent, new).map_err(comparison_failed(dst))? {
                    return Ok(true);
                }
            }
            parent.push(new);
        }
        Ok(false)
    }
}

fn comparison_failed(
    path: &super::GatPath,
) -> impl FnOnce(io::Error) -> super::WorktreePathError + '_ {
    |source| super::WorktreePathError::Io {
        operation: "comparing directory entries for",
        path: path.clone(),
        source,
    }
}

/// What the identities of two names establish.
enum Comparison {
    Distinct,
    Same,
    /// One file under differently spelled names, which may be separate links.
    #[cfg(windows)]
    Linked,
    #[cfg(unix)]
    Linked {
        inode: u64,
    },
}

fn compare_entries(selected: &Path, candidate: &Path) -> io::Result<Comparison> {
    if selected.parent() != candidate.parent() {
        let (Some(left), Some(right)) = (selected.parent(), candidate.parent()) else {
            return Ok(Comparison::Distinct);
        };
        if !same_directory(left, right)? {
            return Ok(Comparison::Distinct);
        }
    }
    // A folded spelling is often absent on a case-sensitive volume.
    // Rule it out before opening the selected file again.
    let Some(right) = entry(candidate)? else {
        return Ok(Comparison::Distinct);
    };
    let Some(left) = entry(selected)? else {
        return Ok(Comparison::Distinct);
    };
    if left.kind.is_dir() || left.kind != right.kind || left.id != right.id {
        return Ok(Comparison::Distinct);
    }
    if left.links == 1 || selected.file_name() == candidate.file_name() {
        return Ok(Comparison::Same);
    }
    #[cfg(windows)]
    let linked = Comparison::Linked;
    #[cfg(unix)]
    let linked = Comparison::Linked { inode: left.id.1 };
    Ok(linked)
}

/// Windows returns the normalized spelling of the opened hard link.
#[cfg(windows)]
fn same_link(selected: &Path, candidate: &Path) -> io::Result<bool> {
    Ok(fs::canonicalize(selected)? == fs::canonicalize(candidate)?)
}

fn same_directory(left: &Path, right: &Path) -> io::Result<bool> {
    let mut parent = std::path::PathBuf::new();
    let mut other = std::path::PathBuf::new();
    if left.iter().count() != right.iter().count() {
        return Ok(false);
    }
    for (a, b) in left.iter().zip(right.iter()) {
        parent.push(a);
        other.push(b);
        if a != b && !same_directory_entry(&parent, &other)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_directory_entry(left: &Path, right: &Path) -> io::Result<bool> {
    let (Some(one), Some(two)) = (entry(left)?, entry(right)?) else {
        return Ok(false);
    };
    Ok(one.kind.is_dir() && two.kind.is_dir() && one.id == two.id)
}

fn lists_name(parent: &Path, name: &str) -> io::Result<bool> {
    for item in fs::read_dir(parent)? {
        if item?.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

struct Identity {
    kind: fs::FileType,
    id: (u64, u64),
    links: u64,
    // Pin the file ID until both handles have been compared.
    #[cfg(windows)]
    _handle: fs::File,
}

fn entry(path: &Path) -> io::Result<Option<Identity>> {
    match identify(path) {
        Ok(identity) => Ok(Some(identity)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Confirm an alternate spelling of a cache location or one of its
/// reserved entries. Names alone cannot reveal a directory's case policy.
pub(crate) fn same_object(a: &Path, b: &Path) -> bool {
    matches!((identify(a), identify(b)), (Ok(a), Ok(b)) if a.kind == b.kind && a.id == b.id)
}

#[cfg(unix)]
fn identify(path: &Path) -> io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path)?;
    Ok(Identity {
        kind: meta.file_type(),
        id: (meta.dev(), meta.ino()),
        links: meta.nlink(),
    })
}

#[cfg(windows)]
fn identify(path: &Path) -> io::Result<Identity> {
    use std::os::windows::fs::OpenOptionsExt;
    // Open directories as well as leaves, without following reparse points
    // or requiring permission to read the file's contents.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let info = winapi_util::file::information(&file)?;
    Ok(Identity {
        kind: file.metadata()?.file_type(),
        id: (info.volume_serial_number(), info.file_index()),
        links: info.number_of_links(),
        _handle: file,
    })
}

/// A hard link can have several names even in a case-insensitive directory.
/// Group physical names by folded spelling so a directory full of links to
/// one inode takes linear work.
#[cfg(unix)]
struct DirectoryLinks {
    parent: std::path::PathBuf,
    stamp: DirectoryStamp,
    only_inode: Option<u64>,
    names: std::collections::HashMap<String, Vec<(u64, String)>>,
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct DirectoryStamp {
    id: (u64, u64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl DirectoryStamp {
    fn read(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Self {
            id: (meta.dev(), meta.ino()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

#[cfg(unix)]
impl DirectoryLinks {
    fn read(
        parent: &Path,
        stamp: DirectoryStamp,
        key: &str,
        inode: u64,
        candidates: Option<Vec<String>>,
    ) -> io::Result<Self> {
        use std::os::unix::fs::DirEntryExt;
        let mut names = std::collections::HashMap::<_, Vec<_>>::new();
        let restricted = candidates.is_some();
        if let Some(leaves) = candidates {
            for name in leaves {
                names.entry(name).or_default();
            }
            names.entry(key.to_owned()).or_default();
        }
        // For one ambiguity the directory entry supplies an allocation-free
        // filter. Multiple handoffs share one pass even for distinct inodes.
        let only_inode = (names.len() <= 1).then_some(inode);
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            if only_inode.is_some_and(|id| id != entry.ino()) {
                continue;
            }
            if let Ok(name) = entry.file_name().into_string() {
                let key = spelling_key(&name);
                if let Some(group) = names.get_mut(&key) {
                    group.push((entry.ino(), name));
                } else if !restricted {
                    names.insert(key, vec![(entry.ino(), name)]);
                }
            }
        }
        Ok(Self {
            parent: parent.to_owned(),
            stamp,
            only_inode,
            names,
        })
    }

    fn same_link(&self, a: &str, b: &str, inode: u64) -> io::Result<bool> {
        let mut direct = 0;
        let mut total = 0;
        for (id, name) in self.names.get(&spelling_key(a)).into_iter().flatten() {
            if *id != inode {
                continue;
            }
            total += 1;
            if name.eq_ignore_ascii_case(a) || name.eq_ignore_ascii_case(b) {
                direct += 1;
                if direct == 2 {
                    return Ok(false);
                }
            }
        }
        if total == 1 || (direct == 1 && a.eq_ignore_ascii_case(b)) {
            return Ok(true);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cannot distinguish hard links with equivalent spellings",
        ))
    }
}

#[cfg(unix)]
fn leaf(path: &Path) -> &str {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .expect("canonical worktree leaf")
}

#[cfg(unix)]
pub(super) enum LinkChange<'a> {
    Removed,
    Renamed(&'a Path),
    Published(&'a fs::Metadata),
}

/// Path order interleaves files with entire child subtrees. Keep the
/// listings on the active branch so returning to a parent costs no scan.
#[cfg(unix)]
fn enter(listings: &mut Vec<DirectoryLinks>, parent: &Path) {
    while listings
        .last()
        .is_some_and(|links| !parent.starts_with(&links.parent))
    {
        listings.pop();
    }
}

#[cfg(unix)]
impl WorktreeCheckout<'_> {
    fn same_link(&self, a: &Path, b: &Path, inode: u64) -> io::Result<bool> {
        let parent = a.parent().expect("worktree paths have a parent");
        let mut listings = self.links.borrow_mut();
        enter(&mut listings, parent);
        let stamp = DirectoryStamp::read(parent)?;
        let key = spelling_key(leaf(a));
        if let Some(links) = listings.last()
            && links.parent == parent
        {
            if links.stamp == stamp
                && links.only_inode.is_none_or(|id| id == inode)
                && links.names.contains_key(&key)
            {
                return links.same_link(leaf(a), leaf(b), inode);
            }
            listings.pop();
        }
        #[cfg(test)]
        self.scans.set(self.scans.get() + 1);
        let candidates = self.spellings.and_then(|spellings| {
            let relative = parent.strip_prefix(self.root).ok()?.to_str()?;
            Some(spellings.retiring_leaves(relative, &key))
        });
        let links = DirectoryLinks::read(parent, stamp, &key, inode, candidates)?;
        let same = links.same_link(leaf(a), leaf(b), inode);
        listings.push(links);
        same
    }

    /// Do not attribute an intervening directory change to our own write.
    pub(super) fn before_mutation(&self, path: &Path) {
        let mut listings = self.links.borrow_mut();
        if listings.is_empty() {
            return;
        }
        let parent = path.parent().expect("worktree paths have a parent");
        enter(&mut listings, parent);
        if let Some(links) = listings.last()
            && parent == links.parent
            && !DirectoryStamp::read(&links.parent).is_ok_and(|stamp| stamp == links.stamp)
        {
            listings.pop();
        }
    }

    /// Patch only an unambiguous name in the original directory. An uncertain
    /// spelling forces a fresh listing.
    pub(super) fn update_link(&self, old: &Path, change: LinkChange<'_>) {
        use std::os::unix::fs::MetadataExt;
        let mut listings = self.links.borrow_mut();
        let Some(links) = listings.last_mut() else {
            return;
        };
        if old.parent() != Some(&links.parent) {
            return;
        }
        let name = leaf(old);
        if let Ok(stamp) = DirectoryStamp::read(&links.parent)
            && stamp.id == links.stamp.id
        {
            let Some(names) = links.names.get_mut(&spelling_key(name)) else {
                links.stamp = stamp;
                return;
            };
            let index = names.iter().position(|(_, physical)| physical == name);
            match (change, index) {
                (LinkChange::Removed, Some(index)) => {
                    names.swap_remove(index);
                }
                (LinkChange::Renamed(new), Some(index)) => {
                    leaf(new).clone_into(&mut names[index].1);
                }
                (LinkChange::Published(meta), Some(index)) => names[index].0 = meta.ino(),
                (LinkChange::Published(meta), None) if names.is_empty() => {
                    names.push((meta.ino(), name.to_owned()));
                }
                _ => {
                    listings.pop();
                    return;
                }
            }
            links.stamp = stamp;
        } else {
            listings.pop();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn one_hardlink_comparison_retains_only_possible_spellings() {
        use gat_core::lexical_path::GatPath;
        use gat_core::lock::Entry;
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_owned());
        let dir = tmp.path().join("data");
        fs::create_dir(&dir).unwrap();
        let old = dir.join("M");
        fs::write(&old, b"one").unwrap();
        if dir.join("m").exists() {
            return;
        }
        fs::hard_link(&old, dir.join("m")).unwrap();
        for i in 0..256 {
            let path = dir.join(format!("neighbor-{i}"));
            if i % 2 == 0 {
                fs::hard_link(&old, path).unwrap();
            } else {
                fs::write(path, []).unwrap();
            }
        }
        let path = |name: &str| GatPath::parse_canonical(name).unwrap();
        let mut store = crate::StateStore::open(&layout).unwrap();
        let old = Entry {
            path: path("data/M"),
            oid: gat_core::oid::Oid::from_bytes([1; 32]),
        };
        store
            .upsert_rows(&[crate::MaterializedRow::from_entry(old.clone(), None)])
            .unwrap();
        let names = crate::CheckoutSpellings::new(&store, None);
        names.desired(&old.path).unwrap();
        let checkout = layout.worktree_client().checkout().with_spellings(&names);
        assert!(!checkout.same_entry(&old.path, &path("data/m")).unwrap());
        let listings = checkout.links.borrow();
        let links = listings.last().unwrap();
        assert_eq!(links.names.len(), 1);
        assert_eq!(links.names["m"].len(), 2);
    }

    #[test]
    fn retiring_multiple_inodes_shares_a_filtered_scan_under_a_unicode_parent() {
        use gat_core::lexical_path::GatPath;
        use gat_core::lock::Entry;
        use gat_core::oid::Oid;

        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_owned());
        let dir = tmp.path().join("Données/模型");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("unrelated"), []).unwrap();
        let path = |name| GatPath::parse_canonical(&format!("Données/模型/{name}")).unwrap();
        let entries = ["ALPHA", "BETA", "nested/GAMMA"].map(|name| Entry {
            path: path(name),
            oid: Oid::from_bytes(*blake3::hash(name.as_bytes()).as_bytes()),
        });
        for name in ["ALPHA", "BETA"] {
            let other = dir.join(name.to_ascii_lowercase());
            fs::write(dir.join(name), name).unwrap();
            if other.exists() {
                return; // Cannot create independent names on this volume.
            }
            fs::hard_link(dir.join(name), other).unwrap();
        }
        let mut store = crate::StateStore::open(&layout).unwrap();
        store
            .upsert_rows(&entries.map(|entry| crate::MaterializedRow::from_entry(entry, None)))
            .unwrap();
        let names = crate::CheckoutSpellings::new(&store, None);
        names.desired(&path("ALPHA")).unwrap();
        let checkout = layout.worktree_client().checkout().with_spellings(&names);
        for (old, kept) in [("ALPHA", "alpha"), ("BETA", "beta")] {
            assert!(!checkout.same_entry(&path(old), &path(kept)).unwrap());
        }
        assert_eq!(checkout.scans.get(), 1);
        assert_eq!(checkout.links.borrow().last().unwrap().names.len(), 2);
    }

    #[test]
    fn interleaved_retirements_and_publications_share_one_directory_scan() {
        use gat_core::config::MaterializationMode;
        use gat_core::lexical_path::GatPath;
        use gat_core::lock::Entry;

        let root = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(root.path().to_owned());
        let cache = layout.resolve_cache_root(None);
        let (replacement, _) = cache.writer().ingest(&b"new"[..]).unwrap();
        let client = cache.open_client();
        let seed = root.path().join("seed");
        fs::write(&seed, b"tracked").unwrap();
        let pairs = ["alpha", "beta", "gamma"].map(|name| {
            (
                root.path().join(name.to_uppercase()),
                root.path().join(name),
            )
        });
        for (old, new) in &pairs {
            fs::hard_link(&seed, old).unwrap();
            if new.exists() {
                return; // A case-insensitive directory cannot hold both entries.
            }
            fs::hard_link(&seed, new).unwrap();
        }
        let entry = |path: &Path| Entry {
            path: GatPath::parse_canonical(leaf(path)).unwrap(),
            oid: replacement.oid,
        };
        let mut store = crate::StateStore::open(&layout).unwrap();
        store
            .upsert_rows(
                &pairs
                    .each_ref()
                    .map(|(old, _)| crate::MaterializedRow::from_entry(entry(old), None)),
            )
            .unwrap();
        store
            .upsert_desired_for_test(
                &pairs.each_ref().map(|(_, new)| entry(new)),
                crate::lock::LockShardLevels::FLAT,
            )
            .unwrap();
        let names = crate::CheckoutSpellings::new(&store, None);
        let mut checkout = layout.worktree_client().checkout().with_spellings(&names);
        for (old, new) in pairs {
            let retired = checkout.retire(&entry(&old).path, None).unwrap();
            assert!(matches!(
                retired,
                super::super::Retirement::Retired(Some(_))
            ));
            assert_eq!(fs::read(&new).unwrap(), b"tracked");
            let published = checkout
                .materialize(
                    &client,
                    &entry(&new),
                    &MaterializationMode::Hardlink.into(),
                    None,
                )
                .unwrap();
            assert!(matches!(
                published,
                super::super::Materialization::Published(_)
            ));
            assert_eq!(fs::read(&new).unwrap(), b"new");
        }
        assert_eq!(checkout.scans.get(), 1);
    }

    #[test]
    fn alternating_hardlink_parents_scan_each_directory_once() {
        let root = tempfile::tempdir().unwrap();
        let seed = root.path().join("seed");
        fs::write(&seed, b"data").unwrap();
        let inode = fs::symlink_metadata(&seed).unwrap().ino();
        let mut pairs = Vec::new();
        for i in 0..16 {
            let child = root.path().join(format!("{i:02}s"));
            fs::create_dir(&child).unwrap();
            for dir in [root.path(), &child] {
                let old = dir.join(format!("{i:02}M"));
                let kept = dir.join(format!("{i:02}m"));
                fs::hard_link(&seed, &old).unwrap();
                if kept.exists() {
                    return; // Cannot create independent names on this volume.
                }
                fs::hard_link(&seed, &kept).unwrap();
                pairs.push((old, kept));
            }
        }
        let checkout = WorktreeCheckout::new(root.path());
        for (old, kept) in pairs {
            assert!(!checkout.same_link(&old, &kept, inode).unwrap());
            checkout.before_mutation(&old);
            fs::remove_file(&old).unwrap();
            checkout.update_link(&old, LinkChange::Removed);
            assert!(checkout.links.borrow().len() <= 2);
        }
        assert_eq!(checkout.scans.get(), 17);
    }

    #[test]
    fn a_changed_directory_is_not_mistaken_for_a_checkout_mutation() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("files");
        fs::create_dir(&dir).unwrap();
        let leaf = dir.join("a");
        fs::write(&leaf, b"old").unwrap();
        let inode = fs::symlink_metadata(&leaf).unwrap().ino();
        let checkout = WorktreeCheckout::new(root.path());
        assert!(checkout.same_link(&leaf, &dir.join("A"), inode).unwrap());
        // A directory swap is observable even on coarse timestamp filesystems.
        fs::rename(&dir, root.path().join("old")).unwrap();
        fs::create_dir(&dir).unwrap();
        checkout.before_mutation(&leaf);
        assert!(checkout.links.borrow().is_empty());
    }

    #[test]
    fn hard_link_names_can_differ_from_both_lookups() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("Straße.bin");
        let new = root.path().join("strasse.bin");
        fs::write(&old, b"tracked").unwrap();
        let inode = fs::symlink_metadata(&old).unwrap().ino();
        if new.exists() {
            return;
        }
        fs::hard_link(&old, root.path().join("STRASSE.bin")).unwrap();
        // Simulate the spelling returned by a case-insensitive mount even
        // on a case-sensitive test volume.
        let aliases = WorktreeCheckout::new(root.path());
        assert!(!aliases.same_link(&old, &new, inode).unwrap());
        assert!(!aliases.same_link(&new, &old, inode).unwrap());
        assert!(
            aliases
                .same_link(&old, &root.path().join("straße.bin"), inode)
                .unwrap()
        );
    }
}
