//! `Failure` mapping for `gat_command::ConfigError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::{ConfigError, ResourceAction};
use gat_core::config_keys::ConfigResource;

impl From<ConfigError> for Failure {
    fn from(err: ConfigError) -> Self {
        match err {
            ConfigError::ManagedResource {
                key,
                resource,
                action,
            } => Self::expected(resource_diagnostic(&key, resource, action)),
            ConfigError::UnknownKey { key } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidArgumentValue, "Unknown config key")
                    .with_subject(UserLine::config_key(&key))
                    .with_detail(UserLine::compose([
                        UserLine::authored("Expected one of: "),
                        UserLine::join(
                            gat_core::config_keys::SettingKey::CANONICAL
                                .into_iter()
                                .map(|key| UserLine::config_key(key.as_str())),
                            ", ",
                        ),
                    ])),
            ),
            ConfigError::WrongValueCount { key, got } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidArgumentValue, "Wrong number of values")
                    .with_subject(UserLine::config_key(key.as_str()))
                    .with_detail(UserLine::compose([
                        UserLine::authored("`"),
                        UserLine::identifier(key.as_str()),
                        UserLine::authored("` takes exactly one value (got "),
                        UserLine::count(got),
                        UserLine::authored(")"),
                    ]))
                    .with_hint(UserLine::compose([
                        UserLine::authored("Use `"),
                        UserLine::compose([
                            UserLine::authored("gat config "),
                            UserLine::identifier(key.as_str()),
                            UserLine::authored(" <value>"),
                        ])
                        .unbroken(),
                        UserLine::authored("`."),
                    ])),
            ),
            ConfigError::ClearNotSupportedForScalar { key } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "`--clear` isn't supported here",
                )
                .with_subject(UserLine::config_key(key.as_str()))
                .with_hint("Use `--unset` instead for a scalar key."),
            ),
            ConfigError::EmptyListNotAllowed { key } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "At least one value is required",
                )
                .with_subject(UserLine::config_key(key.as_str()))
                .with_hint("Use `--clear` to persist an explicit empty list."),
            ),
            ConfigError::ClearAlwaysInvalid { ref key, .. } => Self::with_source(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "This key cannot be cleared to an empty list",
                )
                .with_subject(UserLine::config_key(key.as_str())),
                err,
            ),
            ConfigError::Config(source) => source.into(),
            ConfigError::Repository(source) => (*source).into(),
        }
    }
}

fn resource_diagnostic(key: &str, resource: ConfigResource, action: ResourceAction) -> Diagnostic {
    let (inspect, update, unset, help) = match (resource, key) {
        (ConfigResource::Remote, "remotes.default") => (
            "gat remote default",
            "gat remote default <name>",
            Some("gat remote default --unset"),
            "gat remote default --help",
        ),
        (ConfigResource::Selection, "selections.default") => (
            "gat selection default",
            "gat selection default <name>",
            Some("gat selection default --unset"),
            "gat selection default --help",
        ),
        (ConfigResource::Remote, _) => (
            "gat remote show <name>",
            "gat remote update <name> --url <url>",
            None,
            "gat remote --help",
        ),
        (ConfigResource::Route, _) => (
            "gat route show <name>",
            "gat route update <name> --path <path> --remote <remote>",
            None,
            "gat route --help",
        ),
        (ConfigResource::Mount, _) => (
            "gat mount show <name>",
            "gat mount update <name>",
            None,
            "gat mount --help",
        ),
        (ConfigResource::Selection, _) => (
            "gat selection show <name>",
            "gat selection update <name> --path <path>",
            None,
            "gat selection --help",
        ),
    };
    let primary = match action {
        ResourceAction::Inspect => UserLine::use_hint(
            inspect,
            if unset.is_some() {
                " to inspect the default."
            } else {
                " to inspect a named definition."
            },
        ),
        ResourceAction::Edit(scope) | ResourceAction::Unset(scope) => {
            let (command, suffix) = match (action, unset) {
                (ResourceAction::Unset(_), Some(command)) => (command, " to restore inheritance."),
                (_, Some(_)) => (update, " to choose the default."),
                (_, None) => (
                    update,
                    " with the fields to change. Omit fields you want to keep.",
                ),
            };
            UserLine::compose([
                UserLine::authored("Use "),
                UserLine::scoped_command(command, scope),
                UserLine::authored(suffix),
            ])
        }
    };
    let mut diagnostic = Diagnostic::new(
        ErrorCode::InvalidArgumentValue,
        "Managed resources use their own commands",
    )
    .with_subject(UserLine::config_key(key))
    .with_hint(primary)
    .with_hint(UserLine::use_hint(
        help,
        " for available operations and options.",
    ));
    if resource == ConfigResource::Mount
        && action != ResourceAction::Inspect
        && key.strip_prefix("mounts.").is_some_and(|field| {
            field
                .split_once('.')
                .is_some_and(|(_, field)| field == "rev_lock")
        })
    {
        diagnostic = diagnostic.with_detail(
            "`rev_lock` is generated by mount add/update. Use `--rev <rev>` to select a revision.",
        );
    }
    diagnostic
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_rejections_offer_the_owning_update_command_and_escape_keys() {
        for (resource, command) in [
            (
                ConfigResource::Remote,
                "gat remote update <name> --url <url>",
            ),
            (
                ConfigResource::Route,
                "gat route update <name> --path <path> --remote <remote>",
            ),
            (ConfigResource::Mount, "gat mount update <name>"),
            (
                ConfigResource::Selection,
                "gat selection update <name> --path <path>",
            ),
        ] {
            let failure: Failure = ConfigError::ManagedResource {
                key: "name\nSENTINEL\x1b[31m.field".to_string(),
                resource,
                action: ResourceAction::Edit(gat_core::config::ConfigScope::Project),
            }
            .into();
            let diagnostic = failure.diagnostic();
            let subject = diagnostic.subject_line().unwrap().as_str();
            assert!(!subject.contains('\n'));
            assert!(!subject.contains('\x1b'));
            assert!(diagnostic.hints().iter().any(|hint| hint.contains(command)));
        }
    }

    #[test]
    fn unknown_keys_retain_canonical_choices_as_separate_words() {
        let failure: Failure = ConfigError::UnknownKey {
            key: "selection\nSENTINEL".to_string(),
        }
        .into();
        let diagnostic = failure.diagnostic();
        assert!(!diagnostic.subject_line().unwrap().as_str().contains('\n'));
        let detail = &diagnostic.detail_lines()[0];
        let words: Vec<_> = detail.wrapping_words().collect();
        for key in gat_core::config_keys::SettingKey::CANONICAL {
            assert!(
                words
                    .iter()
                    .any(|word| word.trim_end_matches(',') == key.as_str())
            );
        }
    }
}
