//! Statement sizing shared by the state and cache proof databases.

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
    fn placeholders_preserve_shared_parameters_and_separators() {
        for unit in ["?", "(?, ?)", "(?1, ?, ?)"] {
            for n in [0, 1, 2, sql_chunk_size(1)] {
                assert_eq!(sql_placeholders(unit, n), vec![unit; n].join(", "));
            }
        }
        assert_eq!(sql_chunk_size_with_shared_binds(2, 1), 14_999);
    }
}
