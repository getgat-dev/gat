//! Process-boundary behavior: exit codes, stdout/stderr stream
//! separation, running outside a Git repo, worktree `.git` files,
//! Unicode/space arguments, and Clap usage failures -- behavior that can
//! only be characterized at the real process boundary.

use crate::common::{
    assert_failure_code, assert_ok, assert_success, commit_all, gat, git, init_repo, stderr, stdout,
};

#[test]
fn first_local_config_command_and_next_process_repair_keep_git_clean() {
    let temp = test_support::TestRepo::empty_git_repo();
    let ignore = temp.path().join(".gat/.gitignore");
    assert!(!ignore.exists());
    for _ in 0..2 {
        let out = gat(
            temp.path(),
            &["config", "sync.auto_fetch", "false", "--local"],
        );
        assert_ok(
            &out,
            "writing local configuration before any managed rule exists",
        );
        assert_eq!(std::fs::read(&ignore).unwrap(), b"*\n");
        assert!(
            git(
                temp.path(),
                &["status", "--porcelain", "--untracked-files=all"]
            )
            .stdout
            .is_empty()
        );
        std::fs::remove_file(&ignore).unwrap();
    }
}

/// Repository discovery failure is a typed diagnostic: a concise, specific
/// "not a...repository" message, not the generic internal-error fallback.
#[test]
fn running_outside_a_git_repo_fails_with_nonzero_exit_and_stderr_message() {
    let tmp = tempfile::tempdir().unwrap();
    let args = ["status"];
    let out = gat(tmp.path(), &args);
    assert_failure_code(tmp.path(), &args, &out, 1);
    let err = stderr(&out);
    assert!(!err.is_empty(), "expected an error message on stderr");
    assert!(
        err.to_lowercase().contains("repository"),
        "expected a specific not-a-repository diagnostic, got: {err}"
    );
    assert!(
        !err.contains("unexpected internal error"),
        "expected the typed RepositoryError diagnostic, not the generic internal fallback: {err}"
    );
    assert!(
        stdout(&out).is_empty(),
        "no stdout expected on this failure path"
    );
}

#[test]
fn worktree_style_git_file_is_recognized_as_a_repo_marker() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("big.bin"), b"hello world").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "initial");

    // Create a real linked worktree, whose `.git` is a file pointing back
    // at the main repo's git dir -- this is the shape `Repo::discover`
    // must accept.
    let wt = tempfile::tempdir().unwrap();
    let wt_path = wt.path().join("wt");
    assert_ok(
        &git(
            dir,
            &[
                "worktree",
                "add",
                "-q",
                wt_path.to_str().unwrap(),
                "-b",
                "wt-branch",
            ],
        ),
        "git worktree add",
    );
    assert!(
        wt_path.join(".git").is_file(),
        "worktree .git should be a file"
    );

    let out = gat(&wt_path, &["status"]);
    assert_success(&wt_path, &["status"], &out);
}

#[test]
fn tracks_files_with_unicode_and_space_in_path() {
    let tmp = init_repo();
    let dir = tmp.path();
    let name = "dir with space/héllo wörld 名前.bin";
    std::fs::create_dir_all(dir.join("dir with space")).unwrap();
    std::fs::write(dir.join(name), b"unicode content").unwrap();

    assert_ok(&gat(dir, &["add", name]), "gat add unicode path");
    let lock = std::fs::read_to_string(dir.join("gat.lock")).unwrap();
    assert!(lock.contains("héllo wörld 名前.bin"), "lock file: {lock}");

    let out = gat(dir, &["status"]);
    assert_ok(&out, "gat status");
}

#[test]
fn unknown_subcommand_fails_with_usage_on_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let args = ["this-is-not-a-command"];
    let out = gat(tmp.path(), &args);
    assert_failure_code(tmp.path(), &args, &out, 2);
    let err = stderr(&out);
    assert!(
        err.contains("unrecognized subcommand 'this-is-not-a-command'"),
        "{err}"
    );
    assert!(err.contains("Usage:"), "{err}");
    assert!(stdout(&out).is_empty());
}

/// `gat add`/`gat rm` with no `PATHS` is a CLI syntax error: Clap rejects
/// it before the app runs, so it exits `2` (Clap's usage exit code, distinct
/// from every application-level failure's `1`) and prints Clap's own
/// "Usage:" block, not Gat's `✗ error:` diagnostic.
#[test]
fn mutation_without_paths_is_rejected_by_clap_before_the_app_runs() {
    let tmp = init_repo();
    for command in ["add", "rm"] {
        let args = [command];
        let out = gat(tmp.path(), &args);
        assert_failure_code(tmp.path(), &args, &out, 2);
        let err = stderr(&out);
        assert!(err.contains("Usage:"), "expected Clap usage text: {err}");
        assert!(
            !err.contains('✗'),
            "expected no app-level diagnostic rendering: {err}"
        );
    }
}

#[test]
fn usage_errors_escape_dynamic_values_including_repeated_suggestions() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["ls", "--format", "two\nwords"],
        vec!["add", "--two\nwords"],
        vec!["two\nwords"],
        vec!["push", "--depth", "two\nwords"],
    ] {
        let out = gat(dir.path(), &args);
        assert_failure_code(dir.path(), &args, &out, 2);
        let text = stderr(&out);
        assert!(text.contains("two\\nwords"), "{text}");
        assert!(!text.contains("two\nwords"), "{text}");
        if args[0] == "add" {
            assert!(
                text.contains("tip:") && text.contains("-- --two\\nwords"),
                "{text}"
            );
        }
        assert!(out.stdout.is_empty());
    }
    let out = gat(dir.path(), &["ls", "--format", "a\x1b[31m\u{202e}b"]);
    assert!(stderr(&out).contains("a\\u{1b}[31m\\u{202e}b"));
}

#[test]
fn help_groups_related_flags_and_preserves_selection_requirements() {
    let dir = tempfile::tempdir().unwrap();
    for flag in ["-h", "--help"] {
        let help = |args: &[&str]| {
            let out = gat(dir.path(), args);
            assert_ok(&out, "help");
            assert!(out.stderr.is_empty());
            stdout(&out)
        };
        let status = help(&["status", flag]);
        assert!(status.contains("gat sync --dry-run"));
        assert!(status.contains("Remote history:"));
        assert!(status.find("--remote [").unwrap() < status.find("Path selection:").unwrap());
        for command in ["push", "pull", "fetch", "gc"] {
            assert!(help(&[command, flag]).contains("History:"));
        }
        let sync = help(&["sync", flag]);
        assert!(sync.contains("--no-progress"));
        assert!(sync.find("--force").unwrap() < sync.find("Path selection:").unwrap());
        assert!(!sync.contains("Local-cache only"));
        assert!(help(&["system", "clean", flag]).contains("unpublished"));
        for action in ["add", "update"] {
            let text = help(&["selection", action, flag]);
            assert!(text.contains("Supply at least one"));
            assert!(text.contains("Configuration scope:"));
            assert!(text.contains(&format!("Usage: gat selection {action} <NAME> [OPTIONS]")));
            let bad = gat(dir.path(), &["selection", action, "example"]);
            assert_eq!(bad.status.code(), Some(2));
            assert!(stderr(&bad).contains("at least one"));
            assert!(!stderr(&bad).contains("<--path"));
        }
    }
}
