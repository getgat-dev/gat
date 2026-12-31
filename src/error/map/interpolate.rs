//! `Failure` mapping for remote interpolation errors.

use super::super::{Diagnostic, ErrorCode};
use crate::presentation::UserLine;

pub(super) fn interpolation_syntax_diagnostic() -> Diagnostic {
    Diagnostic::new(
        ErrorCode::InvalidArgumentValue,
        "Invalid `${...}` interpolation",
    )
    .with_hint(
        "Use `${NAME}` with a name matching [A-Za-z_][A-Za-z0-9_]*; `$$` \
         escapes a literal `$`.",
    )
}

pub(super) fn missing_variable_diagnostic(name: &str) -> Diagnostic {
    Diagnostic::new(
        ErrorCode::InvalidArgumentValue,
        UserLine::compose([
            UserLine::authored("Environment variable "),
            UserLine::identifier(name).inline(),
            UserLine::authored(" is not set"),
        ]),
    )
    .with_hint(UserLine::with_identifier(
        "Set the `",
        name,
        "` environment variable and try again.",
    ))
}

/// Two variables whose names the platform does not distinguish have different
/// values.
pub(super) fn ambiguous_variable_diagnostic(name: &gat_engine::EnvironmentName) -> Diagnostic {
    Diagnostic::new(
        ErrorCode::InvalidArgumentValue,
        "Duplicate environment name",
    )
    .with_subject(UserLine::identifier(name.as_str()))
    .with_hint(
        "Unset all but one. On Windows, names that differ only in letter case are the same \
         variable.",
    )
}
