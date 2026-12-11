//! `Failure` mapping for configuration errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;

/// Points at the command that lists mounts from every scope.
pub(super) fn inspect_mounts_hint() -> UserLine {
    UserLine::compose([
        UserLine::authored("Run "),
        UserLine::authored("`gat mount list`").unbroken(),
        UserLine::authored(" to inspect every configured mount across all scopes."),
    ])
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
                Diagnostic::new(ErrorCode::InvalidArgumentValue, "Invalid setting value")
                    .with_subject(UserLine::config_key(key.as_str()))
                    .with_detail(setting_reason(*reason)),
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
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    UserLine::compose([
                        UserLine::authored("Route name `*` is reserved for "),
                        UserLine::authored("`gat route list`").unbroken(),
                        UserLine::authored("'s synthetic row"),
                    ]),
                )
                .with_hint("Rename or remove this route from gat.yaml."),
            ),
            DomainError::RouteConflict {
                first_name,
                second_name,
                path,
            } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    UserLine::compose([
                        UserLine::authored("Two routes ("),
                        UserLine::identifier(first_name),
                        UserLine::authored(" and "),
                        UserLine::identifier(second_name),
                        UserLine::authored(") configure the same path"),
                    ]),
                )
                .with_subject(UserLine::path_text(path))
                .with_hint("Route paths must be unique; rename or remove one of them."),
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
            } => {
                let subject = name.as_deref().unwrap_or(target);
                Self::expected(
                    Diagnostic::new(
                        ErrorCode::InvalidConfig,
                        UserLine::compose([
                            UserLine::authored("This mount target overlaps mount `"),
                            UserLine::identifier(other_name),
                            UserLine::authored("`'s target `"),
                            UserLine::identifier(other_target),
                            UserLine::authored("`"),
                        ]),
                    )
                    .with_subject(UserLine::identifier(subject))
                    .with_hint(inspect_mounts_hint()),
                )
            }
            DomainError::InvalidLinkMode { value } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "Unknown materialization mode",
                )
                .with_subject(UserLine::identifier(value))
                .with_hint(UserLine::compose([
                    UserLine::authored("Valid modes are: "),
                    UserLine::join(
                        gat_core::config::MaterializationMode::ALL
                            .into_iter()
                            .map(|mode| UserLine::identifier(mode.as_str())),
                        ", ",
                    ),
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
                        UserLine::join(
                            gat_core::config::IngestStrategy::ALL
                                .into_iter()
                                .map(|strategy| UserLine::identifier(strategy.as_str())),
                            ", ",
                        ),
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
            DomainError::MultilineGitIgnorePattern { pattern } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "git.ignore_patterns entries must not contain line breaks",
                )
                .with_subject(UserLine::identifier(pattern)),
            ),
            DomainError::InvalidGitIgnorePattern { pattern } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "git.ignore_patterns does not support negated (`!`) entries",
                )
                .with_subject(UserLine::identifier(pattern)),
            ),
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
            DomainError::UnknownSelection { name } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidConfig, "No selection with that name")
                    .with_subject(UserLine::identifier(name.as_str())),
            ),
            DomainError::UnknownRemote { name } => {
                Self::expected(super::remote_catalog::unknown_remote_diagnostic(name))
            }
        }
    }
}

const fn setting_reason(reason: gat_core::settings::SettingValueError) -> &'static str {
    use gat_core::settings::SettingValueError;
    match reason {
        SettingValueError::ScalarRequired => "Supply exactly one value.",
        SettingValueError::InvalidValue => "Supply a supported value for this setting.",
        SettingValueError::OutOfRange => {
            "Supply a whole number within this setting's documented bounds."
        }
        SettingValueError::InvalidBoolean => "Supply true or false.",
        SettingValueError::EmptyPath => "Supply a nonempty path, or unset the setting to inherit.",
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
                InputValueReason::NonUnicode => "This setting requires Unicode text.",
                InputValueReason::InvalidJsonList => "Supply a JSON array of strings.",
                InputValueReason::InvalidValue => {
                    "Supply a valid value for this configuration key, or unset the variable to \
                     inherit."
                }
            }),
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
    fn multiline_ignore_pattern_is_reported_without_injecting_output_lines() {
        let failure = Failure::from(gat_core::config::ConfigError::MultilineGitIgnorePattern {
            pattern: "*.bin\n!AUDIT-SENTINEL\r".to_owned(),
        });
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::InvalidArgumentValue);
        assert!(!diagnostic.subject().unwrap().contains(['\n', '\r']));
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
                Some(
                    "Supply a valid value for this configuration key, or unset the variable to inherit.",
                ),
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
