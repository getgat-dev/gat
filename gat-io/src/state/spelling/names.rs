//! One side of a checkout spelling lookup. Keep small sets in folded
//! order in memory. A large checkout uses the same ordering in a private
//! SQLite index, independent of the pinned ledger and the checkout writer.

use super::{
    ALL, Candidate, Counterparts, DESIRED_PATHS_FROM, RETIRED, common_prefix, folded, neighbours,
    seek_after_mismatch,
};
use crate::state::{GatPath, Result, StateResultExt, StateStore, decode_path, text_column};
use gat_core::lock::Lock;
use rusqlite::Connection;
use std::collections::HashSet;
use unicase::Ascii;

pub(super) const MEMORY_LIMIT: usize = 4096;

// ASCII borrows the path's storage. Only Unicode needs a normalized key.
type Name = (Option<String>, GatPath);

fn key((fold, path): &Name) -> Ascii<&str> {
    Ascii::new(fold.as_deref().unwrap_or_else(|| path.as_str()))
}

pub(super) enum Names {
    Memory(Vec<Name>),
    Scratch(Box<Connection>),
}

/// Keep the first window as the index for small lookups. Once it
/// overflows, reuse that allocation to batch the remaining inserts.
#[derive(Default)]
struct NameBuffer {
    names: Vec<Name>,
    scratch: Option<Box<Connection>>,
}

impl NameBuffer {
    fn push(&mut self, path: GatPath) -> Result<()> {
        if self.names.len() == MEMORY_LIMIT {
            let db = if let Some(db) = &self.scratch {
                db
            } else {
                // SQLite NOCASE folds ASCII only. Normalize Unicode in
                // Rust for the same ordering as the in-memory lookup.
                let db = crate::sql::scratch_database(
                    "CREATE TABLE names (
                        key TEXT COLLATE NOCASE, path TEXT, PRIMARY KEY (key, path)
                     ) WITHOUT ROWID;",
                )
                .state_context("creating temporary checkout spelling index")?;
                self.scratch.insert(Box::new(db))
            };
            Self::write(db, &self.names)?;
            self.names.clear();
        }
        self.names.push((folded(path.as_str()), path));
        Ok(())
    }

    fn write(db: &Connection, names: &[Name]) -> Result<()> {
        // Keep the compiled statement small even at the spill boundary.
        for chunk in names.chunks(128) {
            let values = crate::sql::sql_placeholders("(?, ?)", chunk.len());
            let mut insert = db.prepare_cached(&format!("INSERT INTO names VALUES {values}"))?;
            let fields = chunk
                .iter()
                .flat_map(|name| [key(name).into_inner(), name.1.as_str()]);
            insert.execute(rusqlite::params_from_iter(fields))?;
        }
        Ok(())
    }

    fn finish(self) -> Result<Names> {
        let Some(db) = self.scratch else {
            return Ok(Names::sorted(self.names));
        };
        Self::write(&db, &self.names)?;
        Ok(Names::Scratch(db))
    }
}

impl Names {
    pub(super) fn single(path: &GatPath) -> Self {
        Self::Memory(vec![(folded(path.as_str()), path.clone())])
    }

    pub(super) const fn is_empty(&self) -> bool {
        matches!(self, Self::Memory(names) if names.is_empty())
    }

    fn sorted(mut names: Vec<Name>) -> Self {
        names.sort_unstable_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.1.cmp(&b.1)));
        Self::Memory(names)
    }

    /// The sparse-side optimization is useful only while the live
    /// paths and their possible obstructing parents fit in one window.
    pub(super) fn with_parents(&self) -> Option<Self> {
        let Self::Memory(names) = self else {
            return None;
        };
        let mut related = HashSet::with_capacity(names.len());
        for (_, name) in names {
            for path in name.ancestors() {
                if !related.insert(path) {
                    break;
                }
                if related.len() > MEMORY_LIMIT {
                    return None;
                }
            }
        }
        Some(Self::sorted(
            related
                .into_iter()
                .map(|p| (folded(p.as_str()), p.to_owned()))
                .collect(),
        ))
    }

    pub(super) fn load(
        store: &StateStore,
        sql: &str,
        mut select: impl FnMut(&str) -> Result<Candidate>,
    ) -> Result<Self> {
        let mut statement = store
            .conn
            .prepare_cached(sql)
            .state_context("preparing checkout spelling lookup")?;
        let mut names = NameBuffer::default();
        let mut lower = String::new();
        'seek: loop {
            let mut rows = statement.query([&lower])?;
            while let Some(row) = rows.next()? {
                #[cfg(any(test, feature = "test-support"))]
                crate::state::query::test_support::record_candidate_row_visited();
                let path = text_column(row, 0)?;
                match select(path)? {
                    Candidate::Keep => {
                        names.push(decode_path(path.to_owned(), "checkout path")?)?;
                    }
                    Candidate::Skip => {}
                    Candidate::Seek(next) => {
                        lower = next;
                        continue 'seek;
                    }
                }
            }
            break;
        }
        names.finish()
    }

    pub(super) fn from_lock(
        lock: &Lock,
        mut keep: impl FnMut(&str) -> Result<bool>,
    ) -> Result<Self> {
        let mut names = NameBuffer::default();
        for entry in &lock.entries {
            if keep(entry.path.as_str())? {
                names.push(entry.path.clone())?;
            }
        }
        names.finish()
    }

    /// The primary key is binary. If a byte prefix cannot match even
    /// after folding, seek past every row with that exact spelling.
    pub(super) fn skip_prefix(&self, path: &str) -> Option<String> {
        let Self::Memory(names) = self else {
            return None;
        };
        let fold = folded(path);
        let needle = fold.as_deref().unwrap_or(path);
        // A longest common prefix always has a sorted neighbour.
        let shared = neighbours(names, |entry| key(entry) < Ascii::new(needle))
            .iter()
            .map(|name| common_prefix(key(name).as_ref().as_bytes(), needle.as_bytes()))
            .max()?;
        seek_after_mismatch(path, needle, shared)
    }

    pub(super) fn matching(&self, store: &StateStore, source: Counterparts<'_>) -> Result<Self> {
        if self.is_empty() {
            return Ok(Self::Memory(Vec::new()));
        }
        enum Membership<'a> {
            Memory(HashSet<Ascii<&'a str>>),
            Scratch(rusqlite::CachedStatement<'a>),
        }
        let mut keys = match self {
            Self::Memory(names) => Membership::Memory(names.iter().map(key).collect()),
            Self::Scratch(db) => {
                Membership::Scratch(db.prepare_cached("SELECT 1 FROM names WHERE key = ?1")?)
            }
        };
        let mut matches = |s: &str| -> Result<bool> {
            let fold = folded(s);
            let name = fold.as_deref().unwrap_or(s);
            match &mut keys {
                Membership::Memory(keys) => Ok(keys.contains(&Ascii::new(name))),
                Membership::Scratch(query) => Ok(query.exists([name])?),
            }
        };
        let sql = match source {
            Counterparts::Desired(Some(lock)) => return Self::from_lock(lock, matches),
            Counterparts::Desired(None) => DESIRED_PATHS_FROM,
            Counterparts::Retired => RETIRED,
            Counterparts::Owner => ALL,
        };
        let mut rejected = 0usize;
        Self::load(store, sql, |path| {
            if matches(path)? {
                return Ok(Candidate::Keep);
            }
            // Amortize the search when many names share long prefixes.
            rejected += 1;
            if rejected.is_multiple_of(16)
                && let Some(next) = self.skip_prefix(path)
            {
                return Ok(Candidate::Seek(next));
            }
            Ok(Candidate::Skip)
        })
    }

    pub(super) fn candidates(&self, path: &GatPath) -> Result<Vec<GatPath>> {
        let fold = folded(path.as_str());
        let needle = fold.as_deref().unwrap_or(path.as_str());
        match self {
            Self::Memory(names) => {
                let needle = Ascii::new(needle);
                let start = names.partition_point(|name| key(name) < needle);
                Ok(names[start..]
                    .iter()
                    .take_while(|name| key(name) == needle)
                    .map(|(_, p)| p.clone())
                    .collect())
            }
            Self::Scratch(db) => {
                let mut query =
                    db.prepare_cached("SELECT path FROM names WHERE key = ?1 ORDER BY path")?;
                let mut rows = query.query([needle])?;
                let mut paths = Vec::new();
                while let Some(row) = rows.next()? {
                    paths.push(decode_path(row.get(0)?, "checkout path")?);
                }
                Ok(paths)
            }
        }
    }

    /// Prefetch a window of possible handoffs in the same directory.
    /// The physical check always adds the current name independently.
    #[cfg(unix)]
    pub(super) fn leaves(&self, parent: &str, first: &str) -> rusqlite::Result<Vec<String>> {
        let prefix = if parent.is_empty() {
            String::new()
        } else {
            crate::worktree::spelling_literal(parent)
        };
        let mut leaves = Vec::new();
        let mut include = |name: &str| {
            if !name
                .as_bytes()
                .get(..prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(prefix.as_bytes()))
            {
                return false;
            }
            let leaf = &name[prefix.len()..];
            if !leaf.contains('/') {
                leaves.push(leaf.to_ascii_lowercase());
            }
            true
        };
        match self {
            Self::Memory(names) => {
                let start = names.partition_point(|entry| key(entry) < Ascii::new(prefix.as_str()));
                for entry in &names[start..] {
                    if !include(key(entry).as_ref()) {
                        break;
                    }
                }
            }
            Self::Scratch(db) => {
                let mut query = db.prepare_cached(
                    "SELECT key FROM names WHERE key >= ?1 ORDER BY key LIMIT ?2",
                )?;
                let mut rows = query.query((
                    format!("{prefix}{first}"),
                    i64::try_from(MEMORY_LIMIT).expect("bounded window"),
                ))?;
                while let Some(row) = rows.next()? {
                    if !include(text_column(row, 0)?) {
                        break;
                    }
                }
            }
        }
        Ok(leaves)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> i64 {
        match self {
            Self::Memory(names) => names.len().try_into().unwrap(),
            Self::Scratch(db) => db
                .query_row("SELECT count(*) FROM names", [], |row| row.get(0))
                .unwrap(),
        }
    }
}
