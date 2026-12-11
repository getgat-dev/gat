//! Safe wording for durable output failures.

use crate::error::{Diagnostic, Failure};
use crate::output::{Stream, WriteFailure};

impl From<WriteFailure> for Failure {
    fn from(failure: WriteFailure) -> Self {
        let summary = match failure.stream {
            Stream::Stdout => "Could not write command output to stdout",
            Stream::Stderr => "Could not write command output to stderr",
        };
        Self::with_source(
            Diagnostic::new(super::io_code(&failure.source), summary),
            failure,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn write_failure_keeps_the_os_category_but_not_its_message() {
        for (kind, code) in [
            (std::io::ErrorKind::StorageFull, ErrorCode::StorageExhausted),
            (
                std::io::ErrorKind::BrokenPipe,
                ErrorCode::FilesystemUnavailable,
            ),
        ] {
            let failure = Failure::from(WriteFailure {
                stream: Stream::Stdout,
                source: std::io::Error::new(kind, "SENTINEL_WRITE"),
            });
            assert_eq!(failure.diagnostic().code(), code);
            assert!(failure.diagnostic().summary().contains("stdout"));
            assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
            assert!(failure.technical_source().is_some());
        }
    }
}
