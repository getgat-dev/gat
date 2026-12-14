//! `gat init` convergence report: initialization, Git hooks, Git integration
//! steps, the starter config, and next-step guidance, all on stderr.

use crate::output::terminal as ui;
use crate::output::{Output, WriteFailure};
use crate::presentation::UserLine;

pub(super) fn render(
    output: &mut Output<'_>,
    outcome: &gat_command::InitOutcome,
) -> Result<(), WriteFailure> {
    ui::success(
        output,
        &UserLine::compose([
            UserLine::authored("gat initialized (cache at "),
            UserLine::path(outcome.cache_location.display_path()),
            UserLine::authored(")."),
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
            ui::success(
                output,
                &UserLine::compose([
                    UserLine::authored("Installed Git hooks: "),
                    installed,
                    UserLine::authored(". "),
                    UserLine::command("gat sync"),
                    UserLine::authored(
                        " now runs automatically after checkout, merge/pull, and rebase/amend.",
                    ),
                ]),
            )?;
        }
        gat_command::InitHooksOutcome::AlreadyInstalled => {
            ui::success(output, &UserLine::authored("Git hooks already installed."))?;
        }
        gat_command::InitHooksOutcome::Removed(removed) => {
            let removed = UserLine::join(
                removed
                    .iter()
                    .map(|hook| UserLine::identifier(hook.as_str())),
                ", ",
            );
            ui::success(
                output,
                &UserLine::compose([
                    UserLine::authored("Removed Git hooks: "),
                    removed,
                    UserLine::authored("."),
                ]),
            )?;
        }
        gat_command::InitHooksOutcome::AlreadyAbsent => {
            ui::success(output, &UserLine::authored("Git hooks already absent."))?;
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
            ui::success(
                output,
                &UserLine::authored("Created gat.yaml (all keys commented out; edit as needed)."),
            )?;
        }
        Some(gat_command::InitConfigOutcome::AlreadyPresent) => {
            ui::success(output, &UserLine::authored("gat.yaml already present."))?;
        }
        None => {}
    }
    if outcome.gatignore_created {
        ui::success(
            output,
            &UserLine::compose([
                UserLine::authored("Created "),
                UserLine::identifier(".gatignore"),
                UserLine::authored(" (what "),
                UserLine::command("gat add"),
                UserLine::authored(" skips; edit as needed)."),
            ]),
        )?;
    }
    ui::action(output, &initialization_guidance(outcome.tracks_content))?;
    Ok(())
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
    ui::success(
        output,
        &UserLine::compose([
            UserLine::authored(prefix),
            UserLine::authored(label),
            UserLine::authored(suffix),
        ]),
    )
}

fn initialization_guidance(tracks_content: bool) -> UserLine {
    if tracks_content {
        return UserLine::compose([
            UserLine::authored("Next: "),
            UserLine::command("gat pull"),
            UserLine::authored(" to download and restore tracked files."),
        ]);
    }
    UserLine::compose([
        UserLine::authored("Next: "),
        UserLine::command("gat add <path>"),
        UserLine::authored(" then "),
        UserLine::command("gat remote add origin s3://bucket/prefix"),
        UserLine::authored("."),
    ])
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
            ui::action(&mut output, &initialization_guidance(false)).unwrap();
            assert!(stdout.is_empty());
            let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
            assert!(plain.contains("`gat add <path>`"));
            assert!(plain.contains("`gat remote add origin s3://bucket/prefix`"));
        }
    }

    #[test]
    fn a_repository_that_already_tracks_content_is_pointed_at_pull() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        ui::action(
            &mut Output::new(&mut stdout, &mut stderr),
            &initialization_guidance(true),
        )
        .unwrap();
        let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
        assert!(plain.contains("Next: `gat pull` to download and restore tracked files."));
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
            "✓ Installed gat.lock semantic merge driver."
        );
    }
}
