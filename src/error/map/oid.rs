//! `Failure` mapping for `gat_core::oid`'s typed errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use gat_core::oid::OidFormatError;

impl From<OidFormatError> for Failure {
    fn from(err: OidFormatError) -> Self {
        Self::with_source(
            Diagnostic::new(ErrorCode::Internal, "An object identifier was malformed")
                .with_hint("This should not happen in normal use; it may indicate corrupted state"),
            err,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_oid_text_is_retained_but_never_rendered() {
        let failure = Failure::from(OidFormatError::NotLowercaseHex {
            hex: "SENTINEL_OID\n\u{1b}[31m".to_owned(),
        });
        assert_eq!(failure.diagnostic().code(), ErrorCode::Internal);
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
        assert!(
            failure
                .technical_source()
                .is_some_and(|source| source.to_string().contains("SENTINEL_OID"))
        );
    }
}
