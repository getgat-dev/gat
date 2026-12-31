//! Repository state and candidate discovery in `.gat/state/state.sqlite3`.
//! [`StateStore`] owns the schema and queries. Its readers pin a desired
//! generation so a path walk and any object lookups see the same lock.
//!
//! ## Derived data, never authoritative
//!
//! `gat.lock`, the working tree, and the cache hold the truth; this database
//! only remembers conclusions drawn from them. The desired half is a mirror
//! of `gat.lock`, reused while each lock file's size and modification time
//! are unchanged and re-read otherwise. The materialized half records what
//! Gat placed, so a later sync can prove a file by its metadata instead of
//! hashing it. Both shortcuts share one comparison and its known limit (see
//! `StatProof::matches`): a same-size rewrite that keeps the modification
//! time goes unnoticed, and the stale row is then acted on. No command may
//! read a row as a fact about the working tree without checking the file,
//! unless the user opted in with trust-state.
//! Deleting the database must cost only time: commands reach the same result
//! from an empty one, except that a file Gat placed at a path since dropped
//! from `gat.lock` is no longer known to be Gat's and is left in place.
//!
//! ## Schema and versioning
//!
//! Each row contains the desired and last materialized identities for
//! one path. `target_oid` holds the desired OID. `stored_oid` holds the
//! previous 32-byte OID, an empty blob when the two identities agree,
//! or NULL for an unmaterialized path. The virtual `desired_oid` and
//! `materialized_oid` columns expose full identities to readers.
//! Changing or retiring a desired OID must preserve the previous identity.
//! `dirty` is generated from the two logical identities using SQLite's
//! null-safe `IS NOT`. Removing the last half prunes the row.
//!
//! The first writable open upgrades version 1 or 2 in a single transaction.
//! Read-only opens keep using the original logical path columns. Only
//! version 2 and later have reconciliation records for the root `.gitignore`.
//!
//! `schema::install_indexes` defines the partial indexes used below.
//!
//! The shard index keeps retired paths under the null key even for flat
//! locks. A clean flat lock contributes no keys. The dirty index also
//! covers additions and replacements, which can vastly outnumber removals.
//! Dense walks use the primary table in path order. A bounded probe of
//! retired paths selects the active-path index for sparse walks.
//!
//! The six-byte prefix narrows an object lookup. Every query compares
//! the complete desired OID and filters paths by selection before offering
//! recovery candidates. A candidate still needs a verified content read
//! before it can populate the cache.
//!
//! `WITHOUT ROWID` avoids maintaining a second, redundant B-tree purely to
//! alias `path`, which is already the natural, unique key every lookup
//! and range scan here uses. OIDs are stored as their raw 32-byte blake3
//! digest (see [`gat_core::oid::Oid`]) rather than 64-character hex
//! text, halving the row's dominant column. `PRAGMA user_version` records
//! `SCHEMA_VERSION`; an unrecognised (larger) version fails closed with
//! an actionable error instead of silently trusting or resetting
//! whatever a newer `gat` wrote there.
//!
//! ## Query/mutation shapes
//!
//! Every mutation is one short, explicit transaction. Bulk upserts and
//! proof refreshes are chunked, set-based statements. Exact clears,
//! invalidations and moves reuse a prepared statement per path. Prefix
//! removals and repository moves match a tracked path or anything nested
//! under it using an explicit lexical byte-range (`path >= 'dir/' AND path
//! < 'dir0'`) rather than `LIKE`/`GLOB`, so `%`, `_`, backslashes, and case
//! are never reinterpreted -- `SQLite`'s default `BINARY` collation on
//! `TEXT` already compares raw bytes the same way Rust's `str::starts_with`
//! does, which is exactly the lexical, case-sensitive scope matching
//! [`gat_core::lexical_path::GatPath::is_or_under`] implements in memory.
//!
//! Because desired/materialized state share one row, every materialized
//! mutation (`apply_batch`, `remove_exact`)
//! and every desired-state mutation (`apply_shard_refresh`) updates
//! `dirty` as a side effect of the very same `UPDATE`/`INSERT` that
//! changes the half it touches, inside the very same transaction --
//! there is no separate "now go recompute dirty" pass or second commit
//! following it.

use crate::file_state::{StatProof, decode_stat_proof, encode_stat_proof};
use crate::lock::LockShardId;
#[cfg(test)]
use crate::lock::LockShardLevels;
use crate::repository_layout::RepositoryLayout;
use crate::sql::{
    for_sql_chunks, sql_chunk_size, sql_chunk_size_with_shared_binds, sql_placeholders,
};
use crate::worktree::FileIdentity;
use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::lock::{CanonicalDesiredIdentity, CanonicalShardId, Entry, EntryRef, Lock};
use gat_core::oid::Oid;
use rusqlite::{Connection, OpenFlags, params_from_iter};
use std::cell::RefCell;
use std::path::Path;

// Keep both constraints indexable when the range has an upper bound.
macro_rules! ordered_range_sql {
    ($source:literal, $columns:literal $(, $predicate:literal)?) => {
        (
            concat!("SELECT ",$columns," FROM ",$source," WHERE path >= ?1",
                    $(" AND ", $predicate,)? " ORDER BY path"),
            concat!("SELECT ",$columns," FROM ",$source," WHERE path >= ?1 AND path < ?2",
                    $(" AND ", $predicate,)? " ORDER BY path"),
        )
    };
}

mod desired;
mod error;
mod maintenance;
mod materialized;
mod movement;
mod observed;
mod query;
mod reconciliation;
mod recovery;
mod repository;
mod schema;
mod spelling;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub use self::spelling::CheckoutSpellings;

use self::error::{Result, StateResultExt};
pub use self::error::{StateSqlError, StateSqlErrorKind, StateStoreError};
pub use self::maintenance::{
    StateDatabaseHealth, StateMaintenanceError, count_stale_sidecars, inspect_database,
    inspect_database_for_repair, rebuild_atomically, remove_stale_sidecars,
};
#[cfg(any(test, feature = "test-support"))]
pub use self::maintenance::{
    create_stale_sidecar_for_test, current_schema_version_for_test, reset_database_for_test,
    set_schema_version_for_test,
};
use self::schema::{Schema, configure};

pub use self::observed::ObservedDesired;
pub(crate) use self::query::{CandidateBound, CopyQuery};
pub use self::query::{CheckoutRow, CheckoutRows, DesiredQuery, DesiredWalk, EarlierCopies};
#[cfg(test)]
use self::reconciliation::{ChangedShard, ChangedShardMeta, RefreshScope};
pub use self::reconciliation::{DesiredRefresh, DesiredRefreshError};
pub(crate) use self::reconciliation::{GitIgnoreRecord, RemovedShard, StoredShard};
use self::recovery::RecoveryCheckpoint;
pub(crate) use self::recovery::{PendingRecovery, ReplacementTargets};
pub use self::repository::{
    DesiredMutationOpenError, DesiredMutationSession, DesiredPublicationCause,
    DesiredPublicationError, DesiredStateOpenError, DesiredStateSession, GitIgnoreProof,
    GitIgnoreState, LockOutcome, MaterializationPreparationError, MountMutationSession,
    MountReplayResult, PinnedDesired, PreparedMaterialization, PreparedRepositoryMove,
    RemovalCheck,
};
#[cfg(any(test, feature = "test-support"))]
pub use self::repository::{load_materialized_for_test, record_materialized_for_test};
#[cfg(test)]
use crate::lock::ShardContentIdentity;

#[cfg(any(test, feature = "test-support"))]
pub fn shard_observation_for_test(
    store: &StateStore,
    shard_id: LockShardId,
) -> Result<Option<(crate::lock::ShardContentIdentity, bool)>> {
    Ok(store
        .all_shard_identities()?
        .remove(&shard_id)
        .map(|stored| (stored.identity, stored.proof.is_some())))
}

#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub const fn materialized_row_has_proof_for_test(row: &MaterializedRow) -> bool {
    row.proof.is_some()
}

#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn materialized_row_proof_matches_path_for_test(row: &MaterializedRow, path: &Path) -> bool {
    let Some(proof) = row.proof.as_ref() else {
        return false;
    };
    crate::file_state::observe_regular_file_no_follow(path)
        .is_some_and(|fresh| fresh.matches(proof))
}

#[cfg(any(test, feature = "test-support"))]
pub fn shard_ids_for_test(store: &StateStore) -> Result<Vec<LockShardId>> {
    let mut ids = store
        .all_shard_identities()?
        .into_keys()
        .collect::<Vec<_>>();
    ids.sort_unstable();
    Ok(ids)
}

/// Reuse fixed statements for exact-path cleanup of either state half.
/// Delete rows without an opposite half; otherwise clear the requested half.
fn clear_exact_paths_tx<'path>(
    tx: &rusqlite::Transaction<'_>,
    paths: impl IntoIterator<Item = &'path GatPath>,
    prune_sql: &str,
    clear_sql: &str,
) -> Result<()> {
    let mut prune = tx
        .prepare_cached(prune_sql)
        .state_context("preparing empty state-row cleanup")?;
    let mut clear = tx
        .prepare_cached(clear_sql)
        .state_context("preparing state-half cleanup")?;
    for path in paths {
        let removed = prune
            .execute([path.as_str()])
            .state_context("pruning emptied state row")?;
        if removed == 0 {
            clear
                .execute([path.as_str()])
                .state_context("clearing state half")?;
        }
    }
    Ok(())
}

/// How long a connection waits for another process's write lock before
/// giving up, so a busy database surfaces a bounded, actionable timeout
/// consistent with the repository's other persistence capabilities.
const BUSY_TIMEOUT_MS: u32 = 10_000;

/// A short-lived connection to `.gat/state/state.sqlite3`, opened at the
/// boundary of whichever command operation needs materialized state
/// (never held across a whole process's lifetime)
/// with the pragmas this CLI-shaped workload wants applied on every open.
#[derive(Debug)]
pub struct StateStore {
    conn: Connection,
    schema: Schema,
    /// `reconciliation_meta.validation_required`, loaded once when this
    /// store is opened and kept in sync by [`Self::set_validation_required`]
    /// so the normal sync path consults an in-memory value instead of
    /// querying on every sync.
    validation_required: bool,
    /// The database file and its stat when opened, if nothing but that stat
    /// can tell that its content changed. See [`Self::is_unchanged`].
    unlocked: Option<(std::path::PathBuf, StatProof)>,
    // The ordered planner borrows the store for its entire walk. Only the
    // owner of the mutation lock advances this checkpoint, between reads.
    pending_recovery: RefCell<PendingRecovery>,
}

/// One already-succeeded filesystem mutation pending persistence via
/// [`StateStore::apply_batch`]. Kept as an ordered enum (rather
/// than separate upsert/remove lists) so a batch can preserve the exact
/// order actions were applied in -- e.g. a file-to-directory transition
/// that removes an ancestor path before materializing a descendant must
/// not have its removal re-applied after the descendant's upsert.
#[derive(Clone)]
pub struct StateMutation(StateMutationKind);

#[derive(Clone)]
enum StateMutationKind {
    Upsert(MaterializedRow),
    RefreshStat {
        path: GatPath,
        proof: StatProof,
    },
    RemoveExact(GatPath),
    Rename {
        old: GatPath,
        new: GatPath,
        spelling_applied: bool,
    },
}

impl StateMutation {
    /// Only a new materialization claims the physical entry at a path.
    #[must_use]
    pub const fn claimed_path(&self) -> Option<&GatPath> {
        match &self.0 {
            StateMutationKind::Upsert(row) => Some(row.path()),
            _ => None,
        }
    }

    pub(crate) const fn upsert(row: MaterializedRow) -> Self {
        Self(StateMutationKind::Upsert(row))
    }

    pub(crate) const fn refresh_stat(path: GatPath, proof: StatProof) -> Self {
        Self(StateMutationKind::RefreshStat { path, proof })
    }

    #[must_use]
    pub const fn remove_exact(path: GatPath) -> Self {
        Self(StateMutationKind::RemoveExact(path))
    }

    /// Transfer the last managed identity to another spelling of the same
    /// file. Only validation at the destination can certify its current stat.
    #[must_use]
    pub(crate) const fn transfer_ownership(old: GatPath, new: GatPath) -> Self {
        Self(StateMutationKind::Rename {
            old,
            new,
            spelling_applied: false,
        })
    }

    pub(crate) const fn renamed(old: GatPath, new: GatPath) -> Self {
        Self(StateMutationKind::Rename {
            old,
            new,
            spelling_applied: true,
        })
    }
}

impl std::fmt::Debug for StateMutation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.0 {
            StateMutationKind::Upsert(_) => "upsert",
            StateMutationKind::RefreshStat { .. } => "refresh-stat",
            StateMutationKind::RemoveExact(_) => "remove-exact",
            StateMutationKind::Rename { .. } => "rename",
        };
        formatter
            .debug_struct("StateMutation")
            .field("kind", &kind)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct MaterializedRow {
    path: GatPath,
    oid: Oid,
    /// The optional stat proof (shared [`StatProof`] codec) that lets a
    /// later sync trust this path's materialized OID from a stat alone,
    /// or `None` when no reusable proof was recorded (a row whose file
    /// Gat cannot stat-trust).
    proof: Option<StatProof>,
}

impl MaterializedRow {
    #[must_use]
    pub const fn path(&self) -> &GatPath {
        &self.path
    }

    #[must_use]
    pub const fn oid(&self) -> Oid {
        self.oid
    }

    pub(crate) const fn proof(&self) -> Option<&StatProof> {
        self.proof.as_ref()
    }

    #[must_use]
    pub fn identity(&self) -> FileIdentity {
        self.into()
    }

    #[must_use]
    pub fn into_entry(self) -> Entry {
        Entry {
            path: self.path,
            oid: self.oid,
        }
    }

    /// A row whose file no stat can vouch for.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn for_test(path: GatPath, oid: Oid) -> Self {
        Self {
            path,
            oid,
            proof: None,
        }
    }

    pub(crate) fn from_entry(entry: Entry, proof: Option<StatProof>) -> Self {
        Self {
            path: entry.path,
            oid: entry.oid,
            proof,
        }
    }
}

impl std::fmt::Debug for MaterializedRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MaterializedRow")
            .field("path", &self.path)
            .field("oid", &self.oid)
            .finish_non_exhaustive()
    }
}

/// Decode one materialized-state row, validating the stored path/OID
/// rather than trusting whatever bytes are in the database -- a corrupted
/// or hand-edited row must fail loudly, not silently materialize/delete
/// the wrong content. A malformed or unknown `proof` BLOB
/// decodes as *absent* proof (never a fatal error), so gat simply falls
/// back to re-establishing identity by hash next time -- see
/// [`crate::file_state::decode_stat_proof`].
fn decode_row_raw(path: String, oid: &[u8], proof: Option<&[u8]>) -> Result<MaterializedRow> {
    let path = decode_path(path, "materialized-state row")?;
    Ok(MaterializedRow {
        oid: decode_oid(oid, path.as_borrowed(), "materialized-state row")?,
        path,
        proof: proof.and_then(decode_stat_proof),
    })
}

/// Decode one `SQLite` `TEXT` shard-ID column, wrapping the shared
/// [`LockShardId::parse_canonical`] decoder in the state-store's own
/// `InvalidRow` failure mode so every desired/reconciliation/query
/// call site reports a malformed shard ID the same way instead of
/// hand-rolling its own `map_err`. `context` names the column/row kind
/// being decoded (e.g. `"desired_shard_id"`, `"stored shard id"`) for
/// the resulting error detail.
fn decode_shard_id(raw: &str, context: &str) -> Result<LockShardId> {
    LockShardId::parse_canonical(raw).map_err(|source| StateStoreError::InvalidRow {
        detail: format!("decoding {context}: {source}"),
    })
}

/// Rows in path or shard order repeat a few shard spellings.
/// Cache only the last certified ID, and revalidate every spelling change.
#[derive(Default)]
struct ShardIdDecoder(Option<(CanonicalShardId, LockShardId)>);

impl ShardIdDecoder {
    fn decode(&mut self, raw: &str) -> Result<LockShardId> {
        if let Some((previous, id)) = &self.0
            && previous.as_str() == raw
        {
            return Ok(*id);
        }
        let id = decode_shard_id(raw, "desired_shard_id")?;
        self.0 = Some((id.canonical(), id));
        Ok(id)
    }
}

/// Decode one `SQLite` `TEXT` path column into a strictly-validated
/// [`GatPath`], wrapping [`GatPath::from_canonical_string`] in the
/// state-store's own `InvalidRow` failure mode so every call site
/// reports a malformed path the same way instead of hand-rolling its
/// own `map_err` (mirrors [`decode_shard_id`]'s role for shard IDs).
/// `context` names the column/row kind being decoded (e.g.
/// `"materialized-state row"`, `"directory-conflict row"`) for the
/// resulting error detail.
pub(crate) fn decode_path(raw: String, context: &str) -> Result<GatPath> {
    GatPath::from_canonical_string(raw).map_err(|source| invalid_path(context, source))
}

fn decode_path_ref<'a>(raw: &'a str, context: &str) -> Result<GatPathRef<'a>> {
    GatPathRef::parse_canonical(raw).map_err(|source| invalid_path(context, source))
}

fn invalid_path(
    context: &str,
    source: gat_core::lexical_path::LexicalPathError,
) -> StateStoreError {
    StateStoreError::InvalidRow {
        detail: format!("{context} has invalid path: {source}"),
    }
}

fn decode_oid(bytes: &[u8], path: GatPathRef<'_>, context: &str) -> Result<Oid> {
    bytes
        .try_into()
        .map(Oid::from_bytes)
        .map_err(|_| StateStoreError::InvalidRow {
            detail: format!(
                "{context} {:?}: invalid oid length {} (expected 32 bytes)",
                path.as_str(),
                bytes.len()
            ),
        })
}

fn invalid_column_type(
    row: &rusqlite::Row<'_>,
    index: usize,
    actual: rusqlite::types::Type,
) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(
        index,
        row.as_ref()
            .column_name(index)
            .expect("get_ref validated the column index")
            .to_owned(),
        actual,
    )
}

/// Borrow TEXT with the same type and UTF-8 diagnostics as `Row::get::<_, String>`.
fn text_column<'row>(row: &'row rusqlite::Row<'_>, index: usize) -> rusqlite::Result<&'row str> {
    match row.get_ref(index)? {
        rusqlite::types::ValueRef::Text(bytes) => {
            std::str::from_utf8(bytes).map_err(|error| rusqlite::Error::Utf8Error(index, error))
        }
        other => Err(invalid_column_type(row, index, other.data_type())),
    }
}

/// Borrow a BLOB while preserving the column-type error produced by `Row::get`.
fn blob_column<'row>(row: &'row rusqlite::Row<'_>, index: usize) -> rusqlite::Result<&'row [u8]> {
    let value = row.get_ref(index)?;
    value
        .as_blob()
        .map_err(|_| invalid_column_type(row, index, value.data_type()))
}

fn optional_blob_column<'row>(
    row: &'row rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<&'row [u8]>> {
    let value = row.get_ref(index)?;
    value
        .as_blob_or_null()
        .map_err(|_| invalid_column_type(row, index, value.data_type()))
}

fn decode_materialized_row(row: &rusqlite::Row<'_>) -> Result<MaterializedRow> {
    let path = row.get(0).state_context("reading materialized-state row")?;
    let oid = blob_column(row, 1).state_context("reading materialized-state row")?;
    let proof = optional_blob_column(row, 2).state_context("reading materialized-state row")?;
    decode_row_raw(path, oid, proof)
}

fn decode_desired_row<'a>(row: &'a rusqlite::Row<'_>) -> Result<EntryRef<'a>> {
    let path = text_column(row, 0).state_context("reading desired-state row")?;
    let oid = blob_column(row, 1).state_context("reading desired-state row")?;
    decode_desired_row_raw(path, oid)
}

fn decode_desired_row_raw<'a>(path: &'a str, oid: &[u8]) -> Result<EntryRef<'a>> {
    let path = decode_path_ref(path, "desired-state row")?;
    Ok(EntryRef {
        oid: decode_oid(oid, path, "desired-state row")?,
        path,
    })
}

/// Deduplicate before chunking so a key requested in separate SQL chunks
/// cannot reach an ordered merge twice. Only borrow the canonical text.
fn sorted_unique_paths<'a>(paths: impl IntoIterator<Item = &'a GatPath>) -> Vec<&'a str> {
    let mut keys: Vec<_> = paths.into_iter().map(GatPath::as_str).collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

#[cfg(any(test, feature = "test-support"))]
fn load_materialized_rows<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<MaterializedRow>> {
    let mut stmt = conn
        .prepare_cached(sql)
        .state_context("preparing materialized-state load query")?;
    let mut rows = stmt
        .query(params)
        .state_context("loading materialized state")?;
    let mut entries = Vec::new();
    while let Some(row) = rows
        .next()
        .state_context("reading materialized-state row")?
    {
        entries.push(decode_materialized_row(row)?);
    }
    Ok(entries)
}

/// One explicit desired-state write transaction. A refresh mirrors lock files
/// that already exist. Every other writer stages its rows, publishes the lock
/// files from that view, and commits only if the publication succeeded.
pub(crate) struct DesiredStateWrite<'a> {
    tx: rusqlite::Transaction<'a>,
}

impl DesiredStateWrite<'_> {
    fn commit(self) -> Result<()> {
        commit(self.tx)
    }
}

fn commit(tx: rusqlite::Transaction<'_>) -> Result<()> {
    tx.commit().state_context("committing a state change")
}

/// The half-open byte range `[path/, path0)` that contains exactly
/// every row nested under `path` (`path/...`), excluding `path` itself,
/// expressed as a lexical range instead of a wildcard pattern so `%`,
/// `_`, backslashes, casing, and Unicode in a real path are never
/// reinterpreted as pattern syntax. `/` (0x2F) is immediately followed
/// by `0` (0x30) in byte order, so `path + "0"` is the exclusive upper
/// bound of everything starting with `path + "/"`.
fn descendant_range(path: &str) -> (String, String) {
    (format!("{path}/"), format!("{path}0"))
}

/// Run `statement`, which ends where a condition on `path` belongs, for the
/// row of `path` and then for every row nested under it. Returns the number
/// of changed rows. Two single-range statements let SQLite change rows as it
/// scans; an `OR` of both makes an `UPDATE` collect every key first.
fn execute_in_subtree(
    tx: &rusqlite::Transaction<'_>,
    statement: &str,
    path: &GatPath,
    operation: &'static str,
) -> Result<usize> {
    let exact = tx
        .execute(&format!("{statement} path = ?1"), [path.as_str()])
        .state_context(operation)?;
    let nested = tx
        .execute(
            &format!("{statement} path >= ?1 AND path < ?2"),
            descendant_range(path.as_str()),
        )
        .state_context(operation)?;
    Ok(exact + nested)
}

impl StateStore {
    /// Observe the canonical identity of the complete live desired state,
    /// consulting an existing state database only as a best-effort stat
    /// accelerator. Missing, unreadable, stale, or malformed accelerator
    /// state falls back to authoritative lock bytes and never creates or
    /// mutates the database.
    ///
    /// This is the sole boundary coordinating the state catalog with live
    /// lock observation: callers receive only the semantic identity and
    /// cannot access prior shard rows or stat proofs.
    pub fn observe_canonical_identity(
        repo: &RepositoryLayout,
    ) -> crate::lock::Result<CanonicalDesiredIdentity> {
        let prior = Self::open_if_exists(repo).ok().flatten().and_then(|store| {
            let prior = store.all_shard_identities().ok()?;
            store.is_unchanged().then_some(prior)
        });
        match prior {
            Some(prior) => {
                crate::lock::current_desired_identity_with_prior(repo.root_path(), |shard_id| {
                    let stored = prior.get(&shard_id)?;
                    Some((stored.identity, stored.proof))
                })
            }
            None => crate::lock::current_desired_identity(repo.root_path()),
        }
    }

    /// Open (creating it if it doesn't exist yet) the materialized-state
    /// database for `repo`. Short-lived: callers open one of these at the
    /// start of an operation and let it drop at the end, rather than
    /// holding a connection across a whole process's lifetime.
    pub fn open(repo: &RepositoryLayout) -> Result<Self> {
        repo.local_directory().ensure()?;
        Self::open_at(&repo.materialized_db_path())
    }

    /// Open (creating it if it doesn't exist yet) the materialized-state
    /// database at an explicit path rather than one derived from a
    /// [`RepositoryLayout`]. Used by `gat system repair state`'s atomic rebuild: it
    /// builds and validates a complete replacement database at a
    /// same-directory sibling temp path -- never touching the live
    /// database until that replacement is fully built -- then publishes it
    /// with `crate::atomic::persist_with_retry`.
    pub(super) fn open_at(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| {
                StateStoreError::DirectoryUnavailable {
                    path: parent.to_path_buf(),
                    source,
                }
            })?;
        }
        let mut conn = Self::connect(db_path, OpenFlags::default())?;
        schema::ensure_current(&mut conn, db_path)?;
        Self::from_connection(conn, Schema::Current, None)
    }

    /// Begin a transaction that writes. Take the writer now: a transaction
    /// that has read before it first writes cannot wait for another writer
    /// and fails at once instead.
    fn begin_write(&mut self) -> Result<rusqlite::Transaction<'_>> {
        self.conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .state_context("beginning a state change")
    }

    /// Run `f` in one transaction and commit it only if `f` succeeds.
    fn write<T>(&mut self, f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self.begin_write()?;
        let out = f(&tx)?;
        commit(tx)?;
        Ok(out)
    }

    /// End the read transaction started by [`Self::pin_snapshot`], so this
    /// connection can write again.
    fn release_snapshot(&self) -> Result<()> {
        self.conn
            .execute_batch("ROLLBACK")
            .state_context("releasing desired-state snapshot")
    }

    /// Read once under the repository lock to pin this connection to the
    /// just-refreshed generation. A deferred transaction alone still lets
    /// a later writer commit before the first read establishes the snapshot.
    fn pin_snapshot(&self) -> Result<()> {
        self.conn
            .execute_batch("BEGIN DEFERRED")
            .state_context("beginning a pinned desired-state snapshot")?;
        // Any read against the schema pins the snapshot at the WAL frame
        // current right now -- an empty `state` table still pins it, since
        // the pin happens when the b-tree cursor opens, not when a row is
        // actually returned.
        self.conn
            .prepare("SELECT 1 FROM state LIMIT 1")
            .and_then(|mut stmt| stmt.exists([]))
            .state_context("pinning the desired-state snapshot")?;
        Ok(())
    }

    /// Keep a paged read on one generation, sharing an existing transaction
    /// when the caller already pinned the operation's desired snapshot.
    fn read_snapshot(&self) -> Result<Option<rusqlite::Transaction<'_>>> {
        self.conn
            .is_autocommit()
            .then(|| self.conn.unchecked_transaction())
            .transpose()
            .state_context("beginning a checkout snapshot")
    }

    /// Open the materialized-state database for `repo` if it already
    /// exists on disk *and* has readable state, returning `None`
    /// rather than creating it (see [`Self::open`]) when it doesn't. For
    /// strictly read-only callers such as `gat sync --dry-run`:
    /// a repo that has never been synced yet -- or whose `.gat/state`
    /// directory was removed -- has no materialized state at all, which is
    /// exactly what `None` here means to callers (an absent database is
    /// empty, not an error, and must never be created as a side effect of
    /// merely planning). A database whose schema was never initialized
    /// (`user_version` `0`) is likewise reported as `None` -- a writable
    /// [`Self::open`] would initialize it empty. Any other version this
    /// build does not support fails closed, the same as [`Self::open`].
    ///
    /// Creates and changes no file, and works on a read-only volume. Rows
    /// read outside the repository lock count only if [`Self::is_unchanged`]
    /// still holds afterwards.
    pub fn open_if_exists(repo: &RepositoryLayout) -> Result<Option<Self>> {
        let db_path = repo.materialized_db_path();
        if !Self::database_exists(&db_path)? {
            return Ok(None);
        }
        let (mut conn, opened) = crate::sql::open_without_writing(&db_path).map_err(|source| {
            StateStoreError::OpenFailed {
                path: db_path.clone(),
                source: StateSqlError::from_sqlite(source),
            }
        })?;
        configure(&conn)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
        let Some(schema) = schema::open_existing(&mut conn, &db_path, flags)? else {
            return Ok(None);
        };
        Self::from_connection(conn, schema, opened.map(|opened| (db_path, opened))).map(Some)
    }

    /// Whether the rows read so far come from a single version of the
    /// database. Only a store from [`Self::open_if_exists`] can answer no.
    #[must_use]
    pub fn is_unchanged(&self) -> bool {
        self.unlocked
            .as_ref()
            .is_none_or(|(path, opened)| crate::sql::is_unchanged(path, opened))
    }

    /// Pin an existing, read-only ledger to the generation visible under the
    /// caller's repository lock. Missing or uninitialized state stays absent.
    ///
    /// Without that lock, a writer that closes the database deletes the files
    /// this open relies on or rewrites pages under it. That passes at once, so
    /// a failure to read counts only if it persists.
    pub fn open_pinned_if_exists(repo: &RepositoryLayout) -> Result<Option<Self>> {
        crate::sql::retry_disturbed(
            || {
                let store = Self::open_if_exists(repo)?;
                if let Some(store) = &store {
                    store.pin_snapshot()?;
                }
                Ok(store)
            },
            |opened| {
                !matches!(
                    opened,
                    Err(StateStoreError::OpenFailed { .. }
                        | StateStoreError::QueryFailed { .. }
                        | StateStoreError::InvalidRow { .. })
                )
            },
        )
    }

    /// Cache repair can work without a ledger, including a database that
    /// SQLite identifies as corrupt. If the ledger is healthy, check that
    /// we can retire disproved shortcuts before reading any working files.
    /// Never hold a write transaction across hashing or cache publication.
    pub fn open_for_cache_repair(repo: &RepositoryLayout) -> Result<Option<Self>> {
        let opened = Self::open_existing_writable(repo);
        match opened {
            Err(
                StateStoreError::OpenFailed { source, .. }
                | StateStoreError::QueryFailed { source, .. },
            ) if source.kind() == StateSqlErrorKind::Corrupt => Ok(None),
            Ok(Some(store)) => {
                store.check_writable()?;
                Ok(Some(store))
            }
            other => other,
        }
    }

    fn check_writable(&self) -> Result<()> {
        // SQLite can silently fall back to a read-only connection and
        // even allow BEGIN IMMEDIATE in WAL mode. A zero-row write checks
        // the actual operation and releases the writer immediately.
        self.conn
            .execute("UPDATE state SET materialized_proof = NULL WHERE 0", [])
            .map(|_| ())
            .state_context("checking write access to materialized state")
    }

    fn database_exists(db_path: &Path) -> Result<bool> {
        db_path
            .try_exists()
            .map_err(|source| StateStoreError::DirectoryUnavailable {
                path: db_path.to_path_buf(),
                source,
            })
    }

    fn open_existing_writable(repo: &RepositoryLayout) -> Result<Option<Self>> {
        let db_path = repo.materialized_db_path();
        if !Self::database_exists(&db_path)? {
            return Ok(None);
        }
        repo.local_directory().ensure()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
        let mut conn = Self::connect(&db_path, flags)?;
        let Some(schema) = schema::open_existing(&mut conn, &db_path, flags)? else {
            return Ok(None);
        };
        Self::from_connection(conn, schema, None).map(Some)
    }

    fn connect(db_path: &Path, flags: OpenFlags) -> Result<Connection> {
        let conn = Connection::open_with_flags(db_path, flags).map_err(|source| {
            StateStoreError::OpenFailed {
                path: db_path.to_path_buf(),
                source: StateSqlError::from_sqlite(source),
            }
        })?;
        // Check before configuring WAL. A read-only fallback can otherwise
        // create read-only sidecars that outlive the access problem.
        if conn
            .is_readonly(rusqlite::MAIN_DB)
            .state_context("checking state access mode")?
        {
            return Err(StateStoreError::DirectoryUnavailable {
                path: db_path.to_path_buf(),
                source: std::io::ErrorKind::PermissionDenied.into(),
            });
        }
        configure(&conn)?;
        Ok(conn)
    }

    fn from_connection(
        conn: Connection,
        schema: Schema,
        unlocked: Option<(std::path::PathBuf, StatProof)>,
    ) -> Result<Self> {
        let checkpoint = RecoveryCheckpoint::load(&conn, schema)?;
        Ok(Self {
            conn,
            schema,
            validation_required: checkpoint.validation_required,
            unlocked,
            pending_recovery: RefCell::new(checkpoint.pending),
        })
    }

    /// Whether `gat system repair state` destructively rebuilt this
    /// database's materialized ledger without being able to prove the
    /// freshly reset (empty) ledger still reflects the working tree --
    /// see [`Self::set_validation_required`]. Cached at open
    /// time (see the field doc), so reading this never touches `SQLite`.
    pub const fn validation_required(&self) -> bool {
        self.validation_required
    }

    /// Persist (and update the cached copy of) `validation_required`.
    /// `gat system repair state` sets this to `true` in the same publish
    /// as a destructive materialized-ledger rebuild; a full, unrestricted,
    /// clean `ReconciliationPolicy::Validate` sync sets it back to `false` once it
    /// has re-established trust (`gat_engine::SyncPass`).
    pub fn set_validation_required(&mut self, value: bool) -> Result<()> {
        self.conn
            .execute(
                "UPDATE reconciliation_meta SET validation_required = ?1 WHERE id = 1",
                [i64::from(value)],
            )
            .state_context("updating materialized-state validation-required flag")?;
        self.validation_required = value;
        Ok(())
    }

    /// Fold the WAL back into the main database file and truncate it, so
    /// the temp path a rebuild was staged at is a single, self-contained
    /// file before `crate::atomic::persist_with_retry` publishes it --
    /// the live path must never end up paired with a stale/foreign `-wal`
    /// sidecar left over from the replacement's construction.
    pub fn checkpoint_and_truncate_wal(&self) -> Result<()> {
        // SQLite reports a blocked checkpoint in the result row.
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, bool>(0)
            })
            .and_then(|blocked| {
                if blocked {
                    Err(crate::sql::busy())
                } else {
                    Ok(())
                }
            })
            .state_context("checkpointing rebuilt materialized-state database")
    }

    /// Test-only: override this connection's `busy_timeout`. Production
    /// code never needs this (the default is always appropriate); tests
    /// that intentionally attempt a checkpoint they *expect* to be
    /// blocked by a pinned reader use this to make `SQLite` fail fast
    /// instead of busy-waiting out the full (production, 10s) default.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_busy_timeout_ms_for_test(&self, ms: u32) -> Result<()> {
        self.conn
            .pragma_update(None, "busy_timeout", ms)
            .state_context("setting test busy_timeout")
    }
}

#[cfg(test)]
fn fixture_rows(entries: Vec<Entry>) -> crate::lock::EvidenceRows<'static> {
    crate::lock::EvidenceRows::Validated(
        gat_core::lock::validated::ValidatedLockFile::from_owned(Lock { entries }.to_string())
            .unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_layout::RepositoryLayout as Repo;
    use gat_core::selection::Selection;

    fn git_repo() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn shard_decoder_revalidates_a_changed_spelling() {
        let mut decoder = ShardIdDecoder::default();
        let valid = "gat.lock/aa.tsv";
        let id = LockShardId::parse_canonical(valid).unwrap();
        assert_eq!(decoder.decode(valid).unwrap(), id);
        assert_eq!(decoder.decode(valid).unwrap(), id);
        assert!(matches!(
            decoder.decode("gat.lock/az.tsv"),
            Err(StateStoreError::InvalidRow { .. })
        ));
    }

    #[test]
    fn cache_repair_checks_for_a_busy_writer_without_holding_a_transaction() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_owned());
        let mut writer = StateStore::open(&repo).unwrap();
        let repair = StateStore::open_for_cache_repair(&repo).unwrap().unwrap();
        repair.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let tx = writer
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert!(matches!(
            repair.check_writable(),
            Err(StateStoreError::QueryFailed { source, .. }) if source.kind() == StateSqlErrorKind::Busy
        ));
        tx.rollback().unwrap();
        repair.check_writable().unwrap();
        assert!(repair.conn.is_autocommit());
    }

    #[test]
    fn cache_repair_rejects_sqlite_read_only_fallback() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_owned());
        StateStore::open(&repo).unwrap();
        let readonly = StateStore::open_if_exists(&repo).unwrap().unwrap();
        assert!(matches!(
            readonly.check_writable(),
            Err(StateStoreError::QueryFailed { source, .. })
                if source.kind() == StateSqlErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn cache_repair_never_publishes_files_with_unknown_priors_after_a_query_error() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_owned());
        let store = StateStore::open(&repo).unwrap();
        store.conn.execute_batch("DROP TABLE state").unwrap();
        let entries = [Entry {
            path: gp("copy"),
            oid: Oid::from_bytes(*blake3::hash(b"payload").as_bytes()),
        }];
        std::fs::write(tmp.path().join("copy"), b"payload").unwrap();
        let root = repo.resolve_cache_root(None);
        let batch = root.open_client().repair_files(
            repo.worktree_client().source(),
            &[&entries.each_ref().map(Entry::as_borrowed)],
            Some(&store),
            |_| panic!("a failed query cannot complete a search"),
        );
        assert!(matches!(
            batch.state_error,
            Some(StateStoreError::QueryFailed { .. })
        ));
        assert!(batch.results.is_empty());
        assert!(!root.presence().contains(&entries[0].oid));
    }

    fn gp(path: &str) -> gat_core::lexical_path::GatPath {
        gat_core::lexical_path::GatPath::parse_canonical(path.trim_end_matches('/')).unwrap()
    }

    /// Parse a canonical shard-id literal (`"gat.lock"` or
    /// `"gat.lock/xx/.../yy.tsv"`) used throughout these fixtures.
    fn sid(raw: &str) -> LockShardId {
        LockShardId::parse_canonical(raw).unwrap()
    }

    /// A depth-2 [`LockShardId`] derived deterministically from `i`,
    /// distinct for every distinct `i` in `0..65536` -- for fixtures that
    /// just need many unique shard ids (e.g. large-N refresh tests) and
    /// don't care about the id's relationship to any real path.
    fn nsid(i: u32) -> LockShardId {
        debug_assert!(i < 1 << 16, "nsid only covers 0..65536 at depth 2");
        let b = u16::try_from(i).unwrap().to_be_bytes();
        sid(&format!("gat.lock/{:02x}/{:02x}.tsv", b[0], b[1]))
    }

    fn entry(path: &str, byte: u8, _size: u64) -> Entry {
        Entry {
            path: gp(path),
            oid: Oid::from_bytes([byte; 32]),
        }
    }

    fn stat_proof(size: u64, mtime_secs: i64) -> StatProof {
        StatProof::for_test(size, mtime_secs, 0)
    }

    fn in_scope(scope: &str) -> Selection {
        Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Path(gp(scope)),
            Vec::new(),
            Vec::new(),
        )
    }

    fn materialized_paths(store: &StateStore, selection: &Selection) -> Vec<String> {
        store
            .with_materialized_rows(selection, |mut rows| -> Result<_> {
                let mut paths = Vec::new();
                while let Some(row) = rows.next()? {
                    paths.push(row.path().to_string());
                }
                Ok(paths)
            })
            .unwrap()
    }

    fn seed_desired_shard(
        store: &mut StateStore,
        shard_id: LockShardId,
        byte: u8,
        entries: Vec<Entry>,
    ) {
        let proof = Some(crate::file_state::StatProof::for_test(
            entries.len() as u64,
            i64::from(byte),
            0,
        ));
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![ChangedShard {
                    meta: ChangedShardMeta {
                        shard_id,
                        prior_identity: None,
                        identity: ShardContentIdentity::from_bytes([byte; 32]),
                        proof,
                    },
                    entries: fixture_rows(entries),
                }],
                &[],
                &[],
            )
            .unwrap();
    }

    // Exercise exact and descendant ranges together, including a combination
    // of paths that cannot occur in a valid lock.
    fn seed_overlapping_desired_paths(store: &mut StateStore) {
        store
            .upsert_desired_for_test(
                &[
                    entry("data", 1, 1),
                    entry("data/a.bin", 2, 2),
                    entry("data/nested/b.bin", 3, 3),
                    entry("data.bin", 4, 4),
                ],
                LockShardLevels::FLAT,
            )
            .unwrap();
    }

    fn seed_published_desired(
        repo: &Repo,
        store: &mut StateStore,
        entries: Vec<Entry>,
        levels: LockShardLevels,
    ) {
        let lock = Lock { entries };
        let evidence =
            crate::lock::LockStore::publish_complete_with_evidence(repo, &lock, levels).unwrap();
        store.apply_full_lock_evidence(evidence).unwrap();
    }

    #[test]
    fn opening_a_fresh_repo_creates_an_empty_database() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let store = StateStore::open(&repo).unwrap();
        assert!(store.load_all().unwrap().entries.is_empty());
        assert!(repo.materialized_db_path().exists());
    }

    #[test]
    fn opening_a_fresh_repo_enables_wal_journal_mode() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let store = StateStore::open(&repo).unwrap();
        let mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn upsert_then_load_round_trips_one_row() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let e = entry("a.bin", 0xab, 5);
        store.upsert_many(std::slice::from_ref(&e)).unwrap();
        assert_eq!(
            store.load_all().unwrap().entries,
            vec![entry("a.bin", 0xab, 0)]
        );
    }

    #[test]
    fn upsert_many_handles_a_large_batch_across_chunk_boundaries() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let entries: Vec<Entry> = (0..(sql_chunk_size(3) * 2 + 7))
            .map(|i| {
                entry(
                    &format!("f{i:06}.bin"),
                    (i % 256).to_le_bytes()[0],
                    i as u64,
                )
            })
            .collect();
        store.upsert_many(&entries).unwrap();
        let loaded = store.load_all().unwrap().entries;
        assert_eq!(loaded.len(), entries.len());
    }

    #[test]
    fn upsert_updates_an_existing_row() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        store.upsert_many(&[entry("a.bin", 1, 1)]).unwrap();
        store.upsert_many(&[entry("a.bin", 2, 2)]).unwrap();
        let loaded = store.load_all().unwrap().entries;
        assert_eq!(loaded, vec![entry("a.bin", 2, 0)]);
    }

    #[test]
    fn apply_batch_refresh_stat_updates_large_runs_without_touching_desired_only_rows() {
        for count in [100usize, 1_000, 10_000] {
            let tmp = git_repo();
            let repo = Repo::at(tmp.path().to_path_buf());
            let mut store = StateStore::open(&repo).unwrap();
            let materialized_entries: Vec<Entry> = (0..count)
                .map(|i| {
                    entry(
                        &format!("m{i:06}.bin"),
                        (i % 256).to_le_bytes()[0],
                        i as u64,
                    )
                })
                .collect();
            store.upsert_many(&materialized_entries).unwrap();
            seed_desired_shard(
                &mut store,
                sid("gat.lock/aa.tsv"),
                9,
                vec![entry("desired-only.bin", 3, 3)],
            );

            let ops: Vec<StateMutation> = materialized_entries
                .iter()
                .enumerate()
                .map(|(i, entry)| {
                    StateMutation::refresh_stat(
                        entry.path.clone(),
                        stat_proof(i as u64 + 10, i as i64 + 100),
                    )
                })
                .collect();
            store.apply_batch(&ops).unwrap();

            let refreshed = store.load_all_raw().unwrap();
            assert_eq!(refreshed.len(), materialized_entries.len());
            for (i, row) in refreshed.iter().enumerate() {
                assert_eq!(row.proof, Some(stat_proof(i as u64 + 10, i as i64 + 100)));
            }
            let desired_only_proof: Option<Vec<u8>> = store
                .conn
                .query_row(
                    "SELECT materialized_proof FROM state WHERE path = 'desired-only.bin'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(desired_only_proof.is_none(), "count={count}");
        }
    }

    #[test]
    fn materialized_rows_stream_in_path_order_with_their_proofs() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let rows = ["a.bin", "dir/b.bin", "dir/nested/c.bin"].map(|path| MaterializedRow {
            path: gp(path),
            oid: Oid::from_bytes([1; 32]),
            proof: Some(stat_proof(42, 1000)),
        });
        store.upsert_rows(&rows).unwrap();

        let streamed = store
            .with_materialized_rows(&Selection::root(), |mut stream| -> Result<_> {
                let mut collected = Vec::new();
                while let Some(row) = stream.next()? {
                    collected.push(row);
                }
                Ok(collected)
            })
            .unwrap();
        assert_eq!(streamed, rows);
    }

    #[test]
    fn a_materialized_scope_selects_its_path_and_descendants_literally() {
        let paths = [
            "Data/ßeta.bin",
            "Data/ßeta/nested.bin",
            "a%b.bin",
            "a_b.bin",
            "data",
            "data%/a.bin",
            "data.bin",
            "data.bin.bak",
            "data.bin/nested",
            "data/a.bin",
            "data/nested/b.bin",
            "data/ßeta.bin",
            "data_/b.bin",
            "database.bin",
        ];
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        store
            .upsert_many(&paths.map(|path| entry(path, 1, 1)))
            .unwrap();
        assert_eq!(materialized_paths(&store, &Selection::root()), paths);

        let expected: [(&str, &[&str]); 10] = [
            (
                "data",
                &["data", "data/a.bin", "data/nested/b.bin", "data/ßeta.bin"],
            ),
            ("data.bin", &["data.bin", "data.bin/nested"]),
            ("Data", &["Data/ßeta.bin", "Data/ßeta/nested.bin"]),
            ("Data/ßeta.bin", &["Data/ßeta.bin"]),
            ("data%", &["data%/a.bin"]),
            ("data_", &["data_/b.bin"]),
            ("a%b.bin", &["a%b.bin"]),
            ("a%b", &[]),
            ("a_b", &[]),
            ("missing", &[]),
        ];
        for (scope, expected) in expected {
            assert_eq!(
                materialized_paths(&store, &in_scope(scope)),
                expected,
                "{scope}"
            );
        }
    }

    #[test]
    fn desired_scope_query_matches_exact_path_prefix_and_full_scan_semantics() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        seed_overlapping_desired_paths(&mut store);

        assert_eq!(
            store
                .desired_rows(DesiredQuery::scope(&gp("data")))
                .unwrap()
                .into_iter()
                .map(|e| e.path)
                .collect::<Vec<_>>(),
            vec!["data", "data/a.bin", "data/nested/b.bin"]
        );
        assert_eq!(
            store
                .desired_rows(DesiredQuery::scope(&gp("data.bin")))
                .unwrap()
                .into_iter()
                .map(|e| e.path)
                .collect::<Vec<_>>(),
            vec!["data.bin"]
        );
        assert_eq!(
            store.desired_rows(DesiredQuery::all()).unwrap(),
            store.load_desired_as_lock().unwrap().entries
        );

        for scope in [Some("data"), Some("data/"), Some("data.bin"), None] {
            let expected = store
                .desired_rows(DesiredQuery::in_scope(scope.map(gp).as_ref()))
                .unwrap();
            let streamed = store
                .with_desired_rows(
                    DesiredQuery::in_scope(scope.map(gp).as_ref()),
                    |mut rows| -> Result<Vec<Entry>> {
                        let mut collected = Vec::new();
                        while let Some(row) = rows.next()? {
                            collected.push(row);
                        }
                        Ok(collected)
                    },
                )
                .unwrap();
            assert_eq!(
                streamed, expected,
                "scope {scope:?} desired cursor mismatch"
            );
        }
    }

    /// A malformed row (bad OID length) discovered part-way through a
    /// cursor scan must still fail loudly, exactly like
    /// [`decode_row_rejects_wrong_oid_length`] does for the collected
    /// `Vec` path -- the streaming path is not allowed to silently skip or
    /// truncate at the bad row.
    #[test]
    fn with_materialized_rows_propagates_a_malformed_row_error() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let store = StateStore::open(&repo).unwrap();
        test_support::insert_raw_materialized_row(&repo.materialized_db_path(), "a.bin", &[0; 31]);

        let result = store.with_materialized_rows(
            &gat_core::selection::Selection::root(),
            |mut rows| -> Result<usize> {
                let mut seen = 0usize;
                while rows.next()?.is_some() {
                    seen += 1;
                }
                Ok(seen)
            },
        );
        assert!(
            result.is_err(),
            "a malformed row must fail the whole scan rather than being skipped"
        );
    }

    #[test]
    fn remove_exact_only_removes_named_paths() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        store
            .upsert_many(&[entry("a.bin", 1, 1), entry("dir/b.bin", 2, 2)])
            .unwrap();
        store.remove_exact(&[gp("a.bin")]).unwrap();
        let loaded = store.load_all().unwrap().entries;
        assert_eq!(loaded, vec![entry("dir/b.bin", 2, 0)]);
    }

    #[test]
    fn exact_cleanup_preserves_the_other_half_and_rolls_back_partial_failure() {
        for clear_desired in [false, true] {
            let tmp = git_repo();
            let repo = Repo::at(tmp.path().to_path_buf());
            let mut store = StateStore::open(&repo).unwrap();
            let orphan = entry("a", 1, 1);
            let shared = entry("b", 2, 1);
            let opposite = entry("c", 3, 1);
            let orphan_rows = [orphan, shared.clone()];
            let opposite_rows = [shared, opposite];
            let (desired, materialized) = if clear_desired {
                (orphan_rows, opposite_rows)
            } else {
                (opposite_rows, orphan_rows)
            };
            store
                .upsert_desired_for_test(&desired, crate::lock::LockShardLevels::FLAT)
                .unwrap();
            store.upsert_many(&materialized).unwrap();
            let before_desired = store.load_desired_as_lock().unwrap();
            let before_materialized = store.load_all().unwrap();
            let paths = [gp("a"), gp("b"), gp("a"), gp("missing"), gp("c")];
            let clear = |store: &mut StateStore| -> Result<()> {
                if clear_desired {
                    store.desired_write(|desired| desired.stage_removals(&paths, &[]).map(drop))
                } else {
                    store.remove_exact(&paths)
                }
            };
            store
                .conn
                .execute_batch(
                    "CREATE TRIGGER reject_cleanup BEFORE UPDATE ON state
                 WHEN OLD.path = 'b' BEGIN SELECT RAISE(ABORT, 'cleanup failure'); END;",
                )
                .unwrap();
            assert!(clear(&mut store).is_err());
            assert_eq!(store.load_desired_as_lock().unwrap(), before_desired);
            assert_eq!(store.load_all().unwrap(), before_materialized);
            store
                .conn
                .execute_batch("DROP TRIGGER reject_cleanup")
                .unwrap();
            clear(&mut store).unwrap();
            clear(&mut store).unwrap();
            let after_desired = store.load_desired_as_lock().unwrap().entries;
            let after_materialized = store.load_all().unwrap().entries;
            if clear_desired {
                assert!(after_desired.is_empty());
                assert_eq!(after_materialized, before_materialized.entries);
            } else {
                assert_eq!(after_desired, before_desired.entries);
                assert!(after_materialized.is_empty());
            }
            let empty: i64 = store.conn.query_row(
                "SELECT count(*) FROM state WHERE desired_oid IS NULL AND materialized_oid IS NULL",
                [], |row| row.get(0),
            ).unwrap();
            assert_eq!(empty, 0);
        }
    }

    #[test]
    fn apply_batch_remove_exact_preserves_nested_paths() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        store
            .upsert_many(&[
                entry("a", 1, 1),
                entry("a/b.bin", 2, 2),
                entry("sibling.bin", 3, 3),
            ])
            .unwrap();

        store
            .apply_batch(&[StateMutation::remove_exact(gp("a"))])
            .unwrap();

        let loaded = store.load_all().unwrap().entries;
        assert_eq!(
            loaded,
            vec![entry("a/b.bin", 2, 0), entry("sibling.bin", 3, 0)]
        );
    }

    #[test]
    fn remove_exact_and_prefix_handle_large_batches() {
        for count in [100usize, 1_000, 10_000] {
            let tmp = git_repo();
            let repo = Repo::at(tmp.path().to_path_buf());
            let mut store = StateStore::open(&repo).unwrap();
            let exact_entries: Vec<Entry> = (0..count)
                .map(|i| {
                    entry(
                        &format!("exact/f{i:06}.bin"),
                        (i % 256).to_le_bytes()[0],
                        i as u64,
                    )
                })
                .collect();
            let prefix_entries: Vec<Entry> = (0..count)
                .map(|i| {
                    entry(
                        &format!("prefix/nested/f{i:06}.bin"),
                        (i % 256).to_le_bytes()[0],
                        i as u64,
                    )
                })
                .collect();
            store
                .upsert_many(
                    &exact_entries
                        .iter()
                        .cloned()
                        .chain(prefix_entries.iter().cloned())
                        .chain(std::iter::once(entry("keep.bin", 7, 7)))
                        .collect::<Vec<_>>(),
                )
                .unwrap();

            let exact_paths: Vec<_> = exact_entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect();
            store.remove_exact(&exact_paths).unwrap();
            assert_eq!(
                store.load_all().unwrap().entries.len(),
                count + 1,
                "count={count}"
            );
            assert!(materialized_paths(&store, &in_scope("exact")).is_empty());

            store.clear_materialized_prefix(&gp("prefix")).unwrap();
            assert_eq!(
                store.load_all().unwrap().entries,
                vec![entry("keep.bin", 7, 0)]
            );
        }
    }

    #[test]
    fn clearing_a_materialized_prefix_keeps_siblings_and_other_cases() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        store
            .upsert_many(&[
                entry("Data/a.bin", 5, 5),
                entry("data", 1, 1),
                entry("data/a.bin", 2, 2),
                entry("data/nested/b.bin", 3, 3),
                entry("data.bin", 4, 4),
            ])
            .unwrap();
        store.clear_materialized_prefix(&gp("data")).unwrap();
        assert_eq!(
            store.load_all().unwrap().entries,
            [entry("Data/a.bin", 5, 0), entry("data.bin", 4, 0)]
        );
    }

    /// After `remove_exact` clears a materialized row, a row with no desired half either must be
    /// actually deleted from `state`, not merely left behind with both
    /// halves `NULL`; empty rows are deleted rather than retained as tombstones.
    #[test]
    fn removing_a_materialized_only_row_deletes_it_entirely() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        store.upsert_many(&[entry("a.bin", 1, 1)]).unwrap();
        store.remove_exact(&[gp("a.bin")]).unwrap();

        let count: i64 = store
            .conn
            .query_row("SELECT count(*) FROM state WHERE path = 'a.bin'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            count, 0,
            "an emptied row must be deleted, not left as NULL/NULL"
        );
    }

    #[test]
    fn staging_a_subtree_removal_keeps_siblings() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        seed_overlapping_desired_paths(&mut store);

        let removed = store
            .desired_write(|write| {
                write.stage_subtree_removal(&gp("data"), &mut std::collections::BTreeSet::new())
            })
            .unwrap();
        assert_eq!(removed, 3);
        assert_eq!(
            store.load_desired_as_lock().unwrap().entries,
            vec![entry("data.bin", 4, 0)]
        );
    }

    #[test]
    fn shard_id_lookup_consumes_only_one_sql_batch_before_an_error() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let store = StateStore::open(&repo).unwrap();
        store.conn.execute_batch("DROP TABLE state").unwrap();
        let path = gp("a.bin");
        let consumed = std::cell::Cell::new(0);
        let batch = sql_chunk_size(1);
        let paths = std::iter::repeat_n(&path, batch * 3).inspect(|_| {
            consumed.set(consumed.get() + 1);
        });
        assert!(super::desired::desired_shard_ids_for_paths(&store.conn, paths).is_err());
        assert_eq!(consumed.get(), batch);
    }

    #[test]
    fn shard_id_lookup_merges_ids_across_sql_batches() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        // Query batching depends on input count, not distinct stored rows.
        // Keep the full SQL bind boundary without seeding tens of thousands
        // of unrelated rows; the final batch contributes a different shard.
        let rows = vec![entry("data/a.bin", 1, 0)];
        seed_desired_shard(&mut store, sid("gat.lock/aa.tsv"), 1, rows.clone());
        seed_desired_shard(
            &mut store,
            sid("gat.lock/bb.tsv"),
            1,
            vec![entry("z.bin", 2, 0)],
        );
        let z = gp("z.bin");
        let missing = gp("missing.bin");
        let ids = super::desired::desired_shard_ids_for_paths(
            &store.conn,
            std::iter::once(&rows[0].path)
                .chain(std::iter::repeat_n(&missing, sql_chunk_size(1) * 2 + 3))
                .chain([&z]),
        )
        .unwrap();
        assert_eq!(
            ids,
            std::collections::BTreeSet::from([sid("gat.lock/aa.tsv"), sid("gat.lock/bb.tsv"),])
        );
    }

    #[test]
    fn paths_with_unusual_characters_round_trip() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let weird = [
            "tab\t.bin",
            "lf\n.bin",
            "cr\r.bin",
            "has spaces.bin",
            "percent%.bin",
            "under_score.bin",
            "MixedCase.BIN",
            "unicode-héllo-世界.bin",
        ];
        let entries: Vec<Entry> = weird
            .iter()
            .enumerate()
            .map(|(i, p)| entry(p, (i).to_le_bytes()[0], i as u64))
            .collect();
        store.upsert_many(&entries).unwrap();
        let mut loaded = store.load_all().unwrap().entries;
        loaded.sort_by(|a, b| a.path.cmp(&b.path));
        let mut expected: Vec<Entry> = weird
            .iter()
            .enumerate()
            .map(|(i, p)| entry(p, (i).to_le_bytes()[0], 0))
            .collect();
        expected.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(loaded, expected);
    }

    #[test]
    fn database_row_decoding_rejects_invalid_identity_but_tolerates_unknown_proofs() {
        use rusqlite::types::Value;

        let conn = Connection::open_in_memory().unwrap();
        let sql = "SELECT 'a.bin', ?1, ?2";
        for invalid in [
            Value::Null,
            Value::Integer(1),
            Value::Real(1.0),
            Value::Text("oid".into()),
        ] {
            assert!(matches!(
                load_materialized_rows(&conn, sql, (&invalid, Value::Null)),
                Err(StateStoreError::QueryFailed { .. })
            ));
            let mut stmt = conn.prepare(sql).unwrap();
            let mut rows = stmt.query((&invalid, Value::Null)).unwrap();
            assert!(matches!(
                decode_desired_row(rows.next().unwrap().unwrap()),
                Err(StateStoreError::QueryFailed { .. })
            ));
        }
        for length in [0, 31, 33] {
            let oid = vec![7u8; length];
            assert!(matches!(
                load_materialized_rows(&conn, sql, (&oid, Value::Null)),
                Err(StateStoreError::InvalidRow { .. })
            ));
            let mut stmt = conn.prepare(sql).unwrap();
            let mut rows = stmt.query((&oid, Value::Null)).unwrap();
            assert!(matches!(
                decode_desired_row(rows.next().unwrap().unwrap()),
                Err(StateStoreError::InvalidRow { .. })
            ));
        }
        let rows = load_materialized_rows(&conn, sql, ([7u8; 32], [0xFFu8, 0, 1])).unwrap();
        assert_eq!(rows[0].oid, Oid::from_bytes([7; 32]));
        assert!(rows[0].proof.is_none());
        assert!(matches!(
            load_materialized_rows(&conn, sql, ([7u8; 32], "not a blob")),
            Err(StateStoreError::QueryFailed { .. })
        ));
    }

    #[test]
    fn borrowed_text_preserves_sqlite_type_and_encoding_errors() {
        let conn = Connection::open_in_memory().unwrap();
        let mut stmt = conn
            .prepare("SELECT 'é', NULL, 42, X'FF', CAST(X'FF' AS TEXT)")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().unwrap();
        assert_eq!(text_column(row, 0).unwrap(), "é");
        for index in 1..=4 {
            assert_eq!(
                text_column(row, index).unwrap_err(),
                row.get::<_, String>(index).unwrap_err()
            );
        }
    }

    #[test]
    fn decode_row_rejects_wrong_oid_length() {
        assert!(decode_row_raw("a.bin".to_string(), &[0u8; 31], None).is_err());
    }

    #[test]
    fn decode_row_malformed_proof_decodes_as_absent() {
        // A malformed/unknown proof BLOB must decode as *absent* proof
        // (never a fatal DB error), so gat falls back to re-hashing.
        let row = decode_row_raw("a.bin".to_string(), &[7u8; 32], Some(&[0xFF, 0x00, 0x01]))
            .expect("malformed proof must not be fatal");
        assert!(row.proof.is_none());
    }

    #[test]
    fn decode_row_proof_blob_round_trips() {
        // A well-formed proof BLOB round-trips through the shared codec.
        let proof = crate::file_state::StatProof::for_test(4242, 1_700_000_000, 0);
        let blob = crate::file_state::encode_stat_proof(&proof).to_vec();
        let row = decode_row_raw("a.bin".to_string(), &[9u8; 32], Some(&blob)).unwrap();
        assert_eq!(row.proof, Some(proof));
    }

    #[test]
    fn transaction_rolls_back_on_conflicting_type_error() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        store.upsert_many(&[entry("a.bin", 1, 1)]).unwrap();
        // `upsert_many` does not encode `size`, so simulate a mid-transaction
        // SQL failure and verify the whole statement rolls back.
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_b_bin_before_insert
                 BEFORE INSERT ON state
                 WHEN NEW.path = 'b.bin'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated failure');
                 END;",
            )
            .unwrap();
        assert!(
            store
                .upsert_many(&[entry("c.bin", 3, 3), entry("b.bin", 2, 2)])
                .is_err()
        );
        let loaded = store.load_all().unwrap().entries;
        assert_eq!(loaded, vec![entry("a.bin", 1, 0)]);
    }

    #[test]
    fn unsupported_schema_versions_fail_closed() {
        use super::schema::SCHEMA_VERSION;
        for found in [SCHEMA_VERSION + 1, SCHEMA_VERSION + 2, -1] {
            let tmp = git_repo();
            let repo = Repo::at(tmp.path().to_path_buf());
            StateStore::open(&repo)
                .unwrap()
                .upsert_many(&[entry("a.bin", 1, 1)])
                .unwrap();
            Connection::open(repo.materialized_db_path())
                .unwrap()
                .pragma_update(None, "user_version", found)
                .unwrap();

            for result in [
                StateStore::open(&repo).map(|_| ()),
                StateStore::open_if_exists(&repo).map(|_| ()),
                StateStore::open_for_cache_repair(&repo).map(|_| ()),
            ] {
                assert!(
                    matches!(
                        result,
                        Err(StateStoreError::UnsupportedSchemaVersion {
                            found: actual,
                            expected: SCHEMA_VERSION,
                            ..
                        }) if actual == found
                    ),
                    "version {found}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn read_only_open_treats_an_uninitialized_database_as_absent() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let db_path = repo.materialized_db_path();
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        Connection::open(&db_path)
            .unwrap()
            .execute_batch("CREATE TABLE unrelated(value);")
            .unwrap();

        assert!(StateStore::open_if_exists(&repo).unwrap().is_none());
    }

    #[test]
    fn database_state_persists_across_reopen() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        {
            let mut store = StateStore::open(&repo).unwrap();
            store.upsert_many(&[entry("a.bin", 1, 1)]).unwrap();
        }
        let store = StateStore::open(&repo).unwrap();
        assert_eq!(
            store.load_all().unwrap().entries,
            vec![entry("a.bin", 1, 0)]
        );
    }

    #[test]
    fn busy_database_produces_a_bounded_error_rather_than_hanging() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        // Ensure the database exists first.
        StateStore::open(&repo).unwrap();

        // Hold an exclusive write lock from a second connection with a
        // short busy_timeout, then verify a conflicting writer from this
        // store also fails quickly rather than hanging indefinitely.
        let blocker = Connection::open(repo.materialized_db_path()).unwrap();
        blocker.pragma_update(None, "busy_timeout", 50).unwrap();
        blocker
            .execute_batch(
                "BEGIN IMMEDIATE; \
                 INSERT INTO state (path, stored_oid, materialized_proof) \
                 VALUES ('x', zeroblob(32), NULL);",
            )
            .unwrap();

        let mut store = StateStore::open(&repo).unwrap();
        store.conn.pragma_update(None, "busy_timeout", 50).unwrap();
        let err = store
            .upsert_many(&[entry("a.bin", 1, 1)])
            .expect_err("expected a busy/locked timeout, not a hang");
        assert!(matches!(
            err,
            StateStoreError::QueryFailed {
                source,
                ..
            } if source.kind() == StateSqlErrorKind::Busy
        ));

        blocker.execute_batch("ROLLBACK;").unwrap();
    }

    /// Fault-injection coverage of a *real* invalid-database-bytes
    /// failure: a file at the expected database path that isn't a `SQLite`
    /// database at all (e.g. left over from a corrupted write, or copied
    /// from an unrelated file) must be reported through the same
    /// classification path as a genuine `SQLITE_NOTADB` failure --
    /// `StateCorrupt` -- not panic or silently truncate/recreate the file.
    /// `SQLite` only detects `NotADatabase` on the first real read (here,
    /// inside `configure()`'s `PRAGMA` calls), so this surfaces as a
    /// `StateStoreError::QueryFailed` rather than `OpenFailed`; either way
    /// the typed state error must preserve `SQLite`'s corruption signal.
    #[test]
    fn opening_a_file_that_is_not_a_sqlite_database_reports_state_corrupt() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let db_path = repo.materialized_db_path();
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        std::fs::write(&db_path, b"not a sqlite database, just garbage bytes").unwrap();

        let err = StateStore::open(&repo).expect_err("expected an open failure");
        assert!(matches!(
            err,
            StateStoreError::QueryFailed {
                source,
                ..
            } if source.kind() == StateSqlErrorKind::Corrupt
        ));
    }

    /// Fault-injection coverage of a *real* filesystem permission failure
    /// (not a constructed [`StateStoreError`]): making the `.gat/state`
    /// parent directory read-only denies the directory creation
    /// `StateStore::open_at` needs before it can even attempt to
    /// open the database, and the resulting error must surface as
    /// [`StateStoreError::DirectoryUnavailable`] classified as
    /// `PermissionDenied` -- mirroring `src/atomic.rs`'s
    /// `write_atomic_reports_permission_denied_for_an_unwritable_parent_directory`
    /// coverage for a genuine OS-reported permission failure.
    #[test]
    #[cfg(unix)]
    fn opening_the_database_under_a_readonly_parent_reports_permission_denied() {
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;

        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let db_path = repo.materialized_db_path();
        let parent = db_path.parent().unwrap();
        // The parent of `.gat/state` (i.e. `.gat`) must exist but not be
        // writable, so `create_dir_all(".gat/state")` itself fails.
        std::fs::create_dir_all(parent.parent().unwrap()).unwrap();
        std::fs::set_permissions(
            parent.parent().unwrap(),
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();

        let err = StateStore::open(&repo).expect_err("expected an open failure");
        assert!(
            matches!(err, StateStoreError::DirectoryUnavailable { .. }),
            "expected DirectoryUnavailable, got {err:?}"
        );
        // Restore write permission so the tempdir can clean itself up.
        std::fs::set_permissions(
            parent.parent().unwrap(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }

    #[test]
    fn dirty_is_false_for_a_fresh_row_matching_desired_and_materialized() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let e = entry("a.bin", 1, 1);
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![ChangedShard {
                    meta: ChangedShardMeta {
                        shard_id: sid("gat.lock/aa.tsv"),
                        prior_identity: None,
                        identity: ShardContentIdentity::from_bytes([0u8; 32]),
                        proof: Some(crate::file_state::StatProof::for_test(0, 0, 0)),
                    },
                    entries: fixture_rows(vec![e.clone()]),
                }],
                &[],
                &[],
            )
            .unwrap();
        assert!(store.has_dirty().unwrap());

        store.upsert_many(&[e]).unwrap();
        assert!(!store.has_dirty().unwrap());
    }

    #[test]
    fn a_reshard_or_new_desired_oid_preserves_the_previous_checkout() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let e = entry("a.bin", 1, 1);
        let stat = Some(crate::file_state::StatProof::for_test(0, 0, 0));
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![ChangedShard {
                    meta: ChangedShardMeta {
                        shard_id: sid("gat.lock/aa.tsv"),
                        prior_identity: None,
                        identity: ShardContentIdentity::from_bytes([1u8; 32]),
                        proof: stat,
                    },
                    entries: fixture_rows(vec![e.clone()]),
                }],
                &[],
                &[],
            )
            .unwrap();
        store.upsert_many(std::slice::from_ref(&e)).unwrap();
        assert!(!store.has_dirty().unwrap());

        // Resharding the same content under a different shard id must not
        // flip dirty; resharding is semantic, not physical.
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![ChangedShard {
                    meta: ChangedShardMeta {
                        shard_id: sid("gat.lock/bb.tsv"),
                        prior_identity: None,
                        identity: ShardContentIdentity::from_bytes([2u8; 32]),
                        proof: stat,
                    },
                    entries: fixture_rows(vec![e.clone()]),
                }],
                &[],
                &[RemovedShard {
                    shard_id: sid("gat.lock/aa.tsv"),
                    prior_identity: ShardContentIdentity::from_bytes([1u8; 32]),
                }],
            )
            .unwrap();
        assert!(!store.has_dirty().unwrap());

        // An actual content change does flip dirty.
        let changed = entry("a.bin", 9, 9);
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![ChangedShard {
                    meta: ChangedShardMeta {
                        shard_id: sid("gat.lock/bb.tsv"),
                        prior_identity: Some(ShardContentIdentity::from_bytes([2u8; 32])),
                        identity: ShardContentIdentity::from_bytes([3u8; 32]),
                        proof: stat,
                    },
                    entries: fixture_rows(vec![changed]),
                }],
                &[],
                &[],
            )
            .unwrap();
        assert!(store.has_dirty().unwrap());
        assert_eq!(
            store.load_all().unwrap().entries.as_slice(),
            std::slice::from_ref(&e)
        );

        // A reverted lock can share storage again even without a proof.
        store
            .upsert_desired_for_test(std::slice::from_ref(&e), LockShardLevels::FLAT)
            .unwrap();
        assert!(!store.has_dirty().unwrap());
        assert_eq!(store.load_all().unwrap().entries, [e]);
    }

    #[test]
    fn dirty_rows_only_returns_dirty_rows_under_the_given_scope() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let stat = Some(crate::file_state::StatProof::for_test(0, 0, 0));
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![ChangedShard {
                    meta: ChangedShardMeta {
                        shard_id: sid("gat.lock/aa.tsv"),
                        prior_identity: None,
                        identity: ShardContentIdentity::from_bytes([0u8; 32]),
                        proof: stat,
                    },
                    entries: fixture_rows(vec![
                        entry("data/a.bin", 1, 1),
                        entry("data/b.bin", 2, 2),
                        entry("other.bin", 3, 3),
                    ]),
                }],
                &[],
                &[],
            )
            .unwrap();

        let data = Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Path(gp("data")),
            Vec::new(),
            Vec::new(),
        );
        // Unscoped: every dirty row.
        let all: Vec<String> = store
            .dirty_rows(&Selection::root())
            .unwrap()
            .into_iter()
            .map(|row| row.path().to_string())
            .collect();
        assert_eq!(all, vec!["data/a.bin", "data/b.bin", "other.bin"]);

        // Scoped to `data`: only rows nested under it, not `other.bin`.
        let scoped: Vec<String> = store
            .dirty_rows(&data)
            .unwrap()
            .into_iter()
            .map(|row| row.path().to_string())
            .collect();
        assert_eq!(scoped, vec!["data/a.bin", "data/b.bin"]);

        // Reconciling `data`'s rows must not affect `other.bin`'s dirty
        // status, and a still-clean scope must come back empty.
        store
            .upsert_many(&[entry("data/a.bin", 1, 1), entry("data/b.bin", 2, 2)])
            .unwrap();
        assert!(store.dirty_rows(&data).unwrap().is_empty());
        let remaining: Vec<String> = store
            .dirty_rows(&Selection::root())
            .unwrap()
            .into_iter()
            .map(|row| row.path().to_string())
            .collect();
        assert_eq!(remaining, vec!["other.bin"]);
    }

    #[test]
    fn bulk_refresh_rolls_back_on_failure_and_preserves_materialized_evidence_on_retry() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let initial: Vec<_> = (0..4096)
            .map(|n| entry(&format!("data/{n:04}"), 1, 0))
            .collect();
        seed_published_desired(&repo, &mut store, initial.clone(), LockShardLevels::FLAT);
        let materialized: Vec<_> = initial[..3]
            .iter()
            .map(|e| MaterializedRow {
                path: e.path.clone(),
                oid: e.oid,
                proof: Some(stat_proof(42, 1000)),
            })
            .collect();
        store.upsert_rows(&materialized).unwrap();
        let fingerprint = store.desired_identity().unwrap();
        let target = Lock {
            entries: vec![
                initial[0].clone(),
                entry("data/0001", 2, 0),
                entry("new", 3, 0),
            ],
        };
        crate::lock::LockStore::publish_complete_with_evidence(
            &repo,
            &target,
            LockShardLevels::new(1).unwrap(),
        )
        .unwrap();

        store
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_import BEFORE INSERT ON state WHEN new.path = 'new'
             BEGIN SELECT RAISE(ABORT, 'stop import'); END;",
            )
            .unwrap();
        let failure = store.refresh_desired_state(&repo).unwrap_err();
        assert!(
            matches!(failure,
                DesiredRefreshError::State(StateStoreError::QueryFailed { ref source, .. })
                if source.to_string().contains("stop import")
            ),
            "{failure:?}"
        );
        assert_eq!(store.desired_identity().unwrap(), fingerprint);
        assert_eq!(store.load_desired_as_lock().unwrap().entries, initial);
        assert_eq!(store.load_all_raw().unwrap(), materialized);
        store
            .conn
            .execute_batch("DROP TRIGGER fail_import")
            .unwrap();

        store.refresh_desired_state(&repo).unwrap();
        assert_eq!(store.load_desired_as_lock().unwrap(), target);
        assert_eq!(store.load_all_raw().unwrap(), materialized);
        let dirty = store.dirty_rows(&Selection::root()).unwrap();
        assert_eq!(
            dirty
                .iter()
                .map(|row| row.path().as_str())
                .collect::<Vec<_>>(),
            ["data/0001", "data/0002", "new"]
        );
        assert!(matches!(
            &dirty[0],
            CheckoutRow::Desired { entry, prior: Some(prior) }
                if entry.oid == target.entries[1].oid && prior.oid == initial[1].oid
        ));
        assert!(matches!(dirty[1], CheckoutRow::Removed(_)));
        assert!(matches!(dirty[2], CheckoutRow::Desired { prior: None, .. }));
        assert_eq!(
            store
                .conn
                .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
    }

    #[test]
    fn a_small_shard_update_cannot_replace_the_other_live_shards() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let levels = LockShardLevels::new(1).unwrap();
        let mut lock = Lock {
            entries: (0..4096)
                .map(|n| entry(&format!("data/{n:04}"), 1, 0))
                .collect(),
        };
        seed_published_desired(&repo, &mut store, lock.entries.clone(), levels);
        lock.entries[0].oid = Oid::from_bytes([2; 32]);
        crate::lock::LockStore::publish_complete_with_evidence(&repo, &lock, levels).unwrap();
        store.refresh_desired_state(&repo).unwrap();
        assert_eq!(store.load_desired_as_lock().unwrap(), lock);
    }

    #[test]
    fn apply_shard_refresh_is_a_no_op_when_nothing_changed() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        // With every list empty, this must never even open a write
        // transaction -- exercised indirectly by asserting it succeeds
        // even while another connection holds an exclusive write lock.
        let blocker = Connection::open(repo.materialized_db_path()).unwrap();
        blocker.pragma_update(None, "busy_timeout", 50).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        store
            .apply_shard_refresh(RefreshScope::Incremental, vec![], &[], &[])
            .unwrap();

        blocker.execute_batch("ROLLBACK;").unwrap();
    }

    #[test]
    fn apply_shard_refresh_handles_many_changed_and_removed_shards() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let stat = Some(crate::file_state::StatProof::for_test(1, 1, 0));
        let initial: Vec<ChangedShard<'_>> = (0..1_000usize)
            .map(|i| ChangedShard {
                meta: ChangedShardMeta {
                    shard_id: nsid(u32::try_from(i).unwrap()),
                    prior_identity: None,
                    identity: ShardContentIdentity::from_bytes([(i).to_le_bytes()[0]; 32]),
                    proof: stat,
                },
                entries: fixture_rows(vec![entry(
                    &format!("path-{i:04}.bin"),
                    (i % 256).to_le_bytes()[0],
                    i as u64,
                )]),
            })
            .collect();
        store
            .apply_shard_refresh(RefreshScope::Incremental, initial, &[], &[])
            .unwrap();

        let changed: Vec<ChangedShard<'_>> = (0..500usize)
            .map(|i| ChangedShard {
                meta: ChangedShardMeta {
                    shard_id: nsid(u32::try_from(i).unwrap()),
                    prior_identity: Some(ShardContentIdentity::from_bytes(
                        [(i).to_le_bytes()[0]; 32],
                    )),
                    identity: ShardContentIdentity::from_bytes(
                        [((i).to_le_bytes()[0]).wrapping_add(1); 32],
                    ),
                    proof: stat,
                },
                entries: fixture_rows(vec![entry(
                    &format!("path-{i:04}.bin"),
                    ((i + 1) % 256).to_le_bytes()[0],
                    i as u64,
                )]),
            })
            .collect();
        let removed: Vec<RemovedShard> = (500..1_000usize)
            .map(|i| RemovedShard {
                shard_id: nsid(u32::try_from(i).unwrap()),
                prior_identity: ShardContentIdentity::from_bytes([(i).to_le_bytes()[0]; 32]),
            })
            .collect();
        store
            .apply_shard_refresh(RefreshScope::Incremental, changed, &[], &removed)
            .unwrap();

        assert_eq!(shard_ids_for_test(&store).unwrap().len(), 500);
        assert_eq!(store.load_desired_as_lock().unwrap().entries.len(), 500);
    }

    #[test]
    fn desired_fingerprint_starts_at_a_fixed_empty_value_and_changes_with_shard_content() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let empty = store.desired_identity().unwrap();
        // Seeded from schema creation, not lazily computed on first
        // refresh: a repo with nothing ever tracked has no
        // shard change/removal to trigger a recompute, so this must
        // already agree with the empty identity element
        // `current_desired_identity` independently computes for the same
        // (empty) state.
        assert_eq!(empty, CanonicalDesiredIdentity::empty());

        let stat = crate::file_state::StatProof::for_test(10, 1, 0);
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![ChangedShard {
                    meta: ChangedShardMeta {
                        shard_id: sid("gat.lock/aa.tsv"),
                        prior_identity: None,
                        identity: ShardContentIdentity::from_bytes([1u8; 32]),
                        proof: Some(stat),
                    },
                    entries: fixture_rows(vec![entry("a.bin", 1, 1)]),
                }],
                &[],
                &[],
            )
            .unwrap();
        let after_first = store.desired_identity().unwrap();
        assert_ne!(after_first, empty);

        // A stat-only refresh (identity unchanged) must not perturb the
        // fingerprint at all.
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![],
                &[(sid("gat.lock/aa.tsv"), stat)],
                &[],
            )
            .unwrap();
        assert_eq!(store.desired_identity().unwrap(), after_first);

        // Changing the shard's content identity changes the fingerprint.
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![ChangedShard {
                    meta: ChangedShardMeta {
                        shard_id: sid("gat.lock/aa.tsv"),
                        prior_identity: Some(ShardContentIdentity::from_bytes([1u8; 32])),
                        identity: ShardContentIdentity::from_bytes([2u8; 32]),
                        proof: Some(stat),
                    },
                    entries: fixture_rows(vec![entry("a.bin", 2, 1)]),
                }],
                &[],
                &[],
            )
            .unwrap();
        let after_change = store.desired_identity().unwrap();
        assert_ne!(after_change, after_first);

        // Removing the shard restores the fingerprint to the same
        // deterministic empty identity element this test started with.
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![],
                &[],
                &[RemovedShard {
                    shard_id: sid("gat.lock/aa.tsv"),
                    prior_identity: ShardContentIdentity::from_bytes([2u8; 32]),
                }],
            )
            .unwrap();
        assert_eq!(store.desired_identity().unwrap(), empty);
    }

    /// After a mix of new, changed, unchanged
    /// (stat-only), and removed shards in one refresh, the persisted
    /// whole-lock identity [`StateStore::apply_shard_refresh`]
    /// incrementally maintained must exactly equal an independent
    /// from-scratch recomputation over the final surviving catalog --
    /// proving the incremental XOR toggles never drift from what a full
    /// recompute would say, without ever performing that full recompute
    /// itself.
    #[test]
    fn persisted_identity_after_mixed_refresh_matches_a_from_scratch_recomputation() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let stat = crate::file_state::StatProof::for_test(1, 1, 0);

        // Seed three shards.
        let seed: Vec<ChangedShard<'_>> = (0..3u8)
            .map(|i| ChangedShard {
                meta: ChangedShardMeta {
                    shard_id: nsid(u32::from(i)),
                    prior_identity: None,
                    identity: ShardContentIdentity::from_bytes([i; 32]),
                    proof: Some(stat),
                },
                entries: fixture_rows(vec![entry(&format!("path-{i}.bin"), i, u64::from(i))]),
            })
            .collect();
        store
            .apply_shard_refresh(RefreshScope::Incremental, seed, &[], &[])
            .unwrap();

        // One mixed refresh: shard-0 changes content, shard-1 gets a
        // stat-only touch (identity unchanged), shard-2 is removed, and
        // shard-3 is brand new.
        let changed_or_new: Vec<ChangedShard<'_>> = vec![
            ChangedShard {
                meta: ChangedShardMeta {
                    shard_id: nsid(0),
                    prior_identity: Some(ShardContentIdentity::from_bytes([0u8; 32])),
                    identity: ShardContentIdentity::from_bytes([9u8; 32]),
                    proof: Some(stat),
                },
                entries: fixture_rows(vec![entry("path-0.bin", 9, 0)]),
            },
            ChangedShard {
                meta: ChangedShardMeta {
                    shard_id: nsid(3),
                    prior_identity: None,
                    identity: ShardContentIdentity::from_bytes([3u8; 32]),
                    proof: Some(stat),
                },
                entries: fixture_rows(vec![entry("path-3.bin", 3, 3)]),
            },
        ];
        let stat_only_updates = vec![(nsid(1), stat)];
        let removed: Vec<RemovedShard> = vec![RemovedShard {
            shard_id: nsid(2),
            prior_identity: ShardContentIdentity::from_bytes([2u8; 32]),
        }];
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                changed_or_new,
                &stat_only_updates,
                &removed,
            )
            .unwrap();

        let persisted = store.desired_identity().unwrap();
        let final_catalog = store.all_shard_identities().unwrap();
        let from_scratch = final_catalog
            .iter()
            .fold(CanonicalDesiredIdentity::empty(), |all, (id, stored)| {
                all.toggle_shard(*id, &stored.identity)
            });
        assert_eq!(persisted, from_scratch);
    }

    /// `record_published_shards` performs no SQL lookup of its own; callers
    /// fetch the touched-shard-scoped prior catalog exactly
    /// once via [`DesiredStateWrite::shard_identities`] and pass it in, so
    /// this proves `record_published_shards` itself prepares zero
    /// statements for a prior-identity lookup (the one scoped fetch is
    /// now visible only at the `shard_identities` call site, exercised
    /// separately below).
    #[test]
    fn record_published_shards_performs_no_internal_prior_identity_query() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let stat = crate::file_state::StatProof::for_test(1, 1, 0);

        // A catalog much larger than the two shards this test actually
        // touches.
        let seed: Vec<ChangedShard<'_>> = (0..50u32)
            .map(|i| ChangedShard {
                meta: ChangedShardMeta {
                    shard_id: nsid(i),
                    prior_identity: None,
                    identity: ShardContentIdentity::from_bytes([(i % 256).to_le_bytes()[0]; 32]),
                    proof: Some(stat),
                },
                entries: fixture_rows(vec![]),
            })
            .collect();
        store
            .apply_shard_refresh(RefreshScope::Incremental, seed, &[], &[])
            .unwrap();

        let touched: std::collections::BTreeSet<LockShardId> =
            [nsid(0), nsid(1)].into_iter().collect();
        let prior_catalog = store
            .desired_write(|write| write.shard_identities(&touched))
            .unwrap();

        let before = super::test_support::snapshot();
        store
            .desired_write(|write| {
                write.record_published_shards(
                    &crate::lock::SparseShardPublish {
                        published: vec![crate::lock::flat_publish_test_support::shard_evidence(
                            nsid(0),
                            ShardContentIdentity::from_bytes([200u8; 32]),
                            stat,
                        )],
                        removed: vec![nsid(1)],
                    },
                    &prior_catalog,
                )
            })
            .unwrap();
        let after = super::test_support::snapshot();

        // No statements prepared for a prior-identity lookup: the whole
        // scoped fetch happened once, above, via `shard_identities`.
        assert_eq!(
            after.statements - before.statements,
            0,
            "record_published_shards must not query for prior identity itself"
        );

        // And the result only reflects the touched shards: shard-0000's
        // identity actually changed, shard-0001 is gone, and every other
        // seeded shard is untouched.
        let catalog = store.all_shard_identities().unwrap();
        assert!(!catalog.contains_key(&nsid(1)));
        assert_eq!(
            catalog.get(&nsid(0)).unwrap().identity,
            ShardContentIdentity::from_bytes([200u8; 32])
        );
        assert_eq!(catalog.len(), 49);
    }

    #[test]
    fn gitignore_record_round_trips_fingerprint_count_identity_and_proof() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let store = StateStore::open(&repo).unwrap();

        assert_eq!(store.gitignore_record().unwrap(), None);

        let proof = crate::file_state::StatProof::for_test(3, 100, 0);
        let digest = |lines: &str| *blake3::hash(lines.as_bytes()).as_bytes();
        store
            .record_gitignore_output(
                [7u8; 32],
                3,
                crate::git::GitIgnoreUpdate::for_test(Some(proof), Some("/one\n")),
            )
            .unwrap();
        let first = GitIgnoreRecord {
            fingerprint: [7; 32],
            count: 3,
            block: Some(digest("/one\n")),
            proof: Some(proof),
        };
        assert_eq!(store.gitignore_record().unwrap(), Some(first));

        // A later reconciliation replaces the record rather than merging.
        store
            .record_gitignore_output(
                [8u8; 32],
                5,
                crate::git::GitIgnoreUpdate::for_test(None, Some("/two\n")),
            )
            .unwrap();
        let second = GitIgnoreRecord {
            fingerprint: [8; 32],
            count: 5,
            block: Some(digest("/two\n")),
            proof: None,
        };
        assert_eq!(store.gitignore_record().unwrap(), Some(second.clone()));

        // Confirming the block refreshes only the proof.
        store.refresh_gitignore_proof(proof).unwrap();
        assert_eq!(
            store.gitignore_record().unwrap(),
            Some(GitIgnoreRecord {
                proof: Some(proof),
                ..second
            })
        );

        store
            .record_gitignore_output(
                [9u8; 32],
                0,
                crate::git::GitIgnoreUpdate::for_test(Some(proof), None),
            )
            .unwrap();
        assert_eq!(
            store.gitignore_record().unwrap(),
            Some(GitIgnoreRecord {
                fingerprint: [9; 32],
                count: 0,
                block: None,
                proof: Some(proof),
            })
        );
    }

    /// Another commit after its first read would make a transaction's own
    /// writes fail, however long the connection may wait for a writer.
    #[test]
    fn no_other_writer_intervenes_in_a_state_change_that_reads_first() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let mut other = StateStore::open(&repo).unwrap();
        other.set_busy_timeout_ms_for_test(0).unwrap();
        let touch = "UPDATE reconciliation_meta SET id = id";
        store
            .write(|tx| {
                tx.query_row("SELECT id FROM reconciliation_meta", [], |_| Ok(()))?;
                assert!(other.write(|tx| Ok(tx.execute(touch, [])?)).is_err());
                tx.execute(touch, [])?;
                Ok(())
            })
            .unwrap();
        other.write(|tx| Ok(tx.execute(touch, [])?)).unwrap();
    }

    #[test]
    fn pinned_desired_snapshot_blocks_wal_checkpoint_until_dropped() {
        let tmp = git_repo();
        let repo = Repo::at(tmp.path().to_path_buf());

        // Establish the database and put a small amount of desired state
        // in it so the pinned reader has something to pin against.
        let mut writer = StateStore::open(&repo).unwrap();
        writer
            .desired_write(|desired| -> Result<()> {
                desired.upsert_entries(
                    &[entry("seed.txt", 1, 1)],
                    crate::lock::LockShardLevels::FLAT,
                )?;
                Ok(())
            })
            .unwrap();

        // Simulate the long-running operation's coherent-snapshot barrier:
        // open a second connection and pin its desired-state snapshot,
        // exactly as the engine's coherent desired-operation acquisition
        // does before selection begins.
        let reader = StateStore::open(&repo).unwrap();
        reader.pin_snapshot().unwrap();

        // While the reader's snapshot is pinned, simulate concurrent
        // desired-state commits from unrelated activity (a second process
        // running `gat add`/`gat mv` while the slow transfer proceeds).
        // A single commit with many distinct rows is enough to grow the
        // WAL by several pages -- what matters for this test is that the
        // WAL cannot be truncated while pinned, not how many separate
        // commits produced that growth.
        let concurrent_entries: Vec<Entry> = (0..200u32)
            .map(|i| entry(&format!("concurrent-{i}.txt"), (i % 250) as u8, 1))
            .collect();
        writer
            .desired_write(|desired| -> Result<()> {
                desired.upsert_entries(
                    &concurrent_entries,
                    crate::lock::LockShardLevels::new(0).unwrap(),
                )?;
                Ok(())
            })
            .unwrap();

        let db_path = repo.materialized_db_path();
        let wal_path = db_path.with_file_name(format!(
            "{}-wal",
            db_path.file_name().unwrap().to_string_lossy()
        ));
        let wal_size_while_pinned = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        // The WAL must have grown from the 200 concurrent commits -- proving
        // growth while a reader is pinned is proportional to *concurrent
        // writer* activity, not to anything the pinned reader itself did.
        assert!(
            wal_size_while_pinned > 0,
            "expected concurrent commits to grow the WAL while a reader is pinned"
        );

        // A checkpoint attempted by the writer while the pinned reader is
        // still open must not be able to truncate the WAL: SQLite cannot
        // discard frames a live reader may still need. This checkpoint is
        // *expected* to be unable to proceed, so drop the writer's
        // `busy_timeout` to 0 just for this call -- otherwise SQLite would
        // busy-wait for the full (production, 10s) `busy_timeout` before
        // giving up, since it can't get the exclusive access TRUNCATE mode
        // needs while the reader's snapshot is pinned.
        writer.conn.pragma_update(None, "busy_timeout", 0).unwrap();
        writer.checkpoint_and_truncate_wal().unwrap_err();
        let wal_size_still_pinned = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert!(
            wal_size_still_pinned > 0,
            "checkpoint must not truncate the WAL while a reader's snapshot is pinned"
        );

        // Dropping the pinned reader rolls back its read-only transaction
        // (SQLite implicitly rolls back an open, unmodified transaction on
        // close), releasing the oldest frame the checkpoint needed to keep.
        drop(reader);

        writer.checkpoint_and_truncate_wal().unwrap();
        let wal_size_after_release = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert!(
            wal_size_after_release < wal_size_still_pinned,
            "checkpoint after releasing the pinned reader must shrink the WAL \
             (was {wal_size_still_pinned}, now {wal_size_after_release})"
        );
    }
}
