//! Lifecycle notices: process-level proof that notices land on stderr
//! (never stdout) and that a successful experimental command's exit
//! code/stdout are unaffected. A failing experimental command's notice
//! ordering is covered in `renderer_process_contract`.

use crate::common::{assert_ok, gat, init_repo, stderr, stdout};

/// Experimental resource and maintenance commands print exactly one "Experimental"
/// notice to stderr on a successful run; the notice never leaks into
/// stdout (scripts parsing stdout must never see it) and the exit code
/// stays zero.
#[test]
fn experimental_commands_emit_one_stderr_notice_with_unchanged_success_semantics() {
    for args in [
        vec!["gc", "--dry-run"],
        vec!["mount", "list"],
        vec!["route", "list"],
        vec!["selection", "list"],
    ] {
        let tmp = init_repo();
        let out = gat(tmp.path(), &args);
        assert_ok(&out, &format!("gat {}", args.join(" ")));
        let err = stderr(&out);
        assert_eq!(
            err.matches("Experimental").count(),
            1,
            "gat {}: expected exactly one Experimental notice on stderr, got: {err}",
            args.join(" ")
        );
        assert!(
            !stdout(&out).contains("Experimental"),
            "gat {}: notice must never appear on stdout, got: {}",
            args.join(" "),
            stdout(&out)
        );
    }
}

/// A config notice lands on stderr, never in the stdout a script parses,
/// both when writing through a deprecated alias and when a later process
/// reads the persisted value back through it. Which values and aliases
/// produce which notices is covered in-process in `app_dispatch`.
#[test]
fn config_notices_go_to_stderr_on_write_and_on_read_back() {
    let tmp = init_repo();
    let dir = tmp.path();

    let write = gat(dir, &["config", "git.exclude_patterns", "/data/"]);
    assert_ok(&write, "gat config git.exclude_patterns /data/");
    let read = gat(dir, &["config", "git.exclude_patterns"]);
    assert_ok(&read, "gat config git.exclude_patterns (read)");
    assert!(
        stdout(&read).contains("/data/"),
        "expected the read to return the persisted value: {}",
        stdout(&read)
    );

    for (label, out) in [("write", &write), ("read", &read)] {
        let err = stderr(out);
        assert!(
            err.contains("Deprecated") && err.contains("git.ignore_patterns"),
            "{label}: expected a Deprecated notice naming git.ignore_patterns, got: {err}"
        );
        assert!(
            !stdout(out).contains("Deprecated"),
            "{label}: notice must never appear on stdout, got: {}",
            stdout(out)
        );
    }
}
