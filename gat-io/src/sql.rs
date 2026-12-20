//! Shared SQLite scratch storage and statement sizing.

/// Private to one operation. SQLite can spill beyond the page cache and
/// removes the temporary file on close. Nothing is attached to the repository.
pub(crate) fn scratch_database(schema: &str) -> rusqlite::Result<rusqlite::Connection> {
    let db = rusqlite::Connection::open("")?;
    db.execute_batch("PRAGMA cache_size = -1024; BEGIN;")?;
    db.execute_batch(schema)?;
    Ok(db)
}

/// Leave headroom below the bundled SQLite limit of 32,766 variables.
/// Transaction and application window sizes are independent of this limit.
const SQL_BIND_BUDGET: usize = 30_000;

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
/// vector of up to 30,000 string slices for every statement.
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
        assert_eq!(sql_chunk_size_with_shared_binds(2, 1), 14_999);
    }
}
