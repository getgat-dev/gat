//! Renderer/process-boundary contracts: `NO_COLOR` handling, exit-code contracts, and the
//! ordering of progress/notices/errors relative to each other.

use crate::common::{
    assert_failure_code, assert_ok, commit_all, gat, gat_with_env, init_repo, stderr,
};

/// A real spawned process run with `NO_COLOR=1` must never emit ANSI
/// escape bytes on either stream, on a failing command (the `✗ error:`
/// renderer) or a successful one. `CLICOLOR_FORCE=1` makes the streams emit
/// color despite not being terminals, and `NO_COLOR` must still win; the
/// forced run without `NO_COLOR` proves color would otherwise appear.
#[test]
fn no_color_env_var_suppresses_ansi_escapes_on_a_real_spawned_process() {
    let outside = tempfile::tempdir().unwrap();
    let forced = gat_with_env(
        outside.path(),
        &["status"],
        &[("CLICOLOR_FORCE", Some("1"))],
    );
    assert!(!forced.status.success(), "expected `status` to fail here");
    assert!(
        forced.stderr.contains(&0x1B),
        "CLICOLOR_FORCE=1 must color the error renderer: {:?}",
        stderr(&forced)
    );

    let no_color = [("CLICOLOR_FORCE", Some("1")), ("NO_COLOR", Some("1"))];
    let out = gat_with_env(outside.path(), &["status"], &no_color);
    assert!(!out.status.success(), "expected `status` to fail here");
    assert_no_ansi_escape_bytes(&out.stdout);
    assert_no_ansi_escape_bytes(&out.stderr);

    let repo = init_repo();
    let dir = repo.path();
    std::fs::write(dir.join("a.bin"), b"payload").unwrap();
    let out = gat_with_env(dir, &["add", "a.bin"], &no_color);
    assert_ok(&out, "gat add with NO_COLOR=1");
    assert_no_ansi_escape_bytes(&out.stdout);
    assert_no_ansi_escape_bytes(&out.stderr);

    let args = ["status", "--no-progress"];
    let styled = gat_with_env(dir, &args, &[("CLICOLOR_FORCE", Some("1"))]);
    let plain = gat_with_env(dir, &args, &no_color);
    assert_ok(&styled, "forced-color status");
    assert_ok(&plain, "plain status");
    let styled = String::from_utf8(styled.stdout).unwrap();
    let dim = anstyle::Style::new().dimmed();
    assert!(
        styled.contains(&format!("new, {dim}cached{dim:#}")),
        "{styled:?}"
    );
    assert_eq!(
        anstream::adapter::strip_str(&styled)
            .collect::<String>()
            .as_bytes(),
        plain.stdout
    );
    assert_no_ansi_escape_bytes(&plain.stdout);
    assert_no_ansi_escape_bytes(&plain.stderr);
}

/// Raw byte-level check (not the ANSI-stripped string comparison used
/// elsewhere) for the ESC (`0x1B`) control byte that begins every ANSI
/// escape sequence.
fn assert_no_ansi_escape_bytes(bytes: &[u8]) {
    assert!(
        !bytes.contains(&0x1B),
        "expected no ANSI escape (ESC, 0x1B) bytes with NO_COLOR=1, got: {:?}",
        String::from_utf8_lossy(bytes)
    );
}

/// A lifecycle notice (experimental-command warning) that fires on a
/// command which then goes on to fail must still be rendered, ahead of
/// the final error -- notices are not suppressed just because the
/// overall command later fails, and "notice, then error" ordering must
/// hold within the single combined stderr stream.
#[test]
fn lifecycle_notice_still_renders_before_the_final_error_when_the_command_then_fails() {
    let tmp = init_repo();
    let dir = tmp.path();

    let out = gat(dir, &["gc", "--remote", "does-not-exist"]);
    assert!(
        !out.status.success(),
        "expected `gat gc --remote does-not-exist` to fail"
    );
    let err = stderr(&out);
    let notice_pos = err.find("Experimental");
    assert!(
        notice_pos.is_some(),
        "expected the experimental-command notice on stderr: {err}"
    );
    let error_pos = err.find('✗');
    assert!(
        error_pos.is_some(),
        "expected the application error renderer's `✗` marker on stderr: {err}"
    );
    assert!(
        notice_pos.unwrap() < error_pos.unwrap(),
        "expected the lifecycle notice to render before the final error: {err}"
    );
    assert!(err.contains("`gat gc`"), "{err}");
    assert!(
        out.stdout.is_empty(),
        "no stdout expected on this failure path"
    );
}

#[cfg(target_os = "linux")]
fn full_output() -> std::fs::File {
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap()
}

fn output_command(dir: &std::path::Path, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new(crate::common::gat_bin());
    command.current_dir(dir).args(args);
    crate::common::isolated_child_env(&mut command);
    command.env("NO_COLOR", "1");
    command
}

#[test]
fn successful_status_has_exact_output_bytes() {
    let repo = init_repo();
    let out = output_command(repo.path(), &["status"]).output().unwrap();
    assert_ok(&out, "status");
    assert_eq!(out.stdout, "✓ gat.lock: no tracked files\n".as_bytes());
    assert!(out.stderr.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn stdout_failure_after_add_keeps_the_completed_mutation() {
    let repo = init_repo();
    std::fs::write(repo.path().join("payload.bin"), b"payload").unwrap();
    let out = output_command(repo.path(), &["add", "payload.bin"])
        .stdout(full_output())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        out.stderr,
        "✗ error: Could not write command output to stdout\n".as_bytes()
    );
    let listed = output_command(repo.path(), &["ls-files"]).output().unwrap();
    assert_ok(&listed, "ls-files after failed output");
    assert_eq!(
        listed.stdout,
        "✓ Tracked files: 1\n\n   payload.bin\n".as_bytes()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn stderr_failure_has_no_recursive_or_stdout_fallback() {
    let repo = init_repo();
    let outside = tempfile::tempdir().unwrap();
    for (dir, args) in [
        (outside.path(), vec!["status"]),
        (repo.path(), vec!["gc", "--remote", "does-not-exist"]),
    ] {
        let out = output_command(dir, &args)
            .stderr(full_output())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn broken_output_pipes_preserve_success_and_failure_exit_codes() {
    let repo = init_repo();
    let outside = tempfile::tempdir().unwrap();
    for (dir, args, code) in [
        (repo.path(), "status", 0),
        (outside.path(), "status", 1),
        (outside.path(), "add", 2),
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut command = output_command(dir, &[args]);
        if code == 0 {
            command.stdout(writer);
        } else {
            command.stderr(writer);
        }
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(code));
        assert!(out.stdout.is_empty());
        assert!(out.stderr.is_empty());
    }
}

#[test]
fn closed_status_pipe_skips_the_post_report_integration_hint() {
    let repo = test_support::TestRepo::empty_git_repo();
    repo.write("data.bin", "data");
    assert_ok(&gat(repo.path(), &["add", "data.bin"]), "add before init");
    let status = || output_command(repo.path(), &["status"]);
    let normal = status().output().unwrap();
    assert_ok(&normal, "status before init");
    assert!(stderr(&normal).contains("Git integration is not set up"));

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let closed = status().stdout(writer).output().unwrap();
    assert_ok(&closed, "status with closed stdout");
    assert!(closed.stderr.is_empty(), "{}", stderr(&closed));
}

#[test]
fn redirected_help_uses_the_same_width_regardless_of_shell_columns() {
    let dir = tempfile::tempdir().unwrap();
    for (args, code) in [
        (&["status", "--help"][..], 0),
        (&["help", "route"], 0),
        (&["selection"], 2),
    ] {
        let run = |width| {
            let result = output_command(dir.path(), args)
                .env("COLUMNS", width)
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(code));
            let (help, other) = if code == 0 {
                (result.stdout, result.stderr)
            } else {
                (result.stderr, result.stdout)
            };
            assert!(other.is_empty());
            assert!(String::from_utf8_lossy(&help).contains("Usage: gat"));
            help
        };
        assert_eq!(run("39"), run("100"), "{args:?}");
    }
}

/// Give only stderr a terminal. Clap, the progress reporter and durable
/// output should each respect the destination they actually write to.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn narrow_terminal_on_stderr_leaves_stdout_alone_and_honors_no_color() {
    use rustix::fs::{Mode, OFlags, open};
    use rustix::io::{Errno, FdFlags, fcntl_setfd};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{Winsize, tcsetwinsize};
    use std::io::Read;
    use unicode_width::UnicodeWidthStr;

    let repo = init_repo();
    let run = |args: &[&str]| {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        fcntl_setfd(&master, FdFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let terminal = open(
            ptsname(&master, Vec::new()).unwrap(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        tcsetwinsize(
            &terminal,
            Winsize {
                ws_row: 80,
                ws_col: 39,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Err(error) = std::fs::File::from(master).read_to_end(&mut bytes) {
                // Linux signals the last terminal close with EIO.
                assert_eq!(error.raw_os_error(), Some(Errno::IO.raw_os_error()));
            }
            String::from_utf8(bytes).unwrap()
        });
        let out = output_command(repo.path(), args)
            .env("TERM", "xterm-256color")
            .env("CLICOLOR_FORCE", "1")
            .stderr(terminal)
            .output()
            .unwrap();
        (out, reader.join().unwrap())
    };

    let (help, messages) = run(&["status", "--help"]);
    assert_ok(&help, "explicit help");
    assert!(messages.is_empty());
    let redirected = output_command(repo.path(), &["status", "--help"])
        .output()
        .unwrap();
    assert_eq!(help.stdout, redirected.stdout);

    let (missing, usage) = run(&["selection"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert!(usage.contains("Usage: gat selection"), "{usage}");
    assert!(usage.lines().all(|line| line.width() <= 39), "{usage}");

    repo.write("data.bin", "data");
    let (added, progress) = run(&["add", "data.bin"]);
    assert_ok(&added, "add with progress");
    // Cursor controls are expected. Color and style escapes are not.
    assert!(!progress.is_empty(), "expected progress on the terminal");
    assert!(
        !progress.split("\x1b[").skip(1).any(|sequence| sequence
            .trim_start_matches(|c: char| c.is_ascii_digit() || c == ';')
            .starts_with('m')),
        "{progress:?}"
    );
    let (listed, quiet) = run(&["status", "--no-progress"]);
    assert_ok(&listed, "status without progress");
    assert!(quiet.is_empty(), "{quiet:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn help_output_failure_is_reported_and_usage_failure_keeps_exit_two() {
    let outside = tempfile::tempdir().unwrap();
    let out = output_command(outside.path(), &["--help"])
        .stdout(full_output())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        out.stderr,
        "✗ error: Could not write command output to stdout\n".as_bytes()
    );
    let out = output_command(outside.path(), &["add"])
        .stderr(full_output())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn output_failure_does_not_retry_a_completed_move() {
    let repo = init_repo();
    std::fs::write(repo.path().join("before.bin"), b"payload").unwrap();
    assert_ok(&gat(repo.path(), &["add", "before.bin"]), "add before move");
    let out = output_command(repo.path(), &["mv", "before.bin", "after.bin"])
        .stderr(full_output())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    // Retrying would fail on the now-absent source. Only the output failure
    // from the completed move may reach the process boundary.
    assert!(out.stderr.is_empty());
    assert!(out.stdout.is_empty());
    assert!(!repo.path().join("before.bin").exists());
    assert_eq!(
        std::fs::read(repo.path().join("after.bin")).unwrap(),
        b"payload"
    );
    let listed = output_command(repo.path(), &["ls-files"]).output().unwrap();
    assert_ok(&listed, "ls-files after move");
    assert_eq!(
        listed.stdout,
        "✓ Tracked files: 1\n\n   after.bin\n".as_bytes()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn config_sequence_write_failure_uses_the_output_error_contract() {
    let repo = init_repo();
    let out = output_command(repo.path(), &["config", "cache.materialization_strategy"])
        .stdout(full_output())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        out.stderr,
        "✗ error: Could not write command output to stdout\n".as_bytes()
    );
}

#[test]
fn resource_output_has_shared_style_and_separates_confirmations_from_results() {
    let repo = init_repo();
    let run = |args: &[&str]| {
        let out = output_command(repo.path(), args).output().unwrap();
        assert_ok(&out, "resource UI");
        assert_no_ansi_escape_bytes(&out.stdout);
        assert_no_ansi_escape_bytes(&out.stderr);
        out
    };
    let empty = run(&["selection", "list"]);
    assert_eq!(
        empty.stdout,
        "✓ Selections: none configured\n\nhint: Run `gat selection add <name> --path <path>`.\n"
            .as_bytes()
    );
    let saved = run(&[
        "selection",
        "add",
        "runtime",
        "--path",
        "data files",
        "--include",
        "**/*, final.bin",
    ]);
    assert!(saved.stdout.is_empty());
    assert!(
        saved
            .stderr
            .ends_with("✓ Saved project selection: \"runtime\"\n".as_bytes())
    );
    let list = run(&["selection", "list"]);
    assert_eq!(
        list.stdout,
        "✓ Selections: 1 configured\n\n   \"runtime\"  data files · 1 include filter\n".as_bytes()
    );
    let show = run(&["selection", "show", "runtime"]);
    assert_eq!(show.stdout, "✓ Selection: \"runtime\"\n  Defined in: project\n\n  Default: no\n  Path:    data files\n  Include: \"**/*, final.bin\"\n".as_bytes());
    assert!(stderr(&show).starts_with("! Experimental:"));
    let removed = run(&["selection", "remove", "runtime"]);
    assert!(removed.stdout.is_empty());
    assert!(
        removed
            .stderr
            .ends_with("✓ Removed project selection: \"runtime\"\n".as_bytes())
    );
    for args in [["remote", "default"], ["selection", "default"]] {
        let out = run(&args);
        assert!(out.stdout.starts_with("✓ Default".as_bytes()));
        assert!(out.stderr.is_empty() || stderr(&out).starts_with("! Experimental:"));
    }
}

#[test]
fn config_reads_show_values_and_their_effective_source() {
    let repo = init_repo();
    let read = |key| {
        let out = output_command(repo.path(), &["config", key])
            .output()
            .unwrap();
        assert_ok(&out, "config read");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(
        read("sync.auto_fetch"),
        "✓ Config: sync.auto_fetch\n\n  false\n  Source: built-in default\n"
    );
    for args in [
        vec!["config", "sync.auto_fetch", "true"],
        vec!["config", "sync.auto_fetch", "false", "--local"],
        vec!["config", "git.ignore_patterns", "a,b", "data files"],
    ] {
        let out = output_command(repo.path(), &args).output().unwrap();
        assert_ok(&out, "config set");
    }
    assert_eq!(
        read("sync.auto_fetch"),
        "✓ Config: sync.auto_fetch\n\n  false\n  Source: local\n"
    );
    assert_eq!(
        read("git.ignore_patterns"),
        "✓ Config: git.ignore_patterns (2 values)\n\n  \"a,b\"\n  \"data files\"\n  Source: project\n"
    );
    let out = output_command(
        repo.path(),
        &["config", "git.ignore_patterns", "--clear", "--local"],
    )
    .output()
    .unwrap();
    assert_ok(&out, "config clear");
    assert_eq!(
        read("git.ignore_patterns"),
        "✓ Config: git.ignore_patterns (0 values)\n\n  Source: local\n"
    );
    let cache = repo.path().join("override-cache");
    let out = output_command(repo.path(), &["config", "cache.location"])
        .env("GAT_CACHE_LOCATION", &cache)
        .output()
        .unwrap();
    assert_ok(&out, "config environment source");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!(
            "✓ Config: cache.location\n\n  {}\n  Source: GAT_CACHE_LOCATION environment variable\n",
            cache.display()
        )
    );
}

#[test]
fn status_and_diff_append_effective_mount_ownership_to_existing_metadata() {
    let repo = init_repo();
    repo.write("README", "baseline");
    commit_all(repo.path(), "baseline");
    repo.write("vendor/a.bin", "mounted");
    repo.write("vendor-other/a.bin", "root owned");
    assert_ok(
        &gat(repo.path(), &["add", "vendor", "vendor-other"]),
        "track files",
    );
    repo.write(
        "gat.yaml",
        "mounts:\n  models:\n    url: ./source\n    target: vendor\n",
    );
    for command in ["status", "diff"] {
        for explicit in [false, true] {
            let mut args = vec![command];
            if explicit {
                args.extend(["--path", "."]);
            }
            let out = output_command(repo.path(), &args).output().unwrap();
            assert_ok(&out, "report mount ownership");
            let rendered = String::from_utf8(out.stdout).unwrap();
            let mounted = rendered
                .lines()
                .find(|line| line.contains("vendor/a.bin"))
                .unwrap();
            assert!(
                mounted.ends_with(if command == "status" {
                    "new, cached (mount models)"
                } else {
                    "new (mount models)"
                }),
                "{mounted}"
            );
            let root = rendered
                .lines()
                .find(|line| line.contains("vendor-other/a.bin"))
                .unwrap();
            assert!(!root.contains("(mount"));
        }
    }
}

/// Record formats are data: a redirected process must write their bytes
/// unaltered. The presentation stream strips ANSI sequences and, with them,
/// DEL -- a valid path byte that `raw` writes as stored.
#[test]
fn redirected_records_keep_every_path_byte() {
    let tmp = init_repo();
    let dir = tmp.path();
    // DEL only: other unusual characters depend on how the filesystem stores names.
    let name = "a\u{7f}b.bin";
    std::fs::write(dir.join(name), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "."]), "add file");
    let oid = blake3::hash(b"payload").to_hex();
    for (format, expected) in [
        ("raw", format!("{oid}\t{name}\n")),
        (
            "jsonl",
            format!("{{\"path\":\"a\\u007fb.bin\",\"oid\":\"{oid}\"}}\n"),
        ),
    ] {
        for args in [
            &["ls", "--format", format][..],
            &["ls", "--format", format, "--full-output"],
        ] {
            let out = gat(dir, args);
            assert_ok(&out, "record list");
            assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
        }
    }
}

#[test]
fn redirected_lists_are_bounded_and_full_output_is_global() {
    use unicode_width::UnicodeWidthStr;
    let tmp = init_repo();
    let dir = tmp.path();
    for index in 0..25 {
        let name = format!("{index:02}-{}.bin", "long-name-".repeat(12));
        std::fs::write(dir.join(name), b"payload").unwrap();
    }
    assert_ok(&gat(dir, &["add", "."]), "add files");
    let bounded = gat(dir, &["ls-files"]);
    assert_ok(&bounded, "bounded list");
    let text = String::from_utf8(bounded.stdout).unwrap();
    assert!(
        text.contains("(... 6 more rows, use -o to show all)"),
        "{text}"
    );
    assert_eq!(
        text.lines().filter(|line| line.starts_with("   ")).count(),
        19
    );
    assert!(text.lines().all(|line| line.width() <= 100));
    assert!(text.starts_with("✓ Tracked files: 25\n"));
    for args in [
        ["--full-output", "ls-files"],
        ["ls-files", "--full-output"],
        ["-o", "ls-files"],
        ["ls-files", "-o"],
    ] {
        let full = gat(dir, &args);
        assert_ok(&full, "full list");
        let text = String::from_utf8(full.stdout).unwrap();
        assert!(!text.contains("more rows"));
        assert_eq!(
            text.lines().filter(|line| line.starts_with("   ")).count(),
            25
        );
        assert!(text.lines().any(|line| line.width() > 100));
    }
}

#[test]
fn incomplete_sync_has_one_completion_report_and_a_nonzero_exit() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("file.bin"), b"original").unwrap();
    assert_ok(&gat(dir, &["add", "file.bin"]), "add file");
    std::fs::write(dir.join("file.bin"), b"locally changed").unwrap();
    for args in [vec!["sync", "--dry-run"], vec!["sync", "--dry-run", "-o"]] {
        let result = gat(dir, &args);
        assert_failure_code(dir, &args, &result, 1);
        let text = stderr(&result);
        assert_eq!(
            text.matches("Sync preview: 1 conflict").count(),
            1,
            "{text}"
        );
        assert!(!text.contains("Sync incomplete"));
        assert!(!text.contains("✗ error:"), "{text}");
        assert!(result.stdout.is_empty());
    }
    let result = gat(dir, &["hook", "post-checkout"]);
    assert_ok(&result, "hook tolerates unresolved paths");
    let text = stderr(&result);
    assert_eq!(text.matches("Sync incomplete").count(), 1, "{text}");
    assert!(text.contains("Sync incomplete: 1 conflict"), "{text}");
    assert!(!text.contains("Sync complete"), "{text}");
}

#[test]
fn scope_starts_on_the_first_stderr_line_and_incomplete_work_suppresses_setup() {
    let repo = ::test_support::TestRepo::empty_git_repo();
    repo.write("data.bin", "first version");
    let added = gat(repo.path(), &["add", "data.bin"]);
    assert_ok(&added, "add in a clone without integration");
    assert!(stderr(&added).starts_with("hint: Git integration"));
    for format in ["raw", "jsonl"] {
        let out = gat(repo.path(), &["ls", "--format", format, "--path", "absent"]);
        assert_ok(&out, "empty restricted listing");
        assert!(out.stdout.is_empty());
        assert!(stderr(&out).starts_with("hint: Results cover selected paths"));
        assert!(!stderr(&out).ends_with("\n\n"));
    }
    repo.write("data.bin", "local edit");
    let out = gat(repo.path(), &["sync", "--dry-run"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Sync preview: 1 conflict"));
    assert!(!stderr(&out).contains("gat init"));
}

#[cfg(unix)]
#[test]
fn adjacent_spaces_in_paths_survive_full_alignment_and_record_output() {
    let repo = init_repo();
    for name in ["file", "file ", "file  "] {
        repo.write(name, "same content");
    }
    assert_ok(&gat(repo.path(), &["add", "."]), "add spaced names");
    for flag in [vec!["status"], vec!["status", "-o"]] {
        let out = gat(repo.path(), &flag);
        let text = String::from_utf8(out.stdout).unwrap();
        for path in ["file", "\"file \"", "\"file  \""] {
            assert!(
                text.lines()
                    .any(|line| line.starts_with(&format!("A  {path}  "))),
                "{text}"
            );
        }
    }
    let out = gat(repo.path(), &["ls", "--format", "jsonl"]);
    let text = String::from_utf8(out.stdout).unwrap();
    let paths = text
        .lines()
        .map(|line| {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            row["path"].as_str().unwrap().to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(paths, ["file", "file ", "file  "]);
}
