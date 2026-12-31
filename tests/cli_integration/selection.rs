//! Named selection parsing, process behavior, and result output.
use crate::common::{assert_failure_code, assert_stderr_contains, gat, init_repo, stderr, stdout};

/// Asserts that `gat args` exits with `code` and reports `expected`.
fn assert_rejected(repo: &test_support::TestRepo, args: &[&str], code: i32, expected: &str) {
    let out = gat(repo.path(), args);
    assert_failure_code(repo.path(), args, &out, code);
    assert_stderr_contains(repo.path(), args, &out, expected);
}

#[test]
fn named_selection_reuse_default_and_inline_replacement() {
    let repo = init_repo();
    for path in [
        "models/a.onnx",
        "models/experimental/b.onnx",
        "datasets/a.parquet",
    ] {
        repo.write(path, path);
    }
    assert!(
        gat(repo.path(), &["add", "models", "datasets"])
            .status
            .success()
    );
    for args in [
        vec![
            "selection",
            "add",
            "runtime",
            "--path",
            "models",
            "--include",
            "**/*.onnx",
            "--exclude",
            "experimental/**",
        ],
        vec![
            "selection",
            "add",
            "training",
            "--path",
            "datasets",
            "--include",
            "**/*.parquet",
        ],
    ] {
        let result = gat(repo.path(), &args);
        assert!(result.status.success(), "{}", stderr(&result));
    }
    // Saving the first definition never activates it.
    assert_eq!(
        stdout(&gat(repo.path(), &["ls-files"]))
            .lines()
            .filter(|line| line.starts_with("   "))
            .count(),
        3
    );
    assert!(
        gat(repo.path(), &["selection", "default", "runtime"])
            .status
            .success()
    );
    let saved = gat(&repo.path().join("datasets"), &["ls-files"]);
    assert_eq!(
        stdout(&saved),
        "✓ Tracked files: 1\n\nhint: Results cover the configured selection only.\n\n   models/a.onnx\n"
    );
    assert!(!stderr(&saved).contains("Results cover the configured selection only"));
    let named = gat(repo.path(), &["ls-files", "--selection", "training"]);
    assert!(named.status.success(), "{}", stderr(&named));
    assert_eq!(
        stdout(&named),
        "✓ Tracked files: 1\n\nhint: Results cover selected paths only.\n\n   datasets/a.parquet\n"
    );
    // Record formats carry only the selected rows: no heading, hint, or count.
    let listed = gat(
        repo.path(),
        &["ls", "--selection", "training", "--format", "raw"],
    );
    assert!(stderr(&listed).contains("Results cover selected paths only"));
    let raw = stdout(&listed);
    let (oid, path) = raw.split_at(64);
    assert_eq!(path, "\tdatasets/a.parquet\n");
    assert_eq!(
        stdout(&gat(
            repo.path(),
            &["ls", "--selection", "training", "--format", "jsonl"],
        )),
        format!("{{\"path\":\"datasets/a.parquet\",\"oid\":\"{oid}\"}}\n")
    );
    assert_eq!(stdout(&gat(repo.path(), &["ls-files"])), stdout(&saved));
    assert_eq!(
        stdout(&gat(repo.path(), &["ls-files", "--path", "."]))
            .lines()
            .filter(|line| line.starts_with("   "))
            .count(),
        3
    );
    assert!(
        gat(
            repo.path(),
            &["selection", "default", "training", "--local"]
        )
        .status
        .success()
    );
    assert_eq!(
        stdout(&gat(repo.path(), &["ls-files"]))
            .lines()
            .filter(|line| line.starts_with("   "))
            .collect::<Vec<_>>(),
        stdout(&named)
            .lines()
            .filter(|line| line.starts_with("   "))
            .collect::<Vec<_>>()
    );
    let details = gat(repo.path(), &["selection", "default"]);
    let rendered = stdout(&details);
    assert!(rendered.contains("Chosen in: local"));
    assert_eq!(
        rendered
            .lines()
            .filter(|line| line.starts_with('✓'))
            .count(),
        1
    );
    assert!(rendered.starts_with(
        "✓ Default selection: \"training\"\n  Chosen in: local · Defined in: project\n\n"
    ));
    assert!(stdout(&details).contains("Defined in: project"));
    assert!(
        gat(repo.path(), &["selection", "default", "--local", "--unset"])
            .status
            .success()
    );
    assert_eq!(stdout(&gat(repo.path(), &["ls-files"])), stdout(&saved));
}

#[test]
fn selection_management_respects_scope_and_validates_removal() {
    let repo = init_repo();
    for args in [
        vec![
            "selection",
            "add",
            "runtime",
            "--path",
            "models",
            "--exclude",
            "experimental/**",
        ],
        vec!["selection", "default", "runtime", "--local"],
    ] {
        assert!(gat(repo.path(), &args).status.success());
    }
    let update_local = [
        "selection",
        "update",
        "runtime",
        "--local",
        "--path",
        "data",
    ];
    assert_rejected(
        &repo,
        &update_local,
        1,
        "Defined in: project · Requested: local",
    );
    assert!(
        gat(
            repo.path(),
            &["selection", "add", "runtime", "--local", "--path", "data"]
        )
        .status
        .success()
    );
    let show = gat(repo.path(), &["selection", "show", "runtime"]);
    assert!(stdout(&show).contains("Path:    data"));
    assert!(!stdout(&show).contains("experimental"));
    let update_project = ["selection", "update", "runtime", "--path", "ignored"];
    assert_rejected(
        &repo,
        &update_project,
        1,
        "Defined in: local · Requested: project",
    );
    let removed = gat(repo.path(), &["selection", "remove", "runtime", "--local"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(stderr(&removed).contains("→ Revealed definition in: project"));
    assert_rejected(
        &repo,
        &["selection", "remove", "runtime"],
        1,
        "Removal would leave the default selection undefined: `runtime`",
    );
    assert!(
        gat(repo.path(), &["selection", "default", "--local", "--unset"])
            .status
            .success()
    );
    assert!(
        gat(repo.path(), &["selection", "remove", "runtime"])
            .status
            .success()
    );
}

#[test]
fn named_selection_rejects_ambiguity_unknown_names_and_invalid_paths() {
    let repo = init_repo();
    // A real definition, so ambiguity cases cannot pass by failing on an
    // unknown name instead.
    let saved = gat(
        repo.path(),
        &["selection", "add", "runtime", "--path", "models"],
    );
    assert!(saved.status.success(), "{}", stderr(&saved));
    for (args, code, expected) in [
        (
            vec!["ls-files", "--selection", "missing"],
            1,
            "Unknown selection: `missing`",
        ),
        (
            vec!["ls-files", "--selection", "runtime", "--path", "."],
            2,
            "'--selection <NAME>' cannot be used with '--path <PATH>'",
        ),
        (
            vec!["ls-files", "--selection", "runtime", "--include", "**"],
            2,
            "'--selection <NAME>' cannot be used with '--include <GLOB>'",
        ),
        (
            vec!["ls-files", "--selection", "runtime", "--exclude", "**"],
            2,
            "'--selection <NAME>' cannot be used with '--exclude <GLOB>'",
        ),
        (
            vec![
                "ls-files",
                "--selection",
                "runtime",
                "--selection",
                "training",
            ],
            2,
            "'--selection <NAME>' cannot be used multiple times",
        ),
        (
            vec!["selection", "add", "default", "--path", "."],
            1,
            "Reserved selection name: `default`",
        ),
        (
            vec!["selection", "default", "missing"],
            1,
            "Unknown selection: `missing`",
        ),
        (
            vec!["selection", "add", "bad", "--path", "../escape"],
            1,
            "This path is outside the repository",
        ),
        (
            vec!["selection", "add", "bad", "--include", "["],
            1,
            "not a valid glob pattern",
        ),
    ] {
        assert_rejected(&repo, &args, code, expected);
    }
    repo.write("gat.yaml", "selections:\n  default: missing\n");
    for command in ["ls-files", "status", "diff", "sync", "push", "fetch"] {
        assert_rejected(
            &repo,
            &[command],
            1,
            "Default selection does not exist: `missing`",
        );
    }
    // Unsetting can repair a manually authored dangling reference.
    assert!(
        gat(repo.path(), &["selection", "default", "--unset"])
            .status
            .success()
    );
}

#[test]
fn generic_config_cannot_write_resource_settings_and_singular_selection_is_rejected() {
    let repo = init_repo();
    for key in [
        "remotes.default",
        "mounts.assets.path",
        "routes.assets.path",
        "selections.default",
        "selections.runtime.path",
    ] {
        let managed = format!("Managed resources use their own commands: `{key}`");
        assert_rejected(&repo, &["config", key, "runtime"], 1, &managed);
    }
    for key in ["selection.path", "selection.include"] {
        let unknown = format!("Unknown config key: `{key}`");
        assert_rejected(&repo, &["config", key, "runtime"], 1, &unknown);
    }
    repo.write("gat.yaml", "selection:\n  include: ['models/**']\n");
    assert_rejected(
        &repo,
        &["ls-files"],
        1,
        "Unknown key `selection` at line 1, column 1.",
    );
}

#[test]
fn invalid_selection_reports_typed_errors_without_parser_text() {
    let repo = init_repo();
    repo.write(
        "gat.yaml",
        "selections:\n  runtime:\n    include: ['[SENTINEL_SELECTION_ERROR']\n",
    );
    for command in ["status", "diff", "ls-files"] {
        let result = gat(repo.path(), &[command]);
        assert_failure_code(repo.path(), &[command], &result, 1);
        assert_stderr_contains(
            repo.path(),
            &[command],
            &result,
            "Invalid value for `selections.runtime.include[0]` at line 3, column 14",
        );
        assert!(!stderr(&result).contains("SENTINEL_SELECTION_ERROR"));
    }
}

#[test]
fn remote_defaults_are_explicit_and_scope_safe() {
    let repo = init_repo();
    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support::file_remote_url(remote_dir.path());
    for name in ["origin", "backup"] {
        let added = gat(repo.path(), &["remote", "add", name, &url]);
        assert!(added.status.success(), "{}", stderr(&added));
    }
    assert!(stdout(&gat(repo.path(), &["remote", "default"])).contains("none"));
    assert!(
        gat(repo.path(), &["remote", "default", "origin", "--local"])
            .status
            .success()
    );
    let default = gat(repo.path(), &["remote", "default"]);
    assert!(stdout(&default).contains("Chosen in: local"));
    assert!(stdout(&default).contains("Defined in: project"));
    assert!(
        !gat(repo.path(), &["remote", "remove", "origin"])
            .status
            .success()
    );
    assert!(
        !gat(
            repo.path(),
            &["remote", "update", "origin", "--local", "--url", &url]
        )
        .status
        .success()
    );
    assert!(
        gat(repo.path(), &["remote", "default", "--local", "--unset"])
            .status
            .success()
    );
    assert!(
        gat(repo.path(), &["remote", "remove", "origin"])
            .status
            .success()
    );
    assert!(stdout(&gat(repo.path(), &["remote", "default"])).contains("none"));
}

#[test]
fn selection_updates_preserve_omitted_fields_and_clear_lists_explicitly() {
    let repo = init_repo();
    for path in ["archive/a.bin", "archive/a.onnx", "archive/scratch/b.bin"] {
        repo.write(path, path);
    }
    assert!(gat(repo.path(), &["add", "archive"]).status.success());
    for args in [
        vec![
            "selection",
            "add",
            "runtime",
            "--path",
            "models",
            "--include",
            "**/*.bin",
            "--exclude",
            "scratch/**",
        ],
        vec!["selection", "update", "runtime", "--path", "archive"],
    ] {
        assert!(gat(repo.path(), &args).status.success());
    }
    assert_eq!(
        stdout(&gat(repo.path(), &["ls-files", "--selection", "runtime"])),
        "✓ Tracked files: 1\n\nhint: Results cover selected paths only.\n\n   archive/a.bin\n"
    );
    assert!(
        gat(
            repo.path(),
            &["selection", "update", "runtime", "--clear-exclude"]
        )
        .status
        .success()
    );
    assert_eq!(
        stdout(&gat(repo.path(), &["ls-files", "--selection", "runtime"]))
            .lines()
            .filter(|line| line.starts_with("   "))
            .count(),
        2
    );
    assert!(
        gat(
            repo.path(),
            &["selection", "update", "runtime", "--clear-include"]
        )
        .status
        .success()
    );
    assert_eq!(
        stdout(&gat(repo.path(), &["ls-files", "--selection", "runtime"]))
            .lines()
            .filter(|line| line.starts_with("   "))
            .count(),
        3
    );
    let saved = std::fs::read_to_string(repo.path().join("gat.yaml")).unwrap();
    assert!(!saved.contains("include:"), "{saved}");
    assert!(!saved.contains("exclude:"), "{saved}");
    assert!(stdout(&gat(repo.path(), &["selection", "default"])).contains("none"));
}

#[test]
fn unrestricted_selection_is_explicit_persistent_and_visible() {
    let repo = init_repo();
    repo.write("root.bin", "root");
    repo.write("models/a.bin", "model");
    assert!(
        gat(repo.path(), &["add", "root.bin", "models"])
            .status
            .success()
    );
    assert!(
        gat(
            repo.path(),
            &["selection", "add", "models", "--path", "models"]
        )
        .status
        .success()
    );
    assert!(
        gat(repo.path(), &["selection", "default", "models"])
            .status
            .success()
    );
    let saved = std::fs::read_to_string(repo.path().join("gat.yaml")).unwrap();
    assert!(saved.contains("path: models"), "{saved}");
    assert!(!saved.contains("include:"), "{saved}");
    assert!(!saved.contains("exclude:"), "{saved}");
    let before = std::fs::read(repo.path().join("gat.yaml")).unwrap();
    for args in [
        vec!["selection", "add", "accidental"],
        vec!["selection", "update", "models", "--project"],
    ] {
        let result = gat(repo.path(), &args);
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
        let required = if args[1] == "add" {
            "--path"
        } else {
            "--clear-include"
        };
        assert!(stderr(&result).contains(required), "{}", stderr(&result));
        assert_eq!(std::fs::read(repo.path().join("gat.yaml")).unwrap(), before);
    }
    let saved = gat(
        repo.path(),
        &["selection", "add", "all", "--local", "--path", "."],
    );
    assert!(saved.status.success());
    assert!(stderr(&saved).contains("Saved local selection: \"all\" (all tracked paths)"));
    assert!(!stdout(&gat(repo.path(), &["ls-files"])).contains("root.bin"));
    for args in [vec!["selection", "show", "all"], vec!["selection", "list"]] {
        assert!(stdout(&gat(repo.path(), &args)).contains("All tracked paths"));
    }
    let selected = gat(repo.path(), &["ls-files", "--selection", "all"]);
    assert!(stdout(&selected).contains("root.bin"));
    assert!(stdout(&selected).contains("models/a.bin"));
    let chosen = gat(repo.path(), &["selection", "default", "all", "--local"]);
    assert!(chosen.status.success());
    assert!(stdout(&chosen).contains("All tracked paths"));
    assert!(stdout(&gat(repo.path(), &["ls-files"])).contains("root.bin"));
    assert!(
        gat(repo.path(), &["selection", "default", "--local", "--unset"])
            .status
            .success()
    );
    assert!(!stdout(&gat(repo.path(), &["ls-files"])).contains("root.bin"));
    let narrowed = gat(
        repo.path(),
        &[
            "selection",
            "update",
            "all",
            "--local",
            "--include",
            "*.bin",
        ],
    );
    assert!(narrowed.status.success());
    assert!(!stderr(&narrowed).contains("all tracked paths"));
    let cleared = gat(
        repo.path(),
        &["selection", "update", "all", "--local", "--clear-include"],
    );
    assert!(cleared.status.success());
    assert!(stderr(&cleared).contains("Saved local selection: \"all\" (all tracked paths)"));
}

#[test]
fn default_changes_separate_saved_scope_from_the_active_choice() {
    use crate::common::{HOME_ENV_VAR, assert_ok, gat_with_env};
    for kind in ["remote", "selection"] {
        let repo = init_repo();
        let home = tempfile::tempdir().unwrap();
        let env = [(HOME_ENV_VAR, Some(home.path().to_str().unwrap()))];
        let run = |args: &[&str]| gat_with_env(repo.path(), args, &env);
        let storage = tempfile::tempdir().unwrap();
        let url = test_support_git::file_remote_url(storage.path());
        for name in ["one", "two", "one (default)", "none"] {
            let mut args = if kind == "remote" {
                vec![kind, "add", name, url.as_str()]
            } else {
                vec![kind, "add", name, "--include", "*.bin"]
            };
            if name == "none" {
                args.push("--global");
            }
            assert_ok(&run(&args), "add resource");
        }
        assert_ok(&run(&[kind, "default", "one", "--local"]), "set local");
        let project = run(&[kind, "default", "two"]);
        assert_ok(&project, "set project");
        assert!(stderr(&project).contains(&format!("Saved project default {kind}: \"two\"")));
        assert!(stderr(&project).contains("local default takes precedence."));
        assert!(stdout(&project).contains(&format!("Effective default {kind}: \"one\"")));
        // A local choice must not allow a broken project default to be saved,
        // or removal of the only definition that the project default names.
        let project_file = repo.path().join("gat.yaml");
        let before = std::fs::read(&project_file).unwrap();
        let invalid = run(&[kind, "default", "missing"]);
        assert_eq!(invalid.status.code(), Some(1));
        assert!(stderr(&invalid).contains("missing"));
        assert!(stdout(&invalid).is_empty());
        let rejected = run(&[kind, "remove", "two"]);
        assert_eq!(rejected.status.code(), Some(1));
        assert!(stderr(&rejected).contains(&format!("gat {kind} default --unset --project")));
        assert_eq!(std::fs::read(project_file).unwrap(), before);
        let list = stdout(&run(&[kind, "list"]));
        assert_eq!(list.matches("[default]").count(), 1, "{list}");
        assert!(
            list.lines()
                .any(|line| line.contains("\"one\"") && line.contains("[default]"))
                && list.contains("\"one (default)\""),
            "{list}"
        );
        let rejected = run(&[kind, "remove", "one"]);
        assert_eq!(rejected.status.code(), Some(1));
        assert!(stderr(&rejected).contains(&format!("gat {kind} default --unset --local")));
        assert_ok(
            &run(&[kind, "show", "one"]),
            "rejected edit kept the definition",
        );
        let unset = run(&[kind, "default", "--unset", "--local"]);
        assert_ok(&unset, "unset local");
        assert!(stderr(&unset).contains(&format!("Unset local default {kind}")));
        assert!(stdout(&unset).contains(&format!("Effective default {kind}: \"two\"")));
        let global = run(&[kind, "default", "none", "--global"]);
        assert_ok(&global, "set masked global default");
        assert!(stderr(&global).contains("project default takes precedence."));
        let restored = run(&[kind, "default", "--unset", "--project"]);
        assert_ok(&restored, "restore global default");
        let text = stdout(&restored);
        assert!(
            text.contains(&format!("Effective default {kind}: \"none\"")),
            "{text}"
        );
        assert!(
            text.contains("Chosen in: global · Defined in: global"),
            "{text}"
        );
    }
}

#[test]
fn list_summarizes_selection_filters_and_full_output_quotes_each_pattern() {
    let repo = init_repo();
    for (name, flag) in [("included", "--include"), ("excluded", "--exclude")] {
        assert!(
            gat(repo.path(), &["selection", "add", name, flag, "*.bin"])
                .status
                .success()
        );
    }
    let summary = stdout(&gat(repo.path(), &["selection", "list"]));
    let full = stdout(&gat(repo.path(), &["selection", "list", "-o"]));
    for label in ["include", "exclude"] {
        assert!(summary.contains(&format!("1 {label} filter")), "{summary}");
        assert!(full.contains(&format!("{label} \"*.bin\"")), "{full}");
    }
}

#[test]
fn first_push_guidance_requires_selection_after_adding_a_remote() {
    use crate::common::assert_ok;
    let repo = init_repo();
    let storage = tempfile::tempdir().unwrap();
    let url = test_support::file_remote_url(storage.path());
    repo.write("sample.bin", "sample");
    let run = |args: &[&str]| gat(repo.path(), args);
    assert_ok(&run(&["add", "sample.bin"]), "add");
    let no_destination = || {
        let out = run(&["push"]);
        assert_eq!(out.status.code(), Some(1));
        let err = stderr(&out);
        assert!(
            err.contains("No remote selected for this path: `sample.bin`"),
            "{err}"
        );
        for template in [
            "gat remote list",
            "gat remote add <name> <url>",
            "--remote <name>",
            "gat remote default <name>",
        ] {
            assert!(err.contains(template), "{err}");
        }
    };
    no_destination();
    let added = run(&["remote", "add", "my remote", &url]);
    assert_ok(&added, "remote add");
    assert!(stderr(&added).contains("gat push --remote <name>"));
    no_destination();
    assert_ok(&run(&["push", "--remote", "my remote"]), "explicit push");
    assert_ok(
        &run(&["route", "add", "sample", "my remote", "sample.bin"]),
        "route add",
    );
    assert_ok(&run(&["push"]), "routed push");
    let duplicate = run(&["route", "add", "sample", "my remote", "other.bin"]);
    assert_eq!(duplicate.status.code(), Some(1));
    assert!(stderr(&duplicate).contains("gat route update <name> --path <path>"));
    let same = run(&["route", "update", "sample", "--path", "sample.bin"]);
    assert_ok(&same, "same route");
    assert!(stderr(&same).contains("No change to project route \"sample\""));
    let update = run(&["route", "update", "sample", "--path", "other.bin"]);
    assert_ok(&update, "route update");
    let show = run(&["route", "show", "sample"]);
    assert!(stdout(&show).contains("other.bin"));
    no_destination();
    assert_ok(&run(&["remote", "default", "my remote"]), "set default");
    assert_ok(&run(&["push"]), "push to default");
}

#[test]
fn ls_files_withholds_records_on_a_late_invalid_row() {
    let repo = init_repo();
    repo.write("a.bin", "first");
    repo.write("z.bin", "last");
    let add = gat(repo.path(), &["add", "a.bin", "z.bin"]);
    assert!(add.status.success(), "{}", stderr(&add));

    // The reader meets a valid row before the invalid path.
    let lock = repo.path().join("gat.lock");
    let rows = std::fs::read_to_string(&lock).unwrap();
    std::fs::write(&lock, rows.replace("\tz.bin", "\tz/../bad")).unwrap();

    for format in ["raw", "jsonl"] {
        let output = gat(repo.path(), &["ls-files", "--format", format]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert!(output.stdout.is_empty(), "partial {format} listing");
    }
}
