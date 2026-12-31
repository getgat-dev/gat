//! `gat init` convergence report: initialization, Git hooks, Git integration
//! steps, the starter config, and next-step guidance, all on stderr.

use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::InitGitIntegrationOutcome;

fn detail(output: &mut Output<'_>, line: &UserLine) -> Result<(), WriteFailure> {
    ui::paragraph(output, Stream::Stderr, line, 2)
}

fn hook_list(hooks: &[gat_engine::ManagedHook]) -> UserLine {
    let names = hooks.iter().map(|hook| UserLine::identifier(hook.as_str()));
    UserLine::join(names, ", ")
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
        ])
        .secondary(),
    )?;
    render_hooks(output, &outcome.hooks)?;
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
            detail(
                output,
                &UserLine::authored("gat.yaml already present.").secondary(),
            )?;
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

fn render_hooks(
    output: &mut Output<'_>,
    hooks: &gat_command::InitHooksOutcome,
) -> Result<(), WriteFailure> {
    match hooks {
        gat_command::InitHooksOutcome::Installed(installed) => {
            detail(
                output,
                &UserLine::compose([
                    UserLine::authored("Installed Git hooks: "),
                    hook_list(installed),
                    UserLine::authored(". "),
                    UserLine::command("gat sync"),
                    UserLine::authored(" now runs after checkout, merge, pull, rebase or amend."),
                ]),
            )?;
        }
        gat_command::InitHooksOutcome::AlreadyInstalled => {
            detail(
                output,
                &UserLine::authored("Git hooks already installed.").secondary(),
            )?;
        }
        gat_command::InitHooksOutcome::Overridden { hooks_dir } => {
            ui::caution(
                output,
                &UserLine::compose([
                    UserLine::authored("Git hooks not installed. "),
                    UserLine::identifier("core.hooksPath"),
                    UserLine::authored(" makes Git use "),
                    UserLine::path(hooks_dir),
                    UserLine::authored(". For automatic sync, run "),
                    UserLine::command("gat sync"),
                    UserLine::authored(
                        " from its post-checkout, post-merge and post-rewrite hooks.",
                    ),
                ]),
            )?;
        }
        gat_command::InitHooksOutcome::Foreign { path } => {
            ui::caution(
                output,
                &UserLine::compose([
                    UserLine::authored(
                        "Git hooks not installed. Gat can only extend UTF-8 shell scripts, unlike ",
                    ),
                    UserLine::path(path),
                    UserLine::authored(". For automatic sync, run "),
                    UserLine::command("gat sync"),
                    UserLine::authored(
                        " from your post-checkout, post-merge and post-rewrite hooks.",
                    ),
                ]),
            )?;
        }
        gat_command::InitHooksOutcome::Removed(removed) => {
            detail(
                output,
                &UserLine::compose([
                    UserLine::authored("Removed Git hooks: "),
                    hook_list(removed),
                    UserLine::authored("."),
                ]),
            )?;
        }
        gat_command::InitHooksOutcome::AlreadyAbsent => {
            detail(
                output,
                &UserLine::authored("Git hooks already absent.").secondary(),
            )?;
        }
    }
    Ok(())
}

/// Keep changes prominent beside unchanged Git integration settings.
fn render_git_integration_step(
    output: &mut Output<'_>,
    label: &'static str,
    outcome: InitGitIntegrationOutcome,
) -> Result<(), WriteFailure> {
    let message = |prefix, suffix| {
        UserLine::compose([
            UserLine::authored(prefix),
            UserLine::authored(label),
            UserLine::authored(suffix),
        ])
    };
    let line = match outcome {
        InitGitIntegrationOutcome::Installed => message("Installed ", "."),
        InitGitIntegrationOutcome::Removed => message("Removed ", "."),
        InitGitIntegrationOutcome::AlreadyInstalled => {
            message("", " already installed.").secondary()
        }
        InitGitIntegrationOutcome::AlreadyAbsent => message("", " already absent.").secondary(),
    };
    detail(output, &line)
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
    fn hooks_gat_leaves_alone_are_never_reported_as_installed() {
        for (outcome, expected) in [
            (
                gat_command::InitHooksOutcome::Overridden {
                    hooks_dir: "/shared/hooks".into(),
                },
                "! Git hooks not installed. core.hooksPath makes Git use /shared/hooks. \
                 For automatic sync, run `gat sync` from its post-checkout, post-merge and \
                 post-rewrite hooks.",
            ),
            (
                gat_command::InitHooksOutcome::Foreign {
                    path: "/repo/.git/hooks/post-merge".into(),
                },
                "! Git hooks not installed. Gat can only extend UTF-8 shell scripts, unlike \
                 /repo/.git/hooks/post-merge. For automatic sync, run `gat sync` from your \
                 post-checkout, post-merge and post-rewrite hooks.",
            ),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            render_hooks(&mut Output::new(&mut stdout, &mut stderr), &outcome).unwrap();
            let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
            let prose = plain.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(prose, expected);
        }
    }

    #[test]
    fn unchanged_integration_is_secondary_beside_changes_and_next_steps() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut stdout, &mut stderr);
        for outcome in [
            InitGitIntegrationOutcome::AlreadyInstalled,
            InitGitIntegrationOutcome::Removed,
            InitGitIntegrationOutcome::AlreadyAbsent,
            InitGitIntegrationOutcome::Installed,
        ] {
            render_git_integration_step(&mut output, "Git merge attributes", outcome).unwrap();
        }
        ui::hints(&mut output, Stream::Stderr, &initialization_guidance(true)).unwrap();
        let styled = String::from_utf8(stderr).unwrap();
        let mut lines = styled.lines();
        for state in ["installed", "absent"] {
            let unchanged = lines.next().unwrap();
            assert!(
                unchanged.contains(&ui::dim(&format!("Git merge attributes already {state}."))),
                "{unchanged:?}"
            );
            let changed = lines.next().unwrap();
            assert!(!changed.contains("\x1b[2m"), "{changed:?}");
        }
        assert!(lines.all(|line| !line.contains("\x1b[2m")));
    }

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
            InitGitIntegrationOutcome::Installed,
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
