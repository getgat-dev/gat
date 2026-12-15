//! `gat config` reads and writes: values with their source, and confirmations.

use super::resource::{resource_heading, scope_line};
use crate::output::list::render_omission;
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;

fn config_scalar_line(value: &gat_command::ConfigScalarValue) -> UserLine {
    match value {
        gat_command::ConfigScalarValue::CacheLocation(value) => UserLine::path(value.as_path()),
        gat_command::ConfigScalarValue::Path(value) => UserLine::path(value),
        gat_command::ConfigScalarValue::Unsigned(value) => UserLine::number(i64::from(*value)),
        gat_command::ConfigScalarValue::IngestStrategy(value) => {
            UserLine::identifier(&value.to_string())
        }
        gat_command::ConfigScalarValue::Boolean(value) => {
            UserLine::authored(if *value { "true" } else { "false" })
        }
        gat_command::ConfigScalarValue::ShardLevels(value) => {
            UserLine::number(i64::from(value.get()))
        }
    }
}

fn config_source_line(source: gat_command::ConfigSource) -> UserLine {
    match source {
        gat_command::ConfigSource::Default => UserLine::authored("built-in default"),
        gat_command::ConfigSource::Scope(scope) => scope_line(scope),
        gat_command::ConfigSource::Environment(key) => UserLine::compose([
            UserLine::identifier(&key.environment_name()),
            UserLine::authored(" environment variable"),
        ]),
    }
}

pub(super) fn render(
    output: &mut Output<'_>,
    outcome: &gat_command::ConfigOutcome,
) -> Result<(), WriteFailure> {
    match outcome {
        gat_command::ConfigOutcome::Masked { change, source } => {
            if let gat_command::ConfigOutcome::SetList { key, values } = change.as_ref() {
                render_list_change(output, *key, values, true)?;
            } else {
                render(output, change)?;
            }
            let message = if matches!(change.as_ref(), gat_command::ConfigOutcome::Unset { .. }) {
                "The effective value still comes from "
            } else {
                "The saved setting is overridden by "
            };
            let source = match source {
                gat_command::ConfigSource::Scope(scope) => {
                    UserLine::compose([scope_line(*scope), UserLine::authored(" settings")])
                }
                _ => UserLine::compose([UserLine::authored("the "), config_source_line(*source)]),
            };
            ui::caution(
                output,
                &UserLine::compose([UserLine::authored(message), source, UserLine::authored(".")]),
            )?;
        }

        gat_command::ConfigOutcome::Value { key, value, source } => {
            render_config_values(
                output,
                *key,
                std::iter::once(config_scalar_line(value)),
                *source,
            )?;
        }
        gat_command::ConfigOutcome::Values {
            key,
            values,
            source,
        } => {
            render_config_values(
                output,
                *key,
                values.iter().map(|value| UserLine::quoted(value)),
                *source,
            )?;
        }
        gat_command::ConfigOutcome::Set { key, value } => {
            ui::success(
                output,
                &UserLine::compose([
                    UserLine::identifier(key.as_str()),
                    UserLine::authored(" set to "),
                    config_scalar_line(value),
                ]),
            )?;
        }
        gat_command::ConfigOutcome::SetList { key, values } => {
            render_list_change(output, *key, values, false)?;
        }
        gat_command::ConfigOutcome::Cleared { key } => ui::success(
            output,
            &UserLine::compose([
                UserLine::identifier(key.as_str()),
                UserLine::authored(" cleared (explicit empty list)"),
            ]),
        )?,
        gat_command::ConfigOutcome::Unset { key } => ui::success(
            output,
            &UserLine::compose([
                UserLine::identifier(key.as_str()),
                UserLine::authored(" unset"),
            ]),
        )?,
    }
    Ok(())
}

fn list_heading(key: gat_core::config_keys::SettingKey, count: usize) -> UserLine {
    UserLine::compose([
        UserLine::authored(key.as_str()),
        UserLine::authored(" ("),
        UserLine::counted(count, "value", "values"),
        UserLine::authored(")"),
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
        ui::paragraph(output, stream, &value, 2, ui::Emphasis::Normal)?;
    }
    Ok(rows.omitted)
}

fn render_list_change(
    output: &mut Output<'_>,
    key: gat_core::config_keys::SettingKey,
    values: &[String],
    masked: bool,
) -> Result<(), WriteFailure> {
    ui::success_heading(
        output,
        Stream::Stderr,
        &UserLine::authored("Config updated"),
        &list_heading(key, values.len()),
    )?;
    let omitted = value_rows(
        output,
        Stream::Stderr,
        values.iter().map(|value| UserLine::quoted(value)),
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
        ui::paragraph(output, Stream::Stderr, &marker, 0, ui::Emphasis::Normal)?;
    }
    Ok(())
}

fn render_config_values(
    output: &mut Output<'_>,
    key: gat_core::config_keys::SettingKey,
    values: impl ExactSizeIterator<Item = UserLine>,
    source: gat_command::ConfigSource,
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
    ui::paragraph(output, Stream::Stdout, &metadata, 2, ui::Emphasis::Muted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Outcome;

    #[test]
    fn config_source_is_dimmed_below_full_contrast_escaped_values() {
        let mut stdout = Vec::new();
        render_config_values(
            &mut Output::new(&mut stdout, &mut Vec::new()),
            gat_core::config_keys::SettingKey::GitIgnorePatterns,
            [UserLine::quoted("a,b"), UserLine::quoted("data\nfiles")].into_iter(),
            gat_command::ConfigSource::Scope(gat_core::config::ConfigScope::Global),
        )
        .unwrap();
        let styled = String::from_utf8(stdout).unwrap();
        let lines: Vec<_> = styled.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[2], "  \"a,b\"");
        assert!(!lines[3].contains("\x1b[2m"));
        assert_eq!(lines[4], ui::dim("  Source: global"));
    }

    #[test]
    fn config_list_confirmation_preserves_individual_values() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        super::super::render(
            &mut Output::new(&mut stdout, &mut stderr),
            Outcome::Configured(gat_command::ConfigOutcome::SetList {
                key: gat_core::config_keys::SettingKey::GitIgnorePatterns,
                values: vec!["a,b".into(), "data files".into()],
            }),
        )
        .unwrap();
        assert!(stdout.is_empty());
        assert_eq!(
            crate::output::strip_ansi(&String::from_utf8(stderr).unwrap()),
            "✓ Config updated: git.ignore_patterns (2 values)\n\n  \"a,b\"\n  \"data files\"\n"
        );
    }

    #[test]
    fn long_config_lists_keep_the_source_and_recommend_only_read_only_follow_up() {
        use gat_command::{ConfigOutcome, ConfigSource};
        use gat_core::config::ConfigScope;
        use gat_core::config_keys::SettingKey;

        let key = SettingKey::GitIgnorePatterns;
        let source = ConfigSource::Scope(ConfigScope::Local);
        let values = (0..21).map(|i| format!("item {i}")).collect::<Vec<_>>();
        let write = ConfigOutcome::SetList {
            key,
            values: values.clone(),
        };
        let masked = ConfigOutcome::Masked {
            change: Box::new(write.clone()),
            source,
        };
        let read = ConfigOutcome::Values {
            key,
            source,
            values,
        };
        for full in [false, true] {
            for outcome in [&read, &write, &masked] {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut output = Output::new(&mut stdout, &mut stderr);
                output.set_full_output(full);
                render(&mut output, outcome).unwrap();
                let bytes = if matches!(outcome, ConfigOutcome::Values { .. }) {
                    assert!(stderr.is_empty());
                    stdout
                } else {
                    assert!(stdout.is_empty());
                    stderr
                };
                let text = crate::output::strip_ansi(&String::from_utf8(bytes).unwrap());
                assert!(
                    text.contains("(21 values)") && text.contains("\"item 18\""),
                    "{text}"
                );
                assert_eq!(text.contains("\"item 20\""), full, "{text}");
                assert_eq!(text.contains("2 more"), !full, "{text}");
                match outcome {
                    ConfigOutcome::Values { .. } => {
                        assert!(text.ends_with("  Source: local\n"), "{text}");
                        assert_eq!(text.contains("use -o"), !full, "{text}");
                    }
                    ConfigOutcome::Masked { .. } => {
                        assert!(text.contains("overridden by local settings"), "{text}");
                        assert!(!text.contains("gat config"), "{text}");
                        assert_eq!(text.contains("edited configuration file"), !full, "{text}");
                    }
                    _ => assert_eq!(
                        text.contains("`gat config git.ignore_patterns -o`"),
                        !full,
                        "{text}"
                    ),
                }
            }
        }
    }
}
