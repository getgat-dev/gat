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

impl Names {
    pub(super) fn single(path: &GatPath) -> Self {
        Self::Memory(vec![(folded(path.as_str()), path.clone())])
    }

    pub(super) const fn is_empty(&self) -> bool {
        matches!(self, Self::Memory(names) if names.is_empty())
    }

    fn push(&mut self, path: GatPath) -> Result<()> {
        const INSERT: &str = "INSERT INTO names VALUES (?1, ?2)";
        let fold = folded(path.as_str());
        if let Self::Memory(names) = self {
            if names.len() < MEMORY_LIMIT {
                names.push((fold, path));
                return Ok(());
            }
            // NOCASE folds ASCII only. Normalize Unicode in Rust on both
            // sides of every lookup, just as for the in-memory ordering.
            let db = crate::sql::scratch_database(
                "CREATE TABLE names (
                    key TEXT COLLATE NOCASE, path TEXT, PRIMARY KEY (key, path)
                 ) WITHOUT ROWID;",
            )
            .state_context("creating temporary checkout spelling index")?;
            {
                let mut insert = db.prepare_cached(INSERT)?;
                for name in names {
                    insert.execute((key(name).as_ref(), name.1.as_str()))?;
                }
            }
            *self = Self::Scratch(Box::new(db));
        }
        if let Self::Scratch(db) = self {
            let path = path.as_str();
            db.prepare_cached(INSERT)?
                .execute((fold.as_deref().unwrap_or(path), path))?;
        }
        Ok(())
    }

    fn sorted(mut self) -> Self {
        if let Self::Memory(names) = &mut self {
            names.sort_unstable_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.1.cmp(&b.1)));
        }
        self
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
        Some(
            Self::Memory(
                related
                    .into_iter()
                    .map(|p| (folded(p.as_str()), p.to_owned()))
                    .collect(),
            )
            .sorted(),
        )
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
        let mut names = Self::Memory(Vec::new());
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
        Ok(names.sorted())
    }

    pub(super) fn from_lock(
        lock: &Lock,
        mut keep: impl FnMut(&str) -> Result<bool>,
    ) -> Result<Self> {
        let mut names = Self::Memory(Vec::new());
        for entry in &lock.entries {
            if keep(entry.path.as_str())? {
                names.push(entry.path.clone())?;
            }
        }
        Ok(names.sorted())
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
