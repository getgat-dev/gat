//! Why a local `SQLite` database cannot be used, shared by the state and cache
//! inspections.

/// Whether `SQLite` found the database itself damaged. Only that authorizes a
/// rebuild: a busy, inaccessible or full database fails too, but may be intact.
pub(crate) const fn is_corrupt(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    matches!(
        error,
        rusqlite::Error::SqliteFailure(error, _)
            if matches!(error.code, DatabaseCorrupt | NotADatabase)
    )
}

/// A database diagnostic forwarded transparently as a technical error source.
#[derive(Debug)]
pub struct DbErrorSource(Box<dyn std::error::Error + Send + Sync>);

impl DbErrorSource {
    pub(crate) fn new(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self(source.into())
    }
}

impl std::fmt::Display for DbErrorSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for DbErrorSource {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// `SQLite` integrity diagnostics retained only as a technical error source.
/// The raw text is not part of the command-facing report API.
///
/// ```compile_fail
/// use gat_io::DatabaseUnreadable;
/// fn detail(reason: DatabaseUnreadable) {
///     if let DatabaseUnreadable::IntegrityCheckFailed(detail) = reason {
///         let _: String = detail;
///     }
/// }
/// ```
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DbIntegrityFailure(String);

impl DbIntegrityFailure {
    pub(crate) const fn new(detail: String) -> Self {
        Self(detail)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn for_test(detail: String) -> Self {
        Self::new(detail)
    }
}

#[derive(Debug)]
pub enum DatabaseUnreadable {
    NotARegularFile,
    OpenFailed(DbErrorSource),
    SchemaVersionUnreadable(DbErrorSource),
    IntegrityCheckFailed(DbIntegrityFailure),
    IntegrityCheckUnrunnable(DbErrorSource),
    /// The file holds no schema. Only the cache reports this.
    NotInitialized {
        version: i64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn a_database_diagnostic_is_forwarded_without_an_extra_layer() {
        let source = DbErrorSource::new(std::io::Error::other("sqlite open sentinel"));
        assert_eq!(source.to_string(), "sqlite open sentinel");
        assert!(source.source().is_none());
    }
}
