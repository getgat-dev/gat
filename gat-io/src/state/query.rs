//! The one desired-state query layer: how a command *describes* the rows
//! it needs ([`DesiredQuery`]), and how this store turns that description
//! into the cheapest correct `SQLite` access path.
//!
//! Commands never write SQL and never decide between "scan everything and
//! filter in Rust" and "ask an index": they state their intent as one of
//! exact paths, lexical scopes, unions of ranges, or all rows, optionally
//! paired with a residual [`Selection`] whose
//! `matches()` remains the semantic authority. This module owns the
//! `IN (...)` chunking, the lexical range bounds, the ordering guarantee,
//! and whether a caller streams rows through a cursor or collects them
//! into a `Vec` containing all matches. A path-only walk can skip covered
//! subtrees before decoding their paths ([`DesiredWalk`]).
//!
//! Two rules keep that split honest:
//!
//! - **Narrow first, filter second.** [`Selection::scope_path`] is only a
//!   storage-narrowing hint; storage may return a superset of what the
//!   selection ultimately matches, never a subset. Every row a cursor
//!   yields has already passed the residual `Selection::matches` check, so
//!   a caller cannot forget to apply it.
//! - **One implementation, two consumption modes.**
//!   [`StateStore::with_desired_rows`] is the cursor-oriented core;
//!   [`StateStore::desired_rows`] and
//!   [`StateStore::desired_any`] are thin wrappers over it for
//!   callers that need all matching rows or a mere existence answer.

mod checkout;
mod copies;
pub(super) use checkout::CheckoutScan;
pub use checkout::{CheckoutRow, RecoveryBlock};
pub(crate) use copies::CopyQuery;
pub use copies::RecoveryHints;

use std::borrow::Cow;
use std::collections::VecDeque;

use super::{
    Connection, DesiredRow, DesiredStateWrite, Entry, Result, StateResultExt, StateStore,
    StateStoreError, decode_desired_row, descendant_range, params_from_iter, sql_chunk_size,
    sql_placeholders,
};
use gat_core::globs::GlobBound;
use gat_core::lexical_path::GatPath;
use gat_core::selection::Selection;

/// Which candidate rows the storage layer should retrieve, before any
/// residual [`Selection`] filtering. This is a *storage* concept: it says
/// how to find candidates cheaply, not what the user asked for.
#[derive(Clone, Debug)]
pub(crate) enum DesiredSpan<'a> {
    /// Every desired row, in `path` order.
    All,
    /// No candidate row can match.
    Empty,
    /// Exactly `scope` plus everything nested under it (`scope/...`),
    /// resolved as an exact point plus a descendant range (see [`descendant_range`]).
    Scope(&'a GatPath),
    /// Exactly the named paths (chunked `IN (...)` lookups, never a scan).
    Exact(Vec<&'a str>),
    /// One coalesced union of disjoint lexical ranges and exact points.
    Union(UnionPlan),
}

#[derive(Clone, Debug)]
pub enum CandidateBound<'a> {
    Any,
    Scope(Cow<'a, str>),
    Prefix(Cow<'a, str>),
    Exact(Cow<'a, str>),
}

impl<'a> CandidateBound<'a> {
    pub const fn scope(scope: &'a str) -> Self {
        Self::Scope(Cow::Borrowed(scope))
    }

    pub const fn prefix(prefix: &'a str) -> Self {
        Self::Prefix(Cow::Borrowed(prefix))
    }

    pub const fn exact(path: &'a str) -> Self {
        Self::Exact(Cow::Borrowed(path))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct UnionPlan {
    ranges: Vec<LexicalRange>,
    exact: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LexicalRange {
    lower: String,
    upper: Option<String>,
}

/// How a walk over the desired paths goes on after one of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesiredWalk {
    /// With the next path.
    Next,
    /// Skip the rest of an ancestor directory. A path that is not a
    /// strict ancestor of the current entry has no effect.
    SkipBelow(GatPath),
}

impl DesiredWalk {
    // Both cursors must move strictly forward. Seeking to an unrelated
    // prefix could either revisit the current row or lose unrelated rows.
    fn skipped_ancestor(self, path: &GatPath) -> Option<GatPath> {
        match self {
            Self::SkipBelow(dir) if path != &dir && path.is_or_under(&dir) => Some(dir),
            _ => None,
        }
    }

    /// Walk the paths of a loaded `lock` in their order, passing over what
    /// `visit` skips. [`StateStore::walk_desired_paths`] is the same walk
    /// over the store. Skipped paths are never decoded.
    pub fn over_lock<E>(
        lock: &gat_core::lock::Lock,
        mut visit: impl FnMut(&GatPath) -> std::result::Result<Self, E>,
    ) -> std::result::Result<(), E> {
        let mut entries = lock.entries.iter().peekable();
        while let Some(entry) = entries.next() {
            if let Some(directory) = visit(&entry.path)?.skipped_ancestor(&entry.path) {
                while entries
                    .next_if(|entry| entry.path.is_or_under(&directory))
                    .is_some()
                {}
            }
        }
        Ok(())
    }
}

/// A complete desired-state read request: a candidate `DesiredSpan` and an
/// optional residual [`Selection`] that is applied to every candidate row
/// before it reaches the caller.
#[derive(Clone, Debug)]
pub struct DesiredQuery<'a> {
    span: DesiredSpan<'a>,
    residual: Option<&'a Selection>,
}

impl<'a> DesiredQuery<'a> {
    /// Every desired row, in `path` order.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            span: DesiredSpan::All,
            residual: None,
        }
    }

    /// Exactly `scope` plus everything nested under it.
    #[must_use]
    pub const fn scope(scope: &'a GatPath) -> Self {
        Self {
            span: DesiredSpan::Scope(scope),
            residual: None,
        }
    }

    /// [`Self::scope`] for `Some`, [`Self::all`] for `None` -- the shape
    /// [`Selection::scope_path`] already returns.
    #[must_use]
    pub const fn in_scope(scope: Option<&'a GatPath>) -> Self {
        match scope {
            Some(scope) => Self::scope(scope),
            None => Self::all(),
        }
    }

    /// Exactly `paths`, resolved by chunked primary-key lookups. Never
    /// broadened into a scan, however many paths are named.
    #[must_use]
    pub fn exact(paths: impl IntoIterator<Item = &'a GatPath>) -> Self {
        Self {
            span: DesiredSpan::Exact(super::sorted_unique_paths(paths)),
            residual: None,
        }
    }

    pub fn from_candidate_bounds(bounds: impl IntoIterator<Item = CandidateBound<'a>>) -> Self {
        Self {
            span: span_from_bounds(bounds),
            residual: None,
        }
    }

    /// The query a selection-aware command should run: narrow storage by
    /// the selection's scope, then let `Selection::matches` remain the
    /// final authority over every candidate row. An unrestricted
    /// selection skips per-row matching entirely.
    #[must_use]
    pub fn for_selection(selection: &'a Selection) -> Self {
        let query = query_for_selection(selection);
        if selection.is_unrestricted() {
            query
        } else {
            query.with_residual(selection)
        }
    }

    /// Apply `selection` as the semantic authority over every candidate
    /// row this query retrieves.
    #[must_use]
    pub const fn with_residual(mut self, selection: &'a Selection) -> Self {
        self.residual = Some(selection);
        self
    }
}

pub(super) fn include_bounds(selection: &Selection) -> impl Iterator<Item = CandidateBound<'_>> {
    let scope = selection.scope_path();
    let qualify = move |path| match scope {
        Some(scope) => Cow::Owned(join_scope(scope.as_str(), path)),
        None => Cow::Borrowed(path),
    };
    selection
        .include_globs()
        .iter()
        .map(move |include| match include.bound() {
            GlobBound::Any => CandidateBound::Any,
            GlobBound::Exact(path) => CandidateBound::Exact(qualify(path)),
            GlobBound::Prefix(prefix) => CandidateBound::Prefix(qualify(prefix)),
        })
}

fn query_for_selection(selection: &Selection) -> DesiredQuery<'_> {
    let query = DesiredQuery::from_candidate_bounds(include_bounds(selection));
    if matches!(query.span, DesiredSpan::All | DesiredSpan::Empty) {
        return DesiredQuery::in_scope(selection.scope_path());
    }
    query
}

fn join_scope(scope: &str, rel: &str) -> String {
    if rel.is_empty() {
        scope.to_string()
    } else {
        format!("{scope}/{rel}")
    }
}

/// A path-ordered scan needs only the next excluded interval. A seek past
/// an outer directory also retires any nested or redundant exclusions.
#[derive(Clone, Default)]
pub(super) struct ExcludedRanges(VecDeque<(String, String)>);

impl ExcludedRanges {
    pub(super) fn new(selection: &Selection) -> Self {
        let mut ranges: Vec<_> = selection
            .excluded_subtrees()
            .map(|directory| match selection.scope_path() {
                Some(scope) => descendant_range(&join_scope(scope.as_str(), directory)),
                None => descendant_range(directory),
            })
            .collect();
        ranges.sort_unstable();
        Self(ranges.into())
    }

    pub(super) fn prefixes(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(start, _)| start.as_str())
    }

    /// Compare all live names with the retirement ranges the selection
    /// can visit. Raw bounds estimate cost only. A folded owner outside
    /// those bounds must still participate in the spelling lookup.
    pub(super) fn sparse_desired(
        &self,
        conn: &Connection,
        selection: Option<&Selection>,
    ) -> Result<bool> {
        let Some(selection) = selection else {
            return sparse_desired(conn);
        };
        if !conn
            .prepare_cached("SELECT 1 FROM state WHERE desired_shard_id IS NULL LIMIT 1")?
            .exists([])?
        {
            return Ok(false);
        }
        // A point lookup never justifies reading the entire live set.
        let ranges = match query_for_selection(selection).span {
            DesiredSpan::Exact(_) | DesiredSpan::Empty => return Ok(false),
            DesiredSpan::Union(plan) => plan.ranges,
            span => span.into_ranges(),
        };
        let mut excluded = self.0.iter().peekable();
        'range: for range in &ranges {
            let mut lower = range.lower.as_str();
            let upper = range.upper.as_deref();
            while let Some((start, end)) = excluded.peek().copied() {
                if upper.is_some_and(|upper| start.as_str() >= upper) {
                    break;
                }
                if lower < start.as_str() && sparse_in_range(conn, lower, Some(start))? {
                    return Ok(true);
                }
                lower = lower.max(end);
                if upper.is_some_and(|upper| lower >= upper) {
                    continue 'range;
                }
                excluded.next();
            }
            if sparse_in_range(conn, lower, upper)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Calls must follow binary path order, including across seeks.
    pub(super) fn skip(&mut self, path: &str) -> Option<&str> {
        while self.0.front().is_some_and(|(_, end)| path >= end.as_str()) {
            self.0.pop_front();
        }
        let (start, end) = self.0.front()?;
        (path >= start.as_str()).then_some(end)
    }
}

fn span_from_bounds<'a>(bounds: impl IntoIterator<Item = CandidateBound<'a>>) -> DesiredSpan<'a> {
    let mut ranges = Vec::new();
    let mut exact = Vec::new();
    for bound in bounds {
        match bound {
            CandidateBound::Any => return DesiredSpan::All,
            CandidateBound::Scope(scope) => {
                let mut scope = scope.into_owned();
                if scope.ends_with('/') {
                    scope.pop();
                }
                let (lower, upper) = descendant_range(&scope);
                exact.push(scope);
                ranges.push(LexicalRange {
                    lower,
                    upper: Some(upper),
                });
            }
            CandidateBound::Prefix(prefix) => {
                if prefix.is_empty() {
                    return DesiredSpan::All;
                }
                ranges.push(LexicalRange::for_prefix(prefix));
            }
            CandidateBound::Exact(path) => exact.push(path.into_owned()),
        }
    }

    if ranges.is_empty() && exact.is_empty() {
        return DesiredSpan::Empty;
    }
    coalesce_ranges(&mut ranges);
    exact.sort_unstable();
    exact.dedup();
    retain_uncovered_exacts(&mut exact, &ranges);
    DesiredSpan::Union(UnionPlan { ranges, exact })
}

impl DesiredSpan<'_> {
    /// Disjoint path intervals for a walk that can seek past subtrees.
    /// Appending NUL makes an exclusive upper bound for a single key.
    fn into_ranges(self) -> Vec<LexicalRange> {
        let exact = |path: String| LexicalRange {
            upper: Some(format!("{path}\0")),
            lower: path,
        };
        match self {
            Self::All => vec![LexicalRange {
                lower: String::new(),
                upper: None,
            }],
            Self::Empty => Vec::new(),
            Self::Scope(path) => {
                let (lower, upper) = descendant_range(path.as_str());
                vec![
                    exact(path.as_str().to_owned()),
                    LexicalRange {
                        lower,
                        upper: Some(upper),
                    },
                ]
            }
            Self::Exact(paths) => paths.into_iter().map(|s| exact(s.to_owned())).collect(),
            Self::Union(UnionPlan {
                mut ranges,
                exact: paths,
            }) => {
                ranges.extend(paths.into_iter().map(exact));
                ranges.sort_unstable_by(|a, b| a.lower.cmp(&b.lower));
                ranges
            }
        }
    }
}

impl LexicalRange {
    /// NUL is forbidden in a path and sorts before every suffix.
    fn resume_after(&mut self, path: &str) {
        path.clone_into(&mut self.lower);
        self.lower.push('\0');
    }

    fn for_prefix(prefix: impl Into<String>) -> Self {
        let lower = prefix.into();
        let upper = lexical_prefix_upper(&lower);
        Self { lower, upper }
    }
}

/// Exclusive upper bound for a UTF-8 prefix, or none when it is unbounded.
/// Only trailing maximum scalars require examining an earlier character.
pub(super) fn lexical_prefix_upper(prefix: &str) -> Option<String> {
    for (index, last) in prefix.char_indices().rev() {
        if let Some(next) = next_scalar(last) {
            let mut upper = String::with_capacity(index + next.len_utf8());
            upper.push_str(&prefix[..index]);
            upper.push(next);
            return Some(upper);
        }
    }
    None
}

const fn next_scalar(ch: char) -> Option<char> {
    // Unicode's surrogate range contains no scalar values.
    if ch == '\u{d7ff}' {
        Some('\u{e000}')
    } else {
        char::from_u32(ch as u32 + 1)
    }
}

fn coalesce_ranges(ranges: &mut Vec<LexicalRange>) {
    ranges.sort_by(|a, b| {
        a.lower
            .cmp(&b.lower)
            .then_with(|| cmp_upper(a.upper.as_deref(), b.upper.as_deref()))
    });
    ranges.dedup_by(|range, previous| {
        if !ranges_overlap_or_touch(previous, range) {
            return false;
        }
        if cmp_upper(previous.upper.as_deref(), range.upper.as_deref()).is_lt() {
            previous.upper = range.upper.take();
        }
        true
    });
}

fn ranges_overlap_or_touch(a: &LexicalRange, b: &LexicalRange) -> bool {
    match &a.upper {
        None => true,
        Some(upper) => b.lower.as_str() <= upper.as_str(),
    }
}

fn cmp_upper(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(a), Some(b)) => a.cmp(b),
    }
}

/// Drop every `exact` path already covered by a (sorted, coalesced)
/// `ranges` set, in place. Both sequences are already sorted ascending
/// by `path`, so a single forward two-pointer sweep suffices: `range_idx`
/// only ever advances, giving `O(ranges.len()` + `exact.len()`) overall
/// rather than re-scanning every range for every exact path.
fn retain_uncovered_exacts(exact: &mut Vec<String>, ranges: &[LexicalRange]) {
    let mut range_idx = 0;
    exact.retain(|path| {
        while ranges
            .get(range_idx)
            .and_then(|range| range.upper.as_ref())
            .is_some_and(|upper| path >= upper)
        {
            range_idx += 1;
        }
        ranges
            .get(range_idx)
            .is_none_or(|range| path < &range.lower)
    });
}

/// A large removal can leave the ledger almost entirely materialized-only.
/// Probe both sides of the shard index in increasing steps. Prefer sorting
/// the live subset only when it is substantially smaller. The total probe
/// cost scales with the smaller side and is constant on a clean checkout.
pub(super) fn sparse_desired(conn: &Connection) -> Result<bool> {
    sparse_in_range(conn, "", None)
}

// Only inspect the live shard IDs if this range contains a retired path.
// IS also treats an entirely retired ledger (two NULLs) as a flat lock.
const RETIRED_SCOPE_SQL: &str =
    "SELECT (SELECT min(desired_shard_id) FROM state) IS (SELECT max(desired_shard_id) FROM state)
     FROM state WHERE desired_shard_id IS NULL AND path >= ?1 AND path < ?2 LIMIT 1";

// This probe only chooses the access path. Both statements read their own
// snapshot, so a change between the probe and the cursor cannot omit rows.
fn scope_plan(conn: &Connection, lower: &str, upper: &str) -> Result<ScopePlan> {
    use rusqlite::OptionalExtension as _;

    #[cfg(any(test, feature = "test-support"))]
    test_support::record_sql_statement_prepared();
    let Some(flat) = conn
        .prepare_cached(RETIRED_SCOPE_SQL)?
        .query_row((lower, upper), |row| row.get::<_, bool>(0))
        .optional()
        .state_context("checking scoped retirements")?
    else {
        return Ok(DENSE_SCOPE);
    };
    // The shard index covers paths, but reading each live OID through
    // it costs another lookup. A small hole still favors a primary scan.
    if prefer_live_index(conn, lower, Some(upper), flat)? {
        Ok(INDEXED_SCOPE)
    } else {
        Ok(DENSE_SCOPE)
    }
}

// Compare retired rows *in this range* with the cost of walking all live
// shards. A small scope should not trigger a scan of unrelated live rows.
fn sparse_in_range(conn: &Connection, lower: &str, upper: Option<&str>) -> Result<bool> {
    prefer_live_index(conn, lower, upper, false)
}

// Only a single-shard scope can seek directly to the live interval.
// Global scans and shard merges must charge for unrelated live paths too.
fn prefer_live_index(
    conn: &Connection,
    lower: &str,
    upper: Option<&str>,
    scoped: bool,
) -> Result<bool> {
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_sql_statement_prepared();
    let mut probe = conn.prepare_cached(
        "SELECT CASE WHEN NOT EXISTS(
            SELECT 1 FROM state WHERE desired_shard_id IS NULL
            AND path >= ?1 AND path < ifnull(?2, (SELECT max(path) FROM state) || char(0))
            LIMIT 1 OFFSET ?3
         ) THEN 0 WHEN ?5 THEN CASE WHEN NOT EXISTS(
            SELECT 1 FROM state WHERE desired_shard_id = (SELECT min(desired_shard_id) FROM state)
            AND path >= ?1 AND path < ?2 LIMIT 1 OFFSET ?4
         ) THEN 1 END WHEN NOT EXISTS(
            SELECT 1 FROM state WHERE desired_shard_id IS NOT NULL LIMIT 1 OFFSET ?4
         ) THEN 1 END",
    )?;
    let mut live = 256_i64;
    loop {
        let retired = live.saturating_mul(4);
        let decision: Option<bool> = probe
            .query_row((lower, upper, retired - 1, live, scoped), |row| row.get(0))
            .state_context("checking desired path density")?;
        if let Some(sparse) = decision {
            return Ok(sparse);
        }
        live = live.saturating_mul(2);
    }
}

// A flat lock can lose a whole prefix or suffix at once. Equal shard
// IDs are ordered by path, so both live endpoints take one seek each.
// No row means the requested range should be used unchanged. A row
// with NULL endpoints means the entire ledger is retired.
// LIMIT 1 keeps SQLite from flattening EXISTS into a loop over every
// retired row when the outer query rejects a multi-shard interval.
macro_rules! live_paths_sql {
    ($($query:expr),+ $(,)?) => {
        concat!("WITH shards AS (
            SELECT (SELECT min(desired_shard_id) FROM state) AS first,
                   (SELECT max(desired_shard_id) FROM state) AS last
            WHERE EXISTS(SELECT 1 FROM state WHERE desired_shard_id IS NULL LIMIT 1)
        ), bounds AS (
            SELECT first AS shard,
                   (SELECT min(path) FROM state WHERE desired_shard_id = first) AS lo,
                   (SELECT max(path) FROM state WHERE desired_shard_id = last) AS hi
            FROM shards WHERE first IS last
        ) ", $($query),+)
    };
}

const LIVE_INTERVAL_SQL: &str = live_paths_sql!(
    "SELECT lo, hi FROM bounds WHERE lo IS NOT NULL AND NOT EXISTS(
         SELECT 1 FROM state WHERE desired_shard_id IS NULL AND path BETWEEN lo AND hi
     )"
);

// The shard index orders equal shard IDs by path. Stream the first shard
// directly and merge any others in the same snapshot. For a flat lock the
// second seek is empty, so no live rows need sorting or buffering.
macro_rules! sparse_sql {
    ($columns:literal, $bounds:literal) => {
        concat!(
            "SELECT ",
            $columns,
            " FROM state INDEXED BY state_by_desired_shard
             WHERE desired_shard_id = (SELECT min(desired_shard_id) FROM state) ",
            $bounds,
            " UNION ALL SELECT ",
            $columns,
            " FROM state INDEXED BY state_by_desired_shard
              WHERE desired_shard_id > (SELECT min(desired_shard_id) FROM state) ",
            $bounds
        )
    };
}

const DESIRED_SPARSE_SQL: &str = concat!(sparse_sql!("path, desired_oid", ""), " ORDER BY path");

// A flat lock streams from the shard index. Otherwise a single bounded
// primary-key page reveals whether this range even contains retirements.
// A dense range never needs a separate planning query.
const DESIRED_RANGE_SQL: &str = live_paths_sql!(
    ", request(upper) AS (
        SELECT ifnull(?2, (SELECT max(path) FROM state) || char(0))
    )
    SELECT path, desired_oid FROM state WHERE desired_shard_id = (SELECT shard FROM bounds)
       AND path >= ?1 AND path < (SELECT upper FROM request)
    UNION ALL SELECT path, desired_oid FROM state
       WHERE path >= (SELECT ?1 WHERE NOT EXISTS(SELECT 1 FROM bounds))
       AND path < (SELECT upper FROM request)
    ORDER BY path LIMIT ?3"
);

const DENSE_RANGE_SQL: &str = "SELECT path, desired_oid FROM state WHERE desired_oid IS NOT NULL
       AND path >= ?1 AND path < ifnull(?2, (SELECT max(path) FROM state) || char(0))
     ORDER BY path LIMIT ?3";

// The exact path and its descendants are disjoint. The ordered cursor and
// the count share a plan, but only the cursor needs to load object IDs.
struct ScopePlan {
    rows: &'static str,
    count: &'static str,
}

macro_rules! scope_sql {
    (dense, $columns:literal) => {
        concat!(
            "SELECT ",
            $columns,
            " FROM state WHERE desired_oid IS NOT NULL AND path >= ?1 AND path < ?2",
            scope_sql!(exact, $columns)
        )
    };
    (indexed, $columns:literal) => {
        concat!(
            sparse_sql!($columns, "AND path >= ?1 AND path < ?2"),
            scope_sql!(exact, $columns)
        )
    };
    (exact, $columns:literal) => {
        concat!(
            " UNION ALL SELECT ",
            $columns,
            " FROM state WHERE path = ?3 AND desired_oid IS NOT NULL"
        )
    };
}

const DENSE_SCOPE: ScopePlan = ScopePlan {
    rows: concat!(scope_sql!(dense, "path, desired_oid"), " ORDER BY path"),
    count: concat!("SELECT count(*) FROM (", scope_sql!(dense, "path"), ")"),
};

const INDEXED_SCOPE: ScopePlan = ScopePlan {
    rows: concat!(scope_sql!(indexed, "path, desired_oid"), " ORDER BY path"),
    count: concat!("SELECT count(*) FROM (", scope_sql!(indexed, "path"), ")"),
};

/// A path-only walk can use the covering shard index for a flat lock.
/// Otherwise seek by primary key so skipping a subtree never sorts or
/// buffers the rows under it. Only one branch has a non-NULL seek key.
const DESIRED_PATHS_FROM: &str = live_paths_sql!(
    "SELECT path FROM state WHERE desired_shard_id = (SELECT shard FROM bounds) AND path >= ?1
     UNION ALL SELECT path FROM state WHERE desired_oid IS NOT NULL
         AND path >= (SELECT ?1 WHERE NOT EXISTS(SELECT 1 FROM bounds))
     ORDER BY path"
);

const MULTIPLE_LIVE_SHARDS: &str = live_paths_sql!("SELECT 1 FROM shards WHERE first IS NOT last");
const SPARSE_PATHS: &str = "SELECT path FROM state INDEXED BY state_by_desired_shard
     WHERE desired_shard_id IS NOT NULL AND path >= ?1 ORDER BY path";

/// One chunk of an [`DesiredSpan::Exact`] lookup: `path IN (...)`, ordered
/// so the concatenation of chunks over a globally sorted path list stays
/// globally sorted.
fn exact_chunk_sql(chunk_len: usize) -> String {
    let placeholders = sql_placeholders("?", chunk_len);
    format!(
        "SELECT path, desired_oid FROM state
         WHERE desired_oid IS NOT NULL AND path IN ({placeholders})
         ORDER BY path"
    )
}

/// A `path`-ordered cursor over desired-state rows, produced by
/// [`StateStore::with_desired_rows`]. Rows are decoded one at a
/// time and already residual-filtered; nothing beyond one chunk of an
/// exact lookup is ever held in memory, so a full traversal streams
/// rather than materializing a `Vec<Entry>`/[`gat_core::lock::Lock`] first.
pub struct DesiredRows<'a, 'conn> {
    source: RowSource<'a, 'conn>,
    residual: Option<&'a Selection>,
}

enum RowSource<'a, 'conn> {
    Empty,
    /// A single prepared statement's live result set (`All`/`Scope`).
    Range(rusqlite::Rows<'a>),
    /// A chunked exact lookup: `SQLite`'s bind-variable limit forces more
    /// than one statement past [`sql_chunk_size`] paths, and a `rusqlite::Rows`
    /// borrows the statement that produced it, so each chunk is drained
    /// into a bounded buffer before the next one is prepared. Peak memory
    /// stays at one chunk regardless of how many paths were requested.
    Exact(ExactCursor<'a, &'a str>),
    /// A [`DesiredSpan::Union`]'s coalesced ranges and exact chunks,
    /// merged across multiple bounded statements (see [`UnionCursor`]).
    Union(Box<UnionCursor<'a, 'conn>>),
}

impl<'a> RowSource<'a, '_> {
    fn range(
        statement: &'a mut rusqlite::Statement<'_>,
        params: impl rusqlite::Params,
    ) -> Result<Self> {
        statement
            .query(params)
            .map(Self::Range)
            .state_context("opening desired-state cursor")
    }
}

/// A sorted, deduplicated list of borrowed paths or owned union points,
/// read in bounded chunks. A union can check the next possible path
/// without opening a statement.
struct ExactCursor<'a, P> {
    conn: &'a Connection,
    paths: Vec<P>,
    next: usize,
    buffer: std::vec::IntoIter<DesiredRow>,
}

impl<'a, P: AsRef<str>> ExactCursor<'a, P> {
    fn new(conn: &'a Connection, paths: Vec<P>) -> Self {
        Self {
            conn,
            paths,
            next: 0,
            buffer: Vec::new().into_iter(),
        }
    }

    fn lower_bound(&self) -> Option<&str> {
        self.buffer
            .as_slice()
            .first()
            .map(|row| row.path.as_str())
            .or_else(|| self.paths.get(self.next).map(AsRef::as_ref))
    }

    /// Fetch just one chunk, even if it is empty. In a union, the next
    /// range may sort before the following exact chunk.
    fn fill(&mut self) -> Result<()> {
        let end = (self.next + sql_chunk_size(1)).min(self.paths.len());
        let chunk = &self.paths[self.next..end];
        let sql = exact_chunk_sql(chunk.len());
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_sql_statement_prepared();
        let mut stmt = self
            .conn
            .prepare_cached(&sql)
            .state_context("preparing desired-state exact cursor")?;
        let rows = stmt
            .query(params_from_iter(chunk.iter().map(AsRef::as_ref)))
            .state_context("querying desired-state exact rows")?;
        self.buffer = decode_page(rows)?.into_iter();
        self.next = end;
        Ok(())
    }
}

fn decode_page(mut rows: rusqlite::Rows<'_>) -> Result<Vec<DesiredRow>> {
    let mut decoded = Vec::new();
    while let Some(row) = rows.next().state_context("reading desired-state row")? {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_candidate_row_visited();
        decoded.push(decode_desired_row(row)?);
    }
    Ok(decoded)
}

/// Page size for one bounded fetch of a union plan's range stream --
/// deliberately independent of [`sql_chunk_size`]'s bind-variable
/// transport budget. A range fetch always binds a small, fixed number
/// of parameters (lower and upper bounds plus the limit) no
/// matter how many rows `LIMIT` returns, so the bind budget gives no
/// reason to buffer tens of thousands of rows per page; this is purely
/// a memory/laziness knob bounding how much of the *current* range
/// [`RangeStream::fill`] may hold before the caller (or the union
/// cursor's other stream) is given a chance to run.
pub(super) const RANGE_STREAM_PAGE_ROWS: usize = 512;

/// Page dense ranges independently. If a probe finds a sparse range, keep
/// the ordered live cursor open across all remaining ranges. The statement
/// belongs to the enclosing read so its rows can borrow it until that read ends.
#[derive(Default)]
enum RangeAccess<'stmt, 'conn> {
    Paged {
        sparse: &'stmt mut Option<rusqlite::CachedStatement<'conn>>,
        filter_retired: bool,
    },
    Live(rusqlite::Rows<'stmt>),
    #[default]
    Done,
}

struct RangeStream<'stmt, 'conn> {
    conn: &'conn Connection,
    ranges: VecDeque<LexicalRange>,
    buffer: VecDeque<DesiredRow>,
    access: RangeAccess<'stmt, 'conn>,
}

impl<'stmt, 'conn> RangeStream<'stmt, 'conn> {
    fn lower_bound(&self) -> Option<&str> {
        self.buffer
            .front()
            .map(|row| row.path.as_str())
            .or_else(|| self.ranges.front().map(|range| range.lower.as_str()))
    }

    fn fill(&mut self) -> Result<()> {
        self.access = match std::mem::take(&mut self.access) {
            RangeAccess::Paged {
                sparse,
                filter_retired,
            } => self.seek(sparse, filter_retired)?,
            RangeAccess::Live(mut rows) => {
                self.merge(&mut rows)?;
                RangeAccess::Live(rows)
            }
            RangeAccess::Done => {
                self.ranges.clear();
                return Ok(());
            }
        };
        Ok(())
    }

    /// The remaining ranges are ordered and disjoint. Only decode live
    /// entries inside them, leaving points in the gaps to the exact cursor.
    fn merge(&mut self, rows: &mut rusqlite::Rows<'_>) -> Result<()> {
        while self.buffer.len() < RANGE_STREAM_PAGE_ROWS {
            let Some(row) = rows.next().state_context("reading live shards")? else {
                self.ranges.clear();
                break;
            };
            #[cfg(any(test, feature = "test-support"))]
            test_support::record_candidate_row_visited();
            let path = super::text_column(row, 0).state_context("reading live path")?;
            while self
                .ranges
                .front()
                .and_then(|range| range.upper.as_deref())
                .is_some_and(|end| path >= end)
            {
                self.ranges.pop_front();
            }
            let Some(range) = self.ranges.front() else {
                break;
            };
            if path >= range.lower.as_str() {
                self.buffer.push_back(decode_desired_row(row)?);
            }
        }
        Ok(())
    }

    fn seek(
        &mut self,
        sparse: &'stmt mut Option<rusqlite::CachedStatement<'conn>>,
        mut filter_retired: bool,
    ) -> Result<RangeAccess<'stmt, 'conn>> {
        let range = &mut self.ranges[0];
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_sql_statement_prepared();
        let mut stmt = self
            .conn
            .prepare_cached(if filter_retired {
                DENSE_RANGE_SQL
            } else {
                DESIRED_RANGE_SQL
            })
            .state_context("preparing desired-state union range cursor")?;
        let mut rows = stmt
            .query((&range.lower, &range.upper, RANGE_STREAM_PAGE_ROWS as i64))
            .state_context("querying desired-state union range rows")?;
        while let Some(row) = rows.next().state_context("reading desired range")? {
            #[cfg(any(test, feature = "test-support"))]
            test_support::record_candidate_row_visited();
            if row.get_ref(1)?.data_type() == rusqlite::types::Type::Null {
                // Retry only the unconsumed suffix. The buffered prefix
                // remains available even if the caller stops on this page.
                if let Some(last) = self.buffer.back() {
                    range.resume_after(last.path.as_str());
                }
                if sparse_in_range(self.conn, &range.lower, range.upper.as_deref())? {
                    #[cfg(any(test, feature = "test-support"))]
                    test_support::record_sql_statement_prepared();
                    let statement = self
                        .conn
                        .prepare_cached(DESIRED_SPARSE_SQL)
                        .state_context("preparing live shards")?;
                    let rows = sparse
                        .insert(statement)
                        .query([])
                        .state_context("opening live shards")?;
                    return Ok(RangeAccess::Live(rows));
                }
                return Ok(RangeAccess::Paged {
                    sparse,
                    filter_retired: true,
                });
            }
            self.buffer.push_back(decode_desired_row(row)?);
        }
        if self.buffer.len() == RANGE_STREAM_PAGE_ROWS {
            range.resume_after(self.buffer[RANGE_STREAM_PAGE_ROWS - 1].path.as_str());
        } else {
            self.ranges.pop_front();
            filter_retired = false;
        }
        Ok(RangeAccess::Paged {
            sparse,
            filter_retired,
        })
    }
}

/// Merges disjoint range and exact results in path order. A stream's lower
/// bound lets the cursor yield a buffered row without fetching from a
/// stream that can only contain later paths.
struct UnionCursor<'stmt, 'conn> {
    ranges: RangeStream<'stmt, 'conn>,
    exact: ExactCursor<'conn, String>,
}

impl<'stmt, 'conn> UnionCursor<'stmt, 'conn> {
    fn open(
        conn: &'conn Connection,
        plan: UnionPlan,
        sparse: &'stmt mut Option<rusqlite::CachedStatement<'conn>>,
    ) -> Self {
        let ranges = RangeStream {
            conn,
            ranges: plan.ranges.into(),
            buffer: VecDeque::new(),
            access: RangeAccess::Paged {
                sparse,
                filter_retired: false,
            },
        };
        let exact = ExactCursor::new(conn, plan.exact);
        Self { ranges, exact }
    }

    fn next_row(&mut self) -> Result<Option<DesiredRow>> {
        loop {
            // Recompare after every fetch: a missing key or empty range
            // can change which stream has the earlier lower bound.
            let exact = self.exact.lower_bound();
            if self
                .ranges
                .lower_bound()
                .is_some_and(|range| exact.is_none_or(|key| range <= key))
            {
                if let Some(row) = self.ranges.buffer.pop_front() {
                    return Ok(Some(row));
                }
                self.ranges.fill()?;
            } else if exact.is_some() {
                if let Some(row) = self.exact.buffer.next() {
                    return Ok(Some(row));
                }
                self.exact.fill()?;
            } else {
                return Ok(None);
            }
        }
    }
}

impl DesiredRows<'_, '_> {
    /// Decode and return the next selected desired row in `path` order, or
    /// `None` once the cursor is exhausted. Rows the residual
    /// [`Selection`] rejects are skipped here rather than being handed to
    /// the caller, so storage narrowing can safely return a superset.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<DesiredRow>> {
        loop {
            let row = match &mut self.source {
                RowSource::Empty => return Ok(None),
                RowSource::Range(rows) => {
                    match rows.next().state_context("reading desired-state row")? {
                        None => return Ok(None),
                        Some(row) => {
                            #[cfg(any(test, feature = "test-support"))]
                            test_support::record_candidate_row_visited();
                            decode_desired_row(row)?
                        }
                    }
                }
                // `ExactCursor` and `RangeStream` already record
                // each raw SQLite row as it is decoded off a statement, at
                // actual storage-row consumption time rather than here --
                // buffering a whole chunk/page ahead of yielding it as a
                // logical row would otherwise let the counter understate
                // (or mistime) how much storage work an early exit like
                // `desired_any()` actually did.
                RowSource::Exact(cursor) => {
                    while cursor.buffer.as_slice().is_empty() && cursor.next < cursor.paths.len() {
                        cursor.fill()?;
                    }
                    let Some(row) = cursor.buffer.next() else {
                        return Ok(None);
                    };
                    row
                }
                RowSource::Union(cursor) => match cursor.next_row()? {
                    None => return Ok(None),
                    Some(row) => row,
                },
            };
            match self.residual {
                Some(selection) if !selection.matches(&row.path) => {}
                _ => return Ok(Some(row)),
            }
        }
    }
}

/// Run `f` against a `path`-ordered, residual-filtered cursor over the
/// rows `query` describes, against any connection (a plain store
/// connection or an open desired-state transaction).
pub(super) fn with_desired_rows_on<T, E>(
    conn: &Connection,
    query: DesiredQuery<'_>,
    f: impl FnOnce(DesiredRows<'_, '_>) -> std::result::Result<T, E>,
) -> std::result::Result<T, E>
where
    E: From<StateStoreError>,
{
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_desired_rows_call();
    let prepare = |sql: &str| {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_sql_statement_prepared();
        conn.prepare_cached(sql)
            .state_context("preparing desired-state cursor")
    };
    let prepare_scope = |lower: &str, upper: &str| prepare(scope_plan(conn, lower, upper)?.rows);
    let mut statement;
    let mut sparse = None;
    let (mut probe, mut interval);
    let source = match query.span {
        DesiredSpan::Empty => RowSource::Empty,
        DesiredSpan::Exact(paths) => RowSource::Exact(ExactCursor::new(conn, paths)),
        DesiredSpan::Union(ref plan)
            if let [range] = plan.ranges.as_slice()
                && let Some(upper) = range.upper.as_deref()
                && plan.exact.is_empty() =>
        {
            statement = prepare_scope(&range.lower, upper)?;
            RowSource::range(&mut statement, (&range.lower, upper, None::<&str>))?
        }
        DesiredSpan::Union(plan) => {
            RowSource::Union(Box::new(UnionCursor::open(conn, plan, &mut sparse)))
        }
        DesiredSpan::All => {
            // Hold the probe row until the cursor closes. This pins the
            // same snapshot for bounds and data even outside a transaction.
            probe = prepare(LIVE_INTERVAL_SQL)?;
            interval = probe.query([]).state_context("checking live interval")?;
            if let Some(bounds) = interval.next().state_context("reading live interval")? {
                let lo = super::text_column(bounds, 0).state_context("reading first live path")?;
                let hi = super::text_column(bounds, 1).state_context("reading last live path")?;
                statement = prepare(
                    "SELECT path, desired_oid FROM state WHERE path BETWEEN ?1 AND ?2
                     AND desired_oid IS NOT NULL ORDER BY path",
                )?;
                RowSource::range(&mut statement, (lo, hi))?
            } else {
                statement = prepare(if sparse_desired(conn)? {
                    DESIRED_SPARSE_SQL
                } else {
                    "SELECT path, desired_oid FROM state WHERE desired_oid IS NOT NULL ORDER BY path"
                })?;
                RowSource::range(&mut statement, [])?
            }
        }
        DesiredSpan::Scope(scope) => {
            let (lower, upper) = descendant_range(scope.as_str());
            statement = prepare_scope(&lower, &upper)?;
            RowSource::range(&mut statement, (lower, upper, scope.as_str()))?
        }
    };
    f(DesiredRows {
        source,
        residual: query.residual,
    })
}

/// Collect the entries `query` describes into a `Vec`, in `path` order --
/// the bounded-set consumption mode over [`with_desired_rows_on`].
pub(super) fn desired_rows_on(conn: &Connection, query: DesiredQuery<'_>) -> Result<Vec<Entry>> {
    with_desired_rows_on(conn, query, |mut rows| {
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            entries.push(row.into_entry());
        }
        Ok(entries)
    })
}

/// Whether *any* row matches `query`, stopping at the first hit -- the
/// existence-check consumption mode (e.g. `gat rm`'s glob-vs-literal
/// classification, `gat mount add`'s prefix-occupancy preflight), which
/// must never degrade into loading a matching row set just to ask
/// `is_empty()`.
pub(super) fn desired_any_on(conn: &Connection, query: DesiredQuery<'_>) -> Result<bool> {
    with_desired_rows_on(conn, query, |mut rows| Ok(rows.next()?.is_some()))
}

/// One `COUNT(*)` over an `All` (`scope = None`) or `Scope` span, so a
/// caller that only needs *how many* rows match never pays for decoding
/// any of them.
fn count_scope_rows(conn: &Connection, scope: Option<&GatPath>) -> Result<u64> {
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_sql_statement_prepared();
    let decode = |row: &rusqlite::Row<'_>| {
        let count = row.get::<_, i64>(0)?;
        u64::try_from(count).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, count))
    };
    if let Some(scope) = scope {
        let (lower, upper) = descendant_range(scope.as_str());
        let sql = scope_plan(conn, &lower, &upper)?.count;
        conn.prepare_cached(sql)?
            .query_row((lower, upper, scope.as_str()), decode)
    } else {
        conn.query_row(
            "SELECT COUNT(*) FROM state WHERE desired_shard_id IS NOT NULL",
            [],
            decode,
        )
    }
    .state_context("counting desired-state rows")
}

/// The number of desired rows `query` describes, without materializing or
/// decoding any of them (e.g. `gat mount show`'s tracked-row count over a
/// target scope, which can be arbitrarily large). `Scope`/`All` spans with
/// no residual [`Selection`] run one `COUNT(*)`; every other shape (an
/// `Exact`/`Union` span, or a residual filter that can only be evaluated in
/// Rust) falls back to advancing the same cursor `desired_any_on` uses,
/// still without collecting a `Vec<Entry>`.
pub(super) fn desired_count_on(conn: &Connection, query: DesiredQuery<'_>) -> Result<u64> {
    match (&query.span, query.residual) {
        (DesiredSpan::Scope(scope), None) => count_scope_rows(conn, Some(scope)),
        (DesiredSpan::All, None) => count_scope_rows(conn, None),
        (DesiredSpan::Empty, _) => Ok(0),
        _ => with_desired_rows_on(conn, query, |mut rows| {
            let mut n: u64 = 0;
            while rows.next()?.is_some() {
                n += 1;
            }
            Ok(n)
        }),
    }
}

impl StateStore {
    /// Walk desired paths in lexical order. Skip covered subtrees by seeking
    /// or, on a sparse sharded ledger, by advancing the ordered live keys.
    /// One read transaction keeps every seek on a coherent snapshot.
    /// The callback must not write through this store or open another transaction.
    /// Callback failures stop the walk and release the snapshot.
    pub fn walk_desired_paths<E>(
        &self,
        mut visit: impl FnMut(&GatPath) -> std::result::Result<DesiredWalk, E>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError>,
    {
        let snapshot = self
            .conn
            .unchecked_transaction()
            .state_context("opening desired-path walk snapshot")
            .map_err(E::from)?;
        {
            // A sparse multi-shard checkout sorts only live keys, once.
            // Reopening that cursor on a skip would repeat the entire sort.
            let sparse = snapshot
                .prepare_cached(MULTIPLE_LIVE_SHARDS)
                .and_then(|mut probe| probe.exists([]))
                .state_context("checking live shards")?
                && sparse_desired(&snapshot)?;
            let mut statement = snapshot
                .prepare_cached(if sparse {
                    SPARSE_PATHS
                } else {
                    DESIRED_PATHS_FROM
                })
                .state_context("preparing desired-path walk")
                .map_err(E::from)?;
            let mut lower = String::new();
            'seek: loop {
                let mut rows = statement
                    .query([lower.as_str()])
                    .state_context("seeking in desired-path walk")
                    .map_err(E::from)?;
                while let Some(row) = rows.next().state_context("reading desired path")? {
                    let raw = super::text_column(row, 0).state_context("reading desired path")?;
                    if sparse && raw < lower.as_str() {
                        continue;
                    }
                    let path = super::decode_path(raw.to_owned(), "desired-state row")?;
                    if let Some(directory) = visit(&path)?.skipped_ancestor(&path) {
                        lower = descendant_range(directory.as_str()).1;
                        if !sparse {
                            continue 'seek;
                        }
                    }
                }
                break;
            }
        }
        snapshot
            .commit()
            .state_context("closing desired-path walk snapshot")
            .map_err(E::from)
    }

    /// The cursor-oriented core of desired-state reads: run `f` against a
    /// `path`-ordered, residual-filtered cursor over exactly the rows
    /// `query` describes. Full traversals stream; nothing here builds a
    /// whole-repo `Vec<Entry>`/[`gat_core::lock::Lock`] on the caller's behalf.
    pub fn with_desired_rows<T, E>(
        &self,
        query: DesiredQuery<'_>,
        f: impl FnOnce(DesiredRows<'_, '_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        with_desired_rows_on(&self.conn, query, f)
    }

    /// The collecting wrapper over [`Self::with_desired_rows`], for
    /// callers that genuinely need a concrete, bounded set (a mutation's
    /// touched-path accounting, a preflight check, a test).
    pub fn desired_rows(&self, query: DesiredQuery<'_>) -> Result<Vec<Entry>> {
        desired_rows_on(&self.conn, query)
    }

    /// Whether any desired row matches `query`, without collecting the
    /// matching rows first.
    pub fn desired_any(&self, query: DesiredQuery<'_>) -> Result<bool> {
        desired_any_on(&self.conn, query)
    }

    /// The number of desired rows matching `query`, without collecting or
    /// decoding them first. See `desired_count_on` for the SQL-`COUNT(*)`
    /// fast path.
    pub fn desired_count(&self, query: DesiredQuery<'_>) -> Result<u64> {
        desired_count_on(&self.conn, query)
    }
}

impl DesiredStateWrite<'_> {
    /// The transaction-scoped counterpart of
    /// [`StateStore::with_desired_rows`]: streams this
    /// transaction's uncommitted view through `f` without collecting a
    /// `Vec` first. Used by flat-shape streaming publication
    /// (`publish_flat_streaming`) so a large first mount's
    /// destination-side publish stays bounded by an output buffer instead
    /// of materializing the complete post-mutation row set in memory.
    pub(crate) fn with_desired_rows<T, E>(
        &self,
        query: DesiredQuery<'_>,
        f: impl FnOnce(DesiredRows<'_, '_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        with_desired_rows_on(&self.tx, query, f)
    }
}

/// One current-state row decoded during a full, shard-grouped traversal:
/// the *stored* `desired_shard_id` a writer already placed this row
/// under, next to its [`DesiredRow`]. Carrying the stored id (rather than
/// recomputing it from `row.path` and a shard-depth argument) lets a full
/// comparison group rows by shard without knowing or assuming the current
/// shard depth.
struct ShardedDesiredRow {
    shard_id: crate::lock::LockShardId,
    row: DesiredRow,
}

/// A full desired-state traversal, ordered by `(desired_shard_id, path)`
/// using each row's already-stored shard id, produced by
/// [`StateStore::with_current_shard_groups`]. Rows are decoded and
/// residual-filtered one at a time; [`Self::next_group`] then drains
/// exactly one shard-id's worth of rows into a `Vec`, so a full
/// current-vs-persisted comparison consumes one logical shard at a time
/// instead of collecting every current row into a whole-state map first.
pub struct CurrentShardGroups<'a> {
    rows: rusqlite::Rows<'a>,
    residual: Option<&'a Selection>,
    pending: Option<ShardedDesiredRow>,
    shard_ids: super::ShardIdDecoder,
}

impl CurrentShardGroups<'_> {
    fn next_row(&mut self) -> Result<Option<ShardedDesiredRow>> {
        loop {
            let Some(row) = self
                .rows
                .next()
                .state_context("reading desired-state row")?
            else {
                return Ok(None);
            };
            let shard_value = row.get_ref(0).state_context("reading desired-state row")?;
            let path: String = row.get(1).state_context("reading desired-state row")?;
            let raw = shard_value
                .as_str_or_null()
                .map_err(rusqlite::Error::from)
                .state_context("reading desired-state row")?
                .ok_or_else(|| StateStoreError::InvalidRow {
                    detail: format!("desired-state row {path:?} has no desired_shard_id"),
                })?;
            let shard_id = self.shard_ids.decode(raw)?;
            let row = ShardedDesiredRow {
                shard_id,
                row: super::decode_desired_row_raw(
                    path,
                    super::blob_column(row, 2).state_context("reading desired-state row")?,
                )?,
            };
            #[cfg(any(test, feature = "test-support"))]
            test_support::record_candidate_row_visited();
            match self.residual {
                Some(selection) if !selection.matches(&row.row.path) => {}
                _ => return Ok(Some(row)),
            }
        }
    }

    /// The next shard-id group in `(shard_id, path)` order: every
    /// consecutive row sharing one `shard_id`, or `None` once the
    /// traversal is exhausted. Only that one group's rows are buffered;
    /// the first row of the next group is held in `pending` rather than
    /// discarded, so calling this repeatedly drains the whole traversal
    /// without ever holding two groups' rows at once.
    pub fn next_group(&mut self) -> Result<Option<(crate::lock::LockShardId, Vec<DesiredRow>)>> {
        let first = match self.pending.take() {
            Some(row) => row,
            None => match self.next_row()? {
                None => return Ok(None),
                Some(row) => row,
            },
        };
        let shard_id = first.shard_id;
        let mut entries = vec![first.row];
        loop {
            match self.next_row()? {
                None => break,
                Some(row) if row.shard_id == shard_id => entries.push(row.row),
                Some(row) => {
                    self.pending = Some(row);
                    break;
                }
            }
        }
        Ok(Some((shard_id, entries)))
    }
}

impl StateStore {
    /// Open a full, shard-grouped current-state traversal (see
    /// `CurrentShardGroups`), optionally residual-filtered by
    /// `selection`. Used only for an unscoped comparison: a scoped read
    /// already narrows through [`Self::with_desired_rows`] and stays
    /// bounded by the scope, so it has no need for this shard-ordered
    /// full scan.
    pub fn with_current_shard_groups<T, E>(
        &self,
        residual: Option<&Selection>,
        f: impl FnOnce(CurrentShardGroups<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_current_shard_groups_call();
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_sql_statement_prepared();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT desired_shard_id, path, desired_oid FROM state
                 WHERE desired_oid IS NOT NULL ORDER BY desired_shard_id, path",
            )
            .state_context("preparing full shard-grouped desired-state cursor")
            .map_err(E::from)?;
        let rows = stmt
            .query([])
            .state_context("opening full shard-grouped desired-state cursor")
            .map_err(E::from)?;
        f(CurrentShardGroups {
            rows,
            residual,
            pending: None,
            shard_ids: super::ShardIdDecoder::default(),
        })
    }
}

/// Test-only structural instrumentation for the desired-state access
/// plans this module chooses between: not timing benchmarks,
/// but counters a test can assert against to catch a regression back
/// into a quadratic or whole-state access pattern, the way plain
/// input/output equivalence tests cannot. Thread-local because
/// `cargo test` runs tests concurrently on separate threads; a global
/// counter would be racy across tests.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;
    use std::path::Path;

    use rusqlite::Connection;

    thread_local! {
        static SQL_STATEMENTS_PREPARED: Cell<usize> = const { Cell::new(0) };
        static DESIRED_ROWS_CALLS: Cell<usize> = const { Cell::new(0) };
        static CURRENT_SHARD_GROUPS_CALLS: Cell<usize> = const { Cell::new(0) };
        static CANDIDATE_ROWS_VISITED: Cell<usize> = const { Cell::new(0) };
        static EXISTING_ROWS_VISITED: Cell<usize> = const { Cell::new(0) };
        static REMOVE_PATHS_CALLS: Cell<usize> = const { Cell::new(0) };
        static SCOPED_SHARD_IDENTITIES_CALLS: Cell<usize> = const { Cell::new(0) };
        static FULL_SHARD_IDENTITIES_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    /// Opaque test capability holding an immediate `SQLite` transaction so
    /// callers can prove a read-only fast path does not attempt a write.
    pub struct WriteBlocker(Connection);

    impl Drop for WriteBlocker {
        fn drop(&mut self) {
            let _ = self.0.execute_batch("ROLLBACK;");
        }
    }

    /// # Panics
    /// Panics if the test database cannot be opened or the write lock cannot be acquired.
    #[must_use]
    pub fn block_writes(path: &Path) -> WriteBlocker {
        let connection = Connection::open(path).expect("open state database");
        connection
            .pragma_update(None, "busy_timeout", 50)
            .expect("configure state database busy timeout");
        connection
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("acquire state database write blocker");
        WriteBlocker(connection)
    }

    /// # Panics
    /// Panics if the test database cannot be opened or updated.
    pub fn clear_materialized_proof(path: &Path, gat_path: &str) {
        let connection = Connection::open(path).expect("open state database");
        connection
            .execute(
                "UPDATE state SET materialized_proof = NULL WHERE path = ?1",
                [gat_path],
            )
            .expect("clear materialized proof");
    }

    /// # Panics
    /// Panics if the test database cannot be opened or updated.
    pub fn insert_raw_materialized_row(path: &Path, gat_path: &str, oid: &[u8]) {
        let connection = Connection::open(path).expect("open state database");
        // This fixture intentionally simulates corrupt storage below the writer
        // boundary. The override is confined to this test-only connection.
        connection
            .pragma_update(None, "ignore_check_constraints", true)
            .expect("allow deliberate state corruption in fixture");
        connection
            .execute(
                "INSERT INTO state(path, materialized_oid) VALUES (?1, ?2)",
                rusqlite::params![gat_path, oid],
            )
            .expect("insert raw materialized row");
    }

    /// # Panics
    /// Panics if the test database cannot be opened or updated.
    pub fn replace_raw_materialized_oid(path: &Path, gat_path: &str, oid: &[u8]) {
        let connection = Connection::open(path).expect("open state database");
        // This fixture intentionally simulates corrupt storage below the writer
        // boundary. The override is confined to this test-only connection.
        connection
            .pragma_update(None, "ignore_check_constraints", true)
            .expect("allow deliberate state corruption in fixture");
        connection
            .execute(
                "UPDATE state SET materialized_oid = ?1 WHERE path = ?2",
                rusqlite::params![oid, gat_path],
            )
            .expect("replace raw materialized oid");
    }

    pub fn record_sql_statement_prepared() {
        SQL_STATEMENTS_PREPARED.with(|c| c.set(c.get() + 1));
    }

    pub fn record_desired_rows_call() {
        DESIRED_ROWS_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub fn record_current_shard_groups_call() {
        CURRENT_SHARD_GROUPS_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub fn record_candidate_row_visited() {
        CANDIDATE_ROWS_VISITED.with(|c| c.set(c.get() + 1));
    }

    /// Record one already-persisted `state` row read by
    /// `StateStore::find_directory_conflict`
    /// (either its sparse per-path candidate lookups or its bulk ordered
    /// merge-walk) -- distinct from [`record_sql_statement_prepared`],
    /// since a single statement can still stream an unbounded number of
    /// rows: a test asserting "sparse for a small changed set" must
    /// count rows actually visited, not just statements prepared.
    pub fn record_existing_row_visited() {
        EXISTING_ROWS_VISITED.with(|c| c.set(c.get() + 1));
    }

    /// Record one call to `DesiredStateWrite::remove_paths`
    /// -- distinct from [`snapshot`]'s tuple since it's mutation-side (not
    /// read-side) instrumentation: a multi-glob `rm` must apply the merged
    /// claimed-set deletion exactly once, never once per glob argument.
    pub fn record_remove_paths_call() {
        REMOVE_PATHS_CALLS.with(|c| c.set(c.get() + 1));
    }

    /// Total `DesiredStateWrite::remove_paths` calls on this thread so
    /// far; see [`record_remove_paths_call`].
    ///
    pub fn remove_paths_calls() -> usize {
        REMOVE_PATHS_CALLS.with(Cell::get)
    }

    /// Record one touched-shard-scoped `shard_identities_query`
    /// call (`shard_ids: Some(..)`) -- distinct from
    /// [`record_full_shard_identities_call`] so a sparse mutation test can
    /// prove it only ever performs the scoped variant, never the
    /// whole-catalog one.
    pub fn record_scoped_shard_identities_call() {
        SCOPED_SHARD_IDENTITIES_CALLS.with(|c| c.set(c.get() + 1));
    }

    /// Record one whole-catalog `shard_identities_query`
    /// call (`shard_ids: None`); see [`record_scoped_shard_identities_call`].
    pub fn record_full_shard_identities_call() {
        FULL_SHARD_IDENTITIES_CALLS.with(|c| c.set(c.get() + 1));
    }

    /// `(scoped shard_identities calls, whole-catalog shard_identities
    /// calls)` on this thread so far.
    pub fn shard_identities_call_counts() -> (usize, usize) {
        (
            SCOPED_SHARD_IDENTITIES_CALLS.with(Cell::get),
            FULL_SHARD_IDENTITIES_CALLS.with(Cell::get),
        )
    }

    /// `(sql_statements_prepared, with_desired_rows calls,
    /// with_current_shard_groups calls, desired candidate rows visited,
    /// existing rows visited by
    /// ``find_directory_conflict``)` on this thread so far -- a test takes
    /// a reading before and after the call under test and asserts on the
    /// delta, rather than on an absolute count shared across the whole
    /// test binary.
    pub fn snapshot() -> (usize, usize, usize, usize, usize) {
        (
            SQL_STATEMENTS_PREPARED.with(Cell::get),
            DESIRED_ROWS_CALLS.with(Cell::get),
            CURRENT_SHARD_GROUPS_CALLS.with(Cell::get),
            CANDIDATE_ROWS_VISITED.with(Cell::get),
            EXISTING_ROWS_VISITED.with(Cell::get),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_layout::RepositoryLayout as Repo;
    use gat_core::globs::GatGlobPattern;
    use gat_core::lexical_path::GatSubpath;
    use gat_core::lock::{LockShardId, LockShardLevels};
    use gat_core::oid::Oid;
    use gat_core::selection::Selection;

    fn state_directory() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path.trim_end_matches('/')).unwrap()
    }

    fn entry(path: &str, byte: u8) -> Entry {
        Entry {
            path: gp(path),
            oid: Oid::from_bytes([byte; 32]),
        }
    }

    fn store_with(paths: &[&str]) -> (tempfile::TempDir, StateStore) {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let entries: Vec<Entry> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| entry(p, (i % 251).to_le_bytes()[0] + 1))
            .collect();
        store
            .desired_write(|write| {
                write.upsert_entries(&entries, crate::lock::LockShardLevels::new(0).unwrap())
            })
            .unwrap();
        (tmp, store)
    }

    fn paths(rows: Vec<Entry>) -> Vec<String> {
        rows.into_iter().map(|e| e.path.to_string()).collect()
    }

    fn selection(path: Option<&str>, include: &[&str], exclude: &[&str]) -> Selection {
        let scope = path
            .map(std::path::Path::new)
            .map(GatSubpath::normalize)
            .transpose()
            .unwrap()
            .unwrap_or(GatSubpath::Root);
        let include = include
            .iter()
            .map(|pattern| GatGlobPattern::parse(pattern))
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        let exclude = exclude
            .iter()
            .map(|pattern| GatGlobPattern::parse(pattern))
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        Selection::from_scope_patterns(scope, include, exclude)
    }

    fn candidate_rows_visited_delta(run: impl FnOnce()) -> usize {
        let before = test_support::snapshot();
        run();
        let after = test_support::snapshot();
        after.3 - before.3
    }

    /// The paths a walk visits when it skips below each of `skipped` on
    /// first meeting a path there.
    fn walk_skipping(store: &StateStore, skipped: &[&str]) -> Vec<String> {
        let mut visited = Vec::new();
        store
            .walk_desired_paths(|path| -> Result<DesiredWalk> {
                visited.push(path.as_str().to_owned());
                let above = path
                    .ancestors()
                    .skip(1)
                    .find(|ancestor| skipped.contains(&ancestor.as_str()));
                Ok(above.map_or(DesiredWalk::Next, |directory| {
                    DesiredWalk::SkipBelow(directory.to_owned())
                }))
            })
            .unwrap();
        visited
    }

    #[test]
    fn both_cursors_ignore_skips_outside_the_current_subtree() {
        let paths = ["a", "a.txt", "a/b", "b", "c"];
        let (_tmp, store) = store_with(&paths);
        let lock = gat_core::lock::Lock {
            entries: paths.iter().map(|name| entry(name, 1)).collect(),
        };
        for from_store in [false, true] {
            let mut visited = Vec::new();
            let mut visit = |path: &GatPath| -> Result<DesiredWalk> {
                assert!(visited.len() < paths.len(), "cursor went backwards");
                visited.push(path.to_string());
                Ok(DesiredWalk::SkipBelow(gp(match path.as_str() {
                    "a" => "a",
                    "a.txt" => "c",
                    _ => "0",
                })))
            };
            if from_store {
                store.walk_desired_paths(&mut visit).unwrap();
            } else {
                DesiredWalk::over_lock(&lock, &mut visit).unwrap();
            }
            assert_eq!(visited, paths);
        }
    }

    #[test]
    fn walk_callback_failure_releases_the_read_snapshot() {
        let (_tmp, store) = store_with(&["a", "covered/x", "z"]);
        let mut visited = 0;
        let result: std::result::Result<(), Box<dyn std::error::Error>> =
            store.walk_desired_paths(|_| {
                visited += 1;
                Err("stop the walk".into())
            });
        assert!(result.is_err());
        assert_eq!(visited, 1);
        assert!(store.conn.is_autocommit());
        assert_eq!(walk_skipping(&store, &[]), ["a", "covered/x", "z"]);
    }

    #[test]
    fn walk_seeks_past_a_skipped_subtree_and_materialized_only_rows() {
        let (_tmp, store) = store_with(&["a", "data", "data0", "z"]);
        store.conn.execute_batch("WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
            INSERT INTO state(path, desired_oid, desired_shard_id) SELECT printf('data/%05d', i), zeroblob(32), 'gat.lock' FROM n;
            WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
            INSERT INTO state(path, materialized_oid) SELECT printf('old/%05d', i), zeroblob(32) FROM n;").unwrap();

        let before = test_support::snapshot();
        let visited = walk_skipping(&store, &["data"]);
        let after = test_support::snapshot();

        // The file `data` is no descendant of the directory `data`.
        assert_eq!(visited, ["a", "data", "data/00000", "data0", "z"]);
        // A path-only walk also skips retired rows inside SQLite, even
        // when they lie between two live keys.
        let mut stmt = store.conn.prepare(DESIRED_PATHS_FROM).unwrap();
        let names = stmt
            .query_map(["data0"], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(names, ["data0", "z"]);
        let steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
        assert!(steps < 1000, "{steps} steps for two live paths");
        assert_eq!(stmt.get_status(rusqlite::StatementStatus::Sort), 0);
        assert!(
            after.3 - before.3 < 100,
            "the walk must seek past both large trees, not read and filter them"
        );
        let mut explain = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {DESIRED_PATHS_FROM}"))
            .unwrap();
        let plan: Vec<String> = explain
            .query_map(["data0"], |row| row.get(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|line| line.contains("SEARCH") && line.contains("PRIMARY KEY")),
            "{plan:?}"
        );
    }

    #[test]
    fn sparse_shards_share_one_ordered_scan_across_ranges_and_skips() {
        use rusqlite::StatementStatus::{Sort, VmStep};

        let (_tmp, store) = store_with(&[
            "aaa",
            "cat/first",
            "cat/last",
            "data/z",
            "gap",
            "omit",
            "zzz/tail",
        ]);
        store
            .conn
            .execute_batch(
                "INSERT INTO state(path, materialized_oid) VALUES ('cat/gone', zeroblob(32));
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<2048)
             INSERT INTO state(path, desired_oid, desired_shard_id)
             SELECT printf('data/%05d', i), zeroblob(32), printf('%02x', i % 256) FROM n;
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<39999)
             INSERT INTO state(path, materialized_oid)
             SELECT printf('data/old-%05d', i), zeroblob(32) FROM n;",
            )
            .unwrap();
        let status = |sql, kind| store.conn.prepare_cached(sql).unwrap().get_status(kind);
        let selected = selection(
            None,
            &["cat/**", "data/**", "aaa", "gap", "zzz/**"],
            &["data/00001"],
        );
        let rows = store
            .desired_rows(DesiredQuery::for_selection(&selected))
            .unwrap();
        assert_eq!(rows.len(), 2054);
        assert_eq!(rows[0].path, gp("aaa"));
        assert_eq!(rows[1].path, gp("cat/first"));
        assert_eq!(rows[2].path, gp("cat/last"));
        assert_eq!(rows[3].path, gp("data/00000"));
        assert_eq!(rows[4].path, gp("data/00002"));
        assert_eq!(rows[2051].path, gp("data/z"));
        assert_eq!(rows[2052].path, gp("gap"));
        assert_eq!(rows.last().unwrap().path, gp("zzz/tail"));
        assert!(rows.windows(2).all(|pair| pair[0].path < pair[1].path));
        let steps = status(DESIRED_RANGE_SQL, VmStep) + status(DENSE_RANGE_SQL, VmStep);
        assert!(steps < 40_000, "{steps} steps paging through retired paths");
        assert_eq!(status(DESIRED_SPARSE_SQL, Sort), 1);
        assert_eq!(
            walk_skipping(&store, &["cat", "data"]),
            ["aaa", "cat/first", "data/00000", "gap", "omit", "zzz/tail"]
        );
        assert_eq!(status(SPARSE_PATHS, Sort), 1);
        assert_eq!(walk_skipping(&store, &[]).len(), 2056);
        assert_eq!(status(SPARSE_PATHS, Sort), 2);
        let steps = status(DESIRED_PATHS_FROM, VmStep);
        assert!(
            steps < 40_000,
            "{steps} steps seeking through retired paths"
        );
    }

    #[test]
    fn walk_keeps_lexical_order_across_several_skips() {
        let (_tmp, store) = store_with(&["a", "b/a", "b/b", "c", "d/a", "e", "é/a", "é/b", "ê"]);
        assert_eq!(
            walk_skipping(&store, &["é", "b", "d"]),
            ["a", "b/a", "c", "d/a", "e", "é/a", "ê"]
        );
    }

    #[test]
    fn scoped_cursor_seeks_to_the_first_hit_without_sorting_the_subtree() {
        let (_tmp, store) = store_with(&["data.bin", "data0"]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
             INSERT INTO state(path, desired_oid, desired_shard_id)
             SELECT printf('data/%05d', i), zeroblob(32), 'gat.lock' FROM n;",
            )
            .unwrap();
        // A retirement outside the scope must not impose a shard merge
        // on all 10,000 rows or a linear probe before returning the first.
        store
            .conn
            .execute(
                "INSERT INTO state(path, materialized_oid) VALUES ('outside', zeroblob(32))",
                [],
            )
            .unwrap();
        let mut probe = store.conn.prepare(RETIRED_SCOPE_SQL).unwrap();
        assert!(!probe.exists(("data/", "data0")).unwrap());
        assert!(probe.get_status(rusqlite::StatementStatus::VmStep) < 1000);
        let plan = scope_plan(&store.conn, "data/", "data0").unwrap();
        assert_eq!(plan.rows, DENSE_SCOPE.rows);
        let mut stmt = store.conn.prepare(plan.rows).unwrap();
        let first: String = stmt
            .query_row(("data/", "data0", "data"), |row| row.get(0))
            .unwrap();
        assert_eq!(first, "data/00000");
        assert_eq!(stmt.get_status(rusqlite::StatementStatus::Sort), 0);
        assert!(stmt.get_status(rusqlite::StatementStatus::VmStep) < 1000);
    }

    fn scoped_query_steps(store: &StateStore, sql: &str) -> i32 {
        let mut stmt = store.conn.prepare(sql).unwrap();
        {
            let mut rows = if sql == DESIRED_RANGE_SQL {
                stmt.query(("data/", "data0", RANGE_STREAM_PAGE_ROWS as i64))
            } else {
                stmt.query(("data/", "data0", "data"))
            }
            .unwrap();
            while rows.next().unwrap().is_some() {}
        }
        stmt.get_status(rusqlite::StatementStatus::VmStep)
    }

    #[test]
    fn scoped_reads_seek_past_retired_prefixes_and_suffixes_in_one_statement() {
        let (_tmp, store) = store_with(&["data/m", "data/more", "data/n"]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
             INSERT INTO state(path, materialized_oid)
             SELECT printf('data/a%05d', i), zeroblob(32) FROM n UNION ALL
             SELECT printf('data/z%05d', i), zeroblob(32) FROM n;",
            )
            .unwrap();
        let scope = gp("data");
        let selected = selection(None, &["data/**"], &[]);
        for expected in [vec!["data/m", "data/more", "data/n"], vec![]] {
            for query in [
                DesiredQuery::scope(&scope),
                DesiredQuery::for_selection(&selected),
            ] {
                assert_eq!(paths(store.desired_rows(query).unwrap()), expected);
            }
            assert_eq!(
                store.desired_count(DesiredQuery::scope(&scope)).unwrap(),
                expected.len() as u64
            );
            let plan = scope_plan(&store.conn, "data/", "data0").unwrap();
            for sql in [plan.rows, DESIRED_RANGE_SQL, plan.count] {
                let steps = scoped_query_steps(&store, sql);
                assert!(steps < 1000, "{steps} steps for {sql}");
            }
            store
                .conn
                .execute("DELETE FROM state WHERE desired_oid IS NOT NULL", [])
                .unwrap();
        }
    }

    #[test]
    fn a_few_retirements_keep_a_dense_flat_scope_on_the_primary_cursor() {
        let (_tmp, store) = store_with(&["outside"]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<4095)
             INSERT INTO state(path, desired_oid, desired_shard_id)
             SELECT printf('data/%05d', i), zeroblob(32), 'gat.lock' FROM n;
             INSERT INTO state(path, materialized_oid) VALUES ('data/00000.old', zeroblob(32));",
            )
            .unwrap();
        let selection = gp("data");
        for retired in [1, 1024] {
            if retired > 1 {
                store
                    .conn
                    .execute_batch(
                        "UPDATE state SET materialized_oid=desired_oid, desired_oid=NULL,
                     desired_shard_id=NULL WHERE path >= 'data/00001' AND path < 'data/01024';",
                    )
                    .unwrap();
            }
            let plan = scope_plan(&store.conn, "data/", "data0").unwrap();
            assert_eq!(plan.rows, DENSE_SCOPE.rows);
            assert_eq!(
                store
                    .desired_count(DesiredQuery::scope(&selection))
                    .unwrap(),
                4097 - retired
            );
        }
    }

    #[test]
    fn a_scope_inside_a_retired_gap_in_a_flat_lock_only_needs_index_seeks() {
        let (_tmp, store) = store_with(&["before", "end"]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
             INSERT INTO state(path, materialized_oid)
             SELECT printf('data/%05d', i), zeroblob(32) FROM n;
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
             INSERT INTO state(path, desired_oid, desired_shard_id)
             SELECT printf('elsewhere/%05d', i), zeroblob(32), 'gat.lock' FROM n;",
            )
            .unwrap();
        let scope = gp("data");
        let include = selection(None, &["data/**"], &[]);
        for query in [
            DesiredQuery::scope(&scope),
            DesiredQuery::for_selection(&include),
        ] {
            assert!(store.desired_rows(query).unwrap().is_empty());
        }
        assert_eq!(store.desired_count(DesiredQuery::scope(&scope)).unwrap(), 0);
        let plan = scope_plan(&store.conn, "data/", "data0").unwrap();
        for sql in [plan.rows, plan.count] {
            let steps = scoped_query_steps(&store, sql);
            assert!(steps < 1000, "{steps} steps for {sql}");
        }
    }

    #[test]
    fn scoped_reads_skip_retired_gaps_and_merge_interleaved_shards() {
        let (_tmp, store) = store_with(&["data", "data/a", "data/c", "data/z", "other/z"]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
                 INSERT INTO state(path, materialized_oid)
                 SELECT printf('data/b%05d', i), zeroblob(32) FROM n;",
            )
            .unwrap();
        let selected = selection(None, &["data/**"], &[]);
        let scope = gp("data");
        for sharded in [false, true] {
            if sharded {
                store.conn.execute(
                    "UPDATE state SET desired_shard_id = substr(path, -1) WHERE desired_oid IS NOT NULL",
                    [],
                ).unwrap();
            }
            let mut probe = store.conn.prepare(RETIRED_SCOPE_SQL).unwrap();
            assert!(probe.exists(("data/", "data0")).unwrap());
            let steps = probe.get_status(rusqlite::StatementStatus::VmStep);
            assert!(steps < 1000, "{steps} probe steps, sharded={sharded}");
            assert_eq!(
                scope_plan(&store.conn, "data/", "data0").unwrap().rows,
                INDEXED_SCOPE.rows
            );
            assert_eq!(
                scope_plan(&store.conn, "data/c", "data0").unwrap().rows,
                DENSE_SCOPE.rows
            );
            assert_eq!(
                paths(store.desired_rows(DesiredQuery::scope(&scope)).unwrap()),
                ["data", "data/a", "data/c", "data/z"]
            );
            assert_eq!(store.desired_count(DesiredQuery::scope(&scope)).unwrap(), 4);
            assert_eq!(
                paths(
                    store
                        .desired_rows(DesiredQuery::for_selection(&selected))
                        .unwrap()
                ),
                ["data/a", "data/c", "data/z"]
            );
            for other in ["zzz/**", "zzz.txt"] {
                let pair = selection(None, &["data/**", other], &[]);
                assert_eq!(
                    paths(
                        store
                            .desired_rows(DesiredQuery::for_selection(&pair))
                            .unwrap()
                    ),
                    ["data/a", "data/c", "data/z"]
                );
            }
            for sql in [INDEXED_SCOPE.rows, INDEXED_SCOPE.count, DESIRED_RANGE_SQL] {
                let steps = scoped_query_steps(&store, sql);
                // The sharded range may probe one retired page. Even a
                // single step per retired row would exceed this budget.
                let budget = if sharded && sql == DESIRED_RANGE_SQL {
                    16 * i32::try_from(RANGE_STREAM_PAGE_ROWS).unwrap()
                } else {
                    1000
                };
                assert!(
                    steps < budget,
                    "{steps} steps, sharded={sharded}, sql={sql}"
                );
            }
        }
    }

    #[test]
    fn dirty_pages_seek_past_the_exact_key_and_skipped_siblings() {
        let (_tmp, mut store) = store_with(&["a", "data.bin", "data/a", "data/b", "data0", "z"]);
        store.upsert_many(&[entry("data", 1)]).unwrap();
        let selected = selection(Some("data"), &[], &[]);
        let mut paths = Vec::new();
        store
            .visit_dirty_pages(
                &selected,
                std::num::NonZeroUsize::MIN,
                |rows| -> Result<()> {
                    assert_eq!(rows.len(), 1);
                    paths.push(rows.into_iter().next().unwrap().path);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(paths, ["data", "data/a", "data/b"].map(gp));
    }

    #[test]
    fn trusted_and_preview_pages_agree_on_overlapping_scoped_includes() {
        let (_tmp, mut store) = store_with(&[]);
        let entries = [
            "data",
            "data/a",
            "data/a.bin",
            "data/a/n",
            "data/a0",
            "data/b/1",
            "data/b/2",
            "data/b/ignored/file",
            "data/b/skip",
            "elsewhere/a",
        ]
        .map(|path| entry(path, 1));
        store.upsert_many(&entries).unwrap();
        let selected = selection(
            Some("data"),
            &["b/**", "a/n", "b/1", "a", "a/**"],
            &["b/skip", "b/ignored/**"],
        );
        let expected = ["data/a", "data/a/n", "data/b/1", "data/b/2"].map(gp);
        let visited = candidate_rows_visited_delta(|| {
            let mut dirty = Vec::new();
            store
                .visit_dirty_pages(
                    &selected,
                    std::num::NonZeroUsize::new(2).unwrap(),
                    |rows| -> Result<()> {
                        assert_eq!(rows.len(), 2);
                        dirty.extend(rows.into_iter().map(|row| row.path));
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(dirty, expected);
            let mut prior = Vec::new();
            store
                .with_materialized_rows(&selected, |mut rows| -> Result<()> {
                    while let Some(row) = rows.next()? {
                        prior.push(row.path().clone());
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(prior, expected);
        });
        // Both readers see the four matches and two excluded names.
        assert_eq!(visited, 12);
    }

    #[test]
    fn materialized_exact_keys_are_ordered_and_unique_across_chunks() {
        let (_tmp, mut store) = store_with(&[]);
        store.upsert_many(&[entry("a", 1), entry("z", 2)]).unwrap();
        let mut keys = vec![gp("z")];
        keys.extend((0..sql_chunk_size(1)).map(|i| gp(&format!("missing-{i}"))));
        keys.extend([gp("z"), gp("a")]);
        let rows = store.materialized_rows_for(&keys).unwrap();
        assert!(rows.iter().map(|row| row.path().as_str()).eq(["a", "z"]));
    }

    #[test]
    fn scope_span_returns_the_exact_path_and_its_descendants_only() {
        let (_tmp, store) =
            store_with(&["data", "data.bin", "data/a.bin", "data/n/b.bin", "z.bin"]);
        assert_eq!(
            paths(
                store
                    .desired_rows(DesiredQuery::scope(&gp("data")))
                    .unwrap()
            ),
            vec!["data", "data/a.bin", "data/n/b.bin"]
        );
        // A trailing slash is a scope spelling, not a different scope.
        assert_eq!(
            paths(
                store
                    .desired_rows(DesiredQuery::scope(&gp("data/")))
                    .unwrap()
            ),
            vec!["data", "data/a.bin", "data/n/b.bin"]
        );
    }

    #[test]
    fn exact_span_never_broadens_into_a_descendant_scan() {
        let (_tmp, store) = store_with(&["data/a.bin", "data/n/b.bin"]);
        let requested = vec![gp("data"), gp("data/a.bin")];
        assert_eq!(
            paths(store.desired_rows(DesiredQuery::exact(&requested)).unwrap()),
            vec!["data/a.bin"]
        );
    }

    /// An exact lookup longer than one `IN (...)` chunk must still yield
    /// every requested row exactly once, in global `path` order -- chunking
    /// is an implementation detail of the access path, not a visible
    /// ordering or de-duplication change.
    #[test]
    fn exact_span_spans_chunks_in_global_path_order() {
        let all: Vec<String> = (0..sql_chunk_size(1) * 2 + 7)
            .map(|i| format!("data/{i:05}.bin"))
            .collect();
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let (_tmp, store) = store_with(&refs);

        // Requested out of order and with duplicates: the cursor sorts and
        // dedups its own key list.
        let mut requested: Vec<_> = all.iter().rev().map(|p| gp(p)).collect();
        requested.push(gp(&all[3]));
        let got = paths(store.desired_rows(DesiredQuery::exact(&requested)).unwrap());
        assert_eq!(got, all);
    }

    #[test]
    fn residual_selection_filters_candidate_rows() {
        let (_tmp, store) = store_with(&["data/a.bin", "data/b.txt", "other/c.bin"]);
        let selection = selection(Some("data"), &["**/*.bin"], &[]);
        let query = DesiredQuery::for_selection(&selection);
        assert_eq!(
            paths(store.desired_rows(query).unwrap()),
            vec!["data/a.bin"]
        );
    }

    #[test]
    fn an_unbounded_last_range_includes_the_last_key_across_pages() {
        let last = '\u{10ffff}';
        let mut keys = vec!["a".to_owned()];
        keys.extend((0..=RANGE_STREAM_PAGE_ROWS).map(|i| format!("{last}/{i:04}")));
        let refs: Vec<_> = keys.iter().map(String::as_str).collect();
        let (_tmp, store) = store_with(&refs);
        for retired in [false, true] {
            if retired {
                store
                    .conn
                    .execute(
                        "INSERT INTO state(path, materialized_oid) VALUES ('old', zeroblob(32))",
                        [],
                    )
                    .unwrap();
            }
            let query = DesiredQuery::from_candidate_bounds([
                CandidateBound::exact("a"),
                CandidateBound::prefix("\u{10ffff}"),
            ]);
            assert_eq!(paths(store.desired_rows(query).unwrap()), keys);
        }
    }

    #[test]
    fn coalescing_extends_touching_ranges_and_preserves_unbounded_tails() {
        let range = |lower: &str, upper: Option<&str>| LexicalRange {
            lower: lower.to_owned(),
            upper: upper.map(str::to_owned),
        };
        let mut ranges = vec![
            range("z", Some("zz")),
            range("b", Some("d")),
            range("f", None),
            range("a", Some("b")),
            range("c", Some("e")),
            range("a", Some("a1")),
        ];
        coalesce_ranges(&mut ranges);
        assert_eq!(ranges, vec![range("a", Some("e")), range("f", None)]);
    }

    #[test]
    fn union_plan_coalesces_nested_ranges_and_drops_covered_exacts() {
        let span = span_from_bounds([
            CandidateBound::scope("data"),
            CandidateBound::prefix("data/models/model-"),
            CandidateBound::prefix("assets/"),
            CandidateBound::exact("README.bin"),
            CandidateBound::exact("data"),
            CandidateBound::exact("data/models/model-a.onnx"),
            CandidateBound::prefix("assets/"),
        ]);
        let DesiredSpan::Union(plan) = span else {
            panic!("expected a union span");
        };
        assert_eq!(
            plan.ranges,
            vec![
                LexicalRange::for_prefix("assets/"),
                LexicalRange::for_prefix("data/"),
            ]
        );
        assert_eq!(
            plan.exact,
            vec!["README.bin".to_string(), "data".to_string()]
        );
    }

    #[test]
    fn union_query_stream_is_path_ordered_and_unique() {
        let (_tmp, store) = store_with(&[
            "README.bin",
            "assets/a.bin",
            "assets/nested/b.bin",
            "data",
            "data/a.bin",
            "data/models/model-a.onnx",
            "other/z.bin",
        ]);
        let query = DesiredQuery::from_candidate_bounds([
            CandidateBound::scope("data"),
            CandidateBound::prefix("data/models/model-"),
            CandidateBound::prefix("assets/"),
            CandidateBound::exact("README.bin"),
        ]);
        assert_eq!(
            paths(store.desired_rows(query).unwrap()),
            vec![
                "README.bin",
                "assets/a.bin",
                "assets/nested/b.bin",
                "data",
                "data/a.bin",
                "data/models/model-a.onnx",
            ]
        );
    }

    /// A union plan with more disjoint exact bounds than one `IN (...)`
    /// chunk (plus a range bound) must still stream every candidate row
    /// exactly once, in global `path` order -- the whole point of
    /// merging across several small statements instead of folding every
    /// bound into one `OR` expression is that neither the bind-variable
    /// budget nor the clause count of any *single* statement grows with
    /// the number of bounds. This deliberately does not assert how many
    /// statements the cursor opens, only that the logical stream stays
    /// correct once it must open more than one.
    #[test]
    fn union_stream_spans_multiple_bounded_statements_and_stays_ordered_and_unique() {
        let exact_count = sql_chunk_size(1) + 5;
        let exact_paths: Vec<_> = (0..exact_count)
            .map(|i| format!("exact/{i:06}.bin"))
            .collect();
        let mut store_paths: Vec<&str> = exact_paths.iter().map(String::as_str).collect();
        store_paths.push("ranged/a.bin");
        store_paths.push("ranged/nested/b.bin");
        let (_tmp, store) = store_with(&store_paths);

        let mut bounds: Vec<CandidateBound<'_>> = exact_paths
            .iter()
            .map(|p| CandidateBound::exact(p))
            .collect();
        bounds.push(CandidateBound::prefix("ranged/"));
        let query = DesiredQuery::from_candidate_bounds(bounds);

        let DesiredSpan::Union(plan) = &query.span else {
            panic!("expected a union plan");
        };
        assert!(
            plan.exact.len() > sql_chunk_size(1),
            "test must exceed one exact chunk to be a meaningful regression"
        );

        let got = paths(store.desired_rows(query).unwrap());

        let mut expected = exact_paths;
        expected.push("ranged/a.bin".to_string());
        expected.push("ranged/nested/b.bin".to_string());
        expected.sort();
        assert_eq!(got, expected, "logical stream must stay path-ordered");

        let mut deduped = got.clone();
        deduped.dedup();
        assert_eq!(
            got.len(),
            deduped.len(),
            "logical stream must stay duplicate-free"
        );
    }

    #[test]
    fn short_range_pages_need_no_empty_probe_and_full_pages_resume() {
        let mut keys: Vec<_> = (0..=RANGE_STREAM_PAGE_ROWS)
            .map(|i| format!("a/{i:04}"))
            .collect();
        keys.extend(["b".to_owned(), "c/x".to_owned()]);
        let refs: Vec<_> = keys.iter().map(String::as_str).collect();
        let (_tmp, store) = store_with(&refs);
        let query = DesiredQuery::from_candidate_bounds([
            CandidateBound::prefix("c/"),
            CandidateBound::exact("b"),
            CandidateBound::prefix("a/"),
        ]);
        let before = test_support::snapshot();
        assert_eq!(paths(store.desired_rows(query).unwrap()), keys);
        assert_eq!(test_support::snapshot().0 - before.0, 4);
    }

    #[test]
    fn empty_range_returns_control_to_an_earlier_exact_hit() {
        let (_tmp, store) = store_with(&["b", "z/last"]);
        let query = DesiredQuery::from_candidate_bounds([
            CandidateBound::prefix("a/"),
            CandidateBound::exact("b"),
            CandidateBound::prefix("c/"),
            CandidateBound::prefix("z/"),
        ]);
        let before = test_support::snapshot();
        assert!(store.desired_any(query).unwrap());
        let after = test_support::snapshot();
        assert_eq!(after.0 - before.0, 2);
        assert_eq!(after.3 - before.3, 1);
    }

    /// `desired_any()` over a union plan with many disjoint, *all
    /// populated*, lexically later ranges must still stop at the first
    /// range's first row: it must neither prepare a statement for any
    /// later range nor decode any row beyond the one it reports. This is
    /// the structural counterpart of the ordering/uniqueness regression
    /// above -- it protects the cursor's laziness (a union plan's memory
    /// and statement count at `desired_any()` time must not scale with
    /// how many disjoint ranges the plan has), not just its correctness.
    #[test]
    fn desired_any_over_a_union_plan_does_not_touch_later_ranges() {
        let range_count = 50;
        let prefixes: Vec<String> = (0..range_count).map(|i| format!("range-{i:04}/")).collect();
        let store_paths: Vec<String> = prefixes.iter().map(|p| format!("{p}a.bin")).collect();
        let store_path_refs: Vec<&str> = store_paths.iter().map(String::as_str).collect();
        let (_tmp, store) = store_with(&store_path_refs);

        let bounds: Vec<CandidateBound<'_>> =
            prefixes.iter().map(|p| CandidateBound::prefix(p)).collect();
        let query = DesiredQuery::from_candidate_bounds(bounds);
        let DesiredSpan::Union(plan) = &query.span else {
            panic!("expected a union plan");
        };
        assert_eq!(plan.ranges.len(), range_count, "ranges must stay disjoint");

        let before = test_support::snapshot();
        assert!(store.desired_any(query).unwrap());
        let after = test_support::snapshot();
        assert_eq!(
            after.0 - before.0,
            1,
            "desired_any must open exactly one statement (the first range's), not one per range"
        );
        assert_eq!(
            after.3 - before.3,
            1,
            "desired_any must decode exactly the one row it reports, not every range's rows"
        );
    }

    /// An early exact hit must not force the range side to prepare a
    /// statement for any of many later, lexically-greater, entirely
    /// empty ranges: `UnionCursor::next_row` must compare cheap lower
    /// bounds and see that the exact stream's actual row already sorts
    /// before every range's own `lower` bound, so it can return without
    /// ever calling `RangeStream::fill`.
    #[test]
    fn desired_any_does_not_touch_many_later_empty_ranges_after_an_early_exact_hit() {
        let range_count = 50;
        let prefixes: Vec<String> = (0..range_count).map(|i| format!("zzz-{i:04}/")).collect();
        let (_tmp, store) = store_with(&["aaa.bin"]);

        let mut bounds = vec![CandidateBound::exact("aaa.bin")];
        bounds.extend(prefixes.iter().map(|p| CandidateBound::prefix(p)));
        let query = DesiredQuery::from_candidate_bounds(bounds);
        let DesiredSpan::Union(plan) = &query.span else {
            panic!("expected a union plan");
        };
        assert_eq!(plan.ranges.len(), range_count, "ranges must stay disjoint");
        assert_eq!(plan.exact, vec![gp("aaa.bin")]);

        let before = test_support::snapshot();
        assert!(store.desired_any(query).unwrap());
        let after = test_support::snapshot();
        assert_eq!(
            after.0 - before.0,
            1,
            "desired_any must open exactly one statement (the exact chunk's), not any range's"
        );
        assert_eq!(
            after.3 - before.3,
            1,
            "desired_any must decode exactly the one row it reports, no range row"
        );
    }

    /// An early range hit must not force the exact side to prepare a
    /// statement for any of many later, lexically-greater, entirely
    /// empty `IN (...)` chunks: `UnionCursor::next_row` must see that
    /// the range stream's actual row already sorts before the exact
    /// stream's lower bound (its smallest requested path), so it can
    /// return without ever calling `ExactCursor::fill`, no matter how
    /// many chunks the exact side would otherwise need to exhaust.
    #[test]
    fn desired_any_does_not_touch_many_later_empty_exact_chunks_after_an_early_range_hit() {
        let exact_count = sql_chunk_size(1) + 5;
        let exact_paths: Vec<_> = (0..exact_count)
            .map(|i| format!("zzz/{i:06}.bin"))
            .collect();
        let (_tmp, store) = store_with(&["range/a.bin"]);

        let mut bounds: Vec<CandidateBound<'_>> = vec![CandidateBound::prefix("range/")];
        bounds.extend(exact_paths.iter().map(|p| CandidateBound::exact(p)));
        let query = DesiredQuery::from_candidate_bounds(bounds);
        let DesiredSpan::Union(plan) = &query.span else {
            panic!("expected a union plan");
        };
        assert!(
            plan.exact.len() > sql_chunk_size(1),
            "test must exceed one exact chunk to be a meaningful regression"
        );

        let before = test_support::snapshot();
        assert!(store.desired_any(query).unwrap());
        let after = test_support::snapshot();
        assert_eq!(
            after.0 - before.0,
            1,
            "desired_any must open exactly one statement (the range's), not any exact chunk"
        );
        assert_eq!(
            after.3 - before.3,
            1,
            "desired_any must decode exactly the one row it reports, no exact-chunk row"
        );
    }

    #[test]
    fn prefix_upper_bound_handles_unicode_boundaries_and_carries() {
        for (prefix, expected) in [
            ("", None),
            ("abc", Some("abd")),
            ("a\u{7f}", Some("a\u{80}")),
            ("a\u{7ff}", Some("a\u{800}")),
            ("a\u{d7ff}", Some("a\u{e000}")),
            ("a\u{ffff}", Some("a\u{10000}")),
            ("a\u{10ffff}\u{10ffff}", Some("b")),
            ("\u{10ffff}", None),
        ] {
            assert_eq!(lexical_prefix_upper(prefix).as_deref(), expected);
        }
    }

    #[test]
    fn lexical_prefix_range_handles_unicode_prefixes() {
        let (_tmp, store) = store_with(&["ßeta/a.bin", "ßeta-model.bin", "ßeta2.bin", "z.bin"]);
        let query = DesiredQuery::from_candidate_bounds([CandidateBound::prefix("ßeta")]);
        assert_eq!(
            paths(store.desired_rows(query).unwrap()),
            vec!["ßeta-model.bin", "ßeta/a.bin", "ßeta2.bin"]
        );
    }

    #[test]
    fn any_candidate_bound_forces_full_scan_fallback() {
        let query = DesiredQuery::from_candidate_bounds([
            CandidateBound::prefix("data/"),
            CandidateBound::Any,
            CandidateBound::exact("README.bin"),
        ]);
        assert!(matches!(query.span, DesiredSpan::All));
    }

    #[test]
    fn selection_include_bounds_narrow_candidate_rows() {
        let (_tmp, store) = store_with(&[
            "data/models/a.onnx",
            "data/models/b.bin",
            "data/other/c.onnx",
            "data/x.txt",
            "other/d.onnx",
        ]);
        let selection = selection(Some("data"), &["models/**/*.onnx"], &[]);
        let query = DesiredQuery::for_selection(&selection);
        let visited = candidate_rows_visited_delta(|| {
            let got = paths(store.desired_rows(query.clone()).unwrap());
            assert_eq!(got, vec!["data/models/a.onnx"]);
        });
        assert_eq!(visited, 2);
    }

    #[test]
    fn selection_scope_and_mid_component_include_prefix() {
        let (_tmp, store) = store_with(&[
            "data/models/model-a.onnx",
            "data/models/other.onnx",
            "data/models/model-b.bin",
            "data/other/model-c.onnx",
        ]);
        let selection = selection(Some("data"), &["models/model-*.onnx"], &[]);
        let query = DesiredQuery::for_selection(&selection);
        let visited = candidate_rows_visited_delta(|| {
            let got = paths(store.desired_rows(query.clone()).unwrap());
            assert_eq!(got, vec!["data/models/model-a.onnx"]);
        });
        assert_eq!(visited, 2);
    }

    #[test]
    fn selection_exact_include_uses_exact_candidate_lookup() {
        let (_tmp, store) = store_with(&["models/a.onnx", "models/b.onnx", "other/c.onnx"]);
        let selection = selection(None, &["models/a.onnx"], &[]);
        let query = DesiredQuery::for_selection(&selection);
        let DesiredSpan::Union(plan) = &query.span else {
            panic!("expected a union plan");
        };
        assert!(plan.ranges.is_empty());
        assert_eq!(plan.exact, vec!["models/a.onnx".to_string()]);
        let visited = candidate_rows_visited_delta(|| {
            let got = paths(store.desired_rows(query.clone()).unwrap());
            assert_eq!(got, vec!["models/a.onnx"]);
        });
        assert_eq!(visited, 1);
    }

    #[test]
    fn checkout_seeks_over_excluded_descendants_preserving_the_directory_name() {
        let (_tmp, store) = store_with(&[
            "a/drop",
            "a/drop/.hidden",
            "a/drop/one",
            "a/drop/sub/two",
            "a/drop0",
            "a/keep",
            "a/x/ignored",
            "a/x/keep",
            "b/drop/one",
        ]);
        let selection = selection(
            Some("a"),
            &["d*", "drop/**", "x/**", "keep"],
            &["drop/sub/**", "drop/**", "x/i*", "drop/**"],
        );
        let mut paths = Vec::new();
        let visited = candidate_rows_visited_delta(|| {
            store
                .visit_checkout(&selection, |row| -> Result<()> {
                    let CheckoutRow::Desired { entry, .. } = row else {
                        unreachable!()
                    };
                    paths.push(entry.path);
                    Ok(())
                })
                .unwrap();
        });
        assert_eq!(paths, ["a/drop", "a/drop0", "a/keep", "a/x/keep"].map(gp));
        assert_eq!(visited, 6);
    }

    #[test]
    fn selection_excludes_remain_residual_filters() {
        let (_tmp, store) =
            store_with(&["models/keep/a.onnx", "models/skip/b.onnx", "other/c.onnx"]);
        let selection = selection(None, &["models/**/*.onnx"], &["models/skip/**"]);
        let query = DesiredQuery::for_selection(&selection);
        let visited = candidate_rows_visited_delta(|| {
            let got = paths(store.desired_rows(query.clone()).unwrap());
            assert_eq!(got, vec!["models/keep/a.onnx"]);
        });
        assert_eq!(visited, 2);
    }

    #[test]
    fn selection_any_include_does_not_narrow_beyond_scope() {
        let selection = selection(Some("data"), &["models/*.bin", "**/*.onnx"], &[]);
        let query = DesiredQuery::for_selection(&selection);
        assert!(matches!(query.span, DesiredSpan::Scope(path) if *path == gp("data")));
    }

    /// `for_selection` narrows storage by `scope_path()` but must never
    /// narrow away a row `matches()` would have accepted, and must never
    /// hand back a row `matches()` rejects.
    #[test]
    fn for_selection_agrees_with_matches_over_the_whole_state() {
        let all = ["a.bin", "data/a.bin", "data/n/b.txt", "data2/c.bin"];
        let (_tmp, store) = store_with(&all);
        for selection in [
            selection(None, &[], &[]),
            selection(Some("data"), &[], &[]),
            selection(None, &["**/*.bin"], &[]),
            selection(None, &[], &["**/*.txt"]),
            selection(Some("data"), &[], &["**/*.txt"]),
        ] {
            let expected: Vec<String> = all
                .iter()
                .filter(|p| selection.matches(&gp(p)))
                .map(|p| (*p).to_string())
                .collect();
            let got = paths(
                store
                    .desired_rows(DesiredQuery::for_selection(&selection))
                    .unwrap(),
            );
            assert_eq!(got, expected, "selection {selection:?}");
        }
    }

    #[test]
    fn desired_any_stops_at_the_first_row_and_reports_emptiness() {
        let (_tmp, store) = store_with(&["data/a.bin"]);
        assert!(store.desired_any(DesiredQuery::scope(&gp("data"))).unwrap());
        assert!(
            store
                .desired_any(DesiredQuery::scope(&gp("data/a.bin")))
                .unwrap()
        );
        assert!(!store.desired_any(DesiredQuery::scope(&gp("dat"))).unwrap());
        assert!(
            !store
                .desired_any(DesiredQuery::scope(&gp("other")))
                .unwrap()
        );
        let missing = vec![gp("nope.bin")];
        assert!(!store.desired_any(DesiredQuery::exact(&missing)).unwrap());
    }

    /// `mount show`'s tracked-row count must be a `COUNT(*)`,
    /// not a full row materialize-then-`.len()` -- verified here by
    /// agreement with the collecting path over every query shape
    /// `desired_count` fast-paths (`Scope`/`All`), plus the generic cursor
    /// fallback for an `Exact` span.
    #[test]
    fn desired_count_agrees_with_collecting_every_matching_row() {
        let (_tmp, store) = store_with(&["data/a.bin", "data/b.bin", "data.bin", "other.bin"]);
        assert_eq!(
            store
                .desired_count(DesiredQuery::scope(&gp("data")))
                .unwrap(),
            store
                .desired_rows(DesiredQuery::scope(&gp("data")))
                .unwrap()
                .len() as u64
        );
        assert_eq!(
            store
                .desired_count(DesiredQuery::scope(&gp("missing")))
                .unwrap(),
            0
        );
        assert_eq!(
            store.desired_count(DesiredQuery::all()).unwrap(),
            store.desired_rows(DesiredQuery::all()).unwrap().len() as u64
        );
        let paths = vec![gp("data/a.bin"), gp("other.bin")];
        assert_eq!(store.desired_count(DesiredQuery::exact(&paths)).unwrap(), 2);
    }

    #[test]
    fn sparse_cursor_streams_a_flat_lock_and_merges_interleaved_shards() {
        let (_tmp, store) = store_with(&[]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<2047)
                 INSERT INTO state(path, desired_oid, desired_shard_id)
                 SELECT printf('file/%04d', i), zeroblob(32), 'gat.lock' FROM n;
                 WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<8191)
                 INSERT INTO state(path, materialized_oid)
                 SELECT printf('old/%04d', i), zeroblob(32) FROM n;",
            )
            .unwrap();
        assert!(sparse_desired(&store.conn).unwrap());
        let mut bounds = store.conn.prepare(LIVE_INTERVAL_SQL).unwrap();
        let span: (String, String) = bounds
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert_eq!(span, ("file/0000".to_owned(), "file/2047".to_owned()));
        assert!(bounds.get_status(rusqlite::StatementStatus::VmStep) < 1000);
        let flat = store.desired_rows(DesiredQuery::all()).unwrap();
        assert_eq!(flat.len(), 2048);

        store
            .conn
            .execute(
                "INSERT INTO state(path, materialized_oid) VALUES ('file/0000.old', zeroblob(32))",
                [],
            )
            .unwrap();
        assert!(bounds.query([]).unwrap().next().unwrap().is_none());
        let mut stmt = store.conn.prepare(DESIRED_SPARSE_SQL).unwrap();
        let first: String = stmt.query_row([], |row| row.get(0)).unwrap();
        assert_eq!(first, "file/0000");
        assert!(stmt.get_status(rusqlite::StatementStatus::VmStep) < 1000);

        assert_eq!(store.desired_rows(DesiredQuery::all()).unwrap(), flat);
        store
            .conn
            .execute_batch(
                "DELETE FROM state WHERE path = 'file/0000.old';
                 UPDATE state SET desired_shard_id = substr(path, -1) WHERE desired_oid IS NOT NULL",
            )
            .unwrap();
        assert!(bounds.query([]).unwrap().next().unwrap().is_none());
        assert_eq!(store.desired_rows(DesiredQuery::all()).unwrap(), flat);
    }

    #[test]
    fn all_span_streams_every_row_in_path_order() {
        let (_tmp, store) = store_with(&["z.bin", "a.bin", "m/n.bin"]);
        let streamed = store
            .with_desired_rows(DesiredQuery::all(), |mut rows| -> Result<Vec<String>> {
                let mut seen = Vec::new();
                while let Some(row) = rows.next()? {
                    seen.push(row.path.to_string());
                }
                Ok(seen)
            })
            .unwrap();
        assert_eq!(streamed, vec!["a.bin", "m/n.bin", "z.bin"]);
        assert_eq!(
            streamed,
            paths(store.desired_rows(DesiredQuery::all()).unwrap())
        );
    }

    fn store_sharded_with(
        paths: &[&str],
        shard_levels: crate::lock::LockShardLevels,
    ) -> (tempfile::TempDir, StateStore) {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let entries: Vec<Entry> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| entry(p, (i % 251).to_le_bytes()[0] + 1))
            .collect();
        store
            .desired_write(|write| write.upsert_entries(&entries, shard_levels))
            .unwrap();
        (tmp, store)
    }

    /// A full shard-grouped traversal must yield every row exactly once,
    /// grouped so that every row in one group shares the same *stored*
    /// `desired_shard_id`, groups themselves in ascending shard-id order,
    /// and rows within a group in `path` order -- the ordering the
    /// same-shape merge in `commands::compare` depends on.
    #[test]
    fn current_shard_groups_partitions_rows_by_their_stored_shard_id() {
        let all: Vec<&str> = vec![
            "data/aaa.bin",
            "data/bbb.bin",
            "data/ccc.bin",
            "other/ddd.bin",
            "other/eee.bin",
            "z.bin",
        ];
        let (_tmp, store) = store_sharded_with(&all, crate::lock::LockShardLevels::new(2).unwrap());

        let groups = store
            .with_current_shard_groups(
                None,
                |mut groups| -> Result<Vec<(crate::lock::LockShardId, Vec<DesiredRow>)>> {
                    let mut out = Vec::new();
                    while let Some((id, entries)) = groups.next_group()? {
                        out.push((id, entries));
                    }
                    Ok(out)
                },
            )
            .unwrap();

        // Groups are in ascending shard-id order.
        let ids: Vec<crate::lock::LockShardId> = groups.iter().map(|(id, _)| *id).collect();
        let mut sorted_ids = ids.clone();
        sorted_ids.sort();
        assert_eq!(ids, sorted_ids);

        // Every row appears exactly once, and lands in the group its
        // stored `desired_shard_id` says it should.
        let mut seen: Vec<String> = Vec::new();
        for (id, entries) in &groups {
            let mut prev: Option<&str> = None;
            for e in entries {
                assert_eq!(
                    LockShardId::for_path(&e.path, LockShardLevels::new(2).unwrap()),
                    *id
                );
                if let Some(prev) = prev {
                    assert!(
                        prev < e.path.as_str(),
                        "rows within a group must be path-ordered"
                    );
                }
                prev = Some(e.path.as_str());
                seen.push(e.path.to_string());
            }
        }
        seen.sort();
        let mut expected: Vec<_> = all.iter().map(std::string::ToString::to_string).collect();
        expected.sort();
        assert_eq!(seen, expected);
    }

    /// A residual [`Selection`] must be applied to every row a
    /// shard-grouped traversal yields, exactly like [`DesiredRows`].
    #[test]
    fn current_shard_groups_applies_the_residual_selection() {
        let all: Vec<&str> = vec!["data/a.bin", "data/b.txt", "other/c.bin"];
        let (_tmp, store) = store_sharded_with(&all, crate::lock::LockShardLevels::new(1).unwrap());
        let selection = selection(None, &["**/*.bin"], &[]);

        let paths: Vec<String> = store
            .with_current_shard_groups(Some(&selection), |mut groups| -> Result<Vec<String>> {
                let mut out = Vec::new();
                while let Some((_, entries)) = groups.next_group()? {
                    out.extend(entries.into_iter().map(|e| e.path.to_string()));
                }
                Ok(out)
            })
            .unwrap();
        let mut paths = paths;
        paths.sort();
        assert_eq!(paths, vec!["data/a.bin", "other/c.bin"]);
    }

    /// The parse-once-per-group cache introduced for this cursor must
    /// never let a malformed `desired_shard_id` slip through: since
    /// `ShardIdDecoder` only reuses the previous row's typed
    /// id when the raw spelling still matches it, a spelling change --
    /// including a change *into* garbage -- always re-parses and fails
    /// immediately, rather than being silently reused from the last
    /// good group or skipped.
    #[test]
    fn current_shard_groups_fails_on_the_first_row_of_a_malformed_shard_group() {
        let all: Vec<&str> = vec!["data/aaa.bin", "data/bbb.bin", "other/ccc.bin"];
        let (_tmp, store) = store_sharded_with(&all, crate::lock::LockShardLevels::new(2).unwrap());
        store
            .conn
            .execute(
                "UPDATE state SET desired_shard_id = 'not-a-shard-id' WHERE path = 'other/ccc.bin'",
                [],
            )
            .unwrap();

        let err = store
            .with_current_shard_groups(None, |mut groups| -> Result<()> {
                while groups.next_group()?.is_some() {}
                Ok(())
            })
            .unwrap_err();
        assert!(
            matches!(err, StateStoreError::InvalidRow { .. }),
            "expected an InvalidRow failure, got {err:?}"
        );
    }
}
