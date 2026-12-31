use super::{
    Schema, StateResultExt, StateSqlError, StateSqlErrorKind, StateStore, StateStoreError,
};
use crate::RepositoryLayout;
use crate::database_health::{DatabaseUnreadable, DbErrorSource, DbIntegrityFailure};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum StateDatabaseHealth {
    Absent,
    Healthy { validation_required: bool },
    Outdated(i64),
    NewerVersion(i64),
    Unreadable(DatabaseUnreadable),
}

#[derive(Debug, thiserror::Error)]
pub enum StateMaintenanceError {
    #[error("could not access `{}`", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not publish `{}`", path.display())]
    PersistFailed {
        path: PathBuf,
        #[source]
        source: tempfile::PersistError,
    },
    #[error(transparent)]
    State(#[from] StateStoreError),
    #[error(transparent)]
    Lock(#[from] crate::lock::LockError),
}

impl StateMaintenanceError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

// Only confirmed damage authorizes a rebuild. A locked database can fail
// even the version read, before we know whether this Gat can open it.
fn confirmed_corruption(
    error: rusqlite::Error,
) -> Result<Box<StateSqlError>, StateMaintenanceError> {
    let source = StateSqlError::from_sqlite(error);
    if source.kind() == StateSqlErrorKind::Corrupt {
        return Ok(Box::new(source));
    }
    Err(inspection_failed(source))
}

fn inspection_failed(source: StateSqlError) -> StateMaintenanceError {
    StateStoreError::QueryFailed {
        operation: "inspecting repository state".to_owned(),
        source,
    }
    .into()
}

/// Check the database without creating or changing any file.
///
/// # Errors
/// Returns an error if the database cannot be reached or keeps changing during
/// the inspection. Damage is a finding, not an error.
pub fn inspect_database(
    repository: &RepositoryLayout,
) -> Result<StateDatabaseHealth, StateMaintenanceError> {
    let path = repository.materialized_db_path();
    if let Some(health) = inspect_file(&path)? {
        return Ok(health);
    }
    crate::sql::inspect_without_writing(&path, inspect_opened, |health| {
        matches!(health, Ok(health) if !matches!(health, StateDatabaseHealth::Unreadable(_)))
    })
    .unwrap_or_else(|busy| Err(inspection_failed(StateSqlError::from_sqlite(busy))))
}

/// As [`inspect_database`], for the holder of the repository lock. `SQLite` may
/// create the files it needs to read a log that an interrupted process left.
///
/// # Errors
/// Returns an error if repository storage cannot be prepared or the database
/// cannot be reached.
pub fn inspect_database_for_repair(
    repository: &RepositoryLayout,
) -> Result<StateDatabaseHealth, StateMaintenanceError> {
    let path = repository.materialized_db_path();
    if let Some(health) = inspect_file(&path)? {
        return Ok(health);
    }
    repository
        .local_directory()
        .ensure()
        .map_err(|error| StateMaintenanceError::io(error.path, error.source))?;
    inspect_opened(Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    ))
}

/// The finding, if there is no regular file to open.
fn inspect_file(path: &Path) -> Result<Option<StateDatabaseHealth>, StateMaintenanceError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(StateDatabaseHealth::Absent));
        }
        Err(source) => return Err(StateMaintenanceError::io(path, source)),
    };
    Ok((!meta.is_file()).then_some(StateDatabaseHealth::Unreadable(
        DatabaseUnreadable::NotARegularFile,
    )))
}

fn inspect_opened(
    conn: rusqlite::Result<Connection>,
) -> Result<StateDatabaseHealth, StateMaintenanceError> {
    let mut conn = match conn {
        Ok(conn) => conn,
        Err(err) => {
            return Ok(StateDatabaseHealth::Unreadable(
                DatabaseUnreadable::OpenFailed(DbErrorSource::new(confirmed_corruption(err)?)),
            ));
        }
    };
    inspect_connection(&mut conn)
}

fn inspect_connection(conn: &mut Connection) -> Result<StateDatabaseHealth, StateMaintenanceError> {
    // Keep the version, structural checks and checkpoint on one snapshot
    // if another process upgrades this worktree during inspection.
    let snapshot = conn
        .transaction()
        .state_context("beginning state inspection")?;
    let version: i64 = match snapshot.query_row("PRAGMA user_version", [], |row| row.get(0)) {
        Ok(version) => version,
        Err(err) => {
            return Ok(StateDatabaseHealth::Unreadable(
                DatabaseUnreadable::SchemaVersionUnreadable(DbErrorSource::new(
                    confirmed_corruption(err)?,
                )),
            ));
        }
    };
    if version > super::schema::SCHEMA_VERSION {
        return Ok(StateDatabaseHealth::NewerVersion(version));
    }
    let Some(schema) = Schema::from_version(version) else {
        return Ok(StateDatabaseHealth::Outdated(version));
    };
    match snapshot.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)) {
        Ok(result) if result == "ok" => {}
        Ok(result) => {
            return Ok(StateDatabaseHealth::Unreadable(
                DatabaseUnreadable::IntegrityCheckFailed(DbIntegrityFailure::new(result)),
            ));
        }
        Err(err) => {
            return Ok(StateDatabaseHealth::Unreadable(
                DatabaseUnreadable::IntegrityCheckUnrunnable(DbErrorSource::new(
                    confirmed_corruption(err)?,
                )),
            ));
        }
    }
    match schema.validate(&snapshot) {
        Ok(checkpoint) => Ok(StateDatabaseHealth::Healthy {
            validation_required: checkpoint.validation_required,
        }),
        Err(StateStoreError::InvalidRow { detail }) => Ok(StateDatabaseHealth::Unreadable(
            DatabaseUnreadable::IntegrityCheckFailed(DbIntegrityFailure::new(detail)),
        )),
        // An access failure is not evidence that the database needs rebuilding.
        Err(error) => Err(error.into()),
    }
}

/// Count the sidecars of a missing database and the files of replacements
/// whose rebuild was interrupted.
pub fn count_stale_sidecars(repository: &RepositoryLayout) -> Result<usize, StateMaintenanceError> {
    Ok(stale_files(&repository.materialized_db_path())?.len())
}

/// Remove what [`count_stale_sidecars`] counts. The caller holds the
/// repository lock, so no rebuild is using these files.
pub fn remove_stale_sidecars(
    repository: &RepositoryLayout,
) -> Result<usize, StateMaintenanceError> {
    let stale = stale_files(&repository.materialized_db_path())?;
    for path in &stale {
        remove_file_if_exists(path)?;
    }
    Ok(stale.len())
}

/// Rebuild the database without touching the live path until a complete,
/// checkpointed replacement is staged. A failure or crash after that point
/// can leave the state absent, which costs only the time to derive it again.
/// The caller holds the repository lock.
#[allow(
    clippy::missing_panics_doc,
    reason = "Repository database paths are constructed with a parent directory"
)]
pub fn rebuild_atomically(repository: &RepositoryLayout) -> Result<(), StateMaintenanceError> {
    repository
        .local_directory()
        .ensure()
        .map_err(|error| StateMaintenanceError::io(error.path, error.source))?;
    let db_path = repository.materialized_db_path();
    let dir = db_path
        .parent()
        .expect("materialized database path has a parent");
    std::fs::create_dir_all(dir).map_err(|source| StateMaintenanceError::io(dir, source))?;
    for path in abandoned_replacements(dir)? {
        remove_file_if_exists(&path)?;
    }
    let tmp = tempfile::Builder::new()
        .prefix(REPLACEMENT_PREFIX)
        .suffix(".sqlite3")
        .tempfile_in(dir)
        .map_err(|source| StateMaintenanceError::io(dir, source))?;
    let tmp_path = tmp.path().to_path_buf();
    {
        let mut store = StateStore::open_at(&tmp_path)?;
        let evidence = crate::lock::LockStore::observe_full_with_evidence(repository.root_path())?;
        store.apply_full_lock_evidence(evidence)?;
        store.set_validation_required(true)?;
        store.checkpoint_and_truncate_wal()?;
    }
    for path in sidecar_paths(&tmp_path) {
        remove_file_if_exists(&path)?;
    }
    publish_replacement(tmp, &db_path)
}

/// SQLite trusts a write-ahead log by the checksums in its own header, so a
/// log left from the damaged database would be replayed into the replacement.
/// Retire the old database before its log: the reverse order could expose an
/// earlier checkpoint that looks healthy.
fn publish_replacement(
    replacement: tempfile::NamedTempFile,
    db_path: &Path,
) -> Result<(), StateMaintenanceError> {
    remove_file_if_exists(db_path)?;
    for path in sidecar_paths(db_path) {
        remove_file_if_exists(&path)?;
    }
    crate::atomic::persist_with_retry(replacement, db_path)
        .map(drop)
        .map_err(|source| StateMaintenanceError::PersistFailed {
            path: db_path.to_path_buf(),
            source,
        })
}

/// Begins the name of a replacement database and of its sidecars.
const REPLACEMENT_PREFIX: &str = "state-repair-";

/// The files of every replacement database in `dir`. Under the repository
/// lock no rebuild is running, so a killed one left them.
fn abandoned_replacements(dir: &Path) -> Result<Vec<PathBuf>, StateMaintenanceError> {
    let failed = |source| StateMaintenanceError::io(dir, source);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(failed(error)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let name = entry.file_name();
        if name
            .as_encoded_bytes()
            .starts_with(REPLACEMENT_PREFIX.as_bytes())
        {
            found.push(entry.path());
        }
    }
    Ok(found)
}

fn stale_files(db_path: &Path) -> Result<Vec<PathBuf>, StateMaintenanceError> {
    let dir = db_path.parent().expect("a database path has a parent");
    let mut found = abandoned_replacements(dir)?;
    if entry_exists(db_path)? {
        return Ok(found);
    }
    for path in sidecar_paths(db_path) {
        if entry_exists(&path)? {
            found.push(path);
        }
    }
    Ok(found)
}

// Cleanup requires the database entry itself to be absent. A dangling link
// is an existing obstruction, and orphaned sidecar links must still be found.
fn entry_exists(path: &Path) -> Result<bool, StateMaintenanceError> {
    crate::local_directory::entry_exists(path)
        .map_err(|source| StateMaintenanceError::io(path, source))
}

fn sidecar_paths(db_path: &Path) -> [PathBuf; 2] {
    ["-wal", "-shm"].map(|suffix| sidecar_path(db_path, suffix))
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove_file_if_exists(path: &Path) -> Result<(), StateMaintenanceError> {
    crate::local_directory::remove_file_if_present(path)
        .map(drop)
        .map_err(|source| StateMaintenanceError::io(path, source))
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_schema_version_for_test(
    layout: &RepositoryLayout,
    version: i64,
) -> Result<(), StateMaintenanceError> {
    let db_path = layout.materialized_db_path();
    let conn = Connection::open(&db_path).map_err(|source| StateStoreError::OpenFailed {
        path: db_path,
        source: super::error::StateSqlError::from_sqlite(source),
    })?;
    conn.pragma_update(None, "user_version", version)
        .map_err(StateStoreError::from)?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub const fn current_schema_version_for_test() -> i64 {
    super::schema::SCHEMA_VERSION
}

#[cfg(any(test, feature = "test-support"))]
pub fn reset_database_for_test(layout: &RepositoryLayout) -> Result<(), StateMaintenanceError> {
    let db_path = layout.materialized_db_path();
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|source| StateMaintenanceError::io(parent, source))?;
    }
    for path in std::iter::once(db_path.clone()).chain(sidecar_paths(&db_path)) {
        remove_file_if_exists(&path)?;
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub fn create_stale_sidecar_for_test(
    layout: &RepositoryLayout,
) -> Result<(), StateMaintenanceError> {
    let db_path = layout.materialized_db_path();
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|source| StateMaintenanceError::io(parent, source))?;
    }
    let path = sidecar_path(&db_path, "-wal");
    std::fs::write(&path, []).map_err(|source| StateMaintenanceError::io(path, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A damaged database whose intact log still holds committed pages.
    fn damaged_store_with_log() -> (tempfile::TempDir, RepositoryLayout) {
        let tmp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(tmp.path().to_path_buf());
        let db_path = layout.materialized_db_path();
        let store = StateStore::open(&layout).unwrap();
        // Keep a real log: closing the last connection would remove it.
        let wal = std::fs::read(sidecar_path(&db_path, "-wal")).unwrap();
        assert!(!wal.is_empty());
        drop(store);
        std::fs::write(&db_path, b"not a database").unwrap();
        std::fs::write(sidecar_path(&db_path, "-wal"), wal).unwrap();
        (tmp, layout)
    }

    #[test]
    fn a_rebuild_never_replays_the_log_of_the_damaged_database() {
        let (_tmp, layout) = damaged_store_with_log();
        rebuild_atomically(&layout).unwrap();
        assert!(matches!(
            inspect_database(&layout).unwrap(),
            StateDatabaseHealth::Healthy {
                validation_required: true
            }
        ));
    }

    #[test]
    fn a_failed_publication_leaves_no_log_for_the_next_database() {
        let (_tmp, layout) = damaged_store_with_log();
        let db_path = layout.materialized_db_path();
        let replacement = tempfile::NamedTempFile::new_in(db_path.parent().unwrap()).unwrap();
        std::fs::remove_file(replacement.path()).unwrap();
        assert!(matches!(
            publish_replacement(replacement, &db_path),
            Err(StateMaintenanceError::PersistFailed { .. })
        ));
        for path in sidecar_paths(&db_path) {
            assert!(!entry_exists(&path).unwrap());
        }
        assert!(matches!(
            inspect_database(&layout).unwrap(),
            StateDatabaseHealth::Absent
        ));
    }

    #[test]
    fn a_busy_version_read_cannot_authorize_a_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.sqlite3");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA user_version = 1; BEGIN EXCLUSIVE")
            .unwrap();
        let mut reader =
            Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();

        assert!(matches!(
            inspect_connection(&mut reader),
            Err(StateMaintenanceError::State(StateStoreError::QueryFailed { source, .. }))
                if source.kind() == StateSqlErrorKind::Busy
        ));
        writer.execute_batch("ROLLBACK").unwrap();
        assert_eq!(
            reader
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
