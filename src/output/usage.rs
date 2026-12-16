//! Clap owns help, suggestions and argument validation. Display them on the
//! same color-aware streams as reports, after escaping rejected arguments.

use super::{Output, Stream, WriteFailure, flow, terminal};
use crate::presentation::UserLine;
use anstream::adapter::strip_str;
use clap::error::ErrorKind;
use unicode_width::UnicodeWidthStr;

/// On small screens even the option column can exceed the terminal width.
/// Ask Clap for stacked, unwrapped help so we can use a smaller indentation.
#[must_use]
pub fn for_width(command: clap::Command, width: usize) -> clap::Command {
    if width < super::layout::MIN_TWO_COLUMN_WIDTH {
        command.next_line_help(true).term_width(0).max_term_width(0)
    } else {
        command.term_width(width)
    }
}

pub fn render(output: &mut Output<'_>, error: clap::Error) -> Result<(), WriteFailure> {
    let stream = if error.use_stderr() {
        Stream::Stderr
    } else {
        Stream::Stdout
    };
    let width = output.prose_width(stream);
    let diagnostic = !matches!(
        error.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            | ErrorKind::DisplayVersion
    );
    // Clap renders help while parsing, but formats diagnostic literals like
    // `--help` on demand. Give those the same style as the reflowed synopsis.
    let (error, styles) = if diagnostic {
        let styles = terminal::diagnostic_styles();
        let command = clap::Command::default().styles(styles.clone());
        (usage_error(error, width).with_cmd(&command), styles)
    } else {
        (error, terminal::help_styles())
    };
    let rendered = error.render();
    let reset = anstyle::Reset.to_string();
    for (index, line) in rendered.ansi().to_string().lines().enumerate() {
        // Clap wraps descriptions but keeps the entire synopsis on one line.
        // Its usage tokens come from the command definition. Break only at
        // their boundaries, then apply the destination's style.
        if line.contains("Usage:") {
            let plain: String = strip_str(line).collect();
            if let Some(synopsis) = plain.strip_prefix("Usage: ") {
                let arguments =
                    UserLine::join(synopsis.split_whitespace().map(UserLine::identifier), " ");
                terminal::usage(output, stream, &arguments, &styles)?;
                continue;
            }
        }
        let line = line.trim_end();
        if diagnostic
            && index == 0
            && let Some((label, message)) = line.split_once(' ')
            && strip_str(label).eq(["error:"])
        {
            terminal::error_summary(output, styled_words(message, &reset))?;
        } else if (diagnostic && visible_width(line) > width)
            || (!diagnostic && width < super::layout::MIN_TWO_COLUMN_WIDTH)
        {
            let body = line.trim_start();
            let prefix = &line[..line.len() - body.len()];
            let (indent, continuation) = if diagnostic {
                (prefix, if prefix.is_empty() { "  " } else { "    " })
            } else {
                help_indents(prefix.len(), body)
            };
            let words = styled_words(body, &reset);
            for placed in flow::measured_lines(indent, continuation, words, width) {
                output.line(stream, format_args!("{placed}"))?;
            }
        } else {
            output.line(stream, format_args!("{line}"))?;
        }
    }
    output.flush_stdout()
}

/// Leave room for descriptions on small screens by shrinking Clap's
/// default indentation. Keep hanging indents for bullets.
fn help_indents(spaces: usize, body: &str) -> (&'static str, &'static str) {
    let indent = match spaces {
        0 => "",
        1..=6 => "  ",
        _ => "    ",
    };
    let continuation = if body.starts_with("- ") {
        "      "
    } else {
        indent
    };
    (indent, continuation)
}

fn visible_width(text: &str) -> usize {
    strip_str(text).map(UnicodeWidthStr::width).sum()
}

/// Clap styles each rejected value and suggested replacement as one span.
/// Keep spaces inside those spans, even in a quoted argument that itself
/// contains quotes. Only Clap can produce escapes after `usage_error`.
fn styled_words<'a>(mut text: &'a str, reset: &'a str) -> impl Iterator<Item = (&'a str, usize)> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let mut rest = text;
        while let Some(index) = rest.find([' ', '\x1b']) {
            rest = &rest[index..];
            if rest.starts_with(' ') {
                let word = &text[..text.len() - rest.len()];
                text = rest.trim_start_matches(' ');
                return Some((word, visible_width(word)));
            }
            let Some((_, after)) = rest.split_once(reset) else {
                break;
            };
            rest = after;
        }
        let word = std::mem::take(&mut text);
        Some((word, visible_width(word)))
    })
}

/// Keep Clap's help, suggestions, formatting and routing. Escape the rejected
/// argument wherever Clap repeats it, including in styled trailing-argument tips.
fn usage_error(mut error: clap::Error, width: usize) -> clap::Error {
    use clap::error::{ContextKind, ContextValue};
    for kind in [
        ContextKind::InvalidArg,
        ContextKind::InvalidSubcommand,
        ContextKind::InvalidValue,
        ContextKind::PriorArg,
    ] {
        match error.get(kind) {
            Some(ContextValue::String(raw)) => {
                let std::borrow::Cow::Owned(safe) = crate::presentation::sanitize_line(raw) else {
                    continue;
                };
                let suggestions = match error.get(ContextKind::Suggested) {
                    Some(ContextValue::StyledStrs(tips)) => Some(
                        tips.iter()
                            .map(|tip| {
                                clap::builder::StyledStr::from(
                                    tip.ansi().to_string().replace(raw, &safe),
                                )
                            })
                            .collect(),
                    ),
                    _ => None,
                };
                error.insert(kind, ContextValue::String(safe));
                if let Some(tips) = suggestions {
                    error.insert(ContextKind::Suggested, ContextValue::StyledStrs(tips));
                }
            }
            Some(ContextValue::Strings(values)) => {
                let values = values
                    .iter()
                    .map(|value| {
                        if kind == ContextKind::InvalidArg
                            && error.kind() == ErrorKind::MissingRequiredArgument
                            && let Some(group) = required_options(value, width)
                        {
                            return group;
                        }
                        crate::presentation::sanitize_line(value).into_owned()
                    })
                    .collect();
                error.insert(kind, ContextValue::Strings(values));
            }
            _ => {}
        }
    }
    error
}

/// Clap supplies a required group as one `<--flag <VALUE>|--other>`
/// placeholder. Derive the alternatives from that context so new options
/// cannot drift out of the error message. Leave other placeholders alone.
fn required_options(value: &str, width: usize) -> Option<String> {
    let group = value.strip_prefix('<')?.strip_suffix('>')?;
    if !group.contains('|') {
        return None;
    }
    let options = group
        .split('|')
        .map(|arg| arg.split_whitespace().next().unwrap_or_default());
    if !options.clone().all(|arg| arg.starts_with("--")) {
        return None;
    }
    let requirement = UserLine::compose([
        UserLine::authored("at least one of "),
        UserLine::join(options.map(UserLine::identifier), ", "),
    ]);
    // Clap indents each missing argument by two columns.
    Some(
        flow::lines("", "  ", &requirement, width.saturating_sub(2))
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n  "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use crate::output::{OutputLayout, rendered, strip_ansi};
    use anstyle::{AnsiColor, Style};
    use clap::{CommandFactory, Parser};

    #[test]
    fn argument_diagnostic_uses_bold_for_guidance_and_red_only_for_the_error() {
        let error = Cli::try_parse_from(["gat", "status", "--deph"])
            .err()
            .unwrap();
        let text = rendered(Stream::Stderr, OutputLayout::bounded(100), |output| {
            render(output, error)
        });
        let red = AnsiColor::Red.on_default();
        let label = red.bold();
        let bold = Style::new().bold();
        let body = text
            .strip_prefix(&format!("{red}✗{red:#} {label}error:{label:#} "))
            .unwrap();
        for element in [
            "--deph",
            "tip:",
            "--depth",
            "gat status --depth <DEPTH>",
            "--help",
        ] {
            assert!(
                body.contains(&format!("{bold}{element}{bold:#}")),
                "{text:?}"
            );
        }
        let plain = body
            .replace(&bold.to_string(), "")
            .replace(&anstyle::Reset.to_string(), "");
        assert_eq!(plain, strip_ansi(body));
    }

    #[test]
    fn narrow_help_preserves_all_words_and_fits_the_destination() {
        for args in [
            &["-h"][..],
            &["ls", "--help"],
            &["status", "-h"],
            &["gc", "--help"],
            &["selection", "update", "--help"],
            &["system", "repair", "-h"],
        ] {
            let render_at = |width| {
                let error = for_width(Cli::command(), width)
                    .try_get_matches_from(std::iter::once("gat").chain(args.iter().copied()))
                    .unwrap_err();
                strip_ansi(&rendered(
                    Stream::Stdout,
                    OutputLayout::bounded(width),
                    |output| render(output, error),
                ))
            };
            let wide = render_at(100);
            for width in [20, 28, 39, 40] {
                let text = render_at(width);
                assert!(
                    text.lines().all(|line| line.width() <= width),
                    "{width}: {text}"
                );
                assert!(
                    text.split_whitespace().eq(wide.split_whitespace()),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn narrow_errors_preserve_styled_arguments_suggestions_and_control_escapes() {
        for args in [
            &["status", "--deph"][..],
            &["add", "--two  '日本語\nwords"],
            &["ls", "--format", "json"],
            &["status", "--selection", "dev", "--path", "other"],
            &["status", "--remote", "--depth", "0"],
            &["selection", "add"],
        ] {
            let render_at = |width| {
                let error = Cli::try_parse_from(std::iter::once("gat").chain(args.iter().copied()))
                    .err()
                    .unwrap();
                strip_ansi(&rendered(
                    Stream::Stderr,
                    OutputLayout::bounded(width),
                    |output| render(output, error),
                ))
            };
            let wide = render_at(100);
            for width in [20, 28, 39, 40, 60, 80] {
                if width == 20 && args[0] == "add" {
                    // This quoted argument alone is wider than 20 columns.
                    continue;
                }
                let text = render_at(width);
                assert!(
                    text.lines().all(|line| line.width() <= width),
                    "{width}: {text}"
                );
                assert!(
                    text.split_whitespace().eq(wide.split_whitespace()),
                    "{text}"
                );
                if args[0] == "add" {
                    assert!(text.contains("-- --two  '日本語\\nwords"), "{text}");
                }
            }
        }
    }

    #[test]
    fn missing_options_list_actual_alternatives_and_leave_other_arguments_visible() {
        for action in ["add", "update"] {
            let error = Cli::try_parse_from(["gat", "selection", action])
                .err()
                .unwrap();
            let text = usage_error(error, 39).to_string();
            assert!(text.contains("at least one of"), "{text}");
            assert!(text.contains("  <NAME>"), "{text}");
            assert!(!text.contains("<--"), "{text}");
            for flag in ["--path", "--include", "--exclude"] {
                assert!(text.contains(flag), "{text}");
            }
            for flag in ["--clear-include", "--clear-exclude"] {
                assert_eq!(text.contains(flag), action == "update", "{text}");
            }
            for line in text.lines().skip(1).take_while(|line| !line.is_empty()) {
                assert!(line.width() <= 39, "{text}");
            }
        }
    }

    #[test]
    fn narrow_usage_wraps_between_arguments_on_its_own_stream() {
        for help in [false, true] {
            let mut args = vec!["gat", "route", "add"];
            if help {
                args.push("--help");
            }
            let error = Cli::try_parse_from(args).err().unwrap();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            let narrow = OutputLayout::bounded(39);
            let wide = OutputLayout::bounded(100);
            if help {
                output.set_layouts(narrow, wide);
            } else {
                output.set_layouts(wide, narrow);
            }
            render(&mut output, error).unwrap();
            let (destination, other) = if help {
                (stdout, stderr)
            } else {
                (stderr, stdout)
            };
            assert!(other.is_empty());
            let text = String::from_utf8(destination).unwrap();
            let styled_usage = text
                .split("\n\n")
                .find(|block| strip_ansi(block).starts_with("Usage:"))
                .unwrap();
            let command = if help {
                AnsiColor::Cyan.on_default()
            } else {
                Style::new().bold()
            };
            for line in styled_usage.lines() {
                let plain = strip_ansi(line);
                let arguments = plain.strip_prefix("Usage: ").unwrap_or(&plain);
                assert!(
                    line.ends_with(&format!("{command}{arguments}{command:#}")),
                    "{line:?}"
                );
            }
            let usage = strip_ansi(styled_usage);
            assert!(usage.lines().count() > 1, "{text}");
            assert!(usage.lines().all(|line| line.width() <= 39));
            assert_eq!(
                usage.split_whitespace().collect::<Vec<_>>().join(" "),
                if help {
                    "Usage: gat route add [OPTIONS] <NAME> <REMOTE> <PATH>"
                } else {
                    "Usage: gat route add <NAME> <REMOTE> <PATH>"
                }
            );
        }
    }
}
