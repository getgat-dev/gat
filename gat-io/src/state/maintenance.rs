use super::{
    Schema, StateResultExt, StateSqlError, StateSqlErrorKind, StateStore, StateStoreError,
};
use crate::RepositoryLayout;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum StateDatabaseHealth {
    Absent,
    Healthy { validation_required: bool },
    Outdated(i64),
    NewerVersion(i64),
    Unreadable(StateDatabaseUnreadable),
}

#[derive(Debug)]
pub enum StateDatabaseUnreadable {
    NotARegularFile,
    OpenFailed(Box<dyn std::error::Error + Send + Sync>),
    SchemaVersionUnreadable(Box<dyn std::error::Error + Send + Sync>),
    IntegrityCheckFailed(String),
    IntegrityCheckUnrunnable(Box<dyn std::error::Error + Send + Sync>),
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
    Err(StateStoreError::QueryFailed {
        operation: "inspecting repository state".to_owned(),
        source,
    }
    .into())
}

pub fn inspect_database(
    repository: &RepositoryLayout,
) -> Result<StateDatabaseHealth, StateMaintenanceError> {
    let db_path = repository.materialized_db_path();
    let path = db_path.as_path();
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StateDatabaseHealth::Absent);
        }
        Err(source) => return Err(StateMaintenanceError::io(path, source)),
    };
    if !meta.is_file() {
        return Ok(StateDatabaseHealth::Unreadable(
            StateDatabaseUnreadable::NotARegularFile,
        ));
    }
    // A read-only connection may still create WAL coordination files.
    repository
        .local_directory()
        .ensure()
        .map_err(|error| StateMaintenanceError::io(error.path, error.source))?;
    let mut conn = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(conn) => conn,
        Err(err) => {
            return Ok(StateDatabaseHealth::Unreadable(
                StateDatabaseUnreadable::OpenFailed(confirmed_corruption(err)?),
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
                StateDatabaseUnreadable::SchemaVersionUnreadable(confirmed_corruption(err)?),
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
                StateDatabaseUnreadable::IntegrityCheckFailed(result),
            ));
        }
        Err(err) => {
            return Ok(StateDatabaseHealth::Unreadable(
                StateDatabaseUnreadable::IntegrityCheckUnrunnable(confirmed_corruption(err)?),
            ));
        }
    }
    match schema.validate(&snapshot) {
        Ok(checkpoint) => Ok(StateDatabaseHealth::Healthy {
            validation_required: checkpoint.validation_required,
        }),
        Err(StateStoreError::InvalidRow { detail }) => Ok(StateDatabaseHealth::Unreadable(
            StateDatabaseUnreadable::IntegrityCheckFailed(detail),
        )),
        // An access failure is not evidence that the database needs rebuilding.
        Err(error) => Err(error.into()),
    }
}

pub fn count_stale_sidecars(repository: &RepositoryLayout) -> Result<usize, StateMaintenanceError> {
    Ok(stale_sidecars(&repository.materialized_db_path())?.len())
}

pub fn remove_stale_sidecars(
    repository: &RepositoryLayout,
) -> Result<usize, StateMaintenanceError> {
    let sidecars = stale_sidecars(&repository.materialized_db_path())?;
    for path in &sidecars {
        remove_file_if_exists(path)?;
    }
    Ok(sidecars.len())
}

/// Rebuild the database without touching the live path until a complete,
/// checkpointed replacement is ready to publish.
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
    let tmp = tempfile::Builder::new()
        .prefix("state-repair-")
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
    crate::atomic::persist_with_retry(tmp, &db_path).map_err(|source| {
        StateMaintenanceError::PersistFailed {
            path: db_path.clone(),
            source,
        }
    })?;
    for path in sidecar_paths(&db_path) {
        remove_file_if_exists(&path)?;
    }
    Ok(())
}

fn stale_sidecars(db_path: &Path) -> Result<Vec<PathBuf>, StateMaintenanceError> {
    if entry_exists(db_path)? {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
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
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(StateMaintenanceError::io(path, source)),
    }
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
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(StateMaintenanceError::io(path, source)),
    }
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

#[cfg(any(test, feature = "test-support"))]
#[allow(
    clippy::missing_panics_doc,
    reason = "Repository database paths are constructed with a parent directory"
)]
pub fn repair_temp_count_for_test(
    layout: &RepositoryLayout,
) -> Result<usize, StateMaintenanceError> {
    let db_path = layout.materialized_db_path();
    let dir = db_path
        .parent()
        .expect("materialized database path has a parent");
    let entries =
        std::fs::read_dir(dir).map_err(|source| StateMaintenanceError::io(dir, source))?;
    let mut count = 0;
    for entry in entries {
        let entry = entry.map_err(|source| StateMaintenanceError::io(dir, source))?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("state-repair-")
        {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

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
