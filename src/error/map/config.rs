//! `Failure` mapping for configuration errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_core::config_keys::{ConfigFieldSpec, ConfigPath, ConfigValueSpec, SettingKey};

pub(super) fn reserved_route_name() -> Diagnostic {
    Diagnostic::new(ErrorCode::InvalidConfig, "Reserved route name")
        .with_subject("*")
        .with_detail("Gat uses `*` for the default remote.")
}

pub(super) fn unknown_selection(name: &str) -> Diagnostic {
    Diagnostic::new(ErrorCode::InvalidConfig, "Unknown selection")
        .with_subject(UserLine::identifier(name))
        .with_hint(UserLine::run_hint(
            "gat selection list -o",
            " to check names.",
        ))
}

/// Listing mounts itself requires nonoverlapping targets. Give enough
/// information to repair the definitions without first listing them.
pub(super) fn overlapping_mounts(
    name: Option<&str>,
    target: &str,
    other_name: &str,
    other_target: &str,
) -> Diagnostic {
    let diagnostic = Diagnostic::new(ErrorCode::InvalidConfig, "Mount targets overlap")
        .with_detail(UserLine::compose([
            UserLine::authored("Target "),
            UserLine::path_text(target).inline(),
            UserLine::authored(" conflicts with "),
            UserLine::path_text(other_target).inline(),
            UserLine::authored(" from mount "),
            UserLine::identifier(other_name).inline(),
            UserLine::authored("."),
        ]))
        .with_hint("Choose separate target directories. Neither target can contain the other.");
    match name {
        Some(name) => diagnostic.with_subject(UserLine::identifier(name)),
        None => diagnostic,
    }
}

/// Where users look up every supported `gat.yaml` key and value.
const CONFIGURATION_REFERENCE_HINT: &str =
    "See https://getgat.dev/references/configuration for every supported key and value.";

/// The diagnostic for a configuration access failure, under `summary`
/// ("Could not load the project gat.yaml", ...). A failure that concerns
/// one file names that file and explains its typed cause.
pub(super) fn configuration_diagnostic(
    kind: &gat_engine::ConfigAccessFailureKind,
    summary: UserLine,
) -> Diagnostic {
    use gat_engine::{ConfigAccessFailureKind, ConfigLoadCause};
    match kind {
        ConfigAccessFailureKind::Invalid => Diagnostic::new(ErrorCode::InvalidConfig, summary)
            .with_hint("Check the global, project and local `gat.yaml` files for conflicting definitions or missing references."),
        ConfigAccessFailureKind::Filesystem(kind) => {
            Diagnostic::new(super::filesystem_code(*kind), summary)
        }
        ConfigAccessFailureKind::Load(failure) => {
            let diagnostic = match &failure.cause {
                ConfigLoadCause::Unreadable(kind) => {
                    Diagnostic::new(super::filesystem_code(*kind), summary)
                        .with_detail(unreadable_detail(*kind))
                        .with_hint("Check that the file exists and is readable.")
                }
                ConfigLoadCause::Invalid { problem, location } => {
                    document_problem_diagnostic(problem, *location, summary)
                }
            };
            diagnostic.with_subject(UserLine::path(&failure.file))
        }
    }
}

const fn unreadable_detail(kind: gat_engine::FilesystemFailureKind) -> &'static str {
    match kind {
        gat_engine::FilesystemFailureKind::PermissionDenied => {
            "Could not read the file: permission denied."
        }
        gat_engine::FilesystemFailureKind::StorageExhausted => {
            "Could not read the file: the storage device is full."
        }
        gat_engine::FilesystemFailureKind::Unavailable => "Could not read the file.",
    }
}

fn document_problem_diagnostic(
    problem: &gat_core::config::ConfigDocumentProblem,
    location: Option<gat_core::config::ConfigDocumentLocation>,
    summary: UserLine,
) -> Diagnostic {
    use gat_core::config::ConfigDocumentProblem;
    let invalid = |detail: UserLine| {
        Diagnostic::new(ErrorCode::InvalidConfig, summary.clone())
            .with_detail(detail)
            .with_hint(CONFIGURATION_REFERENCE_HINT)
    };
    let at = || located(location);
    match problem {
        ConfigDocumentProblem::InvalidUtf8 => {
            Diagnostic::new(ErrorCode::InvalidConfig, summary.clone())
                .with_detail("The file is not valid UTF-8 text.")
                .with_hint("Save the file with UTF-8 encoding.")
        }
        ConfigDocumentProblem::InvalidYaml => invalid(UserLine::compose([
            UserLine::authored("Invalid YAML syntax"),
            at(),
            UserLine::authored("."),
        ])),
        ConfigDocumentProblem::UnknownKey(key) => invalid(UserLine::compose([
            UserLine::authored("Unknown key "),
            quoted_key(key),
            at(),
            UserLine::authored("."),
        ])),
        ConfigDocumentProblem::MissingKey(key) => invalid(UserLine::compose([
            UserLine::authored("Missing required key "),
            quoted_key(key),
            at(),
            UserLine::authored("."),
        ])),
        ConfigDocumentProblem::InvalidValue(key) if key.is_root() => invalid(UserLine::compose([
            UserLine::authored("Invalid value"),
            at(),
            UserLine::authored("."),
        ])),
        ConfigDocumentProblem::InvalidValue(key) => {
            let element = matches!(
                key.segments().last(),
                Some(gat_core::config::ConfigKeySegment::Index(_))
            );
            let expected =
                key.field_spec().map(|spec| {
                    UserLine::compose([
                        UserLine::authored("; expected "),
                        match spec.value {
                            gat_core::config_keys::ConfigValueSpec::List {
                                element: spec, ..
                            } if element => expected_element(spec),
                            _ => expected_value(spec),
                        },
                    ])
                });
            invalid(UserLine::compose(
                [
                    UserLine::authored("Invalid value for "),
                    quoted_key(key),
                    at(),
                ]
                .into_iter()
                .chain(expected)
                .chain([UserLine::authored(".")]),
            ))
        }
        ConfigDocumentProblem::UnsupportedVersion { found, expected } => {
            Diagnostic::new(ErrorCode::UnsupportedConfigVersion, summary.clone())
                .with_detail(UserLine::compose([
                    UserLine::authored("Found configuration version "),
                    UserLine::number(i64::from(*found)),
                    UserLine::authored("; this version of Gat supports version "),
                    UserLine::number(i64::from(*expected)),
                    UserLine::authored("."),
                ]))
                .with_hint("Use a Gat version compatible with this configuration.")
        }
    }
}

/// `` `remotes.origin.url` ``: a user-authored document key.
fn quoted_key(key: &gat_core::config::ConfigKeyPath) -> UserLine {
    UserLine::config_key(&key.dotted()).inline()
}

/// ` at line L, column C`, or nothing when the parser gave no position.
fn located(location: Option<gat_core::config::ConfigDocumentLocation>) -> UserLine {
    location.map_or_else(
        || UserLine::authored(""),
        |location| {
            UserLine::compose([
                UserLine::authored(" at line "),
                UserLine::count(location.line),
                UserLine::authored(", column "),
                UserLine::count(location.column),
            ])
        },
    )
}

/// The value form the configuration model documents for a key.
fn expected_value(spec: ConfigFieldSpec) -> UserLine {
    match spec.value {
        ConfigValueSpec::Boolean => UserLine::authored("true or false"),
        ConfigValueSpec::String => UserLine::authored("a text value"),
        ConfigValueSpec::Path if spec.path == ConfigPath::Setting(SettingKey::CacheLocation) => {
            UserLine::authored("an absolute path or a path relative to the repository root")
        }
        ConfigValueSpec::Path => UserLine::authored("a relative path"),
        ConfigValueSpec::GitLocation => UserLine::authored("a Git repository URL or path"),
        ConfigValueSpec::RemoteUrl => UserLine::authored("a remote URL"),
        ConfigValueSpec::Unsigned { min, max } => match (min, max) {
            (Some(min), Some(max)) => UserLine::compose([
                UserLine::authored("a whole number from "),
                UserLine::count(min),
                UserLine::authored(" to "),
                UserLine::count(max),
            ]),
            (Some(min), None) => UserLine::compose([
                UserLine::authored("a whole number of at least "),
                UserLine::count(min),
            ]),
            (None, Some(max)) => UserLine::compose([
                UserLine::authored("a whole number of at most "),
                UserLine::count(max),
            ]),
            (None, None) => UserLine::authored("a whole number"),
        },
        ConfigValueSpec::Enum { values } => one_of(values),
        ConfigValueSpec::List {
            element,
            empty,
            unique,
            ..
        } => {
            use gat_core::config_keys::EmptyListPolicy;
            let (_, plural) = element_nouns(element);
            UserLine::compose(
                [
                    UserLine::authored(if empty == EmptyListPolicy::Forbidden {
                        "a nonempty list of "
                    } else {
                        "a list of "
                    }),
                    UserLine::authored(if unique { "distinct " } else { "" }),
                    UserLine::authored(plural),
                ]
                .into_iter()
                .chain(element.values().map(|values| {
                    UserLine::compose([
                        UserLine::authored(" ("),
                        enumerated(values),
                        UserLine::authored(")"),
                    ])
                })),
            )
        }
    }
}

/// The form of one entry of a documented list value.
fn expected_element(spec: gat_core::config_keys::ConfigElementSpec) -> UserLine {
    spec.values()
        .map_or_else(|| UserLine::authored(element_nouns(spec).0), one_of)
}

/// How one list entry and several are named: `(singular, plural)`.
const fn element_nouns(
    spec: gat_core::config_keys::ConfigElementSpec,
) -> (&'static str, &'static str) {
    use gat_core::config_keys::ConfigElementSpec;
    match spec {
        ConfigElementSpec::String => ("a text value", "text values"),
        ConfigElementSpec::Glob => ("a glob pattern", "glob patterns"),
        ConfigElementSpec::GitIgnorePattern => ("a Git ignore pattern", "Git ignore patterns"),
        ConfigElementSpec::MaterializationMode => {
            ("a materialization mode", "materialization modes")
        }
    }
}

fn one_of(values: &[&str]) -> UserLine {
    UserLine::compose([UserLine::authored("one of "), enumerated(values)])
}

fn enumerated(values: &[&str]) -> UserLine {
    UserLine::join(values.iter().map(|value| UserLine::identifier(value)), ", ")
}

/// `NAME (VALUE)`: a named route or mount and its offending value.
fn named_value(name: &str, value: &str) -> UserLine {
    UserLine::compose([
        UserLine::identifier(name),
        UserLine::authored(" ("),
        UserLine::identifier(value),
        UserLine::authored(")"),
    ])
}

/// `Failure` mapping for `gat_core::config`'s pure semantic/config-value errors.
impl From<gat_core::config::ConfigError> for Failure {
    fn from(err: gat_core::config::ConfigError) -> Self {
        use gat_core::config::ConfigError as DomainError;
        match &err {
            DomainError::InvalidSettingValue { key, reason } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "Invalid value for this setting",
                )
                .with_subject(UserLine::config_key(key.as_str()))
                .with_detail(setting_reason(*key, *reason)),
            ),
            DomainError::InvalidPath { input, .. } => Self::with_source(
                Diagnostic::new(ErrorCode::InvalidPath, "Not a valid path")
                    .with_subject(UserLine::path_text(input)),
                err,
            ),
            DomainError::InvalidRoutePath { name, path, .. } => Self::with_source(
                Diagnostic::new(ErrorCode::InvalidPath, "This route has an invalid path")
                    .with_subject(named_value(name, path)),
                err,
            ),
            DomainError::InvalidMountSourcePath { name, path, .. } => Self::with_source(
                Diagnostic::new(ErrorCode::InvalidPath, "This mount has an invalid path")
                    .with_subject(named_value(name, path)),
                err,
            ),
            DomainError::ReservedRouteName => Self::expected(
                reserved_route_name().with_hint("Rename or remove this route from gat.yaml."),
            ),
            DomainError::RouteConflict {
                first_name,
                second_name,
                path,
            } => Self::expected(
                super::repository::route_conflict_diagnostic(first_name, second_name)
                    .with_subject(UserLine::path_text(path)),
            ),
            DomainError::MountTargetIsRoot { name } => {
                let diagnostic = Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    "A mount target cannot be `.` (the repository root)",
                );
                Self::expected(match name {
                    Some(name) => diagnostic.with_subject(UserLine::identifier(name)),
                    None => diagnostic,
                })
            }
            DomainError::MountTargetOverlap {
                name,
                target,
                other_name,
                other_target,
            } => Self::expected(overlapping_mounts(
                name.as_deref(),
                target,
                other_name,
                other_target,
            )),
            DomainError::InvalidLinkMode { value } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "Unknown materialization mode",
                )
                .with_subject(UserLine::identifier(value))
                .with_hint(UserLine::compose([
                    UserLine::authored("Valid modes are: "),
                    enumerated(gat_core::config::MATERIALIZATION_MODES),
                    UserLine::authored("."),
                ])),
            ),
            DomainError::DuplicateLinkMode { mode } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "Duplicate materialization mode in cache.materialization_strategy",
                )
                .with_subject(UserLine::identifier(mode)),
            ),
            DomainError::EmptyLinkModeList => Self::expected(Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "cache.materialization_strategy must list at least one mode",
            )),
            DomainError::InvalidIngestStrategy { value } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidArgumentValue, "Unknown ingest strategy")
                    .with_subject(UserLine::identifier(value))
                    .with_hint(UserLine::compose([
                        UserLine::authored("Valid strategies are: "),
                        enumerated(gat_core::config::INGEST_STRATEGIES),
                        UserLine::authored("."),
                    ])),
            ),
            DomainError::InvalidShardLevels { value, .. } => Self::with_source(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "Invalid lock.shard_levels value (expected a number)",
                )
                .with_subject(UserLine::identifier(value)),
                err,
            ),
            DomainError::ShardLevelsExceedsMaximum { levels, max } => {
                Self::expected(Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    UserLine::compose([
                        UserLine::authored("lock.shard_levels "),
                        UserLine::number(i64::from(*levels)),
                        UserLine::authored(" exceeds the maximum of "),
                        UserLine::number(i64::from(*max)),
                    ]),
                ))
            }
            DomainError::GitIgnorePattern(source) => {
                use gat_core::git_ignore::GitIgnorePatternError;
                let (message, pattern) = match source {
                    GitIgnorePatternError::Multiline { pattern } => (
                        "git.ignore_patterns entries must not contain line breaks",
                        pattern,
                    ),
                    GitIgnorePatternError::Nul { pattern } => (
                        "git.ignore_patterns entries must not contain NUL bytes",
                        pattern,
                    ),
                    GitIgnorePatternError::Negated { pattern } => (
                        "git.ignore_patterns does not support negated (`!`) entries",
                        pattern,
                    ),
                };
                Self::expected(
                    Diagnostic::new(ErrorCode::InvalidArgumentValue, message)
                        .with_subject(UserLine::identifier(pattern)),
                )
            }
            DomainError::InvalidMountGlobPattern {
                name,
                field,
                pattern,
                ..
            } => {
                let field = *field;
                Self::with_source(
                    Diagnostic::new(
                        ErrorCode::InvalidArgumentValue,
                        UserLine::compose([
                            UserLine::authored("This mount has an invalid "),
                            UserLine::authored(field),
                            UserLine::authored(" pattern"),
                        ]),
                    )
                    .with_subject(named_value(name, pattern)),
                    err,
                )
            }
            DomainError::UnknownSelection { name } => {
                Self::expected(unknown_selection(name.as_str()))
            }
            DomainError::UnknownRemote { name } => {
                Self::expected(super::remote_catalog::unknown_remote_diagnostic(name))
            }
        }
    }
}

/// Use the same accepted values and numeric bounds for CLI, YAML and
/// environment diagnostics. The rejected input itself stays private.
fn setting_requirement(key: SettingKey) -> UserLine {
    let expected = gat_core::config_keys::config_fields()
        .find(|field| field.path == ConfigPath::Setting(key))
        .map_or_else(|| UserLine::authored("a supported value"), expected_value);
    UserLine::compose([
        UserLine::authored("Supply "),
        expected,
        UserLine::authored("."),
    ])
}

fn setting_reason(key: SettingKey, reason: gat_core::settings::SettingValueError) -> UserLine {
    use gat_core::settings::SettingValueError;
    match reason {
        SettingValueError::ScalarRequired => "Supply exactly one value.".into(),
        SettingValueError::InvalidValue
        | SettingValueError::OutOfRange
        | SettingValueError::InvalidBoolean => setting_requirement(key),
        SettingValueError::EmptyPath => {
            "Supply a nonempty path, or unset the setting to inherit.".into()
        }
    }
}

impl From<gat_engine::InvocationInputError> for Failure {
    fn from(error: gat_engine::InvocationInputError) -> Self {
        use gat_engine::{InputValueReason, InvocationInputError};
        Self::expected(match error {
            InvocationInputError::Setting { key, reason } => Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "Invalid environment setting",
            )
            .with_subject(UserLine::identifier(&key.environment_name()))
            .with_detail(match reason {
                InputValueReason::NonUnicode => {
                    UserLine::authored("This setting requires Unicode text.")
                }
                InputValueReason::InvalidJsonList => {
                    UserLine::authored("Supply a JSON array of strings.")
                }
                InputValueReason::InvalidValue => setting_requirement(key),
            })
            .with_hint("Unset the variable to inherit this setting."),
            InvocationInputError::DuplicateName { name } => Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "Duplicate environment name",
            )
            .with_subject(UserLine::identifier(name.as_str())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden_but_retained;

    /// Named route/mount values are the subject; the lexical or glob parser's
    /// own explanation stays technical.
    #[test]
    fn named_value_failures_hide_their_parser_source_text() {
        const SENTINEL: &str = "SENTINEL-config-parser";
        let glob = gat_core::globs::GatGlobPattern::parse("data/[").unwrap_err();
        let glob_text = match &glob {
            gat_core::globs::GlobError::InvalidGlobSyntax { source, .. } => source.to_string(),
            other @ gat_core::globs::GlobError::InvalidLexicalSyntax { .. } => {
                panic!("expected InvalidGlobSyntax, got {other:?}")
            }
        };
        let route = Failure::from(gat_core::config::ConfigError::InvalidRoutePath {
            name: "assets".to_owned(),
            path: "/abs".to_owned(),
            source: Box::new(gat_core::lexical_path::LexicalPathError::NotRelative {
                input: SENTINEL.to_owned(),
            }),
        });
        assert_eq!(route.diagnostic().code(), ErrorCode::InvalidPath);
        assert!(route.diagnostic().subject().unwrap().contains("assets"));
        assert_sentinel_hidden_but_retained(&route, SENTINEL);

        let mount = Failure::from(gat_core::config::ConfigError::InvalidMountGlobPattern {
            name: "models".to_owned(),
            field: "include",
            pattern: "data/[".to_owned(),
            source: Box::new(glob),
        });
        assert_eq!(mount.diagnostic().code(), ErrorCode::InvalidArgumentValue);
        assert!(mount.diagnostic().subject().unwrap().contains("models"));
        assert_sentinel_hidden_but_retained(&mount, &glob_text);
    }

    #[test]
    fn invalid_ignore_patterns_cannot_inject_control_characters() {
        for pattern in ["*.bin\n!AUDIT-SENTINEL\r", "/*\0.bin"] {
            let error =
                gat_core::config::validate_ignore_patterns(vec![pattern.to_owned()]).unwrap_err();
            let failure = Failure::from(error);
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.code(), ErrorCode::InvalidArgumentValue);
            assert!(!diagnostic.subject().unwrap().contains(['\n', '\r', '\0']));
        }
    }

    #[test]
    fn unnamed_root_mount_target_has_no_empty_subject() {
        let unnamed =
            Failure::from(gat_core::config::ConfigError::MountTargetIsRoot { name: None });
        assert_eq!(unnamed.diagnostic().subject(), None);
        let named = Failure::from(gat_core::config::ConfigError::MountTargetIsRoot {
            name: Some("models".to_owned()),
        });
        assert_eq!(named.diagnostic().subject(), Some("models"));
    }

    #[test]
    fn invalid_numbers_show_the_same_bounds_in_config_and_environment_diagnostics() {
        use gat_core::settings::{ConcurrencyLimit, TimeoutSeconds};
        for (key, max) in [
            (SettingKey::NetworkRequestConcurrency, ConcurrencyLimit::MAX),
            (SettingKey::NetworkIoTimeout, TimeoutSeconds::MAX),
        ] {
            let value = "NOT-A-NUMBER";
            let cli = Failure::from(key.parse_values(&[value.to_owned()]).unwrap_err());
            let environment = Failure::from(
                gat_engine::Invocation::from_pairs([(key.environment_name(), value)]).unwrap_err(),
            );
            for failure in [cli, environment] {
                assert_eq!(
                    failure.diagnostic().detail(),
                    Some(format!("Supply a whole number from 1 to {max}.")),
                );
                crate::error::map::assert_sentinel_hidden(&failure, value);
            }
        }
    }

    #[test]
    fn unknown_remote_has_a_remote_not_found_diagnostic() {
        let failure = Failure::from(gat_core::config::ConfigError::UnknownRemote {
            name: "origin".to_string(),
        });
        assert_eq!(failure.diagnostic().code(), ErrorCode::RemoteNotFound);
    }

    /// Rejected invocation inputs name the variable, never its value; the
    /// rejected value is not retained anywhere.
    #[test]
    fn invocation_input_failures_name_the_variable_but_never_its_value() {
        const SENTINEL: &str = "SENTINEL-invocation-value";
        let invalid = |pairs: Vec<(&str, std::ffi::OsString)>| {
            Failure::from(gat_engine::Invocation::from_pairs(pairs).unwrap_err())
        };
        let cases = vec![
            (
                invalid(vec![("GAT_SYNC_AUTO_FETCH", SENTINEL.into())]),
                "Invalid environment setting",
                "GAT_SYNC_AUTO_FETCH",
                Some("Supply true or false."),
            ),
            (
                invalid(vec![("GAT_GIT_IGNORE_PATTERNS", SENTINEL.into())]),
                "Invalid environment setting",
                "GAT_GIT_IGNORE_PATTERNS",
                Some("Supply a JSON array of strings."),
            ),
            (
                invalid(vec![
                    ("GAT_REMOTES_DEFAULT", "origin".into()),
                    ("GAT_REMOTES_DEFAULT", SENTINEL.into()),
                ]),
                "Duplicate environment name",
                "GAT_REMOTES_DEFAULT",
                None,
            ),
        ];
        #[cfg(unix)]
        let cases = {
            use std::os::unix::ffi::OsStringExt;
            let mut cases = cases;
            let mut value = SENTINEL.as_bytes().to_vec();
            value.push(0xff);
            cases.push((
                invalid(vec![(
                    "GAT_SYNC_AUTO_FETCH",
                    std::ffi::OsString::from_vec(value),
                )]),
                "Invalid environment setting",
                "GAT_SYNC_AUTO_FETCH",
                Some("This setting requires Unicode text."),
            ));
            cases
        };
        for (failure, summary, subject, detail) in cases {
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.code(), ErrorCode::InvalidArgumentValue);
            assert_eq!(diagnostic.summary(), summary);
            assert_eq!(diagnostic.subject(), Some(subject));
            assert_eq!(diagnostic.detail().as_deref(), detail);
            assert!(failure.technical_source().is_none());
            crate::error::map::assert_sentinel_hidden(&failure, SENTINEL);
        }
    }
}
