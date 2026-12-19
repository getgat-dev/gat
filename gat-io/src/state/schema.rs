use super::{BUSY_TIMEOUT_MS, Connection, Path, Result, StateResultExt, StateStoreError};

/// The schema version this build of `gat` writes and requires.
/// `PRAGMA user_version` is stamped with this value only once the schema
/// has been created (see [`check_schema_version`]), so a reader never
/// sees a version claiming more than what's actually there.
///
/// A version-`0` database is initialized to this schema. Any other
/// unsupported version fails closed instead of being migrated or discarded
/// and rebuilt; see [`check_schema_version`].
pub const SCHEMA_VERSION: i64 = 2;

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

fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS state (
             path              TEXT PRIMARY KEY,
             desired_oid       BLOB CHECK (
                 desired_oid IS NULL OR (typeof(desired_oid) = 'blob' AND length(desired_oid) = 32)
             ),
             desired_shard_id  TEXT,
             materialized_oid  BLOB CHECK (
                 materialized_oid IS NULL OR (typeof(materialized_oid) = 'blob' AND length(materialized_oid) = 32)
             ),
             materialized_proof BLOB CHECK (
                 materialized_proof IS NULL OR materialized_oid IS NOT NULL
             ),
             dirty INTEGER GENERATED ALWAYS AS (
                 CASE
                   WHEN desired_oid IS NULL AND materialized_oid IS NULL THEN 0
                   WHEN desired_oid IS NULL OR materialized_oid IS NULL THEN 1
                   WHEN desired_oid != materialized_oid THEN 1
                   ELSE 0
                 END
             ) STORED,
             CHECK ((desired_oid IS NULL) = (desired_shard_id IS NULL))
         ) WITHOUT ROWID;

         -- Content-identity catalog for each shard file currently backing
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
         CREATE TABLE IF NOT EXISTS lock_shards (
             shard_id      TEXT PRIMARY KEY,
             identity      BLOB NOT NULL CHECK (typeof(identity) = 'blob' AND length(identity) = 32),
             proof         BLOB
         ) WITHOUT ROWID;

         -- Single-row table (`id` fixed at 1) tracking two fingerprints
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
         CREATE TABLE IF NOT EXISTS reconciliation_meta (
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
         );

         INSERT OR IGNORE INTO reconciliation_meta (id, desired_fingerprint)
         VALUES (1, zeroblob(32));",
    )?;
    install_indexes(conn)
}

/// When the whole new lock is available, import it in primary-key order.
/// Incremental changes always retain their shard index and existing rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BulkImport {
    Fresh,
    Replace,
}

impl BulkImport {
    pub(super) fn plan(tx: &rusqlite::Transaction<'_>, incoming: usize) -> Result<Option<Self>> {
        if !tx
            .prepare_cached("SELECT 1 FROM state LIMIT 1")?
            .exists([])?
        {
            return Ok(Some(Self::Fresh));
        }

        // Rebuilding is worthwhile for large contractions. Probe only the
        // narrow indexes and leave sparse checkouts with large retirement
        // backlogs alone, since a rebuild would revisit all those rows.
        let threshold = i64::try_from(incoming.saturating_mul(2).max(4096)).unwrap_or(i64::MAX);
        if tx
            .prepare_cached("SELECT 1 FROM state WHERE desired_oid IS NOT NULL LIMIT 1 OFFSET ?1")?
            .exists([threshold - 1])?
            && !tx
                .prepare_cached(
                    "SELECT 1 FROM state WHERE desired_shard_id IS NULL LIMIT 1 OFFSET ?1",
                )?
                .exists([threshold / 2])?
        {
            Ok(Some(Self::Replace))
        } else {
            Ok(None)
        }
    }

    /// The caller's transaction owns both DDL and data. A failed write
    /// rolls back the original rows and indexes together.
    pub(super) fn run(
        self,
        tx: &rusqlite::Transaction<'_>,
        shards: usize,
        import: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        tx.execute_batch("DROP INDEX state_by_oid_prefix")
            .state_context("deferring the content index during import")?;
        // A single shard already arrives in (shard, path) order. For a
        // flat lock its index stays empty, saving an extra full table scan.
        if self == Self::Replace || shards > 1 {
            tx.execute_batch("DROP INDEX state_by_desired_shard")
                .state_context("deferring the shard index during import")?;
        }
        if self == Self::Replace {
            tx.execute_batch(
                "DROP INDEX state_desired_path;
                 DROP INDEX state_dirty_path;
                 DELETE FROM state WHERE materialized_oid IS NULL;
                 UPDATE state SET desired_oid = NULL, desired_shard_id = NULL
                 WHERE desired_oid IS NOT NULL;",
            )
            .state_context("retiring the previous desired state")?;
        }
        import()?;
        install_indexes(tx)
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

/// Version 2 stores share the same path keys and proof encoding. Keep
/// their data and checkpoints when updating derived lookup structures.
fn upgrade_metadata(conn: &Connection) -> Result<()> {
    // Older writers can recreate individual indexes on an existing store.
    // Only take a write lock if this store needs an upgrade.
    let indexes_current: bool = conn.query_row(
        "SELECT count(*) FILTER (WHERE partial AND name IN (
                    'state_desired_path', 'state_by_oid_prefix',
                    'state_by_desired_shard', 'state_dirty_path')) = 4
            AND count(*) FILTER (WHERE name IN (
                    'state_by_desired_oid', 'state_by_path_spelling',
                    'state_missing_spelling_key')) = 0
         FROM pragma_index_list('state')",
        [],
        |row| row.get(0),
    )?;
    if indexes_current
        && conn.column_exists(None, "reconciliation_meta", "pending_recovery")?
        && conn.column_exists(None, "reconciliation_meta", "pending_replacements")?
        && !conn.column_exists(None, "reconciliation_meta", "duplicate_summary")?
    {
        return Ok(());
    }

    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // Drop the large indexes first. Adding the checked column before
    // retiring them increases peak memory on large version 2 stores.
    tx.execute_batch(
        "DROP INDEX IF EXISTS state_by_desired_oid;
         DROP INDEX IF EXISTS state_by_path_spelling;
         DROP INDEX IF EXISTS state_missing_spelling_key;",
    )?;
    // The previous index has the same name but also stores the flat sentinel.
    let full_shard_index = tx
        .prepare(
            "SELECT 1 FROM pragma_index_list('state')
             WHERE name = 'state_by_desired_shard' AND NOT partial",
        )?
        .exists([])?;
    if full_shard_index {
        tx.execute_batch("DROP INDEX state_by_desired_shard")?;
    }
    if tx.column_exists(None, "state", "unicode_key")? {
        tx.execute_batch("ALTER TABLE state DROP COLUMN unicode_key")?;
    }
    // Another opener may have changed these columns while we waited.
    if tx.column_exists(None, "reconciliation_meta", "duplicate_summary")? {
        tx.execute_batch("ALTER TABLE reconciliation_meta DROP COLUMN duplicate_summary")?;
    }
    if !tx.column_exists(None, "reconciliation_meta", "pending_recovery")? {
        tx.execute_batch(
            "ALTER TABLE reconciliation_meta ADD COLUMN pending_recovery
             INTEGER NOT NULL DEFAULT 0 CHECK (pending_recovery IN (0, 1, 2))",
        )?;
    }
    if !tx.column_exists(None, "reconciliation_meta", "pending_replacements")? {
        tx.execute_batch("ALTER TABLE reconciliation_meta ADD COLUMN pending_replacements BLOB")?;
    }
    install_indexes(&tx)?;
    tx.commit()
        .state_context("committing state metadata upgrade")
}

/// Read `PRAGMA user_version`: `0` for a database file whose schema has
/// not been initialized yet.
pub(super) fn schema_version(conn: &Connection) -> Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .state_context("reading materialized-state schema version")
}

/// Initialize a version-`0` database in place; reject any other version
/// that is not exactly [`SCHEMA_VERSION`] rather than migrating,
/// discarding, rebuilding, or silently reinterpreting it.
pub(super) fn check_schema_version(conn: &Connection, db_path: &Path) -> Result<()> {
    match schema_version(conn)? {
        0 => {
            set_journal_mode_wal(conn, db_path)?;
            // Publish the entire schema and its version in one durable commit.
            // WAL selection must happen before entering the transaction.
            let tx = conn
                .unchecked_transaction()
                .state_context("beginning materialized-state schema initialization")?;
            create_schema(&tx)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .state_context("stamping materialized-state schema version")?;
            tx.commit()
                .state_context("committing materialized-state schema initialization")
        }
        SCHEMA_VERSION => upgrade_metadata(conn),
        found => Err(StateStoreError::UnsupportedSchemaVersion {
            path: db_path.to_path_buf(),
            found,
            expected: SCHEMA_VERSION,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let row = "INSERT INTO state(path, desired_oid, desired_shard_id)
                   VALUES ('file', zeroblob(32), 'gat.lock/01.tsv')";
        let tx = conn.transaction().unwrap();
        assert_eq!(BulkImport::plan(&tx, 1).unwrap(), Some(BulkImport::Fresh));
        let failure = BulkImport::Fresh.run(&tx, 2, || {
            assert_eq!(indexes(&tx), 2);
            tx.execute_batch(row)?;
            tx.execute_batch(row)?;
            Ok(())
        });
        assert!(failure.is_err());
        tx.rollback().unwrap();
        assert_eq!(indexes(&conn), 4);

        let tx = conn.transaction().unwrap();
        BulkImport::Fresh
            .run(&tx, 1, || {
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
             INSERT INTO state(path, desired_oid, desired_shard_id, materialized_oid)
             SELECT printf('file-%05d', n), zeroblob(32), 'gat.lock', zeroblob(32) FROM items;",
        )
        .unwrap();
        assert_eq!(BulkImport::plan(&tx, 8191).unwrap(), None);
        assert_eq!(BulkImport::plan(&tx, 1).unwrap(), Some(BulkImport::Replace));
        tx.execute_batch(
            "UPDATE state SET desired_oid = NULL, desired_shard_id = NULL WHERE path <= 'file-04096'",
        ).unwrap();
        assert_eq!(BulkImport::plan(&tx, 1).unwrap(), None);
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
            "INSERT INTO state(path, desired_oid, desired_shard_id, materialized_oid)
             VALUES ('file', zeroblob(32), 'gat.lock', zeroblob(32))",
        )
        .unwrap();
        assert_eq!(indexed(), 0);
        for shard in [Some("gat.lock/ab.tsv"), None, Some("gat.lock")] {
            conn.execute(
                "UPDATE state SET desired_shard_id = ?1,
                 desired_oid = CASE WHEN ?1 IS NOT NULL THEN materialized_oid END",
                [shard],
            )
            .unwrap();
            assert_eq!(indexed(), i64::from(shard != Some("gat.lock")));
        }
    }

    #[test]
    fn upgrading_preserves_interrupted_validation_and_indexes_existing_rows() {
        use crate::state::{PendingRecovery, StateStore};

        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let store = StateStore::open(&repo).unwrap();
        store
            .conn
            .execute_batch(
                "DROP INDEX state_by_desired_shard;
                 CREATE INDEX state_by_desired_shard ON state(desired_shard_id);
                 DROP INDEX state_by_oid_prefix;
                 ALTER TABLE reconciliation_meta ADD COLUMN duplicate_summary BLOB;
                 ALTER TABLE reconciliation_meta DROP COLUMN pending_replacements;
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
        use crate::state::{PendingRecovery, StateStore};

        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        store.set_validation_required(true).unwrap();
        store
            .conn
            .execute_batch("ALTER TABLE reconciliation_meta DROP COLUMN pending_recovery")
            .unwrap();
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
    fn old_lookup_indexes_are_retired_without_rebuilding_the_checkout() {
        for (path_index, with_spelling_keys) in [(true, false), (true, true), (false, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
            let store = crate::StateStore::open(&repo).unwrap();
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
            assert!(conn.prepare(
                "SELECT 1 FROM state WHERE path = 'café' AND desired_oid = materialized_oid
                 AND desired_shard_id = 'gat.lock' AND materialized_proof = zeroblob(21) AND dirty = 0",
            ).unwrap().exists([]).unwrap());
        }
    }

    #[test]
    fn failed_schema_initialization_rolls_back_and_can_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.sqlite3");
        let conn = Connection::open(&path).unwrap();
        configure(&conn).unwrap();
        // Force a failure part-way through initialization, after the
        // `state` table and its first indexes have been created.
        conn.execute_batch("CREATE TABLE state_by_desired_shard (sentinel TEXT);")
            .unwrap();

        assert!(check_schema_version(&conn, &path).is_err());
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
        check_schema_version(&conn, &path).unwrap();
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
            "INSERT INTO state(path, desired_oid, desired_shard_id) VALUES('a', zeroblob(31), 'gat.lock')",
            "INSERT INTO state(path, desired_oid, desired_shard_id) VALUES('a', zeroblob(33), 'gat.lock')",
            "INSERT INTO state(path, desired_oid, desired_shard_id) VALUES('a', '01234567890123456789012345678901', 'gat.lock')",
            "INSERT INTO state(path, materialized_oid) VALUES('a', zeroblob(31))",
            "INSERT INTO state(path, materialized_oid) VALUES('a', zeroblob(33))",
            "INSERT INTO state(path, materialized_oid) VALUES('a', '01234567890123456789012345678901')",
            "INSERT INTO state(path, desired_oid) VALUES('a', zeroblob(32))",
            "INSERT INTO state(path, desired_shard_id) VALUES('a', 'gat.lock')",
            "INSERT INTO state(path, materialized_proof) VALUES('a', zeroblob(25))",
        ] {
            rejects_check(&conn, sql);
        }
    }

    #[test]
    fn state_allows_valid_partial_states_and_atomic_clearing() {
        let conn = database();
        conn.execute_batch("INSERT INTO state(path, desired_oid, desired_shard_id) VALUES('a', zeroblob(32), 'gat.lock');
            INSERT INTO state(path, materialized_oid) VALUES('b', zeroblob(32));
            UPDATE state SET materialized_oid = zeroblob(32), materialized_proof = zeroblob(25) WHERE path = 'a';").unwrap();
        let dirty: i64 = conn
            .query_row("SELECT dirty FROM state WHERE path = 'a'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(dirty, 0);
        rejects_check(
            &conn,
            "UPDATE state SET desired_oid = NULL WHERE path = 'a'",
        );
        rejects_check(
            &conn,
            "UPDATE state SET materialized_oid = NULL WHERE path = 'a'",
        );
        conn.execute_batch("UPDATE state SET desired_oid = NULL, desired_shard_id = NULL, materialized_oid = NULL, materialized_proof = NULL WHERE path = 'a';").unwrap();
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
