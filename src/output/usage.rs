//! Clap owns help, suggestions and argument validation. Display them on the
//! same color-aware streams as reports, after escaping rejected arguments.

use super::{Output, Stream, WriteFailure, flow, terminal};
use crate::presentation::{UserLine, sanitize_line};
use crate::redaction::display_url;
use anstream::adapter::strip_str;
use clap::error::ErrorKind;
use std::borrow::Cow;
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
    let diagnostic = stream == Stream::Stderr
        && error.kind() != ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand;
    let rendered = if diagnostic {
        usage_error(error, width).render()
    } else {
        error.render()
    };
    let reset = anstyle::Reset.to_string();
    for (index, line) in rendered.ansi().to_string().lines().enumerate() {
        // Clap wraps descriptions but keeps the entire synopsis on one line.
        // Its usage tokens come from the command definition. Break only at
        // their boundaries, then style each physical line.
        if line.contains("Usage:") {
            let plain: String = strip_str(line).collect();
            if let Some(synopsis) = plain.strip_prefix("Usage: ") {
                terminal::usage(output, stream, synopsis)?;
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

/// Keep Clap's help, suggestions, formatting and routing. Redact and escape the rejected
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
                let Cow::Owned(safe) = safe_argument(raw) else {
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
                let missing = kind == ContextKind::InvalidArg
                    && error.kind() == ErrorKind::MissingRequiredArgument;
                let mut lines = Vec::with_capacity(values.len());
                for value in values {
                    if missing && let Some(group) = required_options(value) {
                        lines.extend(option_lines(&group, width));
                    } else {
                        lines.push(safe_argument(value).into_owned());
                    }
                }
                error.insert(kind, ContextValue::Strings(lines));
            }
            _ => {}
        }
    }
    error
}

/// Whether `text` has the punctuation of a URL or of userinfo beside a host.
/// This includes scp-like locations and URLs missing a slash, but not a file
/// name such as `icon@2x.png`.
fn may_carry_credentials(text: &str) -> bool {
    text.contains("://") || (text.contains('@') && text.contains(':'))
}

/// A misplaced argument can be a remote location with credentials. Redact it,
/// but keep the option name of a `--flag=URL` argument.
fn safe_argument(raw: &str) -> Cow<'_, str> {
    if !may_carry_credentials(raw) {
        return sanitize_line(raw);
    }
    let shown = match raw.split_once('=') {
        Some((flag, url)) if flag.starts_with('-') && !may_carry_credentials(flag) => {
            format!("{flag}={}", display_url(url))
        }
        _ => display_url(raw),
    };
    Cow::Owned(sanitize_line(&shown).into_owned())
}

/// Clap adds two spaces and resets the style for each entry. Wrap at the
/// full width so long flags can use the margin, then keep only the extra
/// indentation needed on continuation lines.
fn option_lines(group: &UserLine, width: usize) -> impl Iterator<Item = String> {
    flow::lines("  ", "    ", group, width).map(|mut line| {
        if let Some(extra) = line.prefix.strip_prefix("  ") {
            line.body.insert_str(0, extra);
        }
        line.body
    })
}

/// Clap supplies a required group as one `<--flag <VALUE>|--other>`
/// placeholder. Derive the alternatives from that context so new options
/// cannot drift out of the error message. Leave other placeholders alone.
fn required_options(value: &str) -> Option<UserLine> {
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
    Some(UserLine::compose([
        UserLine::authored("at least one of "),
        UserLine::join(options.map(UserLine::identifier), ", "),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use crate::output::{OutputLayout, rendered, strip_ansi};
    use anstyle::{AnsiColor, Style};
    use clap::CommandFactory;

    fn render_at(args: &[&str], stream: Stream, width: usize) -> String {
        let args = std::iter::once("gat").chain(args.iter().copied());
        let error = for_width(Cli::command(), width)
            .try_get_matches_from(args)
            .unwrap_err();
        rendered(stream, OutputLayout::bounded(width), |output| {
            render(output, error)
        })
    }

    fn assert_bold_only(text: &str, elements: &[&str]) {
        let bold = Style::new().bold();
        for element in elements {
            assert!(
                text.contains(&format!("{bold}{element}{bold:#}")),
                "{text:?}"
            );
        }
        let plain = text
            .replace(&bold.to_string(), "")
            .replace(&anstyle::Reset.to_string(), "");
        assert_eq!(plain, strip_ansi(text));
    }

    #[test]
    fn argument_diagnostic_uses_bold_for_guidance_and_red_only_for_the_error() {
        let text = render_at(&["status", "--deph"], Stream::Stderr, 100);
        let red = AnsiColor::Red.on_default();
        let label = red.bold();
        let body = text
            .strip_prefix(&format!("{red}✗{red:#} {label}error:{label:#} "))
            .unwrap();
        assert_bold_only(
            body,
            &[
                "--deph",
                "tip:",
                "--depth",
                "Usage: gat status --depth <DEPTH>",
                "--help",
            ],
        );
    }

    #[test]
    fn explicit_and_implicit_help_use_bold_for_headings_commands_flags_and_placeholders() {
        for (args, stream) in [(&["--help"][..], Stream::Stdout), (&[], Stream::Stderr)] {
            let text = render_at(args, stream, 100);
            assert_bold_only(
                &text,
                &[
                    "Usage: gat [OPTIONS] <COMMAND>",
                    "Commands:",
                    "status",
                    "Options:",
                    "-h",
                    "--help",
                ],
            );
        }
        let text = render_at(&["status", "--help"], Stream::Stdout, 100);
        assert_bold_only(&text, &["Remote history:", "--depth", "<DEPTH>"]);
    }

    #[test]
    fn inline_choices_keep_their_punctuation_when_help_wraps() {
        let text = render_at(&["system", "repair", "--help"], Stream::Stdout, 100);
        assert!(
            text.contains("[possible values: lock, state, cache, git, all]"),
            "{text:?}"
        );
        let short = render_at(&["system", "repair", "-h"], Stream::Stdout, 100);
        assert!(short.contains("git, all]"), "{short:?}");
    }

    #[test]
    fn wrapped_required_flags_can_use_the_full_terminal_width() {
        let text = render_at(&["selection", "add"], Stream::Stderr, 10);
        let bold = Style::new().bold();
        let flag = format!("{bold}--include,{bold:#}");
        assert!(text.lines().any(|line| line == flag), "{text:?}");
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
            let wide = strip_ansi(&render_at(args, Stream::Stdout, 100));
            for width in [20, 28, 39, 40] {
                let text = strip_ansi(&render_at(args, Stream::Stdout, width));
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
            let wide = strip_ansi(&render_at(args, Stream::Stderr, 100));
            for width in [20, 28, 39, 40, 60, 80] {
                if width == 20 && args[0] == "add" {
                    // This quoted argument alone is wider than 20 columns.
                    continue;
                }
                let text = strip_ansi(&render_at(args, Stream::Stderr, width));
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
    fn rejected_urls_never_show_credentials() {
        const URL: &str = "s3://KEY:SENTINEL@bucket/p?token=SENTINEL";
        let flag = format!("--url={URL}");
        let dashes = format!("--ulr={URL}");
        for args in [
            &["remote", "update", "origin", URL][..],
            &["remote", "update", "origin", &dashes],
            &["remote", "remove", "origin", &flag],
            &["status", "--format", URL],
            &[URL],
            &["remote", URL],
            &["status", "--depth", URL],
        ] {
            let text = strip_ansi(&render_at(args, Stream::Stderr, 200));
            assert!(
                !text.contains("SENTINEL") && !text.contains("KEY"),
                "{args:?}: {text}"
            );
        }
        for (argument, shown) in [
            ("KEY:SENTINEL@host:repo", "<unparseable-url-redacted>"),
            ("KEY:SENTINEL@host", "<unparseable-url-redacted>"),
            ("SENTINEL@host:repo", "host:repo"),
            ("https:/KEY:SENTINEL@host/x", "<unparseable-url-redacted>"),
            ("https:KEY:SENTINEL@host/x", "<unparseable-url-redacted>"),
            ("--KEY:SENTINEL@host?x=1", "<unparseable-url-redacted>"),
            ("icon@2x.png", "icon@2x.png"),
        ] {
            assert_eq!(safe_argument(argument), shown);
            let text = strip_ansi(&render_at(&["ls-files", argument], Stream::Stderr, 200));
            assert!(!text.contains("SENTINEL"), "{text}");
        }
        let text = strip_ansi(&render_at(
            &["remote", "update", "origin", URL],
            Stream::Stderr,
            200,
        ));
        assert!(text.contains("'s3://bucket/p?token=REDACTED'"), "{text}");
    }

    #[test]
    fn missing_options_list_actual_alternatives_and_leave_other_arguments_visible() {
        for action in ["add", "update"] {
            let styled = render_at(&["selection", action], Stream::Stderr, 39);
            let text = strip_ansi(&styled);
            assert!(text.contains("at least one of"), "{text}");
            assert!(text.contains("  <NAME>"), "{text}");
            assert!(!text.contains("<--"), "{text}");
            for flag in ["--path", "--include", "--exclude"] {
                assert!(text.contains(flag), "{text}");
            }
            for flag in ["--clear-include", "--clear-exclude"] {
                assert_eq!(text.contains(flag), action == "update", "{text}");
            }
            let bold = Style::new().bold();
            for line in styled.lines().take_while(|line| !line.is_empty()) {
                assert!(visible_width(line) <= 39, "{text}");
                if line.contains("--") {
                    let plain = strip_ansi(line);
                    let argument = plain.strip_prefix("  ").unwrap();
                    assert_eq!(line, format!("  {bold}{argument}{bold:#}"));
                }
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
            let error = for_width(Cli::command(), 39)
                .try_get_matches_from(args)
                .unwrap_err();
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
            let bold = Style::new().bold();
            for line in styled_usage.lines() {
                let plain = strip_ansi(line);
                assert_eq!(line, format!("{bold}{plain}{bold:#}"));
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
