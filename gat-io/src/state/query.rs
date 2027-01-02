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
//! - **Narrow first, filter second.** A plain scope maps exactly to a
//!   point and descendant range. Glob bounds can include extra candidates,
//!   so the cursor applies `Selection::matches` before yielding those rows.
//! - **One implementation, two consumption modes.**
//!   [`StateStore::with_desired_rows`] is the cursor-oriented core;
//!   [`StateStore::desired_rows`] and
//!   [`StateStore::desired_any`] are thin wrappers over it for
//!   callers that need all matching rows or a mere existence answer.

mod checkout;
mod copies;
pub(super) use checkout::RangeScan;
pub use checkout::{CheckoutRow, CheckoutRows};
pub(crate) use copies::CopyQuery;
pub use copies::EarlierCopies;

use std::borrow::Cow;
use std::collections::VecDeque;

#[cfg(any(test, feature = "test-support"))]
use super::test_support;
use super::{
    Connection, DesiredStateWrite, Entry, Result, StateResultExt, StateStore, StateStoreError,
    decode_desired_row, descendant_range, params_from_iter, sql_chunk_size, sql_placeholders,
};
use gat_core::globs::GlobBound;
use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::lock::validated::is_directory_prefix;
use gat_core::lock::{EntryRef, LockEntry, LockShardId};
use gat_core::selection::Selection;

/// Which candidate rows the storage layer should retrieve, before any
/// residual [`Selection`] filtering. This is a *storage* concept: it says
/// how to find candidates cheaply, not what the user asked for.
#[derive(Clone, Debug)]
pub(crate) enum DesiredSpan<'a> {
    /// Every desired row, in `path` order.
    All,
    /// Exactly `scope` plus everything nested under it (`scope/...`),
    /// resolved as an exact point plus a descendant range (see [`descendant_range`]).
    Scope(&'a GatPath),
    /// One coalesced union of disjoint lexical ranges and exact points.
    /// Without either no row can match.
    Union(UnionPlan<'a>),
}

#[derive(Clone, Debug)]
pub enum CandidateBound<'a> {
    Any,
    Scope(&'a GatPath),
    Prefix(Cow<'a, str>),
    Exact(Cow<'a, str>),
}

impl<'a> CandidateBound<'a> {
    pub const fn prefix(prefix: &'a str) -> Self {
        Self::Prefix(Cow::Borrowed(prefix))
    }

    pub const fn exact(path: &'a str) -> Self {
        Self::Exact(Cow::Borrowed(path))
    }
}

/// Points are looked up by primary key in `IN (...)` chunks. Both lists are
/// in path order, and no point lies within a range.
#[derive(Clone, Debug, Default)]
pub(crate) struct UnionPlan<'a> {
    ranges: Vec<LexicalRange>,
    exact: Vec<Cow<'a, str>>,
}

impl<'a> UnionPlan<'a> {
    /// `paths` must be sorted and unique.
    fn points(paths: Vec<&'a str>) -> Self {
        Self {
            ranges: Vec::new(),
            exact: paths.into_iter().map(Cow::Borrowed).collect(),
        }
    }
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
    fn skipped_ancestor(self, path: GatPathRef<'_>) -> Option<GatPath> {
        match self {
            Self::SkipBelow(dir) if is_directory_prefix(dir.as_str(), path.as_str()) => Some(dir),
            _ => None,
        }
    }

    /// Walk in storage order, skipping consecutive descendants of each
    /// requested directory. A later shard may visit that directory again.
    pub fn over_paths<'a, E>(
        paths: impl Iterator<Item = GatPathRef<'a>>,
        mut visit: impl FnMut(GatPathRef<'a>) -> std::result::Result<Self, E>,
    ) -> std::result::Result<(), E> {
        let mut paths = paths.peekable();
        while let Some(path) = paths.next() {
            if let Some(directory) = visit(path)?.skipped_ancestor(path) {
                while paths
                    .next_if(|path| is_directory_prefix(directory.as_str(), path.as_str()))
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
            span: DesiredSpan::Union(UnionPlan::points(super::sorted_unique_paths(paths))),
            residual: None,
        }
    }

    /// Strict parents of `path`, borrowing each prefix from the same key.
    pub(super) fn ancestors(path: &'a GatPath) -> Self {
        let mut parents: Vec<_> = path.ancestors().skip(1).map(GatPathRef::as_str).collect();
        // Each parent is a shorter prefix, so reversing gives unique keys in path order.
        parents.reverse();
        Self {
            span: DesiredSpan::Union(UnionPlan::points(parents)),
            residual: None,
        }
    }

    pub fn from_candidate_bounds(bounds: impl IntoIterator<Item = CandidateBound<'a>>) -> Self {
        Self {
            span: span_from_bounds(bounds),
            residual: None,
        }
    }

    /// A plain scope is an exact point and descendant range. Only globs
    /// require residual matching against candidates from the query.
    #[must_use]
    pub fn for_selection(selection: &'a Selection) -> Self {
        if selection.has_globs() {
            query_for_selection(selection).with_residual(selection)
        } else {
            Self::in_scope(selection.scope_path())
        }
    }

    /// Only a narrower scan can save work over reading the whole lock.
    /// Leave matching to the caller so it can bound the number of candidates
    /// examined, including any that the selection will reject.
    pub(super) fn narrow_candidates(selection: &'a Selection) -> Option<Self> {
        let query = query_for_selection(selection);
        (!matches!(query.span, DesiredSpan::All)).then_some(query)
    }

    /// Apply `selection` as the semantic authority over every candidate
    /// row this query retrieves.
    #[must_use]
    pub const fn with_residual(mut self, selection: &'a Selection) -> Self {
        self.residual = Some(selection);
        self
    }
}

/// What can hold a selected path: its include patterns, or the whole scope
/// if there are none or one can match anywhere in it.
pub(super) fn include_bounds(selection: &Selection) -> Vec<CandidateBound<'_>> {
    let scope = selection.scope_path();
    let qualify = move |path| match scope {
        Some(scope) => Cow::Owned(join_scope(scope.as_str(), path)),
        None => Cow::Borrowed(path),
    };
    selection
        .include_globs()
        .iter()
        .map(|include| match include.bound() {
            GlobBound::Any => None,
            GlobBound::Exact(path) => Some(CandidateBound::Exact(qualify(path))),
            GlobBound::Prefix(prefix) => Some(CandidateBound::Prefix(qualify(prefix))),
        })
        .collect::<Option<Vec<_>>>()
        .filter(|bounds| !bounds.is_empty())
        .unwrap_or_else(|| vec![scope.map_or(CandidateBound::Any, CandidateBound::Scope)])
}

fn query_for_selection(selection: &Selection) -> DesiredQuery<'_> {
    if selection.include_globs().is_empty() {
        return DesiredQuery::in_scope(selection.scope_path());
    }
    let bounds = include_bounds(selection);
    // One statement reads a whole scope. Only patterns need a union.
    if let [CandidateBound::Any | CandidateBound::Scope(_)] = bounds.as_slice() {
        return DesiredQuery::in_scope(selection.scope_path());
    }
    DesiredQuery::from_candidate_bounds(bounds)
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
            return sparse_in_range(conn, "", None);
        };
        if !conn
            .prepare_cached("SELECT 1 FROM state WHERE desired_shard_id IS NULL LIMIT 1")?
            .exists([])?
        {
            return Ok(false);
        }
        // A point lookup never justifies reading the entire live set.
        let ranges = match query_for_selection(selection).span {
            DesiredSpan::Union(plan) => plan.ranges,
            span => span.into_ranges(),
        };
        for range in self.included(ranges) {
            if sparse_in_range(conn, &range.lower, range.upper.as_deref())? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Subtract only whole subtrees. Keeping exact directory names and
    /// adjacent punctuation in the ranges preserves binary path order.
    fn included(&self, ranges: Vec<LexicalRange>) -> Vec<LexicalRange> {
        if self.0.is_empty() {
            return ranges;
        }
        let mut included = Vec::new();
        let mut excluded = self.0.iter().peekable();
        'range: for mut range in ranges {
            while let Some((start, end)) = excluded.peek().copied() {
                if range.upper.as_ref().is_some_and(|upper| start >= upper) {
                    break;
                }
                if range.lower < *start {
                    included.push(LexicalRange {
                        lower: std::mem::replace(&mut range.lower, end.clone()),
                        upper: Some(start.clone()),
                    });
                } else if range.lower < *end {
                    range.lower.clone_from(end);
                }
                if range
                    .upper
                    .as_ref()
                    .is_some_and(|upper| &range.lower >= upper)
                {
                    continue 'range;
                }
                excluded.next();
            }
            included.push(range);
        }
        included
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
                let (lower, upper) = descendant_range(scope.as_str());
                exact.push(Cow::Borrowed(scope.as_str()));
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
            CandidateBound::Exact(path) => exact.push(path),
        }
    }

    coalesce_ranges(&mut ranges);
    exact.sort_unstable();
    exact.dedup();
    retain_uncovered_exacts(&mut exact, &ranges);
    DesiredSpan::Union(UnionPlan { ranges, exact })
}

impl<'a> DesiredSpan<'a> {
    fn into_plan(self) -> UnionPlan<'a> {
        match self {
            Self::Union(plan) => plan,
            span => UnionPlan {
                ranges: span.into_ranges(),
                exact: Vec::new(),
            },
        }
    }

    /// Disjoint path intervals for a walk that can seek past subtrees.
    /// Appending NUL gives the immediate successor of a key in binary
    /// order, which bounds a single key exclusively.
    fn into_ranges(self) -> Vec<LexicalRange> {
        let exact = |path: &str| LexicalRange {
            lower: path.to_owned(),
            upper: Some(format!("{path}\0")),
        };
        match self {
            Self::All => vec![LexicalRange {
                lower: String::new(),
                upper: None,
            }],
            Self::Scope(path) => {
                let (lower, upper) = descendant_range(path.as_str());
                vec![
                    exact(path.as_str()),
                    LexicalRange {
                        lower,
                        upper: Some(upper),
                    },
                ]
            }
            Self::Union(UnionPlan {
                mut ranges,
                exact: paths,
            }) => {
                ranges.extend(paths.iter().map(|path| exact(path)));
                ranges.sort_unstable_by(|a, b| a.lower.cmp(&b.lower));
                ranges
            }
        }
    }
}

impl LexicalRange {
    /// Appending NUL gives the immediate successor in binary order.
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
fn retain_uncovered_exacts(exact: &mut Vec<Cow<'_, str>>, ranges: &[LexicalRange]) {
    let mut range_idx = 0;
    exact.retain(|path| {
        while ranges
            .get(range_idx)
            .and_then(|range| range.upper.as_ref())
            .is_some_and(|upper| path.as_ref() >= upper.as_str())
        {
            range_idx += 1;
        }
        ranges
            .get(range_idx)
            .is_none_or(|range| path.as_ref() < range.lower.as_str())
    });
}

// Only spelling reconciliation needs to choose which set of names to hold.
// Prefer indexing the live side when a large removal left very few owners.
fn sparse_in_range(conn: &Connection, lower: &str, upper: Option<&str>) -> Result<bool> {
    let mut probe = conn.prepare_cached(
        "SELECT CASE WHEN NOT EXISTS(
            SELECT 1 FROM state WHERE desired_shard_id IS NULL
            AND path >= ?1 AND path < ifnull(?2, (SELECT max(path) FROM state) || char(0))
            LIMIT 1 OFFSET ?3
         ) THEN 0 WHEN NOT EXISTS(
            SELECT 1 FROM state WHERE desired_oid IS NOT NULL LIMIT 1 OFFSET ?4
         ) THEN 1 END",
    )?;
    let mut live = 256_i64;
    loop {
        let retired = live.saturating_mul(4);
        let decision: Option<bool> = probe
            .query_row((lower, upper, retired - 1, live), |row| row.get(0))
            .state_context("checking desired path density")?;
        if let Some(sparse) = decision {
            return Ok(sparse);
        }
        live = live.saturating_mul(2);
    }
}

/// Decoded rows a paged range scan holds. It binds only its bounds, so the
/// bind budget of a statement says nothing about this size.
pub(super) const PAGE_ROWS: usize = 512;

// The path index covers names, but retrieving an OID from it also
// requires one primary-key lookup per row. Read the table directly if
// skipping retirements would save at most one page of decoded rows.
// Both statements apply the same filter, even if the snapshot changes.
pub(super) fn prefer_primary(conn: &Connection) -> Result<bool> {
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_sql_statement_prepared();
    at_most_retired(conn, PAGE_ROWS)
}

/// The partial shard index puts retirements together, including in flat repositories.
pub(super) fn at_most_retired(conn: &Connection, limit: usize) -> Result<bool> {
    let mut probe = conn
        .prepare_cached("SELECT 1 FROM state WHERE desired_shard_id IS NULL LIMIT 1 OFFSET ?1")?;
    Ok(!probe.exists([i64::try_from(limit).unwrap_or(i64::MAX)])?)
}

/// Probe the live path index only as far as the caller's change set warrants.
pub(super) fn at_most_desired(conn: &Connection, limit: usize) -> Result<bool> {
    let mut probe =
        conn.prepare_cached("SELECT 1 FROM state WHERE desired_oid IS NOT NULL LIMIT 1 OFFSET ?1")?;
    Ok(!probe.exists([i64::try_from(limit).unwrap_or(i64::MAX)])?)
}

// The partial shard index leaves out the flat shard. The shard ID is a
// parameter, so only this explicit term lets SQLite use that index.
macro_rules! in_nested_shard {
    () => {
        "desired_shard_id = ?1 AND desired_shard_id <> 'gat.lock'"
    };
}
/// Matches the rows of the nested shard bound to `?1`, and never a row of
/// the flat shard.
pub(super) const IN_NESTED_SHARD: &str = in_nested_shard!();
const NESTED_SHARD_SQL: &str = concat!(
    "SELECT path, desired_oid FROM state WHERE ",
    in_nested_shard!(),
    " ORDER BY path"
);
const DESIRED_ALL_SQL: &str =
    "SELECT path, desired_oid FROM state WHERE desired_oid IS NOT NULL ORDER BY path";
const PRIMARY_ALL_SQL: &str =
    "SELECT path, desired_oid FROM state NOT INDEXED WHERE desired_oid IS NOT NULL ORDER BY path";
pub(super) const DESIRED_PATHS_FROM: &str =
    "SELECT path FROM state WHERE desired_oid IS NOT NULL AND path >= ?1 ORDER BY path";

const DESIRED_RANGE: (&str, &str) =
    ordered_range_sql!("state", "path, desired_oid", "desired_oid IS NOT NULL");
const PRIMARY_RANGE: (&str, &str) = ordered_range_sql!(
    "state NOT INDEXED",
    "path, desired_oid",
    "desired_oid IS NOT NULL"
);

// The exact path and descendant range are disjoint. Two ordered seeks
// let SQLite return the first match without sorting the whole subtree.
macro_rules! scope_rows {
    ($access:literal) => {
        concat!(
            "SELECT path, desired_oid FROM state WHERE path = ?3 AND desired_oid IS NOT NULL
             UNION ALL SELECT path, desired_oid FROM state ",
            $access,
            " WHERE desired_oid IS NOT NULL AND path >= ?1 AND path < ?2 ORDER BY path"
        )
    };
}
const DESIRED_SCOPE_SQL: &str = scope_rows!("");
const PRIMARY_SCOPE_SQL: &str = scope_rows!("NOT INDEXED");
const DESIRED_SCOPE_COUNT: &str =
    "SELECT EXISTS(SELECT 1 FROM state WHERE path = ?3 AND desired_oid IS NOT NULL)
          + (SELECT COUNT(*) FROM state WHERE desired_oid IS NOT NULL AND path >= ?1 AND path < ?2)";

/// One chunk of a [`UnionPlan`]'s exact points: `path IN (...)`, ordered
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

/// A path-ordered, selection-filtered cursor from
/// [`StateStore::with_desired_rows`]. A single range lends each row directly
/// from its statement. Exact and union queries keep at most one page of
/// selected entries per input stream.
pub struct DesiredRows<'a> {
    source: RowSource<'a>,
    residual: Option<&'a Selection>,
}

enum RowSource<'a> {
    /// A single prepared statement's live result set (`All`/`Scope`).
    Range(rusqlite::Rows<'a>),
    /// Ranges and points merged across bounded statements.
    Union(Box<UnionCursor<'a>>),
}

impl<'a> RowSource<'a> {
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

/// A sorted, deduplicated list of paths, read in bounded chunks. SQLite
/// limits how many can be bound at once, and rows borrow the statement that
/// produced them, so each chunk is buffered before preparing the next one.
struct ExactCursor<'a> {
    conn: &'a Connection,
    paths: Vec<Cow<'a, str>>,
    next: usize,
    buffer: std::vec::IntoIter<Entry>,
}

impl<'a> ExactCursor<'a> {
    fn new(conn: &'a Connection, paths: Vec<Cow<'a, str>>) -> Self {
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
    fn fill(&mut self, residual: Option<&Selection>) -> Result<()> {
        let end = (self.next + sql_chunk_size(1)).min(self.paths.len());
        let chunk = &self.paths[self.next..end];
        let sql = exact_chunk_sql(chunk.len());
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_sql_statement_prepared();
        let mut stmt = self
            .conn
            .prepare_cached(&sql)
            .state_context("preparing desired-state exact cursor")?;
        let mut rows = stmt
            .query(params_from_iter(chunk.iter().map(AsRef::as_ref)))
            .state_context("querying desired-state exact rows")?;
        let mut page = Vec::new();
        while let Some(entry) = next_candidate(&mut rows)? {
            if selected(entry, residual) {
                page.push(entry.into());
            }
        }
        self.buffer = page.into_iter();
        self.next = end;
        Ok(())
    }
}

/// Validate every candidate while its row is live, including rejected
/// paths. Count storage reads here, independent of cursor buffering.
fn next_candidate<'a>(rows: &'a mut rusqlite::Rows<'_>) -> Result<Option<EntryRef<'a>>> {
    let Some(row) = rows.next().state_context("reading desired-state row")? else {
        return Ok(None);
    };
    #[cfg(any(test, feature = "test-support"))]
    test_support::record_candidate_row_visited();
    decode_desired_row(row).map(Some)
}

fn selected(entry: EntryRef<'_>, residual: Option<&Selection>) -> bool {
    residual.is_none_or(|s| s.matches_str(entry.path.as_str()))
}

/// Merge disjoint ranges and exact results in path order, reading only
/// the stream whose lower bound could produce the next row.
struct UnionCursor<'a> {
    ranges: RangePages<'a>,
    exact: ExactCursor<'a>,
}

struct RangePages<'a> {
    conn: &'a Connection,
    scan: RangeScan<'a>,
    /// Chosen before the first page.
    sql: Option<(&'static str, &'static str)>,
    buffer: std::vec::IntoIter<Entry>,
}

impl RangePages<'_> {
    fn lower_bound(&self) -> Option<&str> {
        self.buffer
            .as_slice()
            .first()
            .map(|row| row.path.as_str())
            .or_else(|| self.scan.lower_bound())
    }

    fn fill(&mut self) -> Result<()> {
        let sql = match self.sql {
            Some(sql) => sql,
            None => *self.sql.insert(if prefer_primary(self.conn)? {
                PRIMARY_RANGE
            } else {
                DESIRED_RANGE
            }),
        };
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_sql_statement_prepared();
        self.buffer = self
            .scan
            .read_page(self.conn, sql, |row| Ok(decode_desired_row(row)?.into()))?;
        Ok(())
    }
}

impl<'a> UnionCursor<'a> {
    fn open(conn: &'a Connection, plan: UnionPlan<'a>, residual: Option<&'a Selection>) -> Self {
        Self {
            ranges: RangePages {
                conn,
                scan: RangeScan::new(plan.ranges, residual),
                sql: None,
                buffer: Vec::new().into_iter(),
            },
            exact: ExactCursor::new(conn, plan.exact),
        }
    }

    fn next_row(&mut self, residual: Option<&Selection>) -> Result<Option<Entry>> {
        loop {
            // Recompare after every fetch: a missing key or empty range
            // can change which stream has the earlier lower bound.
            let exact = self.exact.lower_bound();
            if self
                .ranges
                .lower_bound()
                .is_some_and(|range| exact.is_none_or(|key| range <= key))
            {
                if let Some(row) = self.ranges.buffer.next() {
                    return Ok(Some(row));
                }
                self.ranges.fill()?;
            } else if exact.is_some() {
                if let Some(row) = self.exact.buffer.next() {
                    return Ok(Some(row));
                }
                self.exact.fill(residual)?;
            } else {
                return Ok(None);
            }
        }
    }
}

impl DesiredRows<'_> {
    /// Decode and return the next selected desired row in `path` order, or
    /// `None` once the cursor is exhausted. Rows the residual
    /// [`Selection`] rejects are skipped here rather than being handed to
    /// the caller, so storage narrowing can safely return a superset.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Entry>> {
        self.map_next(|entry: LockEntry<'_>| entry.into_owned())
    }

    /// Visit each selected entry, propagating only read errors.
    pub fn for_each(self, mut visit: impl FnMut(LockEntry<'_>)) -> Result<()> {
        self.try_for_each(|row| {
            visit(row);
            Ok(())
        })
    }

    /// Visit each selected entry in order. A streaming statement lends
    /// its current row. A buffered page can transfer ownership directly.
    pub fn try_for_each<E>(
        mut self,
        mut visit: impl FnMut(LockEntry<'_>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError>,
    {
        while let Some(result) = self.map_next(&mut visit)? {
            result?;
        }
        Ok(())
    }

    /// Consume one selected row while a streaming path can still be borrowed.
    pub(super) fn map_next<T>(
        &mut self,
        map: impl FnOnce(LockEntry<'_>) -> T,
    ) -> Result<Option<T>> {
        let entry = match &mut self.source {
            RowSource::Range(rows) => {
                while let Some(row) = next_candidate(rows)? {
                    if selected(row, self.residual) {
                        return Ok(Some(map(LockEntry::Borrowed(row))));
                    }
                }
                return Ok(None);
            }
            RowSource::Union(cursor) => cursor.next_row(self.residual)?,
        };
        Ok(entry.map(|row| map(LockEntry::Owned(row))))
    }
}

/// Run `f` against a `path`-ordered, residual-filtered cursor over the
/// rows `query` describes, against any connection (a plain store
/// connection or an open desired-state transaction).
pub(super) fn with_desired_rows_on<T, E>(
    conn: &Connection,
    query: DesiredQuery<'_>,
    f: impl FnOnce(DesiredRows<'_>) -> std::result::Result<T, E>,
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
    let prepare_scope = || {
        prepare(if prefer_primary(conn)? {
            PRIMARY_SCOPE_SQL
        } else {
            DESIRED_SCOPE_SQL
        })
    };
    let mut statement;
    let source = match query.span {
        // Only the pager can seek past an excluded subtree.
        span if let Some(selection) = query.residual
            && selection.excluded_subtrees().next().is_some() =>
        {
            RowSource::Union(Box::new(UnionCursor::open(
                conn,
                span.into_plan(),
                query.residual,
            )))
        }
        DesiredSpan::Union(ref plan)
            if let [range] = plan.ranges.as_slice()
                && let Some(upper) = range.upper.as_deref()
                && plan.exact.is_empty() =>
        {
            statement = prepare_scope()?;
            RowSource::range(&mut statement, (&range.lower, upper, None::<&str>))?
        }
        DesiredSpan::Union(plan) => {
            RowSource::Union(Box::new(UnionCursor::open(conn, plan, query.residual)))
        }
        DesiredSpan::All => {
            statement = prepare(if prefer_primary(conn)? {
                PRIMARY_ALL_SQL
            } else {
                DESIRED_ALL_SQL
            })?;
            RowSource::range(&mut statement, [])?
        }
        DesiredSpan::Scope(scope) => {
            let (lower, upper) = descendant_range(scope.as_str());
            statement = prepare_scope()?;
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
            entries.push(row);
        }
        Ok(entries)
    })
}

/// Lend the rows of one shard in path order. The flat shard covers the
/// entire desired state.
pub(super) fn visit_shard_rows(
    conn: &Connection,
    id: LockShardId,
    visit: impl FnMut(LockEntry<'_>),
) -> Result<()> {
    if id.is_flat() {
        return with_desired_rows_on(conn, DesiredQuery::all(), |rows| rows.for_each(visit));
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        test_support::record_desired_shard_call();
        test_support::record_sql_statement_prepared();
    }
    let mut stmt = conn
        .prepare_cached(NESTED_SHARD_SQL)
        .state_context("preparing desired shard query")?;
    let id = id.canonical();
    DesiredRows {
        source: RowSource::range(&mut stmt, [id.as_str()])?,
        residual: None,
    }
    .for_each(visit)
}

impl StateStore {
    /// Walk desired paths in lexical order, seeking past skipped subtrees.
    /// Reuse a pinned snapshot or open one read transaction for the whole walk.
    /// The callback must not write through this store or open another transaction.
    /// Callback failures stop the walk and release only a snapshot it opened.
    pub fn walk_desired_paths<E>(
        &self,
        mut visit: impl FnMut(GatPathRef<'_>) -> std::result::Result<DesiredWalk, E>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError>,
    {
        let snapshot = self.read_snapshot()?;
        {
            let mut statement = self
                .conn
                .prepare_cached(DESIRED_PATHS_FROM)
                .state_context("preparing desired-path walk")?;
            let mut lower = String::new();
            'seek: loop {
                let mut rows = statement
                    .query([lower.as_str()])
                    .state_context("seeking in desired-path walk")?;
                while let Some(row) = rows.next().state_context("reading desired path")? {
                    #[cfg(any(test, feature = "test-support"))]
                    test_support::record_walked_path();
                    let raw = super::text_column(row, 0).state_context("reading desired path")?;
                    let path = super::decode_path_ref(raw, "desired-state row")?;
                    if let Some(directory) = visit(path)?.skipped_ancestor(path) {
                        lower = descendant_range(directory.as_str()).1;
                        continue 'seek;
                    }
                }
                break;
            }
        }
        if let Some(snapshot) = snapshot {
            snapshot
                .commit()
                .state_context("closing desired-path walk snapshot")?;
        }
        Ok(())
    }

    /// The cursor-oriented core of desired-state reads: run `f` against a
    /// `path`-ordered, residual-filtered cursor over exactly the rows
    /// `query` describes. Full traversals stream; nothing here builds a
    /// whole-repo `Vec<Entry>`/[`gat_core::lock::Lock`] on the caller's behalf.
    ///
    /// The caller holds the repository lock or has pinned a snapshot: a query
    /// can take several statements, which only then read one generation.
    pub fn with_desired_rows<T, E>(
        &self,
        query: DesiredQuery<'_>,
        f: impl FnOnce(DesiredRows<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        with_desired_rows_on(&self.conn, query, f)
    }

    /// Lend the rows of one shard from the refreshed catalog in path order.
    /// The flat shard covers the entire desired state.
    pub fn visit_desired_shard(
        &self,
        id: LockShardId,
        visit: impl FnMut(LockEntry<'_>),
    ) -> Result<()> {
        visit_shard_rows(&self.conn, id, visit)
    }

    /// The collecting wrapper over [`Self::with_desired_rows`], for
    /// callers that genuinely need a concrete, bounded set (a mutation's
    /// touched-path accounting, a preflight check, a test).
    pub fn desired_rows(&self, query: DesiredQuery<'_>) -> Result<Vec<Entry>> {
        desired_rows_on(&self.conn, query)
    }

    /// Whether any desired row matches `query`, stopping at the first one.
    pub fn desired_any(&self, query: DesiredQuery<'_>) -> Result<bool> {
        self.with_desired_rows(query, |mut rows| Ok(rows.map_next(|_| ())?.is_some()))
    }

    /// A complete subtree can be read directly. For a large range, allow up
    /// to one page of extra OIDs' worth of data, including the path bytes.
    /// With the active path index both probes are bounded.
    pub(super) fn prefers_lock_for_subtree(&self, scope: &GatPath) -> Result<bool> {
        const PAGE: i64 = PAGE_ROWS as i64;
        const HEX_BYTES: i64 = 64;
        let (lower, upper) = descendant_range(scope.as_str());
        // Estimate the range from the primary key. Probing the partial
        // index can add one table lookup per key. Retired paths can
        // inflate this estimate, but never the byte budget below.
        let large = self
            .conn
            .prepare_cached("SELECT 1 FROM state WHERE path >= ?1 AND path < ?2 LIMIT 1 OFFSET ?3")?
            .exists((&lower, &upper, 2 * PAGE))?;
        let allowance = if large { PAGE } else { 0 };
        let outside: i64 = self
            .conn
            .prepare_cached(
                "SELECT coalesce(sum(?4 + length(CAST(path AS BLOB))), 0) FROM (
                     SELECT path FROM state WHERE desired_oid IS NOT NULL AND path < ?1
                     UNION ALL
                     SELECT path FROM state WHERE desired_oid IS NOT NULL AND path >= ?2
                     LIMIT ?3
                 )",
            )?
            .query_row((lower, upper, allowance + 1, HEX_BYTES), |row| row.get(0))
            .state_context("checking desired path bounds")?;
        Ok(outside <= allowance * HEX_BYTES)
    }

    /// The number of desired rows, without decoding any.
    pub(crate) fn desired_total(&self) -> Result<u64> {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_sql_statement_prepared();
        self.conn
            .prepare_cached("SELECT count(*) FROM state WHERE desired_oid IS NOT NULL")?
            .query_row([], read_count)
            .state_context("counting desired-state rows")
    }

    /// The number of desired rows at or below `scope`, without decoding any.
    pub fn desired_count(&self, scope: &GatPath) -> Result<u64> {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_sql_statement_prepared();
        let (lower, upper) = descendant_range(scope.as_str());
        self.conn
            .prepare_cached(DESIRED_SCOPE_COUNT)?
            .query_row((lower, upper, scope.as_str()), read_count)
            .state_context("counting desired-state rows")
    }
}

fn read_count(row: &rusqlite::Row<'_>) -> rusqlite::Result<u64> {
    let count = row.get::<_, i64>(0)?;
    u64::try_from(count).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, count))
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
        f: impl FnOnce(DesiredRows<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        with_desired_rows_on(&self.tx, query, f)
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
        after.candidate_rows - before.candidate_rows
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
        for from_store in [false, true] {
            let mut visited = Vec::new();
            let mut visit = |path: GatPathRef<'_>| -> Result<DesiredWalk> {
                assert!(visited.len() < paths.len(), "cursor went backwards");
                visited.push(path.as_str().to_owned());
                Ok(DesiredWalk::SkipBelow(gp(match path.as_str() {
                    "a" => "a",
                    "a.txt" => "c",
                    _ => "0",
                })))
            };
            if from_store {
                store.walk_desired_paths(&mut visit).unwrap();
            } else {
                let paths = paths
                    .into_iter()
                    .map(|s| GatPathRef::parse_canonical(s).unwrap());
                DesiredWalk::over_paths(paths, &mut visit).unwrap();
            }
            assert_eq!(visited, paths);
        }
    }

    #[test]
    fn walk_reuses_and_preserves_a_pinned_snapshot_across_seeks() {
        let (tmp, reader) = store_with(&["a/one", "a/two", "z"]);
        reader.pin_snapshot().unwrap();
        let mut writer = StateStore::open(&Repo::at(tmp.path().to_path_buf())).unwrap();
        writer
            .upsert_desired_for_test(&[entry("b", 4)], LockShardLevels::FLAT)
            .unwrap();

        assert_eq!(walk_skipping(&reader, &["a"]), ["a/one", "z"]);
        reader.release_snapshot().unwrap();
        assert_eq!(walk_skipping(&reader, &["a"]), ["a/one", "b", "z"]);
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
            INSERT INTO state(path, target_oid, desired_shard_id) SELECT printf('data/%05d', i), zeroblob(32), 'gat.lock' FROM n;
            WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
            INSERT INTO state(path, stored_oid) SELECT printf('old/%05d', i), zeroblob(32) FROM n;").unwrap();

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
            after.candidate_rows - before.candidate_rows < 100,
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
                .any(|line| line.contains("SEARCH") && line.contains("state_desired_path")),
            "{plan:?}"
        );
    }

    #[test]
    fn sparse_shards_seek_in_path_order_across_ranges_and_skips() {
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
                "INSERT INTO state(path, stored_oid) VALUES ('cat/gone', zeroblob(32));
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<2048)
             INSERT INTO state(path, target_oid, desired_shard_id)
             SELECT printf('data/%05d', i), zeroblob(32), printf('%02x', i % 256) FROM n;
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<39999)
             INSERT INTO state(path, stored_oid)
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
        let steps = status(DESIRED_RANGE.1, VmStep);
        assert!(steps < 40_000, "{steps} steps paging through retired paths");
        assert_eq!(status(DESIRED_RANGE.1, Sort), 0);
        assert_eq!(
            walk_skipping(&store, &["cat", "data"]),
            ["aaa", "cat/first", "data/00000", "gap", "omit", "zzz/tail"]
        );
        assert_eq!(status(DESIRED_PATHS_FROM, Sort), 0);
        assert_eq!(walk_skipping(&store, &[]).len(), 2056);
        assert_eq!(status(DESIRED_PATHS_FROM, Sort), 0);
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
             INSERT INTO state(path, target_oid, desired_shard_id)
             SELECT printf('data/%05d', i), zeroblob(32), 'gat.lock' FROM n;",
            )
            .unwrap();
        // A retirement outside the scope must not impose a shard merge
        // on all 10,000 rows or a linear probe before returning the first.
        store
            .conn
            .execute(
                "INSERT INTO state(path, stored_oid) VALUES ('outside', zeroblob(32))",
                [],
            )
            .unwrap();
        let mut stmt = store.conn.prepare(DESIRED_SCOPE_SQL).unwrap();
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
            let mut rows = if sql == DESIRED_RANGE.1 {
                stmt.query(("data/", "data0"))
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
             INSERT INTO state(path, stored_oid)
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
            assert_eq!(store.desired_count(&scope).unwrap(), expected.len() as u64);
            for sql in [DESIRED_SCOPE_SQL, DESIRED_RANGE.1, DESIRED_SCOPE_COUNT] {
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
    fn a_direct_subtree_listing_bounds_extra_work_on_both_sides() {
        let scope = gp("data");
        let (_tmp, mut store) = store_with(&["data/one"]);
        assert!(store.prefers_lock_for_subtree(&scope).unwrap());
        store
            .upsert_desired_for_test(
                &[entry("data.txt", 1), entry("z.txt", 2)],
                LockShardLevels::FLAT,
            )
            .unwrap();
        assert!(!store.prefers_lock_for_subtree(&scope).unwrap());
        let rows: Vec<_> = (0..2 * PAGE_ROWS)
            .map(|n| entry(&format!("data/{n:04}"), 3))
            .collect();
        store
            .upsert_desired_for_test(&rows, LockShardLevels::FLAT)
            .unwrap();
        assert!(store.prefers_lock_for_subtree(&scope).unwrap());
        assert!(!store.prefers_lock_for_subtree(&gp("data/one")).unwrap());
        assert!(!store.prefers_lock_for_subtree(&gp("absent")).unwrap());

        for prefix in ["a", "z"] {
            let long = format!("{prefix}/{}", "é".repeat(10_000));
            store
                .upsert_desired_for_test(&[entry(&long, 4)], LockShardLevels::FLAT)
                .unwrap();
            assert_eq!(
                store.prefers_lock_for_subtree(&scope).unwrap(),
                prefix == "a"
            );
        }
    }

    #[test]
    fn a_dense_scope_counts_only_active_paths() {
        let (_tmp, store) = store_with(&["outside"]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<4095)
             INSERT INTO state(path, target_oid, desired_shard_id)
             SELECT printf('data/%05d', i), zeroblob(32), 'gat.lock' FROM n;
             INSERT INTO state(path, stored_oid) VALUES ('data/00000.old', zeroblob(32));",
            )
            .unwrap();
        let selection = gp("data");
        for retired in [1, 1024] {
            if retired > 1 {
                store
                    .conn
                    .execute_batch(
                        "UPDATE state SET stored_oid=desired_oid, target_oid=NULL,
                     desired_shard_id=NULL WHERE path >= 'data/00001' AND path < 'data/01024';",
                    )
                    .unwrap();
            }
            assert_eq!(store.desired_count(&selection).unwrap(), 4097 - retired);
        }
    }

    #[test]
    fn a_scope_inside_a_retired_gap_in_a_flat_lock_only_needs_index_seeks() {
        let (_tmp, store) = store_with(&["before", "end"]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
             INSERT INTO state(path, stored_oid)
             SELECT printf('data/%05d', i), zeroblob(32) FROM n;
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<9999)
             INSERT INTO state(path, target_oid, desired_shard_id)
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
        assert_eq!(store.desired_count(&scope).unwrap(), 0);
        // Even a large range of retirements cannot make a full read
        // attractive when there are many unrelated active rows.
        assert!(!store.prefers_lock_for_subtree(&scope).unwrap());
        for sql in [DESIRED_SCOPE_SQL, DESIRED_SCOPE_COUNT] {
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
                 INSERT INTO state(path, stored_oid)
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
            assert_eq!(
                paths(store.desired_rows(DesiredQuery::scope(&scope)).unwrap()),
                ["data", "data/a", "data/c", "data/z"]
            );
            assert_eq!(store.desired_count(&scope).unwrap(), 4);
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
            for sql in [DESIRED_SCOPE_SQL, DESIRED_SCOPE_COUNT, DESIRED_RANGE.1] {
                let steps = scoped_query_steps(&store, sql);
                assert!(steps < 1000, "{steps} steps, sharded={sharded}, sql={sql}");
            }
        }
    }

    #[test]
    fn dirty_pages_seek_past_the_exact_key_and_skipped_siblings() {
        let (_tmp, mut store) = store_with(&["a", "data.bin", "data/a", "data/b", "data0", "z"]);
        store.upsert_many(&[entry("data", 1)]).unwrap();
        let selected = selection(Some("data"), &[], &[]);
        let mut paths = Vec::new();
        let mut rows = store.dirty_checkout_rows(&selected).unwrap();
        for _ in 0..3 {
            rows.read(std::num::NonZeroUsize::MIN, |row| {
                paths.push(row.path().clone());
            })
            .unwrap();
        }
        assert_eq!(paths, ["data", "data/a", "data/b"].map(gp));
    }

    #[test]
    fn a_malformed_dirty_id_names_its_path() {
        let (tmp, mut store) = store_with(&["bad.bin"]);
        store.upsert_many(&[entry("bad.bin", 2)]).unwrap();
        let db_path = Repo::at(tmp.path().to_path_buf()).materialized_db_path();
        test_support::replace_raw_materialized_oid(&db_path, "bad.bin", &[0; 31]);
        assert!(matches!(
            store.dirty_rows(&Selection::root()),
            Err(StateStoreError::InvalidRow { detail }) if detail.contains("bad.bin")
        ));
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
            let mut rows = store.dirty_checkout_rows(&selected).unwrap();
            for read in [2, 4, 4] {
                rows.read(std::num::NonZeroUsize::new(2).unwrap(), |row| {
                    dirty.push(row.path().clone());
                })
                .unwrap();
                assert_eq!(dirty.len(), read);
            }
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

    #[test]
    fn ancestor_query_visits_only_strict_parents_in_path_order() {
        let (_tmp, store) = store_with(&["a", "a.b", "a/b", "a/b/c", "a/b/c/d", "a/bb"]);
        let visited = candidate_rows_visited_delta(|| {
            let target = gp("a/b/c");
            let query = DesiredQuery::ancestors(&target);
            assert_eq!(paths(store.desired_rows(query).unwrap()), ["a", "a/b"]);
            assert!(
                !store
                    .desired_any(DesiredQuery::ancestors(&gp("a")))
                    .unwrap()
            );
        });
        assert_eq!(visited, 2);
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
        keys.extend((0..=PAGE_ROWS).map(|i| format!("{last}/{i:04}")));
        let refs: Vec<_> = keys.iter().map(String::as_str).collect();
        let (_tmp, store) = store_with(&refs);
        for retired in [false, true] {
            if retired {
                store
                    .conn
                    .execute(
                        "INSERT INTO state(path, stored_oid) VALUES ('old', zeroblob(32))",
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
        let data = gp("data");
        let span = span_from_bounds([
            CandidateBound::Scope(&data),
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
    fn union_range_resumes_after_a_fully_rejected_page_without_owning_it() {
        use gat_core::lock::test_probes::owned_entries;

        let mut names: Vec<_> = (0..PAGE_ROWS).map(|i| format!("dir/{i:04}.txt")).collect();
        names.extend(["dir/last.bin".to_owned(), "other.txt".to_owned()]);
        let refs: Vec<_> = names.iter().map(String::as_str).collect();
        let (_tmp, store) = store_with(&refs);
        let filter = selection(None, &["**/*.bin"], &[]);
        let query = DesiredQuery::from_candidate_bounds([
            CandidateBound::prefix("dir/"),
            CandidateBound::exact("other.txt"),
        ])
        .with_residual(&filter);
        let before = owned_entries();
        assert_eq!(paths(store.desired_rows(query).unwrap()), ["dir/last.bin"]);
        assert_eq!(owned_entries() - before, 1);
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
        let data = gp("data");
        let query = DesiredQuery::from_candidate_bounds([
            CandidateBound::Scope(&data),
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
        let mut keys: Vec<_> = (0..=PAGE_ROWS).map(|i| format!("a/{i:04}")).collect();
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
        assert_eq!(test_support::snapshot().statements - before.statements, 5);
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
        assert_eq!(after.statements - before.statements, 3);
        assert_eq!(after.candidate_rows - before.candidate_rows, 1);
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
            after.statements - before.statements,
            2,
            "desired_any must open only the density probe and the first range's statement"
        );
        assert_eq!(
            after.candidate_rows - before.candidate_rows,
            1,
            "desired_any must decode exactly the one row it reports, not every range's rows"
        );
    }

    /// An early exact hit must not force the range side to prepare a
    /// statement for any of many later, lexically-greater, entirely
    /// empty ranges: `UnionCursor::next_row` must compare cheap lower
    /// bounds and see that the exact stream's actual row already sorts
    /// before every range's own `lower` bound, so it can return without
    /// ever calling `RangePages::fill`.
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
        assert_eq!(plan.exact, ["aaa.bin"]);

        let before = test_support::snapshot();
        assert!(store.desired_any(query).unwrap());
        let after = test_support::snapshot();
        assert_eq!(
            after.statements - before.statements,
            1,
            "desired_any must open exactly one statement (the exact chunk's), not any range's"
        );
        assert_eq!(
            after.candidate_rows - before.candidate_rows,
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
            after.statements - before.statements,
            2,
            "desired_any must open only the density probe and the range's statement"
        );
        assert_eq!(
            after.candidate_rows - before.candidate_rows,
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
    fn checkout_windows_read_one_generation_across_concurrent_commits() {
        let (tmp, reader) = store_with(&["a", "z"]);
        let selection = Selection::root();
        let mut cursor = reader.checkout_rows(&selection).unwrap();
        let mut writer = StateStore::open(&Repo::at(tmp.path().to_path_buf())).unwrap();
        let mut seen = Vec::new();
        let mut collect = |row| {
            let CheckoutRow::Desired { entry, prior } = row else {
                unreachable!()
            };
            assert!(prior.is_none());
            seen.push(entry);
        };
        cursor
            .read(std::num::NonZeroUsize::MIN, &mut collect)
            .unwrap();
        writer.upsert_many(&[entry("z", 2)]).unwrap();
        writer
            .desired_write(|write| {
                write.upsert_entries(
                    &[entry("m", 3), entry("z", 4)],
                    LockShardLevels::new(0).unwrap(),
                )
            })
            .unwrap();
        cursor.read(std::num::NonZeroUsize::MAX, collect).unwrap();
        assert_eq!(seen, [entry("a", 1), entry("z", 2)]);
        drop(cursor);
        assert!(reader.conn.is_autocommit());
        assert_eq!(reader.load_all().unwrap().entries, [entry("z", 2)]);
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
            let mut cursor = store.checkout_rows(&selection).unwrap();
            for _ in 0..5 {
                cursor
                    .read(std::num::NonZeroUsize::MIN, |row| {
                        let CheckoutRow::Desired { entry, .. } = row else {
                            unreachable!()
                        };
                        paths.push(entry.path);
                    })
                    .unwrap();
            }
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
    fn visits_borrow_streamed_rows_and_move_buffered_entries() -> Result<()> {
        use gat_core::lock::test_probes::owned_entries;

        let (_tmp, store) = store_with(&["a.bin", "b.txt", "c.bin"]);
        let filter = selection(None, &["*.bin"], &[]);
        let selected = DesiredQuery::all().with_residual(&filter);
        let before = owned_entries();
        let mut ids = Vec::new();
        store.with_desired_rows(selected.clone(), |rows| -> Result<()> {
            rows.try_for_each(|row| {
                ids.push(row.as_borrowed().oid);
                Ok(())
            })
        })?;
        assert_eq!(ids, [Oid::from_bytes([1; 32]), Oid::from_bytes([3; 32])]);
        assert_eq!(owned_entries(), before);

        let keys = [gp("a.bin"), gp("c.bin")];
        let mut retained = Vec::new();
        store.with_desired_rows(DesiredQuery::exact(&keys), |rows| -> Result<()> {
            rows.try_for_each(|row| {
                retained.push(row.into_owned());
                Ok(())
            })
        })?;
        assert_eq!(retained, [entry("a.bin", 1), entry("c.bin", 3)]);
        assert_eq!(owned_entries() - before, keys.len());
        Ok(())
    }

    #[test]
    fn row_visits_stop_at_the_first_error_and_validate_before_filtering() {
        let (_tmp, store) = store_with(&["a.bin", "z.txt"]);
        store
            .conn
            .execute(
                "UPDATE state SET path = 'z/../bad.txt' WHERE path = 'z.txt'",
                [],
            )
            .unwrap();
        let filter = selection(None, &["*.bin"], &[]);
        let query = DesiredQuery::all().with_residual(&filter);
        let visited = candidate_rows_visited_delta(|| {
            let result: Result<()> = store.with_desired_rows(query.clone(), |rows| {
                rows.try_for_each(|_| {
                    Err(StateStoreError::InvalidRow {
                        detail: "stop".into(),
                    })
                })
            });
            assert!(
                matches!(result, Err(StateStoreError::InvalidRow { detail }) if detail == "stop")
            );
        });
        assert_eq!(visited, 1);
        let result: Result<()> =
            store.with_desired_rows(query, |rows| rows.try_for_each(|_| Ok(())));
        assert!(matches!(result, Err(StateStoreError::InvalidRow { .. })));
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

    #[test]
    fn desired_count_agrees_with_collecting_every_matching_row() {
        let (_tmp, store) = store_with(&["data/a.bin", "data/b.bin", "data.bin", "other.bin"]);
        for (scope, count) in [("data", 2), ("data.bin", 1), ("missing", 0)] {
            let scope = gp(scope);
            assert_eq!(store.desired_count(&scope).unwrap(), count);
            let rows = store.desired_rows(DesiredQuery::scope(&scope)).unwrap();
            assert_eq!(rows.len() as u64, count);
        }
    }

    #[test]
    fn desired_reads_seek_past_excluded_subtrees() {
        let names = [
            "a",
            "data",
            "data/a",
            "data/raw",
            "data/raw.bin",
            "data/raw0",
            "z",
        ];
        let (_tmp, store) = store_with(&names);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<999)
                 INSERT INTO state(path, target_oid, desired_shard_id)
                 SELECT printf('data/raw/%04d', i), zeroblob(32), 'gat.lock' FROM n;",
            )
            .unwrap();
        for (scope, include, exclude, expected) in [
            (None, &[][..], "data/raw/**", &names[..]),
            (
                None,
                &["data/raw*", "data/raw/**", "z"],
                "data/raw/**",
                &names[3..],
            ),
            (None, &["data/raw/**"], "data/raw/**", &[]),
            (Some("data"), &[], "raw/**", &names[1..6]),
        ] {
            let selected = selection(scope, include, &[exclude]);
            let mut all = paths(store.desired_rows(DesiredQuery::all()).unwrap());
            all.retain(|path| selected.matches_str(path));
            assert_eq!(all, expected);
            let visited = candidate_rows_visited_delta(|| {
                let query = DesiredQuery::for_selection(&selected);
                assert_eq!(paths(store.desired_rows(query).unwrap()), expected);
            });
            // Only the first row of the excluded subtree is read.
            assert!(visited <= expected.len() + 1, "{selected:?} read {visited}");
        }
    }

    #[test]
    fn dense_ranges_read_the_table_without_index_lookups() {
        let (_tmp, store) = store_with(&["a/1", "b/1"]);
        let plan = |sql: &str| -> String {
            store
                .conn
                .query_row(&format!("EXPLAIN QUERY PLAN {sql}"), ["a/", "a0"], |row| {
                    row.get(3)
                })
                .unwrap()
        };
        assert!(plan(PRIMARY_RANGE.1).contains("PRIMARY KEY"));
        assert!(plan(DESIRED_RANGE.1).contains("state_desired_path"));
        let query = || {
            DesiredQuery::from_candidate_bounds([
                CandidateBound::prefix("a/"),
                CandidateBound::prefix("b/"),
            ])
        };
        let steps = |sql: &str| {
            let statement = store.conn.prepare_cached(sql).unwrap();
            statement.get_status(rusqlite::StatementStatus::VmStep)
        };
        assert_eq!(paths(store.desired_rows(query()).unwrap()), ["a/1", "b/1"]);
        assert!(steps(PRIMARY_RANGE.1) > 0);
        assert_eq!(steps(DESIRED_RANGE.1), 0);
    }

    #[test]
    fn only_a_bounded_set_of_retirements_can_use_the_primary_scan() {
        let (_tmp, store) = store_with(&["cat", "data/z"]);
        let insert = "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i+1<?1)
                      INSERT INTO state(path, stored_oid)
                      SELECT printf('data/old-%05d', i), zeroblob(32) FROM n";
        store.conn.execute(insert, [PAGE_ROWS as i64]).unwrap();
        assert!(prefer_primary(&store.conn).unwrap());
        let before = store.desired_rows(DesiredQuery::all()).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO state(path, stored_oid) VALUES('more',zeroblob(32))",
                [],
            )
            .unwrap();
        assert!(!prefer_primary(&store.conn).unwrap());
        assert_eq!(store.desired_rows(DesiredQuery::all()).unwrap(), before);
        // Loading the next path must never require sorting all selected
        // rows or spilling them to temporary storage.
        for (sql, active_index) in [
            (PRIMARY_ALL_SQL, false),
            (PRIMARY_SCOPE_SQL, false),
            (DESIRED_ALL_SQL, true),
            (DESIRED_SCOPE_SQL, true),
        ] {
            let plan = format!("EXPLAIN QUERY PLAN {sql}");
            let mut statement = store.conn.prepare(&plan).unwrap();
            let mut rows = if statement.parameter_count() == 0 {
                statement.query([])
            } else {
                statement.query(("data/", "data0", "data"))
            }
            .unwrap();
            let mut uses_active_index = false;
            while let Some(row) = rows.next().unwrap() {
                let step: String = row.get(3).unwrap();
                assert!(!step.contains("TEMP B-TREE"), "{step}");
                uses_active_index |= step.contains("state_desired_path");
            }
            assert_eq!(uses_active_index, active_index, "{sql}");
        }
    }

    #[test]
    fn active_cursor_streams_interleaved_shards_in_path_order() {
        let (_tmp, store) = store_with(&[]);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<2047)
                 INSERT INTO state(path, target_oid, desired_shard_id)
                 SELECT printf('file/%04d', i), zeroblob(32), 'gat.lock' FROM n;
                 WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<8191)
                 INSERT INTO state(path, stored_oid)
                 SELECT printf('old/%04d', i), zeroblob(32) FROM n;",
            )
            .unwrap();
        let flat = store.desired_rows(DesiredQuery::all()).unwrap();
        assert_eq!(flat.len(), 2048);

        store
            .conn
            .execute(
                "INSERT INTO state(path, stored_oid) VALUES ('file/0000.old', zeroblob(32))",
                [],
            )
            .unwrap();
        let mut stmt = store.conn.prepare(DESIRED_ALL_SQL).unwrap();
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

    #[test]
    fn shard_and_streaming_queries_report_the_same_invalid_path() {
        let levels = LockShardLevels::new(1).unwrap();
        let (_tmp, store) = store_sharded_with(&["a.bin"], levels);
        let id = LockShardId::for_path(&gp("a.bin"), levels);
        store
            .conn
            .execute("UPDATE state SET path = '../bad.bin'", [])
            .unwrap();
        let streamed = store.desired_rows(DesiredQuery::all()).unwrap_err();
        let single = store
            .visit_desired_shard(id, |_| panic!("invalid path escaped"))
            .unwrap_err();
        assert_eq!(streamed.to_string(), single.to_string());
        assert!(matches!(streamed, StateStoreError::InvalidRow { .. }));
    }

    #[test]
    fn desired_shard_visits_only_its_rows_in_path_order_and_borrows_every_path() {
        let paths: Vec<_> = (0..512).rev().map(|n| format!("p/{n:03}")).collect();
        let refs: Vec<_> = paths.iter().map(String::as_str).collect();
        for levels in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
            let (_tmp, store) = store_sharded_with(&refs, levels);
            let mut expected = std::collections::BTreeMap::new();
            for path in paths.iter().rev() {
                let id = LockShardId::for_path(&gp(path), levels);
                expected
                    .entry(id)
                    .or_insert_with(Vec::new)
                    .push(path.as_str());
            }
            for (id, group) in expected {
                let mut expected = group.into_iter();
                store
                    .visit_desired_shard(id, |row| {
                        let LockEntry::Borrowed(entry) = row else {
                            panic!("a streaming shard query must lend its paths")
                        };
                        assert_eq!(Some(entry.path.as_str()), expected.next());
                    })
                    .unwrap();
                assert_eq!(expected.next(), None);
            }
        }
    }

    #[test]
    fn desired_shard_seeks_past_retired_rows_without_sorting() {
        use rusqlite::StatementStatus::{Sort, VmStep};

        let levels = LockShardLevels::new(1).unwrap();
        let (_tmp, store) = store_sharded_with(&["live"], levels);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<8192)
             INSERT INTO state(path, stored_oid)
             SELECT printf('old-%05d', i), zeroblob(32) FROM n",
            )
            .unwrap();
        let id = LockShardId::for_path(&gp("live"), levels);
        let mut stmt = store.conn.prepare(NESTED_SHARD_SQL).unwrap();
        let first: String = stmt.query_row([id.to_string()], |row| row.get(0)).unwrap();
        assert_eq!(first, "live");
        assert_eq!(stmt.get_status(Sort), 0);
        assert!(stmt.get_status(VmStep) < 1000);
    }
}
