//! CLI-level characterization of malformed/invalid `gat.yaml` failures
//! through the typed `gat-command` error boundary.

use crate::common::{assert_no_low_level_error_leak, gat, init_repo, stderr, stdout};

/// Loads the project configuration from `contents` and asserts the command
/// fails with exit code 1, the typed repository diagnostic, no stdout, and
/// neither low-level vocabulary nor the YAML parser's own wording.
fn assert_config_load_fails_cleanly(contents: &str) -> String {
    let repo = init_repo();
    repo.write("gat.yaml", contents);

    let out = gat(repo.path(), &["config", "cache.materialization_strategy"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("Could not load the project gat.yaml"),
        "expected the typed repository diagnostic: {err}"
    );
    assert!(
        stdout(&out).is_empty(),
        "no stdout expected on this failure path"
    );
    assert_no_low_level_error_leak(&out, &["invalid type", "while parsing", "did not find"]);
    assert!(
        err.contains("gat.yaml`"),
        "the failing file is named: {err}"
    );
    err
}

#[test]
fn malformed_config_yaml_fails_cleanly_without_a_panic_or_raw_parser_text() {
    // An unterminated flow sequence is invalid YAML syntax.
    let err = assert_config_load_fails_cleanly("version: 1\nmounts: [this is not closed\n");
    assert!(err.contains("Invalid YAML syntax at line "), "{err}");
}

#[test]
fn invalid_config_value_fails_cleanly_without_a_panic_or_raw_parser_text() {
    // `cache.materialization_strategy` only accepts known mode names.
    let err = assert_config_load_fails_cleanly(
        "version: 1\ncache:\n  materialization_strategy: [not-a-real-mode]\n",
    );
    assert!(
        err.contains("Invalid value for `cache.materialization_strategy[0]`"),
        "{err}"
    );
}

#[test]
fn unsupported_config_version_fails_cleanly_without_a_panic_or_raw_parser_text() {
    let err = assert_config_load_fails_cleanly("version: 999999\n");
    assert!(err.contains("Found configuration version 999999"), "{err}");
}

#[test]
fn unknown_config_keys_are_named_with_their_full_key_path() {
    let err = assert_config_load_fails_cleanly("remotes:\n  origin:\n    urll: s3://x\n");
    assert!(err.contains("Unknown key `remotes.origin.urll`"), "{err}");
    assert!(err.contains("getgat.dev/references/configuration"), "{err}");
    let err = assert_config_load_fails_cleanly("foo: 1\n");
    assert!(
        err.contains("Unknown key `foo` at line 1, column 1"),
        "{err}"
    );
}

#[test]
fn missing_default_references_are_named_across_commands() {
    let repo = init_repo();
    repo.write("gat.yaml", "remotes:\n  default: absent\n");
    for args in [
        &["push"][..],
        &["status", "--remote"],
        &["gc", "--dry-run", "--remote", "absent"],
    ] {
        let out = gat(repo.path(), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(
            stderr(&out).contains("Default remote does not exist `absent`"),
            "{}",
            stderr(&out)
        );
    }
    for args in [["remote", "default"], ["route", "list"]] {
        let out = gat(repo.path(), &args);
        assert!(out.status.success());
        assert!(
            stdout(&out).starts_with('!') && stdout(&out).contains("Undefined default remote"),
            "{}",
            stdout(&out)
        );
        assert!(
            stdout(&out)
                .lines()
                .any(|line| line.starts_with('!') && line.contains("absent"))
        );
    }
    repo.write(
        "gat.yaml",
        "routes:\n  models:\n    remote: absent\n    path: data\n",
    );
    for args in [&["route", "list"][..], &["route", "show", "models"]] {
        let out = gat(repo.path(), args);
        assert!(out.status.success());
        assert!(
            stdout(&out).starts_with('!')
                && stdout(&out).contains("\"absent\" (undefined remote)")
                && stdout(&out).contains("gat route update <name> --remote <remote>"),
            "{}",
            stdout(&out)
        );
    }
    let err = stderr(&gat(repo.path(), &["push"]));
    assert!(
        err.contains("Route names an unknown remote `models`"),
        "{err}"
    );
    assert!(err.contains("Unknown remote `absent`"), "{err}");

    // Even an unchanged route must validate its destination.
    let unchanged = gat(
        repo.path(),
        &["route", "update", "models", "--path", "data"],
    );
    assert_eq!(unchanged.status.code(), Some(1));
    assert!(stderr(&unchanged).contains("undefined remote `absent`"));
}

#[test]
fn dangling_defaults_stay_inspectable_and_identify_the_scope_to_fix() {
    for kind in ["remote", "selection"] {
        let repo = init_repo();
        let definition = if kind == "remote" {
            "{url: '${UNEXPANDED_URL}'}"
        } else {
            "{}"
        };
        repo.write("gat.yaml", format!("{kind}s:\n  existing: {definition}\n"));
        repo.write(".gat/gat.yaml", format!("{kind}s:\n  default: absent\n"));
        for action in ["list", "default"] {
            let result = gat(repo.path(), &[kind, action]);
            assert!(result.status.success(), "{}", stderr(&result));
            let text = stdout(&result);
            assert!(text.starts_with('!'), "{text}");
            assert!(text.contains("\"absent\""), "{text}");
            assert!(
                text.contains(&format!("gat {kind} default --unset --local")),
                "{text}"
            );
            if action == "list" {
                assert!(text.contains("\"existing\""), "{text}");
                assert!(!text.contains("[default]"), "{text}");
            }
        }
        let result = gat(repo.path(), &[kind, "default", "--unset", "--local"]);
        assert!(result.status.success(), "{}", stderr(&result));
        assert!(stdout(&result).contains("none"));
    }
}

#[test]
fn mount_show_reports_the_undefined_destination_and_its_repair_scope() {
    let repo = init_repo();
    repo.write(
        "gat.yaml",
        "mounts:\n  models:\n    url: 'source'\n    target: data\n",
    );
    for (config, command) in [
        (
            "remotes:\n  default: absent\n",
            "gat remote default --unset --local",
        ),
        (
            "routes:\n  local-rule:\n    path: data\n    remote: absent\n",
            "gat route update <name> --remote <remote> --local",
        ),
    ] {
        repo.write(".gat/gat.yaml", config);
        let result = gat(repo.path(), &["mount", "show", "models"]);
        assert!(result.status.success(), "{}", stderr(&result));
        let text = stdout(&result);
        assert!(text.starts_with("! Mount: \"models\""), "{text}");
        assert!(text.contains("\"absent\""), "{text}");
        assert!(text.contains(command), "{text}");
    }
}

#[test]
fn config_lists_distinguish_zero_values_empty_strings_and_literal_markers() {
    let repo = init_repo();
    for (argument, expected) in [
        ("--clear", "(0 values)\n\n  Source: project"),
        ("", "(1 value)\n\n  \"\"\n  Source: project"),
        ("(empty)", "(1 value)\n\n  \"(empty)\"\n  Source: project"),
    ] {
        let out = gat(repo.path(), &["config", "git.ignore_patterns", argument]);
        assert!(out.status.success(), "{}", stderr(&out));
        let out = gat(repo.path(), &["config", "git.ignore_patterns"]);
        assert!(stdout(&out).contains(expected), "{}", stdout(&out));
    }
}
