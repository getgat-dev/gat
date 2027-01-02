//! Renders a [`crate::error::Diagnostic`] as a `✗ error: ...` block on
//! stderr -- the *only* place in the crate that turns an application
//! failure into user-visible text. This module intentionally
//! has no function that accepts `&dyn std::error::Error`: it only ever
//! sees a `&Diagnostic`, which by construction carries no technical error,
//! so there is no way for third-party/OS/parser error text to reach this
//! renderer even by mistake.

use crate::error::Diagnostic;
use crate::output::terminal;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use unicode_width::UnicodeWidthStr;

/// Renders a diagnostic to borrowed stderr: a wrapped summary, optional detail,
/// and hints. Stops on the first write failure without rendering another error.
pub fn render(output: &mut Output<'_>, diagnostic: &Diagnostic) -> Result<(), WriteFailure> {
    let summary = summary_with_subject(diagnostic.summary_line(), diagnostic.subject_line());
    terminal::error_summary(
        output,
        summary.wrapping_words().map(|word| (word, word.width())),
    )?;
    details(output, diagnostic.detail_lines())?;
    terminal::hints(output, Stream::Stderr, diagnostic.hint_lines())
}

pub(super) fn details(output: &mut Output<'_>, details: &[UserLine]) -> Result<(), WriteFailure> {
    if !details.is_empty() {
        output.section(Stream::Stderr);
        for detail in details {
            terminal::paragraph(output, Stream::Stderr, detail, 2)?;
        }
    }

    Ok(())
}

/// A colon introduces the subject, so summaries read as complete statements and
/// never depend on it grammatically. Compose before placement: subjects stay
/// atomic but can move to the next line.
fn summary_with_subject(summary: &UserLine, subject: Option<&UserLine>) -> UserLine {
    match subject {
        Some(subject) => UserLine::compose([
            summary.clone(),
            UserLine::authored(": "),
            subject.clone().inline(),
        ]),
        None => summary.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_at(diagnostic: &Diagnostic, width: usize) -> String {
        let layout = crate::output::OutputLayout::bounded(width);
        let styled =
            crate::output::rendered(Stream::Stderr, layout, |output| render(output, diagnostic));
        crate::output::strip_ansi(&styled)
    }

    fn rendered_lines(diagnostic: &Diagnostic) -> Vec<String> {
        rendered_at(diagnostic, 100)
            .strip_prefix("✗ ")
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn subjects_with_delimiters_use_one_unambiguous_pair_of_quotes() {
        for (name, expected) in [
            ("a`b", "\"a`b\""),
            ("a`\"b", "\"a`\\\"b\""),
            (" a ", "\" a \""),
            ("a\nb", "\"a\\nb\""),
            ("a b", "`a b`"),
        ] {
            let diagnostic = Diagnostic::new_for_test("Unknown remote").with_subject_for_test(name);
            assert_eq!(
                rendered_lines(&diagnostic),
                [format!("error: Unknown remote: {expected}")]
            );
        }
    }

    #[test]
    fn subject_moves_to_a_continuation_line_before_exceeding_width() {
        let diagnostic =
            Diagnostic::new_for_test("Read failed").with_subject_for_test("data/file.bin");
        assert_eq!(
            rendered_at(&diagnostic, 28),
            "✗ error: Read failed:\n         `data/file.bin`\n"
        );
    }

    #[test]
    fn summary_wrapping_accounts_for_the_prefix_and_preserves_the_subject() {
        let diagnostic =
            Diagnostic::new_for_test("The tracked files need attention before continuing");
        let text = rendered_at(&diagnostic, 24);
        assert!(text.lines().count() > 1);
        assert!(text.lines().all(|line| line.width() <= 24), "{text}");
        assert!(
            text.lines()
                .skip(1)
                .all(|line| line.starts_with("         "))
        );
        for subject in ["a path with spaces", "/wider/than the/whole/line/file.bin"] {
            let diagnostic = diagnostic.clone().with_subject_for_test(subject);
            let text = rendered_at(&diagnostic, 24);
            assert!(text.ends_with(&format!("`{subject}`\n")), "{text}");
        }
    }

    #[test]
    fn summary_only() {
        let diagnostic = Diagnostic::new_for_test("Not a Gat repository");
        let lines = rendered_lines(&diagnostic);
        assert_eq!(lines, vec!["error: Not a Gat repository".to_string()]);
    }

    #[test]
    fn summary_and_details() {
        let diagnostic = Diagnostic::new_for_test("gat.yaml is invalid")
            .with_detail_for_test("The `mounts` section has an unrecognized key.");
        let lines = rendered_lines(&diagnostic);
        assert_eq!(
            lines,
            vec![
                "error: gat.yaml is invalid".to_string(),
                String::new(),
                "  The `mounts` section has an unrecognized key.".to_string(),
            ]
        );
    }

    #[test]
    fn logical_details_and_identifiers_remain_intact() {
        let path = format!("original  files/{}.bin", "long path ".repeat(15));
        let diagnostic = Diagnostic::new_for_test("Move rollback failed")
            .with_detail_for_test("The moved file was not restored.")
            .with_detail_for_test(path.clone())
            .with_hint_for_test(path.clone());
        assert_eq!(
            rendered_lines(&diagnostic),
            vec![
                "error: Move rollback failed".to_owned(),
                String::new(),
                "  The moved file was not restored.".to_owned(),
                format!("  {path}"),
                String::new(),
                format!("hint: {path}"),
            ]
        );
    }

    #[test]
    fn summary_and_one_hint() {
        let diagnostic = Diagnostic::new_for_test("Remote not found")
            .with_hint_for_test("Run `gat remote add origin <url>` to configure it.");
        let lines = rendered_lines(&diagnostic);
        assert_eq!(
            lines,
            vec![
                "error: Remote not found".to_string(),
                String::new(),
                "hint: Run `gat remote add origin <url>` to configure it.".to_string(),
            ]
        );
    }

    #[test]
    fn detail_is_separated_from_the_hint_block() {
        let diagnostic = Diagnostic::new_for_test("Invalid configuration")
            .with_detail_for_test("The requested scope differs.")
            .with_hint_for_test("Update the defining scope.");
        assert_eq!(
            rendered_lines(&diagnostic),
            vec![
                "error: Invalid configuration",
                "",
                "  The requested scope differs.",
                "",
                "hint: Update the defining scope.",
            ]
        );
    }

    #[test]
    fn summary_and_multiple_hints() {
        let diagnostic = Diagnostic::new_for_test("Sync blocked by a conflict")
            .with_hint_for_test("Resolve the conflict in the working tree.")
            .with_hint_for_test("Then run `gat sync` again.");
        let lines = rendered_lines(&diagnostic);
        assert_eq!(
            lines,
            vec![
                "error: Sync blocked by a conflict".to_string(),
                String::new(),
                "hint: Resolve the conflict in the working tree.".to_string(),
                "hint: Then run `gat sync` again.".to_string(),
            ]
        );
    }
}
