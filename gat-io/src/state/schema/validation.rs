//! Checks shared by explicit state inspection and schema changes. Ordinary
//! opens of the current schema only read the recovery checkpoint.

use super::{Connection, GITIGNORE_METADATA, RecoveryCheckpoint, Result, SHARED_METADATA, Schema};
use crate::state::{ShardRowDecoder, StateResultExt, StateStoreError, decode_shard_id};
use gat_core::lexical_path::GatPathRef;
use rusqlite::types::ValueRef;

impl Schema {
    /// Validate the logical rows before changing their representation.
    /// Stream borrowed values, keeping no per-path data after the check.
    pub(in crate::state) fn validate(self, conn: &Connection) -> Result<RecoveryCheckpoint> {
        let checkpoint = self.validate_layout(conn)?;
        validate_shards(conn)?;
        validate_paths(conn)?;
        Ok(checkpoint)
    }

    /// SQLite's integrity check accepts missing tables, keys and singletons.
    /// Check these before and after a migration without a second ledger walk.
    pub(super) fn validate_layout(self, conn: &Connection) -> Result<RecoveryCheckpoint> {
        require_key(conn, "state", "path")?;
        require_key(conn, "lock_shards", "shard_id")?;
        require_key(conn, "reconciliation_meta", "id")?;
        require_columns(
            conn,
            "state",
            &[
                "desired_oid",
                "desired_shard_id",
                "materialized_oid",
                "materialized_proof",
                "dirty",
            ],
        )?;
        require_columns(conn, "lock_shards", &["identity", "proof"])?;
        require_columns(conn, "reconciliation_meta", SHARED_METADATA)?;
        if self.records_gitignore() {
            require_columns(conn, "reconciliation_meta", GITIGNORE_METADATA)?;
        }
        if self == Self::Current {
            require_columns(conn, "state", &["target_oid", "stored_oid"])?;
            require_columns(
                conn,
                "reconciliation_meta",
                &["pending_recovery", "pending_replacements"],
            )?;
        }
        let checkpoint = RecoveryCheckpoint::load(conn, self)?;
        if self.records_gitignore() {
            conn.query_row(
                "SELECT gitignore_proof FROM reconciliation_meta WHERE id = 1",
                [],
                |row| Ok(validate_proof(row.get_ref(0)?)),
            )
            .state_context("checking the .gitignore proof")??;
        }
        Ok(checkpoint)
    }
}

fn invalid(detail: impl Into<String>) -> StateStoreError {
    StateStoreError::InvalidRow {
        detail: detail.into(),
    }
}

fn require_key(conn: &Connection, table: &str, key: &str) -> Result<()> {
    // A composite key does not support Gat's single-column ON CONFLICT.
    let matches: bool = conn
        .query_row(
            "SELECT count(*) = 1 AND min(name) = ?2 FROM pragma_table_info(?1) WHERE pk > 0",
            (table, key),
            |row| row.get(0),
        )
        .state_context("checking state table keys")?;
    if !matches {
        return Err(invalid(format!("missing primary key {table}.{key}")));
    }
    Ok(())
}

fn require_columns(conn: &Connection, table: &str, columns: &[&str]) -> Result<()> {
    for &column in columns {
        if !conn.column_exists(None, table, column)? {
            return Err(invalid(format!("missing {table}.{column}")));
        }
    }
    Ok(())
}

// Unknown binary encodings are safe. The reader treats them as absent.
// Other SQLite storage classes would make that same read fail.
fn validate_proof(value: ValueRef<'_>) -> Result<()> {
    match value {
        ValueRef::Null | ValueRef::Blob(_) => Ok(()),
        _ => Err(invalid("invalid stat proof storage type")),
    }
}

fn validate_shards(conn: &Connection) -> Result<()> {
    let mut statement = conn.prepare("SELECT shard_id, identity, proof FROM lock_shards")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id = row
            .get_ref(0)?
            .as_str()
            .map_err(|_| invalid("invalid shard ID"))?;
        decode_shard_id(id, "stored shard id")?;
        if !matches!(row.get_ref(1)?, ValueRef::Blob(bytes) if bytes.len() == 32) {
            return Err(invalid("invalid shard identity"));
        }
        validate_proof(row.get_ref(2)?)?;
    }
    Ok(())
}

fn validate_paths(conn: &Connection) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT path, desired_shard_id, desired_oid, materialized_oid, materialized_proof FROM state",
    )?;
    let mut rows = statement.query([])?;
    let mut decoder = ShardRowDecoder::default();
    while let Some(row) = rows.next()? {
        let path = row
            .get_ref(0)?
            .as_str()
            .map_err(|_| invalid("invalid path encoding"))?;
        GatPathRef::parse_canonical(path).map_err(|_| invalid("invalid state path"))?;
        let shard = row
            .get_ref(1)?
            .as_str_or_null()
            .map_err(|_| invalid("invalid desired shard ID"))?;
        if let Some(id) = shard {
            decoder.decode_id(id)?;
        }
        if has_oid(row.get_ref(2)?)? != shard.is_some() {
            return Err(invalid("incomplete desired state"));
        }
        has_oid(row.get_ref(3)?)?;
        validate_proof(row.get_ref(4)?)?;
    }
    Ok(())
}

// Only the physical v3 stored_oid may be empty. An empty legacy identity
// must never acquire the meaning "matches the desired file".
fn has_oid(value: ValueRef<'_>) -> Result<bool> {
    match value {
        ValueRef::Null => Ok(false),
        ValueRef::Blob(bytes) if bytes.len() == 32 => Ok(true),
        _ => Err(invalid("invalid state content ID")),
    }
}
