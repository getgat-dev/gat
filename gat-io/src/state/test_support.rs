//! Instrumentation and raw fixtures for tests of repository state.
//!
//! The counters describe access plans rather than timing, so a test can
//! catch a regression into a whole-state read. They are thread-local
//! because tests run concurrently on separate threads.

use std::cell::Cell;
use std::path::Path;

use rusqlite::Connection;

thread_local! {
    static SQL_STATEMENTS_PREPARED: Cell<usize> = const { Cell::new(0) };
    static DESIRED_ROWS_CALLS: Cell<usize> = const { Cell::new(0) };
    static DESIRED_SHARD_CALLS: Cell<usize> = const { Cell::new(0) };
    static CANDIDATE_ROWS_VISITED: Cell<usize> = const { Cell::new(0) };
    static WALKED_PATHS: Cell<usize> = const { Cell::new(0) };
    static EXISTING_ROWS_VISITED: Cell<usize> = const { Cell::new(0) };
    static REMOVE_PATHS_CALLS: Cell<usize> = const { Cell::new(0) };
    static SCOPED_SHARD_IDENTITIES_CALLS: Cell<usize> = const { Cell::new(0) };
    static FULL_SHARD_IDENTITIES_CALLS: Cell<usize> = const { Cell::new(0) };
    static MAX_RETAINED_PUBLISH_ROWS: Cell<usize> = const { Cell::new(0) };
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
            "INSERT INTO state(path, stored_oid) VALUES (?1, ?2)",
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
            "UPDATE state SET stored_oid = ?1 WHERE path = ?2",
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

pub fn record_desired_shard_call() {
    DESIRED_SHARD_CALLS.with(|c| c.set(c.get() + 1));
}

pub fn record_candidate_row_visited() {
    CANDIDATE_ROWS_VISITED.with(|c| c.set(c.get() + 1));
}

pub fn record_walked_path() {
    WALKED_PATHS.with(|c| c.set(c.get() + 1));
}

/// Count rows examined during directory conflict checks. A single
/// SQL statement can still read the entire desired mirror.
pub fn record_existing_row_visited() {
    EXISTING_ROWS_VISITED.with(|c| c.set(c.get() + 1));
}

/// Record one exact-path removal. A multi-glob `rm` must apply the merged
/// claimed set exactly once, never once per glob argument.
pub fn record_remove_paths_call() {
    REMOVE_PATHS_CALLS.with(|c| c.set(c.get() + 1));
}

/// Total exact-path removals on this thread so far.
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

/// Raise the high-water mark of rows held by one sharded publication group.
pub fn record_retained_publish_rows(rows: usize) {
    MAX_RETAINED_PUBLISH_ROWS.with(|max| max.set(max.get().max(rows)));
}

/// The high-water mark since the last call on this thread.
pub fn take_max_retained_publish_rows() -> usize {
    MAX_RETAINED_PUBLISH_ROWS.with(Cell::take)
}

/// Work counted on this thread. Compare two snapshots around one operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// SQL statements prepared for state reads.
    pub statements: usize,
    /// Desired row cursors and lookups opened.
    pub row_queries: usize,
    /// Reads of one nonflat shard.
    pub shard_queries: usize,
    /// Rows a cursor examined, including those a selection rejected.
    pub candidate_rows: usize,
    /// Indexed rows examined for directory conflicts.
    pub conflict_rows: usize,
    /// Desired paths lent to a walk that can skip directories.
    pub walked_paths: usize,
}

#[must_use]
pub fn snapshot() -> Snapshot {
    Snapshot {
        statements: SQL_STATEMENTS_PREPARED.with(Cell::get),
        row_queries: DESIRED_ROWS_CALLS.with(Cell::get),
        shard_queries: DESIRED_SHARD_CALLS.with(Cell::get),
        candidate_rows: CANDIDATE_ROWS_VISITED.with(Cell::get),
        conflict_rows: EXISTING_ROWS_VISITED.with(Cell::get),
        walked_paths: WALKED_PATHS.with(Cell::get),
    }
}
