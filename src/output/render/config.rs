//! `gat config` reads and writes: values with their source, and confirmations.

use super::resource::{resource_heading, scope_line};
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
        gat_command::ConfigScalarValue::ExcludeGranularity(value) => {
            UserLine::identifier(value.as_str())
        }
        gat_command::ConfigScalarValue::Boolean(value) => {
            UserLine::authored(if *value { "true" } else { "false" })
        }
        gat_command::ConfigScalarValue::ShardLevels(value) => {
            UserLine::number(i64::from(value.get()))
        }
    }
}

pub(super) fn render(
    output: &mut Output<'_>,
    outcome: &gat_command::ConfigOutcome,
) -> Result<(), WriteFailure> {
    match outcome {
        gat_command::ConfigOutcome::Masked { change, source } => {
            render(output, change)?;
            let source = match source {
                gat_command::ConfigSource::Environment(key) => {
                    UserLine::identifier(&key.environment_name())
                }
                gat_command::ConfigSource::Scope(scope) => scope_line(*scope),
                gat_command::ConfigSource::Default => UserLine::authored("built-in default"),
            };
            ui::paragraph(
                output,
                Stream::Stderr,
                &UserLine::compose([
                    UserLine::authored("Saved configuration is currently overridden by "),
                    source,
                ]),
                0,
                ui::Emphasis::Normal,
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
                values.iter().map(|value| UserLine::identifier(value)),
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
            ui::success_heading(
                output,
                Stream::Stderr,
                &UserLine::authored("Config updated"),
                &UserLine::authored(key.as_str()),
            )?;
            ui::section(output, Stream::Stderr)?;
            for value in values {
                ui::paragraph(
                    output,
                    Stream::Stderr,
                    &UserLine::identifier(value),
                    2,
                    ui::Emphasis::Normal,
                )?;
            }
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

fn render_config_values(
    output: &mut Output<'_>,
    key: gat_core::config_keys::SettingKey,
    values: impl ExactSizeIterator<Item = UserLine>,
    source: gat_command::ConfigSource,
) -> Result<(), WriteFailure> {
    resource_heading(output, "Config", UserLine::authored(key.as_str()))?;
    ui::section(output, Stream::Stdout)?;
    if values.len() == 0 {
        ui::paragraph(
            output,
            Stream::Stdout,
            &UserLine::authored("(empty)"),
            2,
            ui::Emphasis::Normal,
        )?;
    } else {
        for value in values {
            ui::paragraph(output, Stream::Stdout, &value, 2, ui::Emphasis::Normal)?;
        }
    }
    let source = match source {
        gat_command::ConfigSource::Default => UserLine::authored("built-in default"),
        gat_command::ConfigSource::Scope(scope) => scope_line(scope),
        gat_command::ConfigSource::Environment(key) => UserLine::compose([
            UserLine::identifier(&key.environment_name()),
            UserLine::authored(" environment variable"),
        ]),
    };
    let metadata = UserLine::compose([UserLine::authored("Source: "), source]);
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
            [
                UserLine::identifier("a,b"),
                UserLine::identifier("data\nfiles"),
            ]
            .into_iter(),
            gat_command::ConfigSource::Scope(gat_core::config::ConfigScope::Global),
        )
        .unwrap();
        let styled = String::from_utf8(stdout).unwrap();
        let lines: Vec<_> = styled.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[2], "  a,b");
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
            "✓ Config updated: git.ignore_patterns\n\n  a,b\n  data files\n"
        );
    }
}
