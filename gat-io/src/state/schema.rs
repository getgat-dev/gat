use super::{
    BUSY_TIMEOUT_MS, Connection, OpenFlags, Path, PendingRecovery, RecoveryCheckpoint, Result,
    StateResultExt, StateStoreError,
};

mod validation;

pub const SCHEMA_VERSION: i64 = 3;

const SHARED_METADATA: &[&str] = &["id", "desired_fingerprint", "validation_required"];
const GITIGNORE_METADATA: &[&str] = &[
    "gitignore_fingerprint",
    "gitignore_count",
    "gitignore_block_identity",
    "gitignore_proof",
];

/// All supported schemas expose the same logical path columns. Only the
/// current schema is writable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Schema {
    V1,
    V2,
    Current,
}

impl Schema {
    pub(super) const fn from_version(version: i64) -> Option<Self> {
        match version {
            1 => Some(Self::V1),
            2 => Some(Self::V2),
            SCHEMA_VERSION => Some(Self::Current),
            _ => None,
        }
    }

    pub(super) const fn records_gitignore(self) -> bool {
        matches!(self, Self::V2 | Self::Current)
    }

    /// Only v2 has variants with different recovery checkpoints. Select
    /// consistent defaults for absent columns without probing current stores.
    pub(super) fn checkpoint(self, conn: &Connection) -> Result<rusqlite::Statement<'_>> {
        match self {
            Self::Current => conn.prepare(
                "SELECT validation_required, pending_recovery, pending_replacements
                 FROM reconciliation_meta WHERE id = 1",
            ),
            Self::V1 | Self::V2 => {
                let column_or = |name: &'static str, default: &'static str| -> Result<&'static str> {
                    if self == Self::V2 && conn.column_exists(None, "reconciliation_meta", name)? {
                        Ok(name)
                    } else {
                        Ok(default)
                    }
                };
                let status = column_or("pending_recovery", "0")?;
                let targets = column_or("pending_replacements", "NULL")?;
                conn.prepare(&format!(
                    "SELECT validation_required, {status}, {targets} FROM reconciliation_meta WHERE id = 1"
                ))
            }
        }
        .state_context("preparing the working file recovery checkpoint")
    }

    /// Only an uninitialized database has no schema. Never treat a foreign
    /// version as empty, even when opening for a read-only preview.
    fn read(conn: &Connection, db_path: &Path) -> Result<Option<Self>> {
        let found = schema_version(conn)?;
        if found == 0 {
            return Ok(None);
        }
        Self::from_version(found).map(Some).ok_or_else(|| {
            StateStoreError::UnsupportedSchemaVersion {
                path: db_path.to_path_buf(),
                found,
                expected: SCHEMA_VERSION,
            }
        })
    }
}

/// Per-connection pragmas, applied on every open since (aside from
/// `journal_mode`) none of these persist in the database file itself.
///
/// - `synchronous = FULL` alongside `journal_mode = WAL`: fsyncs at every
///   commit, not just at WAL checkpoints, preserving the required
///   durability contract:
///   the most recent commit always survives an OS crash or power loss,
///   not only an application crash. `WAL + synchronous = NORMAL` trades
///   that guarantee away for extra throughput and is deliberately *not*
///   used here without a separate, explicit decision to
///   accept weaker power-loss durability.
/// - `busy_timeout`: bounded wait for another process's write lock,
///   matching [`BUSY_TIMEOUT_MS`].
/// - `temp_store = FILE` lets large index builds spill sorted runs instead
///   of maintaining one in-memory sort over the whole repository. SQLite
///   can use up to two auxiliary workers for these sorts. Small sorts
///   stay in memory and ordered index walks need no sorter.
/// - `foreign_keys = ON` / `trusted_schema = OFF`: no foreign keys are
///   declared here, but both are cheap, conservative hardening defaults
///   for an embedded database this crate doesn't need to relax.
/// - `cache_size`/`mmap_size`: a 4,000 KiB page-cache target and a 32 MiB
///   memory-mapping limit per connection.
/// - `wal_autocheckpoint` requests a checkpoint after 1,000 WAL pages.
///   `journal_size_limit` limits retained WAL space after a reset, not
///   active WAL growth; long-lived readers can prevent checkpoints from
///   completing and allow the WAL to grow beyond this limit.
pub(super) fn configure(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS};
         PRAGMA synchronous = FULL;
         PRAGMA temp_store = FILE;
         PRAGMA threads = 2;
         PRAGMA foreign_keys = ON;
         PRAGMA trusted_schema = OFF;
         PRAGMA cache_size = -4000;
         PRAGMA mmap_size = 33554432;
         PRAGMA wal_autocheckpoint = 1000;
         PRAGMA journal_size_limit = 4194304;"
    ))
    .state_context("configuring SQLite connection")
}

/// Set `journal_mode = WAL` once, when the schema is first created on a
/// fresh database. Unlike the per-connection pragmas in [`configure`],
/// `journal_mode` is a persistent property of the database file itself:
/// once WAL is selected, every later connection that opens this file is
/// already in WAL mode without needing to set it again.
fn set_journal_mode_wal(conn: &Connection, db_path: &Path) -> Result<()> {
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .state_context(format!(
            "enabling WAL journal mode for {}",
            db_path.display()
        ))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StateStoreError::WalUnsupported {
            path: db_path.to_path_buf(),
            mode,
        });
    }
    Ok(())
}

/// Only matching OIDs share storage. A zero-length blob refers to the
/// desired OID in this row. NULL means Gat owns no working file, even
/// when a desired OID is present. Both logical OID columns are read-only.
/// This also prevents a legacy writer already open during migration from
/// changing the target underneath a shared materialization.
fn create_state(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE state (
             path TEXT PRIMARY KEY,
             target_oid BLOB CHECK (
                 target_oid IS NULL OR (typeof(target_oid) = 'blob' AND length(target_oid) = 32)
             ),
             desired_oid BLOB GENERATED ALWAYS AS (target_oid) VIRTUAL,
             desired_shard_id TEXT,
             stored_oid BLOB CHECK (
                 stored_oid IS NULL OR
                 (stored_oid = X'' AND target_oid IS NOT NULL) OR
                 (typeof(stored_oid) = 'blob' AND length(stored_oid) = 32 AND stored_oid IS NOT target_oid)
             ),
             materialized_oid BLOB GENERATED ALWAYS AS (
                 iif(stored_oid = X'', target_oid, stored_oid)
             ) VIRTUAL,
             materialized_proof BLOB CHECK (
                 materialized_proof IS NULL OR materialized_oid IS NOT NULL
             ),
             dirty INTEGER GENERATED ALWAYS AS (desired_oid IS NOT materialized_oid) STORED,
             CHECK ((desired_oid IS NULL) = (desired_shard_id IS NULL))
         ) WITHOUT ROWID;",
    )
    .state_context("creating repository state")
}

/// SQLite evaluates every right-hand side against the original row.
/// Expand a shared OID before retiring the desired half in any write path.
pub(super) const RETIRE_DESIRED: &str =
    "UPDATE state SET stored_oid = materialized_oid, target_oid = NULL, desired_shard_id = NULL
     WHERE desired_oid IS NOT NULL";

fn create_schema(conn: &Connection) -> Result<()> {
    create_state(conn)?;
    conn.execute_batch(
        "-- Content-identity catalog for each shard file currently backing
         -- `gat.lock` (`shard_id` is `\"gat.lock\"` for the flat case, or a
         -- shard's path relative to the repo root when sharded). Used to
         -- decide whether a shard needs reparsing at all: an unchanged
         -- `identity` (confirmed via an unchanged stat `proof`) means the
         -- shard's desired rows in `state` are already current. `identity`
         -- is always exactly 32 bytes --
         -- `crate::lock::ShardContentIdentity`'s fixed-width
         -- `BLAKE3(raw shard file bytes)` digest, one meaning, not a
         -- tagged union of encodings, so there is no `identity_kind`
         -- column to discriminate -- enforced by
         -- the `CHECK` constraint below, not just by convention. `proof`
         -- is one optional encoded `crate::file_state::StatProof` (the
         -- application's one shared filesystem-identity-preservation
         -- accelerator):
         -- `NULL` means the identity above is known but must be
         -- re-established from a coherent read/hash before any stat-only
         -- reuse -- an observed pre/post metadata mismatch during that
         -- read fails closed rather than minting a proof for an
         -- observation that was never coherent in the first place (see
         -- `crate::file_state::coherent_observation`).
         CREATE TABLE lock_shards (
             shard_id      TEXT PRIMARY KEY,
             identity      BLOB NOT NULL CHECK (typeof(identity) = 'blob' AND length(identity) = 32),
             proof         BLOB
         ) WITHOUT ROWID;",
    )?;
    create_reconciliation_meta(conn)?;
    conn.execute_batch(
        "INSERT INTO reconciliation_meta (id, desired_fingerprint) VALUES (1, zeroblob(32))",
    )?;
    install_indexes(conn)
}

fn create_reconciliation_meta(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "-- Single-row table (`id` fixed at 1) tracking two fingerprints
         -- so `gat-engine`'s clean-sync fast path never has
         -- to load the full desired lock set just to find out nothing
         -- changed:
         --
         -- `desired_fingerprint` is the current
         -- `crate::lock::CanonicalDesiredIdentity`, a domain-separated
         -- XOR set accumulator over per-shard components, maintained
         -- incrementally in O(k) time for a k-shard
         -- change by `reconciliation::apply_shard_catalog_tx` XORing only
         -- the touched shards' old/new contributions in or out, never by
         -- rereading and re-deriving the whole `lock_shards` catalog.
         -- Seeded to `zeroblob(32)` -- `CanonicalDesiredIdentity::empty()`,
         -- the XOR accumulator's identity element, not an arbitrary
         -- placeholder -- which already agrees with
         -- `current_desired_revision`'s independently-computed identity
         -- for a repository with nothing tracked yet, with no special
         -- empty-catalog case required anywhere to make that true.
         --
         -- `gitignore_fingerprint`/`gitignore_count` cache the fingerprint
         -- (desired fingerprint plus the configured patterns and mount
         -- targets) and rule count that `.gitignore`'s gat-managed block
         -- was last reconciled from. The fingerprint
         -- proves only that the *inputs* to that reconciliation are
         -- unchanged; `gitignore_block_identity` (BLAKE3 of exactly the
         -- gat-managed block's own bytes, never the whole file -- lines
         -- outside gat's markers are user-owned and are never folded
         -- into gat's semantic output identity) and `gitignore_proof` (one
         -- optional encoded `crate::file_state::StatProof`, same shape
         -- as `lock_shards.proof`) additionally
         -- prove the *output* file on disk still matches what was last
         -- written -- so an externally deleted or hand-edited
         -- `.gitignore` is never mistaken for unchanged just
         -- because its generating inputs didn't change. `NULL`
         -- `gitignore_proof` means the block identity is known but must be
         -- re-established from bytes before any stat-only reuse.
         -- `validation_required` records whether `gat system repair state`
         -- destructively rebuilt this database's materialized ledger
         -- without being able to prove the freshly reset (empty) ledger
         -- still reflects the working tree. It lives in this table (set in
         -- the same
         -- transaction/publish that rebuilds the ledger) rather than as a
         -- separate marker file, so there is no window where the ledger
         -- is reset but the reduced-trust condition isn't yet durable.
         -- One checkpoint covers all windows of an interrupted recovery.
         -- It carries no path or object identities.
         CREATE TABLE reconciliation_meta (
             id                       INTEGER PRIMARY KEY CHECK (id = 1),
             desired_fingerprint      BLOB NOT NULL CHECK (typeof(desired_fingerprint) = 'blob' AND length(desired_fingerprint) = 32),
             gitignore_fingerprint    BLOB CHECK (
                 gitignore_fingerprint IS NULL OR (typeof(gitignore_fingerprint) = 'blob' AND length(gitignore_fingerprint) = 32)
             ),
             gitignore_count          INTEGER NOT NULL DEFAULT 0 CHECK (typeof(gitignore_count) = 'integer' AND gitignore_count >= 0),
             gitignore_block_identity BLOB CHECK (
                 gitignore_block_identity IS NULL OR (typeof(gitignore_block_identity) = 'blob' AND length(gitignore_block_identity) = 32)
             ),
             gitignore_proof          BLOB CHECK (gitignore_proof IS NULL OR gitignore_block_identity IS NOT NULL),
             validation_required      INTEGER NOT NULL DEFAULT 0 CHECK (validation_required IN (0, 1)),
             pending_recovery         INTEGER NOT NULL DEFAULT 0 CHECK (pending_recovery IN (0, 1, 2)),
             pending_replacements     BLOB,
             CHECK ((gitignore_fingerprint IS NULL) = (gitignore_block_identity IS NULL)),
             CHECK (gitignore_fingerprint IS NOT NULL OR gitignore_count = 0)
         );",
    )
    .state_context("creating reconciliation metadata")
}

/// Build expensive secondary indexes once after a large, ordered write.
/// Only a complete replacement may retire the entire prior generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BulkImport {
    Merge,
    Replace,
}

impl BulkImport {
    pub(super) fn is_empty(tx: &rusqlite::Transaction<'_>) -> Result<bool> {
        Ok(!tx
            .prepare_cached("SELECT 1 FROM state LIMIT 1")?
            .exists([])?)
    }

    /// Once the edits exceed one statement, rebuilding the content index
    /// pays off at roughly one change per sixteen unchanged paths. Skip it
    /// if scanning retired rows alone would exceed the changed set.
    pub(super) fn should_rebuild(
        tx: &rusqlite::Transaction<'_>,
        changed: usize,
        unchanged: usize,
    ) -> Result<bool> {
        Ok(changed >= unchanged.div_ceil(16) && super::query::at_most_retired(tx, changed)?)
    }

    pub(super) fn plan(tx: &rusqlite::Transaction<'_>, incoming: usize) -> Result<Option<Self>> {
        if Self::is_empty(tx)? {
            return Ok(Some(Self::Merge));
        }

        // Rebuilding is worthwhile for large contractions. Probe only the
        // narrow indexes and leave sparse checkouts with large retirement
        // backlogs alone, since a rebuild would revisit all those rows.
        let threshold = incoming.saturating_mul(2).max(4096);
        if tx
            .prepare_cached("SELECT 1 FROM state WHERE desired_oid IS NOT NULL LIMIT 1 OFFSET ?1")?
            .exists([i64::try_from(threshold - 1).unwrap_or(i64::MAX)])?
            && super::query::at_most_retired(tx, threshold / 2)?
        {
            Ok(Some(Self::Replace))
        } else {
            Ok(None)
        }
    }

    /// The caller's transaction owns both DDL and data. A failed write
    /// rolls back the original rows and indexes together.
    pub(super) fn run<T>(
        self,
        tx: &rusqlite::Transaction<'_>,
        multiple_shards: bool,
        import: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        tx.execute_batch("DROP INDEX state_by_oid_prefix")
            .state_context("deferring the content index during import")?;
        // A single shard already arrives in (shard, path) order. For a
        // flat lock its index stays empty, saving an extra full table scan.
        if self == Self::Replace || multiple_shards {
            tx.execute_batch("DROP INDEX state_by_desired_shard")
                .state_context("deferring the shard index during import")?;
        }
        if self == Self::Replace {
            tx.execute_batch(&format!(
                "DROP INDEX state_desired_path;
                 DROP INDEX state_dirty_path;
                 DELETE FROM state WHERE materialized_oid IS NULL;
                 {RETIRE_DESIRED};",
            ))
            .state_context("retiring the previous desired state")?;
        }
        let result = import()?;
        install_indexes(tx)?;
        Ok(result)
    }
}

fn install_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS state_dirty_path ON state(path) WHERE dirty = 1;
         CREATE INDEX IF NOT EXISTS state_by_desired_shard ON state(desired_shard_id)
         WHERE desired_shard_id <> 'gat.lock' OR desired_shard_id IS NULL;
         CREATE INDEX IF NOT EXISTS state_desired_path ON state(path) WHERE desired_oid IS NOT NULL;
         CREATE INDEX IF NOT EXISTS state_by_oid_prefix
         ON state(substr(desired_oid,1,6)) WHERE desired_oid IS NOT NULL;",
    )
    .state_context("indexing active paths and content IDs")
}

/// Rows per insert during an upgrade. Each batch frees its source pages
/// for the next one without committing a partially migrated database.
const MIGRATION_ROWS: u16 = 32_768;

/// Both released layouts store the full desired and materialized OIDs.
fn compact_legacy_rows(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    // Free index pages before copying the table. Dropping the indexes
    // also makes retiring each old range a single primary-key walk.
    tx.execute_batch(
        "DROP INDEX IF EXISTS state_by_desired_oid;
         DROP INDEX IF EXISTS state_by_path_spelling;
         DROP INDEX IF EXISTS state_missing_spelling_key;
         DROP INDEX IF EXISTS state_by_desired_shard;
         DROP INDEX IF EXISTS state_by_oid_prefix;
         DROP INDEX IF EXISTS state_desired_path;
         DROP INDEX IF EXISTS state_dirty_path;
         ALTER TABLE state RENAME TO legacy_state;",
    )
    .state_context("retiring legacy state indexes")?;
    create_state(tx)?;
    let mut copy = tx.prepare(
        "INSERT INTO state(path, target_oid, desired_shard_id, stored_oid, materialized_proof)
         SELECT path, desired_oid, desired_shard_id,
                iif(materialized_oid = desired_oid, X'', materialized_oid), materialized_proof
         FROM legacy_state ORDER BY path LIMIT ?1",
    )?;
    let mut recycle =
        tx.prepare("DELETE FROM legacy_state WHERE path <= (SELECT max(path) FROM state)")?;
    while copy
        .execute([MIGRATION_ROWS])
        .state_context("compacting materialized state")?
        == usize::from(MIGRATION_ROWS)
    {
        recycle
            .execute([])
            .state_context("releasing old state pages")?;
    }
    Ok(())
}

/// Copy the singleton into the same table definition used for new stores.
/// The v1 exclude record describes .git/info/exclude and cannot prove
/// anything about .gitignore. Leave those fields at their initial defaults.
fn migrate_metadata(
    tx: &rusqlite::Transaction<'_>,
    source: Schema,
    pending: &PendingRecovery,
) -> Result<()> {
    let mut columns = SHARED_METADATA.to_vec();
    if source.records_gitignore() {
        columns.extend_from_slice(GITIGNORE_METADATA);
    }
    let columns = columns.join(", ");
    tx.execute_batch("ALTER TABLE reconciliation_meta RENAME TO legacy_meta")
        .state_context("retiring legacy reconciliation metadata")?;
    create_reconciliation_meta(tx)?;
    tx.execute(
        &format!("INSERT INTO reconciliation_meta ({columns}) SELECT {columns} FROM legacy_meta"),
        [],
    )
    .state_context("migrating reconciliation metadata")?;
    if !matches!(pending, PendingRecovery::None) {
        pending.save(tx)?;
    }
    tx.execute_batch("DROP TABLE legacy_meta")
        .state_context("removing legacy reconciliation metadata")
}

fn upgrade(
    tx: &rusqlite::Transaction<'_>,
    source: Schema,
    pending: &PendingRecovery,
) -> Result<()> {
    migrate_metadata(tx, source, pending)?;
    compact_legacy_rows(tx)?;
    tx.execute_batch("DROP TABLE legacy_state")
        .state_context("removing legacy state")?;
    install_indexes(tx)
}

/// Read `PRAGMA user_version`: `0` for a database file whose schema has
/// not been initialized yet.
fn schema_version(conn: &Connection) -> Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .state_context("reading materialized-state schema version")
}

/// Preview and cache repair both leave an uninitialized store alone. All
/// writable access to an existing store follows the same upgrade path.
pub(super) fn open_existing(
    conn: &mut Connection,
    db_path: &Path,
    flags: OpenFlags,
) -> Result<Option<Schema>> {
    let Some(schema) = Schema::read(conn, db_path)? else {
        return Ok(None);
    };
    if schema == Schema::Current || !flags.contains(OpenFlags::SQLITE_OPEN_READ_WRITE) {
        return Ok(Some(schema));
    }
    update_schema(conn, db_path)?;
    Ok(Some(Schema::Current))
}

pub(super) fn ensure_current(conn: &mut Connection, db_path: &Path) -> Result<()> {
    if open_existing(conn, db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?.is_some() {
        return Ok(());
    }
    // WAL selection must happen outside the initialization transaction.
    set_journal_mode_wal(conn, db_path)?;
    update_schema(conn, db_path)
}

/// Publish the entire schema and version in one durable commit. Another
/// opener can finish an upgrade while this connection waits for the writer.
fn update_schema(conn: &mut Connection, db_path: &Path) -> Result<()> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .state_context("beginning state schema update")?;
    let expected = match Schema::read(&tx, db_path)? {
        None => {
            create_schema(&tx)?;
            RecoveryCheckpoint::default()
        }
        Some(Schema::Current) => return Ok(()),
        Some(source) => {
            let checkpoint = source.validate(&tx)?;
            upgrade(&tx, source, &checkpoint.pending)?;
            checkpoint
        }
    };
    // Never publish a version that cannot be opened, or silently clear
    // pending checks during an upgrade.
    if Schema::Current.validate_layout(&tx)? != expected {
        return Err(StateStoreError::InvalidRow {
            detail: "state schema update changed the recovery checkpoint".to_owned(),
        });
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .state_context("stamping materialized-state schema version")?;
    tx.commit().state_context("committing state schema update")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{PendingRecovery, StateStore};

    // Keep the released layouts independent of fresh database creation.
    // Only the four ignore fields differ between v0.0.15 and v0.1.0.
    fn legacy_store(repo: &crate::RepositoryLayout, version: i64) -> StateStore {
        let ignore = match version {
            1 => "exclude",
            2 => "gitignore",
            _ => panic!("unexpected fixture version {version}"),
        };
        let path = repo.materialized_db_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(&path).unwrap();
        configure(&conn).unwrap();
        set_journal_mode_wal(&conn, &path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE state (
                path TEXT PRIMARY KEY, desired_oid BLOB, desired_shard_id TEXT,
                materialized_oid BLOB, materialized_proof BLOB,
                dirty INTEGER AS (desired_oid IS NOT materialized_oid) STORED
             ) WITHOUT ROWID;
             CREATE INDEX state_dirty_path ON state(path) WHERE dirty = 1;
             CREATE INDEX state_desired_path ON state(path) WHERE desired_oid IS NOT NULL;
             CREATE INDEX state_by_desired_shard ON state(desired_shard_id);
             CREATE TABLE lock_shards (
                shard_id TEXT PRIMARY KEY,
                identity BLOB NOT NULL CHECK (typeof(identity) = 'blob' AND length(identity) = 32),
                proof BLOB
             ) WITHOUT ROWID;
             CREATE TABLE reconciliation_meta (
                id INTEGER PRIMARY KEY CHECK (id = 1), desired_fingerprint BLOB NOT NULL,
                {ignore}_fingerprint BLOB, {ignore}_count INTEGER NOT NULL DEFAULT 0,
                {ignore}_block_identity BLOB, {ignore}_proof BLOB,
                validation_required INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO reconciliation_meta (id, desired_fingerprint) VALUES (1, zeroblob(32));
             PRAGMA user_version = {version};"
        ))
        .unwrap();
        StateStore::from_connection(conn, Schema::from_version(version).unwrap()).unwrap()
    }

    #[test]
    fn a_fresh_import_builds_indexes_in_key_order_and_rolls_them_back_with_the_data() {
        let mut conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        let indexes = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type='index' AND tbl_name='state'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        let row = "INSERT INTO state(path, target_oid, desired_shard_id)
                   VALUES ('file', zeroblob(32), 'gat.lock/01.tsv')";
        let tx = conn.transaction().unwrap();
        assert_eq!(BulkImport::plan(&tx, 1).unwrap(), Some(BulkImport::Merge));
        let failure = BulkImport::Merge.run(&tx, true, || {
            assert_eq!(indexes(&tx), 2);
            tx.execute_batch(row)?;
            tx.execute_batch(row)?;
            Ok(())
        });
        assert!(failure.is_err());
        tx.rollback().unwrap();
        assert_eq!(indexes(&conn), 4);

        let tx = conn.transaction().unwrap();
        BulkImport::Merge
            .run(&tx, false, || {
                assert_eq!(indexes(&tx), 3);
                tx.execute_batch(row)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(indexes(&tx), 4);
        assert_eq!(BulkImport::plan(&tx, 1).unwrap(), None);
        tx.commit().unwrap();
    }

    #[test]
    fn bulk_replacement_requires_a_large_contraction_and_few_prior_retirements() {
        let mut conn = database();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(
            "WITH RECURSIVE items(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM items WHERE n < 8192)
             INSERT INTO state(path, target_oid, desired_shard_id, stored_oid)
             SELECT printf('file-%05d', n), zeroblob(32), 'gat.lock', X'' FROM items;",
        )
        .unwrap();
        assert_eq!(BulkImport::plan(&tx, 8191).unwrap(), None);
        assert_eq!(BulkImport::plan(&tx, 1).unwrap(), Some(BulkImport::Replace));
        assert!(!BulkImport::should_rebuild(&tx, 1, 8191).unwrap());
        assert!(BulkImport::should_rebuild(&tx, 2048, 6144).unwrap());
        tx.execute_batch(&format!("{RETIRE_DESIRED} AND path <= 'file-04096'"))
            .unwrap();
        assert_eq!(BulkImport::plan(&tx, 1).unwrap(), None);
        assert!(!BulkImport::should_rebuild(&tx, 2048, 2048).unwrap());
    }

    #[test]
    fn the_shard_index_tracks_layout_changes_and_retirements() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        let indexed = || {
            conn.query_row(
                "SELECT count(*) FROM state INDEXED BY state_by_desired_shard
                 WHERE desired_shard_id <> 'gat.lock' OR desired_shard_id IS NULL",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        conn.execute_batch(
            "INSERT INTO state(path, target_oid, desired_shard_id, stored_oid)
             VALUES ('file', zeroblob(32), 'gat.lock', X'')",
        )
        .unwrap();
        assert_eq!(indexed(), 0);
        for shard in [Some("gat.lock/ab.tsv"), None, Some("gat.lock")] {
            conn.execute(
                "UPDATE state SET desired_shard_id = ?1,
                 stored_oid = iif(?1 IS NULL, materialized_oid, X''),
                 target_oid = CASE WHEN ?1 IS NOT NULL THEN materialized_oid END",
                [shard],
            )
            .unwrap();
            assert_eq!(indexed(), i64::from(shard != Some("gat.lock")));
        }
    }

    #[test]
    fn upgrades_preserve_file_and_lock_proofs_but_reset_v1_excludes() {
        use crate::file_state::{StatProof, encode_stat_proof};
        use crate::lock::{LockShardId, ShardContentIdentity};
        use crate::state::{StateDatabaseHealth, inspect_database};

        for (version, ignore) in [(1, "exclude"), (2, "gitignore")] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
            let old = legacy_store(&repo, version);
            let proof = StatProof::for_test(7, 123, 456);
            let bytes = encode_stat_proof(&proof);
            old.conn.execute(
                "INSERT INTO state(path, desired_oid, desired_shard_id, materialized_oid, materialized_proof)
                 VALUES ('file', ?1, 'gat.lock', ?1, ?2)",
                ([1_u8; 32], bytes),
            ).unwrap();
            old.conn
                .execute(
                    "INSERT INTO lock_shards VALUES ('gat.lock', ?1, ?2)",
                    ([2_u8; 32], bytes),
                )
                .unwrap();
            old.conn.execute(
                &format!("UPDATE reconciliation_meta SET desired_fingerprint = ?1,
                          {ignore}_fingerprint = ?2, {ignore}_count = 7,
                          {ignore}_block_identity = ?3, {ignore}_proof = ?4, validation_required = 1"),
                ([3_u8; 32], [4_u8; 32], [5_u8; 32], bytes),
            ).unwrap();
            drop(old);

            let check = |store: &StateStore| {
                assert!(store.validation_required());
                assert_eq!(store.pending_recovery(), PendingRecovery::None);
                assert_eq!(store.desired_fingerprint().unwrap(), [3; 32]);
                let shards = store.all_shard_identities().unwrap();
                let shard = &shards[&LockShardId::flat()];
                assert_eq!(shard.identity, ShardContentIdentity::from_bytes([2; 32]));
                assert_eq!(shard.proof, Some(proof));
                assert_eq!(store.load_all_raw().unwrap()[0].proof, Some(proof));
                let record = store.gitignore_record().unwrap();
                let applicable = version == 2;
                assert_eq!(record.fingerprint(), applicable.then_some([4; 32]));
                assert_eq!(record.count(), if applicable { 7 } else { 0 });
                assert_eq!(record.block_identity(), applicable.then_some([5; 32]));
                assert_eq!(record.proof(), applicable.then_some(proof));
            };
            assert!(matches!(
                inspect_database(&repo).unwrap(),
                StateDatabaseHealth::Healthy {
                    validation_required: true
                }
            ));
            let preview = StateStore::open_if_exists(&repo).unwrap().unwrap();
            check(&preview);
            assert_eq!(schema_version(&preview.conn).unwrap(), version);
            drop(preview);

            let upgraded = StateStore::open(&repo).unwrap();
            check(&upgraded);
            assert_eq!(schema_version(&upgraded.conn).unwrap(), SCHEMA_VERSION);
            assert!(
                !upgraded
                    .conn
                    .column_exists(None, "reconciliation_meta", "exclude_proof")
                    .unwrap()
            );
            drop(upgraded);
            check(&StateStore::open(&repo).unwrap());
        }
    }

    #[test]
    fn every_supported_upgrade_produces_the_fresh_schema() {
        fn definitions(conn: &Connection) -> Vec<(String, String)> {
            conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
                .unwrap()
                .query_map([], |row| {
                    let sql: String = row.get(1)?;
                    Ok((
                        row.get(0)?,
                        sql.split_whitespace().collect::<Vec<_>>().join(" "),
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        let expected = definitions(&database());
        for version in 1..SCHEMA_VERSION {
            let tmp = tempfile::tempdir().unwrap();
            let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
            drop(legacy_store(&repo, version));
            let upgraded = StateStore::open(&repo).unwrap();
            assert_eq!(definitions(&upgraded.conn), expected, "source v{version}");
        }
    }

    #[test]
    fn unknown_binary_proofs_do_not_block_preview_or_upgrade() {
        for version in 1..SCHEMA_VERSION {
            let tmp = tempfile::tempdir().unwrap();
            let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
            let old = legacy_store(&repo, version);
            old.conn
                .execute_batch(
                    "INSERT INTO state(path, materialized_oid, materialized_proof)
                 VALUES ('file', zeroblob(32), X'ff01');
                 INSERT INTO lock_shards VALUES ('gat.lock', zeroblob(32), X'ff02');",
                )
                .unwrap();
            if old.schema.records_gitignore() {
                old.conn
                    .execute_batch(
                        "UPDATE reconciliation_meta SET gitignore_fingerprint = zeroblob(32),
                     gitignore_block_identity = zeroblob(32), gitignore_proof = X'ff03'",
                    )
                    .unwrap();
            }
            drop(old);
            let check = |store: StateStore| {
                assert!(store.load_all_raw().unwrap()[0].proof.is_none());
                assert!(
                    store.all_shard_identities().unwrap()[&crate::lock::LockShardId::flat()]
                        .proof
                        .is_none()
                );
                assert!(store.gitignore_record().unwrap().proof().is_none());
            };
            check(StateStore::open_if_exists(&repo).unwrap().unwrap());
            check(StateStore::open(&repo).unwrap());
        }
    }

    #[test]
    fn damaged_stores_are_repairable_without_committing_a_partial_upgrade() {
        use crate::state::{StateDatabaseHealth, StateDatabaseUnreadable, inspect_database};

        for (version, damage) in [
            (1, "DROP TABLE lock_shards"),
            (2, "DROP TABLE state"),
            (1, "DELETE FROM reconciliation_meta"),
            (2, "DELETE FROM reconciliation_meta"),
            (
                1,
                "INSERT INTO lock_shards VALUES ('gat.lock', zeroblob(32), 42)",
            ),
            (
                2,
                "INSERT INTO state(path, materialized_oid, materialized_proof)
                 VALUES ('file', zeroblob(32), 'invalid')",
            ),
            (
                2,
                "UPDATE reconciliation_meta SET gitignore_fingerprint = zeroblob(32),
                 gitignore_block_identity = zeroblob(32), gitignore_proof = 'invalid'",
            ),
            (
                2,
                "DROP TABLE lock_shards; CREATE TABLE lock_shards(shard_id TEXT, identity BLOB, proof BLOB)",
            ),
            (
                1,
                "INSERT INTO lock_shards VALUES (X'FF', zeroblob(32), NULL)",
            ),
            (
                2,
                "INSERT INTO state(path, materialized_oid) VALUES (X'FF', zeroblob(32))",
            ),
            (
                1,
                "INSERT INTO state(path, materialized_oid) VALUES ('../outside', zeroblob(32))",
            ),
            (
                2,
                "INSERT INTO state(path, desired_oid, desired_shard_id) VALUES ('file', zeroblob(32), 'bad')",
            ),
            (
                2,
                "ALTER TABLE reconciliation_meta ADD COLUMN pending_recovery INTEGER DEFAULT 0;
                 ALTER TABLE reconciliation_meta ADD COLUMN pending_replacements BLOB;
                 UPDATE reconciliation_meta SET pending_replacements = 'invalid'",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
            let old = legacy_store(&repo, version);
            old.conn.execute_batch(damage).unwrap();
            assert!(matches!(
                StateStore::open(&repo),
                Err(StateStoreError::InvalidRow { .. })
            ));
            assert!(matches!(
                inspect_database(&repo).unwrap(),
                StateDatabaseHealth::Unreadable(StateDatabaseUnreadable::IntegrityCheckFailed(_))
            ));
            assert_eq!(schema_version(&old.conn).unwrap(), version);
            assert!(!old.conn.column_exists(None, "state", "stored_oid").unwrap());
            drop(old);
            crate::state::rebuild_atomically(&repo).unwrap();
            assert!(StateStore::open(&repo).unwrap().validation_required());
        }
    }

    #[test]
    fn preview_and_upgrade_agree_on_a_v2_replacement_checkpoint_without_a_status() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let old = legacy_store(&repo, 2);
        old.conn
            .execute_batch(
                "ALTER TABLE reconciliation_meta ADD COLUMN pending_replacements BLOB;
             UPDATE reconciliation_meta SET pending_replacements = X'00'",
            )
            .unwrap();
        drop(old);

        // A damaged filter requires checking all files, including on retry.
        let preview = StateStore::open_if_exists(&repo).unwrap().unwrap();
        assert_eq!(preview.pending_recovery(), PendingRecovery::Files);
        assert_eq!(schema_version(&preview.conn).unwrap(), 2);
        let upgraded = StateStore::open(&repo).unwrap();
        assert_eq!(upgraded.pending_recovery(), preview.pending_recovery());
    }

    #[test]
    fn upgrading_preserves_interrupted_validation_and_indexes_existing_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let store = legacy_store(&repo, 2);
        store
            .conn
            .execute_batch(
                "ALTER TABLE reconciliation_meta ADD COLUMN duplicate_summary BLOB;
                 ALTER TABLE reconciliation_meta ADD COLUMN pending_recovery INTEGER NOT NULL DEFAULT 0;
                 UPDATE reconciliation_meta SET pending_recovery = 2, duplicate_summary = zeroblob(2080);
                 INSERT INTO state(path, desired_oid, desired_shard_id)
                 VALUES ('first', zeroblob(32), 'gat.lock'), ('second', zeroblob(32), 'gat.lock');",
            )
            .unwrap();
        drop(store);
        let store = StateStore::open(&repo).unwrap();
        assert!(
            !store
                .conn
                .column_exists(None, "reconciliation_meta", "duplicate_summary")
                .unwrap()
        );
        assert!(
            store
                .conn
                .prepare(
                    "SELECT 1 FROM pragma_index_list('state')
                     WHERE name = 'state_by_desired_shard' AND partial"
                )
                .unwrap()
                .exists([])
                .unwrap()
        );
        assert_eq!(store.pending_recovery(), PendingRecovery::Files);
        store.set_pending_recovery(PendingRecovery::None).unwrap();
        let count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM state INDEXED BY state_by_oid_prefix
                 WHERE desired_oid = zeroblob(32)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn a_legacy_store_gains_a_recovery_checkpoint_only_on_writable_open() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = legacy_store(&repo, 2);
        store.set_validation_required(true).unwrap();
        drop(store);

        let preview = StateStore::open_if_exists(&repo).unwrap().unwrap();
        assert_eq!(preview.pending_recovery(), PendingRecovery::None);
        assert!(preview.validation_required());
        assert!(
            !preview
                .conn
                .column_exists(None, "reconciliation_meta", "pending_recovery")
                .unwrap()
        );
        drop(preview);

        let store = StateStore::open(&repo).unwrap();
        assert_eq!(store.pending_recovery(), PendingRecovery::None);
        store.set_pending_recovery(PendingRecovery::Files).unwrap();
        drop(store);
        let reopened = StateStore::open(&repo).unwrap();
        assert!(reopened.validation_required());
        assert_eq!(reopened.pending_recovery(), PendingRecovery::Files);
        reopened.finish_cache_rebuild().unwrap();
        assert_eq!(reopened.pending_recovery(), PendingRecovery::Files);
        reopened
            .set_pending_recovery(PendingRecovery::Cache)
            .unwrap();
        reopened.finish_cache_rebuild().unwrap();
        drop(reopened);
        let checked = StateStore::open_if_exists(&repo).unwrap().unwrap();
        assert!(checked.validation_required());
        assert_eq!(checked.pending_recovery(), PendingRecovery::None);
    }

    #[test]
    fn upgrading_replaces_old_lookup_indexes_and_preserves_materialized_proofs() {
        for (path_index, with_spelling_keys) in [(true, false), (true, true), (false, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
            let store = legacy_store(&repo, 2);
            store.conn.execute_batch(
                "INSERT INTO state(path, desired_oid, desired_shard_id, materialized_oid, materialized_proof)
                    VALUES('café', zeroblob(32), 'gat.lock', zeroblob(32), zeroblob(21));",
            ).unwrap();
            if !path_index {
                store
                    .conn
                    .execute_batch("DROP INDEX state_desired_path")
                    .unwrap();
            }
            if with_spelling_keys {
                store.conn.execute_batch(
                    "ALTER TABLE state ADD COLUMN unicode_key TEXT;
                     UPDATE state SET unicode_key = 'café';
                     CREATE INDEX state_by_desired_oid ON state(desired_oid, path);
                     CREATE INDEX state_by_path_spelling ON state(coalesce(unicode_key, path) COLLATE NOCASE);
                     CREATE INDEX state_missing_spelling_key ON state(path) WHERE unicode_key IS NULL;",
                ).unwrap();
            }
            drop(store);
            let read = crate::StateStore::open_if_exists(&repo).unwrap().unwrap();
            assert_eq!(
                read.conn
                    .column_exists(None, "state", "unicode_key")
                    .unwrap(),
                with_spelling_keys
            );
            let has_path_index = |conn: &Connection| {
                conn.prepare("SELECT 1 FROM sqlite_schema WHERE name = 'state_desired_path'")
                    .unwrap()
                    .exists([])
                    .unwrap()
            };
            assert_eq!(has_path_index(&read.conn), path_index);
            drop(read);

            let current = crate::StateStore::open(&repo).unwrap();
            let conn = &current.conn;
            assert_eq!(schema_version(conn).unwrap(), SCHEMA_VERSION);
            assert!(has_path_index(conn));
            assert!(!conn.column_exists(None, "state", "unicode_key").unwrap());
            let indexes = conn.prepare(
                "SELECT name FROM sqlite_schema WHERE type = 'index' AND tbl_name = 'state' ORDER BY name",
            ).unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
                .collect::<rusqlite::Result<Vec<_>>>().unwrap();
            assert_eq!(
                indexes,
                [
                    "state_by_desired_shard",
                    "state_by_oid_prefix",
                    "state_desired_path",
                    "state_dirty_path"
                ]
            );
            assert!(
                conn.prepare(
                    "SELECT 1 FROM state WHERE path = 'café' AND desired_oid = materialized_oid
                 AND desired_shard_id = 'gat.lock' AND materialized_proof = zeroblob(21)
                 AND stored_oid = X'' AND dirty = 0",
                )
                .unwrap()
                .exists([])
                .unwrap()
            );
        }
    }

    #[test]
    fn a_second_writer_rechecks_the_schema_after_the_first_upgrade() {
        for version in 1..SCHEMA_VERSION {
            let tmp = tempfile::tempdir().unwrap();
            let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
            let mut waiting = legacy_store(&repo, version).conn;
            let path = repo.materialized_db_path();
            assert_eq!(schema_version(&waiting).unwrap(), version);

            // The first writer commits between the other writer's initial
            // version read and its acquisition of the SQLite write lock.
            let first = StateStore::open(&repo).unwrap();
            first.set_pending_recovery(PendingRecovery::Files).unwrap();
            update_schema(&mut waiting, &path).unwrap();

            assert!(waiting.is_autocommit());
            assert_eq!(schema_version(&waiting).unwrap(), SCHEMA_VERSION);
            assert_eq!(
                RecoveryCheckpoint::load(&waiting, Schema::Current)
                    .unwrap()
                    .pending,
                PendingRecovery::Files
            );
        }
    }

    #[test]
    fn a_failed_upgrade_preserves_the_legacy_snapshot_for_retry() {
        let mut targets = crate::state::ReplacementTargets::default();
        targets.insert(&gat_core::oid::Oid::from_bytes([7; 32]));
        check_failed_upgrade(1, PendingRecovery::None);
        check_failed_upgrade(2, PendingRecovery::Cache);
        check_failed_upgrade(2, PendingRecovery::Replacements(targets));
    }

    fn check_failed_upgrade(version: i64, pending: PendingRecovery) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let old = legacy_store(&repo, version);
        old.conn.execute_batch(
            "INSERT INTO state(path, desired_oid, desired_shard_id, materialized_oid, materialized_proof)
             VALUES ('current', zeroblob(32), 'gat.lock', zeroblob(32), NULL),
                    ('changed', cast(hex(zeroblob(16)) AS BLOB), 'gat.lock', zeroblob(32), X'12'),
                    ('added', zeroblob(32), 'gat.lock', NULL, NULL),
                    ('retired', NULL, NULL, zeroblob(32), X'34');
             CREATE TABLE state_by_oid_prefix (sentinel TEXT);",
        ).unwrap();
        if pending != PendingRecovery::None {
            old.conn.execute_batch(
                "ALTER TABLE reconciliation_meta ADD COLUMN pending_recovery INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE reconciliation_meta ADD COLUMN pending_replacements BLOB;",
            ).unwrap();
            old.set_pending_recovery(pending).unwrap();
        }
        let rows = |store: &StateStore| {
            use rusqlite::types::Value;
            type Row = (String, Value, Value, Value, Value, bool);
            let mut query = store.conn.prepare(
                "SELECT path, desired_oid, desired_shard_id, materialized_oid, materialized_proof, dirty
                 FROM state ORDER BY path",
            ).unwrap();
            query
                .query_map([], |row| Row::try_from(row))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let original = rows(&old);
        // The name collision fails the last index build after the old
        // table has been dropped. The entire transaction must roll back.
        assert!(StateStore::open(&repo).is_err());
        assert_eq!(schema_version(&old.conn).unwrap(), version);
        assert_eq!(
            old.conn
                .column_exists(None, "reconciliation_meta", "exclude_proof")
                .unwrap(),
            version == 1
        );
        assert_eq!(rows(&old), original);
        old.conn
            .execute_batch("DROP TABLE state_by_oid_prefix")
            .unwrap();
        old.pin_snapshot().unwrap();
        let current = StateStore::open_for_cache_repair(&repo).unwrap().unwrap();
        assert_eq!(schema_version(&current.conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(current.pending_recovery(), old.pending_recovery());
        assert_eq!(rows(&current), original);
        assert_eq!(schema_version(&old.conn).unwrap(), version);
        assert_eq!(rows(&old), original);
        old.release_snapshot().unwrap();
        assert_eq!(rows(&old), original);
        for sql in [
            "UPDATE state SET materialized_oid = NULL WHERE path = 'current'",
            "UPDATE state SET desired_oid = zeroblob(32) WHERE path = 'changed'",
        ] {
            assert!(old.conn.execute(sql, []).is_err());
        }
    }

    #[test]
    fn multi_batch_upgrade_preserves_every_row_and_compacts_only_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let old = legacy_store(&repo, 2);
        let count = u32::from(MIGRATION_ROWS) * 2 + 1;
        old.conn.execute(
            "WITH RECURSIVE items(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM items WHERE n < ?1)
             INSERT INTO state(path, desired_oid, desired_shard_id, materialized_oid)
             SELECT printf('p%05d', n), zeroblob(32), 'gat.lock',
                    CASE WHEN n % 2 = 0 THEN zeroblob(32) ELSE cast(hex(zeroblob(16)) AS BLOB) END
             FROM items",
            [count],
        ).unwrap();
        drop(old);
        let upgraded = StateStore::open(&repo).unwrap();
        let actual: (u32, u32, u32) = upgraded
            .conn
            .query_row(
                "SELECT count(*), sum(stored_oid = X''), sum(dirty) FROM state",
                [],
                |row| row.try_into(),
            )
            .unwrap();
        assert_eq!(actual, (count, count / 2, count.div_ceil(2)));
    }

    #[test]
    fn an_empty_legacy_identity_cannot_become_a_match() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let old = legacy_store(&repo, 2);
        old.conn
            .execute_batch(
                "INSERT INTO state(path, desired_oid, desired_shard_id, materialized_oid)
             VALUES ('broken', zeroblob(32), 'gat.lock', X'')",
            )
            .unwrap();
        assert!(matches!(
            StateStore::open(&repo),
            Err(StateStoreError::InvalidRow { .. })
        ));
        assert_eq!(schema_version(&old.conn).unwrap(), 2);
    }

    #[test]
    fn failed_schema_initialization_rolls_back_and_can_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.sqlite3");
        let mut conn = Connection::open(&path).unwrap();
        configure(&conn).unwrap();
        // Force a failure part-way through initialization, after the
        // `state` table and its first indexes have been created.
        conn.execute_batch("CREATE TABLE state_by_desired_shard (sentinel TEXT);")
            .unwrap();

        assert!(ensure_current(&mut conn, &path).is_err());
        assert!(conn.is_autocommit());
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 0);
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(tables, ["state_by_desired_shard"]);

        conn.execute_batch("DROP TABLE state_by_desired_shard;")
            .unwrap();
        ensure_current(&mut conn, &path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM reconciliation_meta", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
        let synchronous: i64 = conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 2);
    }

    fn database() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn
    }

    fn rejects_check(conn: &Connection, sql: &str) {
        let error = conn.execute_batch(sql).unwrap_err();
        assert!(
            matches!(error, rusqlite::Error::SqliteFailure(code, _)
            if code.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_CHECK),
            "{error}"
        );
    }

    #[test]
    fn state_rejects_invalid_oid_types_widths_and_unpaired_columns() {
        let conn = database();
        for sql in [
            "INSERT INTO state(path, target_oid, desired_shard_id) VALUES('a', zeroblob(31), 'gat.lock')",
            "INSERT INTO state(path, target_oid, desired_shard_id) VALUES('a', zeroblob(33), 'gat.lock')",
            "INSERT INTO state(path, target_oid, desired_shard_id) VALUES('a', '01234567890123456789012345678901', 'gat.lock')",
            "INSERT INTO state(path, stored_oid) VALUES('a', zeroblob(31))",
            "INSERT INTO state(path, stored_oid) VALUES('a', zeroblob(33))",
            "INSERT INTO state(path, stored_oid) VALUES('a', X'')",
            "INSERT INTO state(path, target_oid, desired_shard_id, stored_oid) VALUES('a', zeroblob(32), 'gat.lock', zeroblob(32))",
            "INSERT INTO state(path, target_oid, desired_shard_id, stored_oid) VALUES('a', zeroblob(32), 'gat.lock', '')",
            "INSERT INTO state(path, stored_oid) VALUES('a', '01234567890123456789012345678901')",
            "INSERT INTO state(path, target_oid) VALUES('a', zeroblob(32))",
            "INSERT INTO state(path, desired_shard_id) VALUES('a', 'gat.lock')",
            "INSERT INTO state(path, materialized_proof) VALUES('a', zeroblob(25))",
        ] {
            rejects_check(&conn, sql);
        }
    }

    #[test]
    fn state_allows_valid_partial_states_and_atomic_clearing() {
        let conn = database();
        conn.execute_batch("INSERT INTO state(path, target_oid, desired_shard_id) VALUES('a', zeroblob(32), 'gat.lock');
            INSERT INTO state(path, stored_oid) VALUES('b', zeroblob(32));
            UPDATE state SET stored_oid = X'', materialized_proof = zeroblob(25) WHERE path = 'a';").unwrap();
        let dirty: i64 = conn
            .query_row("SELECT dirty FROM state WHERE path = 'a'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(dirty, 0);
        rejects_check(&conn, "UPDATE state SET target_oid = NULL WHERE path = 'a'");
        rejects_check(
            &conn,
            "UPDATE state SET target_oid = NULL, desired_shard_id = NULL WHERE path = 'a'",
        );
        rejects_check(&conn, "UPDATE state SET stored_oid = NULL WHERE path = 'a'");
        conn.execute_batch("UPDATE state SET target_oid = NULL, desired_shard_id = NULL, stored_oid = NULL, materialized_proof = NULL WHERE path = 'a';").unwrap();
    }

    #[test]
    fn metadata_rejects_invalid_hashes_and_incomplete_gitignore_records() {
        let conn = database();
        for sql in [
            "INSERT INTO lock_shards(shard_id, identity) VALUES('gat.lock', zeroblob(31))",
            "INSERT INTO lock_shards(shard_id, identity) VALUES('gat.lock', '01234567890123456789012345678901')",
            "UPDATE reconciliation_meta SET desired_fingerprint = zeroblob(31)",
            "UPDATE reconciliation_meta SET desired_fingerprint = '01234567890123456789012345678901'",
            "UPDATE reconciliation_meta SET gitignore_fingerprint = zeroblob(32)",
            "UPDATE reconciliation_meta SET gitignore_block_identity = zeroblob(32)",
            "UPDATE reconciliation_meta SET gitignore_proof = zeroblob(25)",
            "UPDATE reconciliation_meta SET gitignore_count = 1",
            "UPDATE reconciliation_meta SET gitignore_count = -1",
            "UPDATE reconciliation_meta SET gitignore_count = 0.5",
            "UPDATE reconciliation_meta SET validation_required = 2",
            "UPDATE reconciliation_meta SET pending_recovery = 3",
            "UPDATE reconciliation_meta SET gitignore_fingerprint = zeroblob(31), gitignore_block_identity = zeroblob(32)",
            "UPDATE reconciliation_meta SET gitignore_fingerprint = zeroblob(32), gitignore_block_identity = '01234567890123456789012345678901'",
        ] {
            rejects_check(&conn, sql);
        }
        conn.execute_batch("INSERT INTO lock_shards(shard_id, identity) VALUES('gat.lock', zeroblob(32));
            UPDATE reconciliation_meta SET gitignore_fingerprint = zeroblob(32), gitignore_block_identity = zeroblob(32), gitignore_count = 3;
            UPDATE reconciliation_meta SET gitignore_proof = zeroblob(25), validation_required = 1;
            UPDATE reconciliation_meta SET gitignore_fingerprint = NULL, gitignore_block_identity = NULL, gitignore_count = 0, gitignore_proof = NULL;").unwrap();
    }
}
