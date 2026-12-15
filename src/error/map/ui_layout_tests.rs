//! Exercise real mapper output, rather than idealized prose supplied to flow.
use crate::error::Failure;
use crate::output::{Output, OutputLayout};
use gat_core::config::{ConfigScope, IngestStrategy, MaterializationMode};
use unicode_width::UnicodeWidthStr;

fn render(failure: &Failure, width: usize, full: bool) -> String {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut output = Output::new(&mut stdout, &mut stderr);
    output.set_layouts(OutputLayout::bounded(1), OutputLayout::bounded(width));
    output.set_full_output(full);
    crate::output::error::render(&mut output, failure.diagnostic()).unwrap();
    assert!(stdout.is_empty());
    crate::output::strip_ansi(&String::from_utf8(stderr).unwrap())
}

#[test]
fn canonical_alternatives_wrap_between_values_without_losing_choices() {
    let failures = [
        Failure::from(
            gat_command::ConfigRequest::from_raw(
                "selection".into(),
                gat_command::ConfigAction::Get,
                ConfigScope::Project,
            )
            .unwrap_err(),
        ),
        Failure::from("invalid".parse::<MaterializationMode>().unwrap_err()),
        Failure::from("invalid".parse::<IngestStrategy>().unwrap_err()),
    ];
    for (failure, choices) in failures.iter().zip([
        gat_core::config_keys::SettingKey::CANONICAL
            .into_iter()
            .map(gat_core::config_keys::SettingKey::as_str)
            .collect::<Vec<_>>(),
        vec!["reflink", "hardlink", "symlink", "copy"],
        vec!["safe", "hybrid", "mmap"],
    ]) {
        for width in [20, 39, 40, 60, 100, 120] {
            let text = render(failure, width, false);
            assert_eq!(text, render(failure, width, true));
            for choice in &choices {
                assert!(text.contains(choice));
            }
            for line in text.lines() {
                // Only a single oversized key or prose word can exceed the cap.
                if line.width() > width.min(100) {
                    assert_eq!(line.split_whitespace().count(), 1, "{line}");
                }
            }
            assert!(!text.contains("\n\n\n"));
        }
    }
}

#[test]
fn unknown_resources_point_to_complete_lists() {
    use gat_command::{MountError, RemoteError, RouteError, SavedSelectionError};
    for (failure, kind) in [
        (
            Failure::from(RemoteError::UnknownRemote {
                name: "lost".into(),
            }),
            "remote",
        ),
        (
            Failure::from(RouteError::NotFound {
                name: "lost".into(),
            }),
            "route",
        ),
        (
            Failure::from(MountError::NotFound {
                name: "lost".into(),
            }),
            "mount",
        ),
        (
            Failure::from(SavedSelectionError::NotFound {
                name: "lost".into(),
            }),
            "selection",
        ),
    ] {
        let text = render(&failure, 39, false);
        assert!(
            text.starts_with(&format!("✗ error: Unknown {kind}: `lost`\n")),
            "{text}"
        );
        assert!(text.contains(&format!("`gat {kind} list -o`")), "{text}");
    }
}

#[test]
fn duplicate_and_reserved_names_follow_the_same_resource_grammar() {
    use gat_command::{MountError, RemoteError, RouteError, SavedSelectionError};
    for (failure, kind) in [
        (
            Failure::from(RemoteError::DuplicateRemote {
                name: "test".into(),
            }),
            "remote",
        ),
        (
            Failure::from(RouteError::AlreadyExists {
                name: "test".into(),
            }),
            "route",
        ),
        (
            Failure::from(MountError::AlreadyExists {
                name: "test".into(),
            }),
            "mount",
        ),
        (
            Failure::from(SavedSelectionError::AlreadyExists {
                name: "test".into(),
            }),
            "selection",
        ),
    ] {
        let text = render(&failure, 60, false);
        assert!(
            text.starts_with(&format!("✗ error: Duplicate {kind} name: `test`\n")),
            "{text}"
        );
    }

    for failure in [
        Failure::from(RouteError::ReservedName),
        Failure::from(gat_core::config::ConfigError::ReservedRouteName),
    ] {
        let text = render(&failure, 40, false);
        assert!(text.starts_with("✗ error: Reserved route name: `*`\n"));
        assert!(text.contains("default remote"));
    }
}

#[test]
fn overlapping_mounts_explain_both_targets_without_recommending_the_failing_list() {
    let failure = Failure::from(gat_engine::RepositoryError::InvalidEffectiveMounts(
        gat_core::config::ConfigError::MountTargetOverlap {
            name: Some("new".into()),
            target: "data files/models".into(),
            other_name: "base`one".into(),
            other_target: "data files".into(),
        },
    ));
    let text = render(&failure, 39, false);
    for value in [
        "`new`",
        "`data files/models`",
        "\"base`one\"",
        "`data files`",
        "separate target",
    ] {
        assert!(text.contains(value), "{text}");
    }
    assert!(!text.contains("gat mount list"));
}

#[test]
fn mapped_commands_remain_copyable_in_summaries_details_and_hints() {
    use gat_command::{AddError, RemoteError, SystemError};
    use gat_core::{lexical_path::GatPath, name::RemoteName};
    for (failure, command) in [
        (
            Failure::from(RemoteError::DefaultWouldDangle {
                name: RemoteName::from_string("origin".into()),
                chosen_in: ConfigScope::Local,
            }),
            "`gat remote default --unset --local`",
        ),
        (
            Failure::from(SystemError::RecoveryChoiceOnlyForLock),
            "`gat system repair lock`",
        ),
        (
            Failure::from(SystemError::CachePurgeOnlyForCacheScope),
            "`gat system clean cache`",
        ),
        (
            Failure::from(crate::app::AppError::HistoryRequiresRemote),
            "`gat status`",
        ),
        (
            Failure::from(AddError::AlreadyGitTracked {
                path: GatPath::parse_canonical("a file.bin").unwrap(),
            }),
            "`git --literal-pathspecs rm --cached -- <path>`",
        ),
    ] {
        for width in [20, 39, 40, 60, 100, 120] {
            let text = render(&failure, width, false);
            assert!(text.contains(command), "{width}: {text}");
            assert_eq!(text, render(&failure, width, true));
        }
    }
}

#[test]
fn resource_hints_distinguish_reads_from_writes_and_keep_commands_copyable() {
    use gat_command::{ConfigAction, ConfigRequest};
    for (key, inspect, update) in [
        (
            "remotes.default",
            "gat remote default",
            "gat remote default <name>",
        ),
        (
            "selections.default",
            "gat selection default",
            "gat selection default <name>",
        ),
        (
            "remotes.origin.url",
            "gat remote show <name>",
            "gat remote update <name> --url <url>",
        ),
        (
            "routes.models.path",
            "gat route show <name>",
            "gat route update <name> --path <path> --project",
        ),
        (
            "routes.models.remote",
            "gat route show <name>",
            "gat route update <name> --remote <remote> --project",
        ),
        (
            "mounts.models.rev_lock",
            "gat mount show <name>",
            "gat mount update <name>",
        ),
        (
            "mounts.models.rev",
            "gat mount show <name>",
            "gat mount update <name>",
        ),
        (
            "selections.runtime.path",
            "gat selection show <name>",
            "gat selection update <name>",
        ),
    ] {
        for (action, expected) in [
            (ConfigAction::Get, inspect),
            (ConfigAction::Set(vec!["value".into()]), update),
        ] {
            let failure = Failure::from(
                ConfigRequest::from_raw(key.into(), action, ConfigScope::Project).unwrap_err(),
            );
            for width in [20, 40, 80] {
                let text = render(&failure, width, false);
                assert!(text.contains(expected), "{width}: {text}");
                assert_eq!(
                    text.contains("generated"),
                    key == "mounts.models.rev_lock" && expected == update,
                    "unexpected revision hint: {text}"
                );
                if key.ends_with(".default") {
                    assert!(!text.contains("show <name>"));
                    assert!(!text.contains("update <name>"));
                }
                if expected == inspect {
                    assert!(!text.contains(update), "read suggests mutation: {text}");
                }
            }
        }
    }
}

#[test]
fn rejected_resource_writes_preserve_the_requested_action_and_scope() {
    use gat_command::{ConfigAction, ConfigRequest};
    for (key, action, scope, command) in [
        (
            "remotes.default",
            ConfigAction::Unset,
            ConfigScope::Local,
            "gat remote default --unset --local",
        ),
        (
            "selections.default",
            ConfigAction::Set(vec!["unexpected".into()]),
            ConfigScope::Global,
            "gat selection default <name> --global",
        ),
        (
            "remotes.accounts.url",
            ConfigAction::Set(vec!["SENTINEL_PASSWORD".into()]),
            ConfigScope::Local,
            "gat remote update <name> --url <url> --local",
        ),
    ] {
        let error = ConfigRequest::from_raw(key.into(), action, scope).unwrap_err();
        let text = render(&Failure::from(error), 20, false);
        assert!(text.contains(command), "{text}");
        assert!(!text.contains("SENTINEL_PASSWORD"));
        assert!(!text.contains("--project"));
    }
}

#[test]
fn command_templates_keep_dynamic_paths_and_resource_names_out_of_shell_input() {
    for name in [
        "dir/two words.bin",
        "-leading",
        "a'b",
        "files/*.bin",
        "back`tick",
        "dollar$sign",
    ] {
        let failures = [
            Failure::from(gat_command::AddError::AlreadyGitTracked {
                path: gat_core::lexical_path::GatPath::parse_canonical(name).unwrap(),
            }),
            Failure::from(gat_command::RemoteError::DuplicateRemote { name: name.into() }),
            Failure::from(gat_command::RouteError::AlreadyExists { name: name.into() }),
            Failure::from(gat_command::MountError::AlreadyExists { name: name.into() }),
            Failure::from(gat_command::SavedSelectionError::AlreadyExists { name: name.into() }),
        ];
        for (failure, template) in failures.iter().zip([
            "git --literal-pathspecs rm --cached -- <path>",
            "gat remote update <name> --url <url>",
            "gat route update <name> --path <path>",
            "gat mount update --help",
            "gat selection update --help",
        ]) {
            let hints = failure.diagnostic().hints().join(" ");
            assert!(hints.contains(template), "{hints}");
            assert!(!hints.contains(name), "{hints}");
            assert!(failure.diagnostic().subject().unwrap().contains(name));
        }
    }
}
