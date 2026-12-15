//! `gat init` convergence report: initialization, Git hooks, Git integration
//! steps, the starter config, and next-step guidance, all on stderr.

use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;

fn detail(output: &mut Output<'_>, line: &UserLine) -> Result<(), WriteFailure> {
    ui::paragraph(output, Stream::Stderr, line, 2, ui::Emphasis::Normal)
}

pub(super) fn render(
    output: &mut Output<'_>,
    outcome: &gat_command::InitOutcome,
) -> Result<(), WriteFailure> {
    ui::success(output, &UserLine::authored("Gat initialized"))?;
    detail(
        output,
        &UserLine::compose([
            UserLine::authored("Cache: "),
            UserLine::path(outcome.cache_location.display_path()),
        ]),
    )?;
    match &outcome.hooks {
        gat_command::InitHooksOutcome::Installed(installed) => {
            let installed = UserLine::join(
                installed
                    .iter()
                    .map(|hook| UserLine::identifier(hook.as_str())),
                ", ",
            );
            detail(
                output,
                &UserLine::compose([
                    UserLine::authored("Installed Git hooks: "),
                    installed,
                    UserLine::authored(". "),
                    UserLine::command("gat sync"),
                    UserLine::authored(" now runs after checkout, merge, pull, rebase or amend."),
                ]),
            )?;
        }
        gat_command::InitHooksOutcome::AlreadyInstalled => {
            detail(output, &UserLine::authored("Git hooks already installed."))?;
        }
        gat_command::InitHooksOutcome::Removed(removed) => {
            let removed = UserLine::join(
                removed
                    .iter()
                    .map(|hook| UserLine::identifier(hook.as_str())),
                ", ",
            );
            detail(
                output,
                &UserLine::compose([
                    UserLine::authored("Removed Git hooks: "),
                    removed,
                    UserLine::authored("."),
                ]),
            )?;
        }
        gat_command::InitHooksOutcome::AlreadyAbsent => {
            detail(output, &UserLine::authored("Git hooks already absent."))?;
        }
    }
    render_git_integration_step(
        output,
        "gat.lock semantic merge driver",
        outcome.merge_driver,
    )?;
    render_git_integration_step(output, "Git merge attributes", outcome.attributes)?;
    match &outcome.config {
        Some(gat_command::InitConfigOutcome::Created) => {
            detail(
                output,
                &UserLine::authored("Created gat.yaml with commented examples."),
            )?;
        }
        Some(gat_command::InitConfigOutcome::AlreadyPresent) => {
            detail(output, &UserLine::authored("gat.yaml already present."))?;
        }
        None => {}
    }
    if outcome.gatignore_created {
        detail(
            output,
            &UserLine::compose([
                UserLine::authored("Created "),
                UserLine::identifier(".gatignore"),
                UserLine::authored(" to control which files "),
                UserLine::command("gat add"),
                UserLine::authored(" skips."),
            ]),
        )?;
    }
    ui::hints(
        output,
        Stream::Stderr,
        &initialization_guidance(outcome.tracks_content),
    )
}

/// Renders one always-on `gat init` Git-integration step (the merge-driver
/// config, or its `info/attributes` selector) -- `label` names which one.
/// Every outcome is quiet/routine: `gat init` is a declarative convergence
/// command, so "already installed" and "already absent" are both expected
/// steady states, not something the user needs to act on.
fn render_git_integration_step(
    output: &mut Output<'_>,
    label: &'static str,
    outcome: gat_command::InitGitIntegrationOutcome,
) -> Result<(), WriteFailure> {
    let (prefix, suffix) = match outcome {
        gat_command::InitGitIntegrationOutcome::Installed => ("Installed ", "."),
        gat_command::InitGitIntegrationOutcome::AlreadyInstalled => ("", " already installed."),
        gat_command::InitGitIntegrationOutcome::Removed => ("Removed ", "."),
        gat_command::InitGitIntegrationOutcome::AlreadyAbsent => ("", " already absent."),
    };
    detail(
        output,
        &UserLine::compose([
            UserLine::authored(prefix),
            UserLine::authored(label),
            UserLine::authored(suffix),
        ]),
    )
}

fn initialization_guidance(tracks_content: bool) -> [UserLine; 2] {
    if tracks_content {
        return [
            UserLine::run_hint("gat remote list", " to check storage."),
            UserLine::compose([
                UserLine::authored("With a default remote or matching routes, run "),
                UserLine::command("gat pull"),
                UserLine::authored(" to restore tracked files."),
            ]),
        ];
    }
    [
        UserLine::run_hint("gat add <path>", " to track files."),
        UserLine::compose([
            UserLine::authored("Check storage with "),
            UserLine::command("gat remote list"),
            UserLine::authored(". To set up storage, run "),
            UserLine::command("gat remote add <name> <url>"),
            UserLine::authored(" then "),
            UserLine::command("gat remote default <name>"),
            UserLine::authored("."),
        ]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn initialization_commands_remain_intact_at_narrow_widths() {
        for width in [20, 40, 60] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_layouts(
                crate::output::OutputLayout::default(),
                crate::output::OutputLayout::bounded(width),
            );
            ui::hints(&mut output, Stream::Stderr, &initialization_guidance(false)).unwrap();
            assert!(stdout.is_empty());
            let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
            assert!(plain.contains("`gat add <path>`"));
            assert!(plain.contains("`gat remote add <name> <url>`"));
            assert!(plain.contains("`gat remote default <name>`"));
        }
    }

    #[test]
    fn a_repository_that_already_tracks_content_is_pointed_at_pull() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        ui::hints(
            &mut Output::new(&mut stdout, &mut stderr),
            Stream::Stderr,
            &initialization_guidance(true),
        )
        .unwrap();
        let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
        assert!(plain.contains("hint: Run `gat remote list`"));
        assert!(plain.contains("`gat pull` to restore tracked files."));
        assert!(!plain.contains("gat add"), "{plain}");
    }

    #[test]
    fn integration_step_prose_wraps_instead_of_becoming_a_protected_phrase() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut stdout, &mut stderr);
        output.set_layouts(
            crate::output::OutputLayout::default(),
            crate::output::OutputLayout::bounded(20),
        );
        render_git_integration_step(
            &mut output,
            "gat.lock semantic merge driver",
            gat_command::InitGitIntegrationOutcome::Installed,
        )
        .unwrap();
        let text = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
        assert!(text.lines().all(|line| line.width() <= 20), "{text}");
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>().join(" "),
            "Installed gat.lock semantic merge driver."
        );
    }
}
