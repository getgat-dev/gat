//! Safe wording for durable output failures.

use crate::error::Failure;
use crate::output::{Stream, WriteFailure};

impl From<WriteFailure> for Failure {
    fn from(failure: WriteFailure) -> Self {
        let summary = match failure.stream {
            Stream::Stdout => "Could not write command output to stdout",
            Stream::Stderr => "Could not write command output to stderr",
        };
        Self::new(super::io_diagnostic(&failure.source, summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_failure_keeps_the_os_category_but_not_its_message() {
        for (kind, cause) in [
            (
                std::io::ErrorKind::StorageFull,
                Some("The storage device is full."),
            ),
            (std::io::ErrorKind::BrokenPipe, None),
        ] {
            let failure = Failure::from(WriteFailure {
                stream: Stream::Stdout,
                source: std::io::Error::new(kind, "SENTINEL_WRITE"),
            });
            assert_eq!(failure.diagnostic().detail().as_deref(), cause);
            assert!(failure.diagnostic().summary().contains("stdout"));
            assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
        }
    }
}
