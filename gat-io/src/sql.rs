//! Shared SQLite scratch storage, read-only access and statement sizing.

use crate::file_state::{StatProof, stat_proof_from_metadata};
use rusqlite::{Connection, OpenFlags};
use std::fmt::Write as _;
use std::path::Path;

/// Open a WAL database without creating or changing any file, which an
/// ordinary read-only connection does not promise: it creates the `-wal` and
/// `-shm` files, and cannot open the database at all on a read-only volume.
///
/// Without pending WAL frames the main file holds everything and is read as
/// immutable, which takes no lock. A checkpoint can then rewrite it under the
/// reader, so the caller gets its stat to check afterwards. With pending
/// frames, SQLite reads them through the existing `-shm` file and keeps the
/// snapshot itself.
pub(crate) fn open_without_writing(
    path: &Path,
) -> rusqlite::Result<(Connection, Option<StatProof>)> {
    let opened = std::fs::metadata(path)
        .ok()
        .as_ref()
        .and_then(stat_proof_from_metadata);
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let pending = std::fs::metadata(wal).is_ok_and(|wal| wal.len() > 0);
    let (access, opened) = match opened {
        Some(opened) if !pending => ("immutable", Some(opened)),
        _ => ("readonly_shm", None),
    };
    // Escape everything that has a meaning in a URI, and path separators so
    // that a leading pair never reads as an authority.
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a string cannot fail");
        }
    }
    write!(uri, "?{access}=1").expect("writing to a string cannot fail");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    Ok((Connection::open_with_flags(uri, flags)?, opened))
}

/// Whether the database at `path` still has the stat it had when
/// [`open_without_writing`] opened it.
pub(crate) fn is_unchanged(path: &Path, opened: &StatProof) -> bool {
    std::fs::metadata(path)
        .ok()
        .as_ref()
        .and_then(stat_proof_from_metadata)
        .is_some_and(|now| now.matches(opened))
}

/// Run `inspect` on a connection from [`open_without_writing`].
///
/// A checkpoint can rewrite the file under the connection, and a writer that
/// closes the database deletes the files the connection relies on. Both pass at
/// once and can look like damage, so a finding that is not `settled` counts
/// only if it persists.
///
/// # Errors
/// Returns `SQLITE_BUSY` if the file changed during every attempt.
pub(crate) fn inspect_without_writing<T>(
    path: &Path,
    mut inspect: impl FnMut(rusqlite::Result<Connection>) -> T,
    settled: impl Fn(&T) -> bool,
) -> rusqlite::Result<T> {
    let (found, unchanged) = retry_disturbed(
        || {
            let (conn, opened) = match open_without_writing(path) {
                Ok((conn, opened)) => (Ok(conn), opened),
                Err(error) => (Err(error), None),
            };
            let found = inspect(conn);
            let unchanged = opened.is_none_or(|opened| is_unchanged(path, &opened));
            (found, unchanged)
        },
        |(found, unchanged)| *unchanged && settled(found),
    );
    if unchanged { Ok(found) } else { Err(busy()) }
}

/// Repeat a read that another process can disturb for a moment until it is
/// `settled`, and accept the last of a few attempts either way.
pub(crate) fn retry_disturbed<T>(
    mut attempt: impl FnMut() -> T,
    settled: impl Fn(&T) -> bool,
) -> T {
    for _ in 0..2 {
        let found = attempt();
        if settled(&found) {
            return found;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    attempt()
}

pub(crate) fn busy() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None)
}

/// Private to one operation. SQLite can spill beyond the page cache and
/// removes the temporary file on close. Nothing is attached to the repository.
pub(crate) fn scratch_database(schema: &str) -> rusqlite::Result<rusqlite::Connection> {
    let db = rusqlite::Connection::open("")?;
    db.execute_batch("PRAGMA cache_size = -1024; BEGIN;")?;
    db.execute_batch(schema)?;
    Ok(db)
}

/// Bound variables per statement, a tenth of what the bundled SQLite allows.
/// Every connection caches its last statements, and each holds memory in
/// proportion to its variables: larger ones cost megabytes and run no faster.
/// Transaction and application window sizes are independent of this limit.
const SQL_BIND_BUDGET: usize = 3_000;

pub(crate) const fn sql_chunk_size(binds_per_row: usize) -> usize {
    sql_chunk_size_with_shared_binds(binds_per_row, 0)
}

/// Numbered parameters shared by every row consume one slot per statement.
pub(crate) const fn sql_chunk_size_with_shared_binds(
    binds_per_row: usize,
    shared_binds: usize,
) -> usize {
    (SQL_BIND_BUDGET - shared_binds) / binds_per_row
}

/// Pack an iterator into full statements and at most one short tail.
/// This keeps the statement cache small even for a sparse filtered input.
pub(crate) fn for_sql_chunks<T, E>(
    rows: impl IntoIterator<Item = T>,
    size: usize,
    mut visit: impl FnMut(&[T]) -> Result<(), E>,
) -> Result<(), E> {
    assert!(size > 0, "a SQL chunk must hold at least one row");
    let mut rows = rows.into_iter().fuse();
    let mut chunk = Vec::with_capacity(rows.size_hint().0.min(size));
    loop {
        chunk.clear();
        chunk.extend(rows.by_ref().take(size));
        if chunk.is_empty() {
            return Ok(());
        }
        visit(&chunk)?;
    }
}

/// Expand one placeholder or VALUES tuple without building a temporary
/// vector of string slices for every statement.
pub(crate) fn sql_placeholders(unit: &str, n: usize) -> String {
    match n {
        0 => String::new(),
        1 => unit.to_owned(),
        _ => {
            let mut list = format!("{unit}, ").repeat(n);
            list.truncate(list.len() - 2);
            list
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_inspection_repeats_until_no_checkpoint_disturbs_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("db.sqlite3");
        let writer = Connection::open(&path).unwrap();
        let version = |conn: rusqlite::Result<Connection>| {
            conn.unwrap()
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap()
        };
        for disturbances in [1, usize::MAX] {
            let mut attempts = 0;
            let found = inspect_without_writing(
                &path,
                |conn| {
                    let found = version(conn);
                    if attempts < disturbances {
                        writer
                            .execute_batch(&format!(
                                "CREATE TABLE t{found}(x); PRAGMA user_version = {}",
                                found + 1
                            ))
                            .unwrap();
                    }
                    attempts += 1;
                    found
                },
                |_| true,
            );
            if disturbances == 1 {
                assert_eq!((found.unwrap(), attempts), (1, 2));
            } else {
                assert_eq!(
                    found.unwrap_err().sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy)
                );
                assert_eq!(attempts, 3);
            }
        }
    }

    #[test]
    fn an_unsettled_finding_counts_only_if_it_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("db.sqlite3");
        let mut attempts = 0;
        let found = inspect_without_writing(
            &path,
            |conn| {
                attempts += 1;
                conn.is_ok()
            },
            |opened| *opened,
        );
        assert_eq!((found, attempts), (Ok(false), 3));
    }

    #[test]
    fn sql_chunks_pack_filtered_rows_and_stop_at_the_first_error() {
        let rows = (0..21).filter(|n| n % 3 == 0);
        let mut chunks = Vec::new();
        for_sql_chunks(rows, 3, |chunk| {
            chunks.push(chunk.to_vec());
            Ok::<_, ()>(())
        })
        .unwrap();
        assert_eq!(chunks, [vec![0, 3, 6], vec![9, 12, 15], vec![18]]);

        let mut inputs = 0..10;
        assert_eq!(for_sql_chunks(&mut inputs, 3, |_| Err("stop")), Err("stop"));
        assert_eq!(inputs.next(), Some(3));
    }

    #[test]
    fn placeholders_preserve_shared_parameters_and_separators() {
        for unit in ["?", "(?, ?)", "(?1, ?, ?)"] {
            for n in [0, 1, 2, sql_chunk_size(1)] {
                assert_eq!(sql_placeholders(unit, n), vec![unit; n].join(", "));
            }
        }
        assert_eq!(sql_chunk_size_with_shared_binds(2, 1), 1_499);
    }
}
