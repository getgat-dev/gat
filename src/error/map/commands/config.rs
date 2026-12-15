//! `Failure` mapping for `gat_command::ConfigError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::{ConfigError, ResourceAction};
use gat_core::config::ConfigKeyPath;
use gat_core::config_keys::{ConfigPath, ConfigResource, ResourceDefault, ResourceField};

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
                        UserLine::authored("Expected one value, received "),
                        UserLine::count(got),
                        UserLine::authored("."),
                    ]))
                    .with_hint(UserLine::compose([
                        UserLine::authored("Use "),
                        UserLine::compose([
                            UserLine::authored("gat config "),
                            UserLine::identifier(key.as_str()),
                            UserLine::authored(" <value>"),
                        ])
                        .inline(),
                        UserLine::authored("."),
                    ])),
            ),
            ConfigError::ClearNotSupportedForScalar { key } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "`--clear` requires a list setting",
                )
                .with_subject(UserLine::config_key(key.as_str()))
                .with_hint("Use `--unset` to restore inheritance."),
            ),
            ConfigError::EmptyListNotAllowed { key } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "At least one value is required",
                )
                .with_subject(UserLine::config_key(key.as_str()))
                .with_hint("Supply each list item as a separate argument, or use `--unset` to restore inheritance."),
            ),
            ConfigError::ClearAlwaysInvalid { ref key, .. } => Self::with_source(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "This setting requires a nonempty list",
                )
                .with_subject(UserLine::config_key(key.as_str()))
                .with_hint("Supply at least one value, or use `--unset` to restore inheritance."),
                err,
            ),
            ConfigError::Config(source) => source.into(),
            ConfigError::Repository(source) => (*source).into(),
        }
    }
}

/// A named entry can contain dots. Match its outer section and final field
/// against the same schema used for configuration document diagnostics.
fn resource_path(key: &str) -> Option<ConfigPath> {
    let (namespace, rest) = key.split_once('.')?;
    let path = match rest.rsplit_once('.') {
        Some(("", _)) => return None,
        Some((name, field)) => ConfigKeyPath::from_keys([namespace, name, field]),
        None => ConfigKeyPath::from_keys([namespace, rest]),
    };
    path.field_spec().map(|spec| spec.path)
}

/// Commands are fixed templates. Never copy a name or supplied value into them.
const fn update_command(field: ResourceField) -> &'static str {
    match field {
        ResourceField::RemoteUrl => "gat remote update <name> --url <url>",
        ResourceField::RoutePath => "gat route update <name> --path <path>",
        ResourceField::RouteRemote => "gat route update <name> --remote <remote>",
        ResourceField::MountUrl => "gat mount update <name> --url <url>",
        ResourceField::MountTarget => "gat mount update <name> --target <target>",
        ResourceField::MountPath => "gat mount update <name> --path <path>",
        ResourceField::MountRevision | ResourceField::MountRevisionLock => {
            "gat mount update <name> --rev <rev>"
        }
        ResourceField::MountInclude => "gat mount update <name> --include <pattern>",
        ResourceField::MountExclude => "gat mount update <name> --exclude <pattern>",
        ResourceField::SelectionPath => "gat selection update <name> --path <path>",
        ResourceField::SelectionInclude => "gat selection update <name> --include <pattern>",
        ResourceField::SelectionExclude => "gat selection update <name> --exclude <pattern>",
    }
}

fn resource_diagnostic(key: &str, resource: ConfigResource, action: ResourceAction) -> Diagnostic {
    let path = resource_path(key);
    let (inspect, help) = match resource {
        ConfigResource::Remote => ("gat remote show <name>", "gat remote --help"),
        ConfigResource::Route => ("gat route show <name>", "gat route --help"),
        ConfigResource::Mount => ("gat mount show <name>", "gat mount --help"),
        ConfigResource::Selection => ("gat selection show <name>", "gat selection --help"),
    };
    let change = |command, scope, suffix| {
        UserLine::compose([
            UserLine::authored("Use "),
            UserLine::scoped_command(command, scope),
            UserLine::authored(suffix),
        ])
    };
    let primary = match (path, action) {
        (Some(ConfigPath::ResourceDefault(default)), action) => {
            let (show, choose, unset) = match default {
                ResourceDefault::Remote => (
                    "gat remote default",
                    "gat remote default <name>",
                    "gat remote default --unset",
                ),
                ResourceDefault::Selection => (
                    "gat selection default",
                    "gat selection default <name>",
                    "gat selection default --unset",
                ),
            };
            match action {
                ResourceAction::Inspect => UserLine::run_hint(show, " to inspect the default."),
                ResourceAction::Edit(scope) => change(choose, scope, " to choose the default."),
                ResourceAction::Reset(scope) => change(unset, scope, " to restore inheritance."),
            }
        }
        (Some(ConfigPath::ResourceField(field)), ResourceAction::Edit(scope)) => {
            let suffix = if resource == ConfigResource::Mount {
                " to update the field and refresh the mount."
            } else {
                " to change the field."
            };
            change(update_command(field), scope, suffix)
        }
        (Some(ConfigPath::ResourceField(field)), ResourceAction::Reset(scope)) => match field {
            ResourceField::SelectionInclude => change(
                "gat selection update <name> --clear-include",
                scope,
                " to clear that filter.",
            ),
            ResourceField::SelectionExclude => change(
                "gat selection update <name> --clear-exclude",
                scope,
                " to clear that filter.",
            ),
            ResourceField::MountInclude => change(
                "gat mount update <name> --clear-include",
                scope,
                " to clear that filter and refresh the mount.",
            ),
            ResourceField::MountExclude => change(
                "gat mount update <name> --clear-exclude",
                scope,
                " to clear that filter and refresh the mount.",
            ),
            _ => UserLine::run_hint(
                inspect,
                " to review the definition. This field cannot be unset individually.",
            ),
        },
        // Unknown fields and bare names must never suggest an unrelated edit.
        _ => UserLine::run_hint(inspect, " to inspect a named definition."),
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
    if path == Some(ConfigPath::ResourceField(ResourceField::MountRevisionLock))
        && action != ResourceAction::Inspect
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
    fn unrecognized_fields_and_bare_names_only_suggest_inspection() {
        for resource in [
            ConfigResource::Remote,
            ConfigResource::Route,
            ConfigResource::Mount,
            ConfigResource::Selection,
        ] {
            for suffix in ["", ".unknown", ".name\nSENTINEL\x1b[31m.field"] {
                let key = format!("{}{suffix}", resource.namespace());
                let diagnostic = resource_diagnostic(
                    &key,
                    resource,
                    ResourceAction::Edit(gat_core::config::ConfigScope::Project),
                );
                let subject = diagnostic.subject_line().unwrap().as_str();
                assert!(!subject.contains(['\n', '\x1b']));
                let hints = diagnostic.hints().join(" ");
                assert!(
                    hints.contains("show <name>") && !hints.contains("update"),
                    "{hints}"
                );
            }
        }
    }

    #[test]
    fn rejected_clear_offers_inheritance_instead_of_another_clear() {
        use gat_core::config_keys::SettingKey;
        let key = SettingKey::CacheMaterializationStrategy;
        let source = key.parse_values(&[]).unwrap_err();
        let error = Failure::from(ConfigError::ClearAlwaysInvalid { key, source });
        assert!(error.diagnostic().hints()[0].contains("`--unset`"));
        assert_eq!(error.diagnostic().subject(), Some(key.as_str()));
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
