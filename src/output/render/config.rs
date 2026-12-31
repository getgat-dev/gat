//! `gat config` reads and writes: values with their source, and confirmations.

use super::{resource_heading, scope_line};
use crate::output::list::render_omission;
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::{ConfigOutcome, ConfigSource};
use gat_core::config::{ConfigScope, MaterializationMode};
use gat_core::config_keys::SettingKey;
use gat_core::git_ignore::GitIgnorePattern;
use gat_core::settings::{SettingAssignment, SettingChange};

/// A setting's value as shown: one line, or the entries of a list.
enum SettingValue<'a> {
    Scalar(UserLine),
    List(Vec<&'a str>),
}

fn setting_value(assignment: &SettingAssignment) -> SettingValue<'_> {
    use SettingAssignment as A;
    use SettingValue::{List, Scalar};
    match assignment {
        A::CacheLocation(value) => Scalar(UserLine::path(value.as_path())),
        A::CacheMaterializationStrategy(value) => List(
            value
                .modes()
                .iter()
                .copied()
                .map(MaterializationMode::as_str)
                .collect(),
        ),
        A::CacheIngestStrategy(value) => Scalar(UserLine::authored(value.as_str())),
        A::SyncTrustState(value)
        | A::SyncAutoFetch(value)
        | A::SyncAutoRepair(value)
        | A::GitManageGitignore(value) => {
            Scalar(UserLine::authored(if *value { "true" } else { "false" }))
        }
        A::LockShardLevels(value) => Scalar(UserLine::number(i64::from(value.get()))),
        A::GitIgnorePatterns(value) => List(value.iter().map(GitIgnorePattern::as_str).collect()),
        A::NetworkReadinessTimeout(value)
        | A::NetworkOperationTimeout(value)
        | A::NetworkIoTimeout(value) => Scalar(UserLine::number(i64::from(value.get()))),
        A::NetworkRequestConcurrency(value) => Scalar(UserLine::number(i64::from(value.get()))),
    }
}

fn config_source_line(source: ConfigSource) -> UserLine {
    match source {
        ConfigSource::Default => UserLine::authored("built-in default"),
        ConfigSource::Scope(scope) => scope_line(scope),
        ConfigSource::Environment(key) => UserLine::compose([
            UserLine::identifier(&key.environment_name()),
            UserLine::authored(" environment variable"),
        ]),
    }
}

fn settings_line(scope: ConfigScope) -> UserLine {
    UserLine::compose([scope_line(scope), UserLine::authored(" settings")])
}

pub(super) fn render(output: &mut Output<'_>, outcome: &ConfigOutcome) -> Result<(), WriteFailure> {
    match outcome {
        ConfigOutcome::Value { value, source } => match setting_value(value) {
            SettingValue::Scalar(line) => {
                render_config_values(output, value.key(), std::iter::once(line), *source)
            }
            SettingValue::List(values) => render_config_values(
                output,
                value.key(),
                values.into_iter().map(UserLine::quoted),
                *source,
            ),
        },
        ConfigOutcome::Changed {
            scope,
            change,
            masked_by,
        } => render_change(output, *scope, change, *masked_by),
    }
}

fn render_change(
    output: &mut Output<'_>,
    scope: ConfigScope,
    change: &SettingChange,
    masked_by: Option<ConfigSource>,
) -> Result<(), WriteFailure> {
    match change {
        SettingChange::Set(assignment) => {
            let key = assignment.key();
            match setting_value(assignment) {
                SettingValue::Scalar(value) => ui::success(
                    output,
                    &UserLine::compose([
                        UserLine::config_key(key.as_str()),
                        UserLine::authored(" set to "),
                        value,
                        UserLine::authored(" in "),
                        settings_line(scope),
                    ]),
                )?,
                SettingValue::List(values) if values.is_empty() => ui::success(
                    output,
                    &UserLine::compose([
                        UserLine::config_key(key.as_str()),
                        UserLine::authored(" cleared in "),
                        settings_line(scope),
                        UserLine::authored(" (explicit empty list)"),
                    ]),
                )?,
                SettingValue::List(values) => {
                    render_list_change(output, scope, key, values, masked_by.is_some())?;
                }
            }
        }
        SettingChange::Unset(key) => ui::success(
            output,
            &UserLine::compose([
                UserLine::config_key(key.as_str()),
                UserLine::authored(" unset in "),
                settings_line(scope),
            ]),
        )?,
    }
    let Some(source) = masked_by else {
        return Ok(());
    };
    let message = if matches!(change, SettingChange::Unset(_)) {
        "The effective value still comes from "
    } else {
        "The saved setting is overridden by "
    };
    let source = match source {
        ConfigSource::Scope(scope) => settings_line(scope),
        _ => UserLine::compose([UserLine::authored("the "), config_source_line(source)]),
    };
    ui::caution(
        output,
        &UserLine::compose([UserLine::authored(message), source, UserLine::authored(".")]),
    )
}

fn list_heading(key: SettingKey, count: usize) -> UserLine {
    let total = UserLine::compose([
        UserLine::authored("("),
        UserLine::counted(count, "value", "values"),
        UserLine::authored(")"),
    ]);
    UserLine::compose([
        UserLine::authored(key.as_str()),
        UserLine::authored(" "),
        // An empty list has no value rows. Its zero count is the result.
        if count == 0 { total } else { total.secondary() },
    ])
}

// Config values are individual, copyable settings. Apply the report budget
// before quoting them, but never shorten a visible value like a path preview.
fn value_rows(
    output: &mut Output<'_>,
    stream: Stream,
    values: impl ExactSizeIterator<Item = UserLine>,
) -> Result<usize, WriteFailure> {
    let count = values.len();
    let rows = output.layout(stream).budget(count).take(count);
    output.section(stream);
    for value in values.take(rows.visible) {
        ui::paragraph(output, stream, &value, 2)?;
    }
    Ok(rows.omitted)
}

fn render_list_change(
    output: &mut Output<'_>,
    scope: ConfigScope,
    key: SettingKey,
    values: Vec<&str>,
    masked: bool,
) -> Result<(), WriteFailure> {
    ui::success_heading(
        output,
        Stream::Stderr,
        &UserLine::compose([UserLine::authored("Updated "), settings_line(scope)]),
        &list_heading(key, values.len()),
    )?;
    let omitted = value_rows(
        output,
        Stream::Stderr,
        values.into_iter().map(UserLine::quoted),
    )?;
    if omitted > 0 {
        // Reading a masked list would show a different scope's values.
        let location = if masked {
            UserLine::authored(" in the edited configuration file")
        } else {
            UserLine::compose([
                UserLine::authored(", run "),
                UserLine::compose([
                    UserLine::authored("gat config "),
                    UserLine::config_key(key.as_str()),
                    UserLine::authored(" -o"),
                ])
                .inline(),
                UserLine::authored(" to show all"),
            ])
        };
        let marker = UserLine::compose([
            UserLine::authored("(... "),
            UserLine::counted(omitted, "more value", "more values"),
            location,
            UserLine::authored(")"),
        ]);
        ui::paragraph(output, Stream::Stderr, &marker, 0)?;
    }
    Ok(())
}

fn render_config_values(
    output: &mut Output<'_>,
    key: SettingKey,
    values: impl ExactSizeIterator<Item = UserLine>,
    source: ConfigSource,
) -> Result<(), WriteFailure> {
    let heading = if key.cardinality() == gat_core::config_keys::ValueCardinality::List {
        list_heading(key, values.len())
    } else {
        UserLine::authored(key.as_str())
    };
    resource_heading(output, "Config", heading)?;
    let omitted = value_rows(output, Stream::Stdout, values)?;
    render_omission(output, Stream::Stdout, omitted)?;
    let metadata = UserLine::compose([UserLine::authored("Source: "), config_source_line(source)]);
    ui::paragraph(output, Stream::Stdout, &metadata.secondary(), 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Outcome;

    fn patterns(patterns: &[impl ToString]) -> SettingAssignment {
        SettingKey::GitIgnorePatterns
            .parse_values(&patterns.iter().map(ToString::to_string).collect::<Vec<_>>())
            .unwrap()
    }

    #[test]
    fn config_source_is_dimmed_below_full_contrast_escaped_values() {
        let mut stdout = Vec::new();
        render_config_values(
            &mut Output::new(&mut stdout, &mut Vec::new()),
            SettingKey::GitIgnorePatterns,
            [UserLine::quoted("a,b"), UserLine::quoted("data\nfiles")].into_iter(),
            ConfigSource::Scope(ConfigScope::Global),
        )
        .unwrap();
        let styled = String::from_utf8(stdout).unwrap();
        let lines: Vec<_> = styled.lines().collect();
        assert_eq!(lines.len(), 5);
        assert!(lines[0].ends_with(&format!("git.ignore_patterns {}", ui::dim("(2 values)"))));
        assert_eq!(lines[2], "  \"a,b\"");
        assert!(!lines[3].contains("\x1b[2m"));
        assert_eq!(lines[4], format!("  {}", ui::dim("Source: global")));
    }

    #[test]
    fn an_empty_list_keeps_its_only_result_at_full_contrast() {
        let mut stdout = Vec::new();
        render_config_values(
            &mut Output::new(&mut stdout, &mut Vec::new()),
            SettingKey::GitIgnorePatterns,
            std::iter::empty(),
            ConfigSource::Default,
        )
        .unwrap();
        let styled = String::from_utf8(stdout).unwrap();
        let heading = styled.lines().next().unwrap();
        assert!(heading.ends_with("git.ignore_patterns (0 values)"));
        assert!(!heading.contains("\x1b[2m"));
    }

    #[test]
    fn config_list_confirmation_preserves_individual_values() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        super::super::render(
            &mut Output::new(&mut stdout, &mut stderr),
            Outcome::Configured(ConfigOutcome::Changed {
                scope: ConfigScope::Local,
                change: SettingChange::Set(patterns(&["a,b", "data files"])),
                masked_by: None,
            }),
        )
        .unwrap();
        assert!(stdout.is_empty());
        assert_eq!(
            crate::output::strip_ansi(&String::from_utf8(stderr).unwrap()),
            "✓ Updated local settings: git.ignore_patterns (2 values)\n\n  \"a,b\"\n  \"data files\"\n"
        );
    }

    #[test]
    fn long_config_lists_keep_the_source_and_recommend_only_read_only_follow_up() {
        let source = ConfigSource::Scope(ConfigScope::Local);
        let values = (0..21).map(|i| format!("item {i}")).collect::<Vec<_>>();
        let value = patterns(&values);
        let change = SettingChange::Set(value.clone());
        let write = ConfigOutcome::Changed {
            scope: ConfigScope::Project,
            change: change.clone(),
            masked_by: None,
        };
        let masked = ConfigOutcome::Changed {
            scope: ConfigScope::Project,
            change,
            masked_by: Some(source),
        };
        let read = ConfigOutcome::Value { value, source };
        for full in [false, true] {
            for outcome in [&read, &write, &masked] {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut output = Output::new(&mut stdout, &mut stderr);
                output.set_full_output(full);
                render(&mut output, outcome).unwrap();
                let bytes = if matches!(outcome, ConfigOutcome::Value { .. }) {
                    assert!(stderr.is_empty());
                    stdout
                } else {
                    assert!(stdout.is_empty());
                    stderr
                };
                let styled = String::from_utf8(bytes).unwrap();
                assert!(styled.contains(&ui::dim("(21 values)")));
                let text = crate::output::strip_ansi(&styled);
                assert!(
                    text.contains("(21 values)") && text.contains("\"item 18\""),
                    "{text}"
                );
                assert_eq!(text.contains("\"item 20\""), full, "{text}");
                assert_eq!(text.contains("2 more"), !full, "{text}");
                match outcome {
                    ConfigOutcome::Value { .. } => {
                        assert!(text.ends_with("  Source: local\n"), "{text}");
                        assert_eq!(text.contains("use -o"), !full, "{text}");
                    }
                    ConfigOutcome::Changed {
                        masked_by: Some(_), ..
                    } => {
                        assert!(
                            styled
                                .ends_with("The saved setting is overridden by local settings.\n"),
                            "{styled}"
                        );
                        assert!(!text.contains("gat config"), "{text}");
                        assert_eq!(text.contains("edited configuration file"), !full, "{text}");
                    }
                    ConfigOutcome::Changed { .. } => assert_eq!(
                        text.contains("`gat config git.ignore_patterns -o`"),
                        !full,
                        "{text}"
                    ),
                }
            }
        }
    }
}
