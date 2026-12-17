//! `Failure` mapping for saved-selection and resource-scope errors.

use crate::error::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::{ResourceKind, ResourceScopeError, SavedSelectionError};

impl From<ResourceScopeError> for Failure {
    fn from(error: ResourceScopeError) -> Self {
        let flag = crate::presentation::config_scope_flag(error.actual);
        // Adding the same name overrides the definition only from a scope
        // that takes precedence.
        let hint = if error.requested.precedence() > error.actual.precedence() {
            UserLine::compose([
                UserLine::use_hint(
                    flag,
                    " with `update` or `remove` to change the effective definition. To override it, add the same name with ",
                ),
                UserLine::command(crate::presentation::config_scope_flag(error.requested)),
                UserLine::authored("."),
            ])
        } else {
            UserLine::use_hint(
                flag,
                " with `update` or `remove` to change the effective definition. To add a separate definition, choose a different name.",
            )
        };
        Self::expected(
            Diagnostic::new(
                ErrorCode::InvalidConfig,
                match error.kind {
                    ResourceKind::Remote => "Conflicting scope for remote",
                    ResourceKind::Route => "Conflicting scope for route",
                    ResourceKind::Selection => "Conflicting scope for selection",
                },
            )
            .with_subject(UserLine::identifier(&error.name))
            .with_detail(super::definition_scope(error.actual, Some(error.requested)))
            .with_hint(hint),
        )
    }
}

impl From<SavedSelectionError> for Failure {
    fn from(error: SavedSelectionError) -> Self {
        match error {
            SavedSelectionError::DefaultWouldDangle { name, chosen_in } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    "Removal would leave the default selection undefined",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_hint(super::default_removal_hint(
                    "gat selection default --unset",
                    chosen_in,
                )),
            ),
            SavedSelectionError::ReservedName => Self::expected(
                Diagnostic::new(ErrorCode::InvalidConfig, "Reserved selection name")
                    .with_subject("default")
                    .with_hint("Choose a different name."),
            ),
            SavedSelectionError::AlreadyExists { name } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidConfig, "Duplicate selection name")
                    .with_subject(UserLine::identifier(name.as_str()))
                    .with_hint(UserLine::run_hint(
                        "gat selection update --help",
                        " to see how to change the existing selection.",
                    )),
            ),
            SavedSelectionError::NotFound { name } => {
                Self::expected(super::super::config::unknown_selection(name.as_str()))
            }
            SavedSelectionError::Scope(source) => source.into(),
            SavedSelectionError::Repository(source) => source.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_mismatch_includes_both_scopes_in_a_separate_detail() {
        for (kind, resource) in [
            (ResourceKind::Selection, "selection"),
            (ResourceKind::Remote, "remote"),
            (ResourceKind::Route, "route"),
        ] {
            let failure = Failure::from(ResourceScopeError {
                kind,
                name: "runtime".into(),
                actual: gat_core::config::ConfigScope::Local,
                requested: gat_core::config::ConfigScope::Project,
            });
            let diagnostic = failure.diagnostic();
            assert_eq!(
                diagnostic.summary(),
                format!("Conflicting scope for {resource}")
            );
            assert_eq!(diagnostic.subject(), Some("runtime"));
            assert_eq!(
                diagnostic.detail().as_deref(),
                Some("Defined in: local · Requested: project")
            );
            assert!(diagnostic.hints()[0].contains("`--local`"));
            assert!(diagnostic.hints()[0].contains("choose a different name"));
        }
    }

    #[test]
    fn a_higher_precedence_request_is_told_how_to_override() {
        use gat_core::config::ConfigScope::{Global, Local, Project};
        for (actual, requested, flag) in [
            (Project, Local, "`--local`"),
            (Global, Project, "`--project`"),
        ] {
            let failure = Failure::from(ResourceScopeError {
                kind: ResourceKind::Remote,
                name: "runtime".into(),
                actual,
                requested,
            });
            let hint = &failure.diagnostic().hints()[0];
            assert!(
                hint.ends_with(&format!("add the same name with {flag}.")),
                "{hint}"
            );
        }
    }

    #[test]
    fn selection_names_and_scope_errors_never_inject_diagnostic_lines() {
        let sentinel = "runtime\nSENTINEL_SELECTION_NAME";
        for error in [
            SavedSelectionError::NotFound {
                name: sentinel.into(),
            },
            SavedSelectionError::AlreadyExists {
                name: sentinel.into(),
            },
            SavedSelectionError::Scope(ResourceScopeError {
                kind: gat_command::ResourceKind::Selection,
                name: sentinel.into(),
                requested: gat_core::config::ConfigScope::Local,
                actual: gat_core::config::ConfigScope::Project,
            }),
        ] {
            let failure = Failure::from(error);
            let subject = failure.diagnostic().subject().unwrap();
            assert_eq!(subject.lines().count(), 1);
            assert!(subject.contains("SENTINEL_SELECTION_NAME"));
        }
    }
}
