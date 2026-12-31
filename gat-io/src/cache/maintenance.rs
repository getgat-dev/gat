use super::object::TEMP_PREFIX;
use super::proof::{
    CACHE_DB_FILENAME, CACHE_DB_SIDECARS, CacheProofError, CacheState, CacheStateError,
    SCHEMA_VERSION,
};
use crate::database_health::{DatabaseUnreadable, DbErrorSource, DbIntegrityFailure, is_corrupt};
use crate::local_directory::{remove_dir_if_empty, remove_file_if_present};
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum CacheDatabaseHealth {
    Absent,
    Healthy,
    UnsupportedVersion(i64),
    Unreadable(DatabaseUnreadable),
}

#[derive(Debug, thiserror::Error)]
pub enum CacheMaintenanceError {
    #[error("could not access `{}`", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Proof(#[from] CacheProofError),
}

pub struct CacheMaintenance<'cache> {
    root: &'cache crate::cache::root::CacheRootInner,
}

impl<'cache> CacheMaintenance<'cache> {
    pub(crate) const fn new(root: &'cache crate::cache::root::CacheRootInner) -> Self {
        Self { root }
    }

    /// Check the database without creating or changing any file.
    ///
    /// # Errors
    /// Returns an error if the database cannot be reached or keeps changing
    /// during the inspection. Damage is a finding, not an error.
    pub fn inspect_database(&self) -> Result<CacheDatabaseHealth, CacheMaintenanceError> {
        let path = self.root.objects_dir.join(CACHE_DB_FILENAME);
        if let Some(health) = inspect_file(&path)? {
            return Ok(health);
        }
        crate::sql::inspect_without_writing(&path, inspect_connection, |health| {
            matches!(health, Ok(health) if !matches!(health, CacheDatabaseHealth::Unreadable(_)))
        })
        .flatten()
        .map_err(inspection_failed)
    }

    /// As [`Self::inspect_database`], for the holder of the claim. `SQLite` may
    /// create the files it needs to read a log that an interrupted process left.
    ///
    /// # Errors
    /// Returns an error if cache storage cannot be prepared or the database
    /// cannot be reached.
    pub fn inspect_database_for_repair(
        &self,
        _claim: &super::CacheClaim,
    ) -> Result<CacheDatabaseHealth, CacheMaintenanceError> {
        let path = self.root.objects_dir.join(CACHE_DB_FILENAME);
        if let Some(health) = inspect_file(&path)? {
            return Ok(health);
        }
        self.prepare_directory()?;
        inspect_connection(Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        ))
        .map_err(inspection_failed)
    }

    /// Replace the database files. The claim excludes every other operation
    /// that records proofs, which would keep writing to the unlinked files.
    pub fn rebuild_database(
        &self,
        _claim: &super::CacheClaim,
    ) -> Result<(), CacheMaintenanceError> {
        rebuild_database(&self.prepare_directory()?)
    }

    pub fn count_temporary_objects(&self) -> Result<usize, CacheMaintenanceError> {
        temporary_entries(&self.root.objects_dir, false)
    }

    /// Delete every unpublished file. The claim proves that no ingest still
    /// writes one of them.
    pub fn purge_temporary_objects(
        &self,
        _claim: &super::CacheClaim,
    ) -> Result<usize, CacheMaintenanceError> {
        temporary_entries(&self.root.objects_dir, true)
    }

    /// Delete every object and its recorded proof, returning how many
    /// objects this call removed.
    pub fn purge_objects(
        &self,
        _claim: &super::CacheClaim,
    ) -> Result<usize, CacheMaintenanceError> {
        let purged = purge_objects(&self.root.objects_dir)?;
        let directory = self.prepare_directory()?;
        // Read-only commands can keep a healthy database open while objects
        // are purged. Unlinking it would leave them reading files that a new
        // connection no longer shares.
        match CacheState::open_strict(&directory) {
            Ok(state) => state.clear().map_err(CacheProofError::from)?,
            Err(error) if error.is_damage() => rebuild_database(&directory)?,
            Err(error) => return Err(CacheProofError::from(error).into()),
        }
        Ok(purged)
    }

    fn prepare_directory(
        &self,
    ) -> Result<super::root::PreparedCacheDirectory<'_>, CacheMaintenanceError> {
        self.root
            .prepare_directory()
            .map_err(|error| CacheMaintenanceError::io(error.path, error.source))
    }

    /// Sweep independent first-level directories concurrently, deleting
    /// objects only under a `claim`. Without one this is a preview that counts
    /// what would be deleted. Decisions may
    /// overlap; all groups finish and proof cleanup is attempted for confirmed
    /// deletions before a traversal or decision failure is returned.
    pub fn sweep<E: Send>(
        &self,
        claim: Option<&super::CacheClaim>,
        decide: impl Fn(gat_core::oid::Oid) -> Result<super::enumeration::CacheSweepDecision, E> + Sync,
    ) -> Result<
        Result<super::enumeration::CacheSweepStats, E>,
        super::enumeration::CacheEnumerationError,
    > {
        super::enumeration::sweep_objects(self.root, claim.is_none(), decide)
    }
}

impl CacheMaintenanceError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// The finding, if there is no regular file to open.
fn inspect_file(path: &Path) -> Result<Option<CacheDatabaseHealth>, CacheMaintenanceError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(None),
        Ok(_) => Ok(Some(CacheDatabaseHealth::Unreadable(
            DatabaseUnreadable::NotARegularFile,
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(Some(CacheDatabaseHealth::Absent))
        }
        Err(source) => Err(CacheMaintenanceError::io(path, source)),
    }
}

fn inspection_failed(source: rusqlite::Error) -> CacheMaintenanceError {
    CacheProofError::from(CacheStateError::QueryFailed {
        operation: "inspecting the database",
        source,
    })
    .into()
}

/// Only confirmed damage is a finding, because it authorizes a rebuild.
fn inspect_connection(conn: rusqlite::Result<Connection>) -> rusqlite::Result<CacheDatabaseHealth> {
    let conn = match conn {
        Ok(conn) => conn,
        Err(error) => {
            return Ok(CacheDatabaseHealth::Unreadable(
                DatabaseUnreadable::OpenFailed(confirmed_damage(error)?),
            ));
        }
    };
    let version: i64 = match conn.query_row("PRAGMA user_version", [], |row| row.get(0)) {
        Ok(version) => version,
        Err(error) => {
            return Ok(CacheDatabaseHealth::Unreadable(
                DatabaseUnreadable::SchemaVersionUnreadable(confirmed_damage(error)?),
            ));
        }
    };
    if version == 0 {
        return Ok(CacheDatabaseHealth::Unreadable(
            DatabaseUnreadable::NotInitialized { version },
        ));
    }
    if version != SCHEMA_VERSION {
        return Ok(CacheDatabaseHealth::UnsupportedVersion(version));
    }
    match conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)) {
        Ok(result) if result == "ok" => Ok(CacheDatabaseHealth::Healthy),
        Ok(result) => Ok(CacheDatabaseHealth::Unreadable(
            DatabaseUnreadable::IntegrityCheckFailed(DbIntegrityFailure::new(result)),
        )),
        Err(error) => Ok(CacheDatabaseHealth::Unreadable(
            DatabaseUnreadable::IntegrityCheckUnrunnable(confirmed_damage(error)?),
        )),
    }
}

fn confirmed_damage(error: rusqlite::Error) -> rusqlite::Result<DbErrorSource> {
    if is_corrupt(&error) {
        Ok(DbErrorSource::new(error))
    } else {
        Err(error)
    }
}

fn rebuild_database(
    directory: &super::root::PreparedCacheDirectory<'_>,
) -> Result<(), CacheMaintenanceError> {
    let objects_dir = directory.path();
    std::fs::create_dir_all(objects_dir)
        .map_err(|source| CacheMaintenanceError::io(objects_dir, source))?;
    remove_database_files(objects_dir)?;
    CacheState::open_strict(directory).map_err(CacheProofError::from)?;
    Ok(())
}

fn temporary_entries(objects_dir: &Path, remove: bool) -> Result<usize, CacheMaintenanceError> {
    let entries = match std::fs::read_dir(objects_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => return Err(CacheMaintenanceError::io(objects_dir, source)),
    };
    let mut count = 0;
    for entry in entries {
        let entry = entry.map_err(|source| CacheMaintenanceError::io(objects_dir, source))?;
        if entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
            let path = entry.path();
            // A live ingest can publish or discard its file after the listing.
            if !remove
                || remove_file_if_present(&path)
                    .map_err(|source| CacheMaintenanceError::io(path, source))?
            {
                count += 1;
            }
        }
    }
    Ok(count)
}

fn purge_objects(objects_dir: &Path) -> Result<usize, CacheMaintenanceError> {
    purge_namespace(&super::object::object_namespace_dir(objects_dir))
}

fn purge_namespace(path: &Path) -> Result<usize, CacheMaintenanceError> {
    let Some(entries) = crate::local_directory::read_directory_if_present(path)
        .map_err(|source| CacheMaintenanceError::io(path, source))?
    else {
        return Ok(0);
    };
    let entries = entries
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|source| CacheMaintenanceError::io(path, source))?;
    let purged = entries
        .into_par_iter()
        .map(|entry| {
            let path = entry.path();
            let removed = match entry.file_type() {
                Ok(file_type) if file_type.is_dir() => return purge_namespace(&path),
                Ok(_) => remove_file_if_present(&path),
                Err(source) => Err(source),
            };
            removed
                .map(usize::from)
                .map_err(|source| CacheMaintenanceError::io(path, source))
        })
        .try_reduce(|| 0, |a, b| Ok(a + b))?;
    remove_dir_if_empty(path).map_err(|source| CacheMaintenanceError::io(path, source))?;
    Ok(purged)
}

/// The database goes first. `SQLite` discards a log it finds beside a missing
/// database, while a database without its log could pass for an earlier,
/// healthy one.
fn remove_database_files(objects_dir: &Path) -> Result<(), CacheMaintenanceError> {
    for suffix in std::iter::once("").chain(CACHE_DB_SIDECARS) {
        let path = objects_dir.join(format!("{CACHE_DB_FILENAME}{suffix}"));
        remove_file_if_present(&path).map_err(|source| CacheMaintenanceError::io(path, source))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn purge_rejects_a_namespace_symlink_without_touching_its_target() {
        let cache = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let payload = external.path().join("user-file");
        std::fs::write(&payload, b"preserve").unwrap();
        let namespace = super::super::object::object_namespace_dir(cache.path());
        std::os::unix::fs::symlink(external.path(), &namespace).unwrap();
        assert!(
            matches!(purge_objects(cache.path()), Err(CacheMaintenanceError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::InvalidData)
        );
        assert_eq!(std::fs::read(payload).unwrap(), b"preserve");
        assert!(std::fs::symlink_metadata(namespace).unwrap().is_symlink());
    }

    #[test]
    fn purge_rejects_a_non_directory_namespace() {
        let cache = tempfile::tempdir().unwrap();
        let namespace = super::super::object::object_namespace_dir(cache.path());
        std::fs::write(&namespace, b"preserve").unwrap();
        assert!(purge_objects(cache.path()).is_err());
        assert_eq!(std::fs::read(namespace).unwrap(), b"preserve");
    }

    #[test]
    fn purge_objects_removes_only_the_blake3_namespace() {
        let tmp = tempfile::tempdir().unwrap();
        let objects = tmp.path();
        std::fs::create_dir_all(objects.join("blake3/aa/bb")).unwrap();
        std::fs::write(objects.join("blake3/aa/object-a"), b"a").unwrap();
        std::fs::write(objects.join("blake3/aa/bb/object-b"), b"b").unwrap();
        std::fs::create_dir_all(objects.join("sha256/aa")).unwrap();
        std::fs::write(objects.join("sha256/aa/unknown"), b"unknown").unwrap();
        // A case variant is a separate namespace only on case-sensitive volumes.
        let case_sensitive = !objects.join("BLAKE3").exists();
        if case_sensitive {
            std::fs::create_dir_all(objects.join("BLAKE3/AA")).unwrap();
            std::fs::write(objects.join("BLAKE3/AA/unknown"), b"unknown").unwrap();
        }
        std::fs::create_dir_all(objects.join("aa")).unwrap();
        std::fs::write(objects.join("aa/legacy"), b"legacy").unwrap();
        std::fs::write(objects.join(format!("{TEMP_PREFIX}active")), b"temporary").unwrap();
        std::fs::write(objects.join("unrecognized"), b"state").unwrap();

        assert_eq!(purge_objects(objects).unwrap(), 2);

        assert!(!objects.join("blake3").exists());
        assert!(objects.join("sha256/aa/unknown").exists());
        if case_sensitive {
            assert!(objects.join("BLAKE3/AA/unknown").exists());
        }
        assert!(objects.join("aa/legacy").exists());
        assert!(objects.join(format!("{TEMP_PREFIX}active")).exists());
        assert!(objects.join("unrecognized").exists());
    }

    /// A connection that outlives the purge must keep sharing the database
    /// with later ones rather than write to an unlinked file.
    #[test]
    fn purging_objects_clears_a_healthy_database_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let root = super::super::CacheRoot::for_test(tmp.path());
        let oid = gat_core::oid::Oid::from_bytes([1; 32]);
        let file = tmp.path().join("observed");
        std::fs::write(&file, b"observed").unwrap();
        let proof = crate::file_state::observe_regular_file_no_follow(&file).unwrap();
        let open = CacheState::open_for_test(tmp.path());
        open.upsert(&oid, &proof).unwrap();

        let claim = root.claim().unwrap().unwrap();
        root.maintenance().purge_objects(&claim).unwrap();
        assert_eq!(open.lookup(&oid).unwrap(), None);

        open.upsert(&oid, &proof).unwrap();
        let later = CacheState::open_for_test(tmp.path());
        assert_eq!(later.lookup(&oid).unwrap(), Some(proof));
    }

    #[test]
    fn purging_objects_replaces_an_unreadable_database_and_its_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let root = super::super::CacheRoot::for_test(tmp.path());
        std::fs::write(tmp.path().join(CACHE_DB_FILENAME), b"not a database").unwrap();
        for sidecar in CACHE_DB_SIDECARS {
            let path = tmp.path().join(format!("{CACHE_DB_FILENAME}{sidecar}"));
            std::fs::write(path, b"stale").unwrap();
        }
        let claim = root.claim().unwrap().unwrap();
        root.maintenance().purge_objects(&claim).unwrap();
        assert!(matches!(
            root.maintenance().inspect_database().unwrap(),
            CacheDatabaseHealth::Healthy
        ));
        assert!(
            !tmp.path()
                .join(format!("{CACHE_DB_FILENAME}-journal"))
                .exists()
        );
    }

    /// A database that is only inaccessible may be intact, and other
    /// repositories can share it.
    #[test]
    fn only_damage_is_reported_as_an_unreadable_database() {
        use rusqlite::ffi;
        let inspect = |code| {
            inspect_connection(Err(rusqlite::Error::SqliteFailure(
                ffi::Error::new(code),
                None,
            )))
        };
        for code in [
            ffi::SQLITE_BUSY,
            ffi::SQLITE_CANTOPEN,
            ffi::SQLITE_PERM,
            ffi::SQLITE_IOERR,
        ] {
            assert!(inspect(code).is_err(), "{code}");
        }
        for code in [ffi::SQLITE_NOTADB, ffi::SQLITE_CORRUPT] {
            assert!(matches!(
                inspect(code),
                Ok(CacheDatabaseHealth::Unreadable(
                    DatabaseUnreadable::OpenFailed(_)
                ))
            ));
        }
    }

    #[test]
    fn a_busy_version_read_cannot_authorize_a_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(CACHE_DB_FILENAME);
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA user_version = 1; BEGIN EXCLUSIVE")
            .unwrap();
        let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        assert!(inspect_connection(Ok(reader)).is_err());
    }

    /// Removal can be interrupted after any file.
    #[test]
    fn a_log_that_outlives_its_database_is_never_replayed() {
        let tmp = tempfile::tempdir().unwrap();
        let oid = gat_core::oid::Oid::from_bytes([1; 32]);
        let file = tmp.path().join("observed");
        std::fs::write(&file, b"observed").unwrap();
        let proof = crate::file_state::observe_regular_file_no_follow(&file).unwrap();
        let log = tmp.path().join(format!("{CACHE_DB_FILENAME}-wal"));
        // Keep a real log: closing the last connection would remove it.
        let state = CacheState::open_for_test(tmp.path());
        state.upsert(&oid, &proof).unwrap();
        let pending = std::fs::read(&log).unwrap();
        assert!(!pending.is_empty());
        drop(state);

        std::fs::remove_file(tmp.path().join(CACHE_DB_FILENAME)).unwrap();
        std::fs::write(&log, pending).unwrap();
        let state = CacheState::open_for_test(tmp.path());
        assert_eq!(state.lookup(&oid).unwrap(), None);
        state.upsert(&oid, &proof).unwrap();
        assert_eq!(state.lookup(&oid).unwrap(), Some(proof));
    }

    #[test]
    fn repair_reads_a_log_whose_shared_memory_file_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = super::super::CacheRoot::for_test(tmp.path());
        let log = tmp.path().join(format!("{CACHE_DB_FILENAME}-wal"));
        let state = CacheState::open_for_test(tmp.path());
        let pending = std::fs::read(&log).unwrap();
        drop(state);
        std::fs::write(&log, pending).unwrap();
        let claim = root.claim().unwrap().unwrap();
        assert!(matches!(
            root.maintenance()
                .inspect_database_for_repair(&claim)
                .unwrap(),
            CacheDatabaseHealth::Healthy
        ));
    }
}
