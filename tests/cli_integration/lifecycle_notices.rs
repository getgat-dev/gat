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
/// both when writing a deprecated value and when a later process reads the
/// persisted value back. Which values produce which notices is covered
/// in-process in `app_dispatch`.
#[test]
fn config_notices_go_to_stderr_on_write_and_on_read_back() {
    let tmp = init_repo();
    let dir = tmp.path();

    let write = gat(dir, &["config", "cache.ingest_strategy", "mmap"]);
    assert_ok(&write, "gat config cache.ingest_strategy mmap");
    let read = gat(dir, &["config", "cache.ingest_strategy"]);
    assert_ok(&read, "gat config cache.ingest_strategy (read)");
    assert!(
        stdout(&read).contains("mmap"),
        "expected the read to return the persisted value: {}",
        stdout(&read)
    );

    for (label, out) in [("write", &write), ("read", &read)] {
        let err = stderr(out);
        assert!(
            err.contains("Deprecated") && err.contains("cache.ingest_strategy=mmap"),
            "{label}: expected a Deprecated notice naming cache.ingest_strategy=mmap, got: {err}"
        );
        assert!(
            !stdout(out).contains("Deprecated"),
            "{label}: notice must never appear on stdout, got: {}",
            stdout(out)
        );
    }
}

#[test]
fn experimental_setting_notices_cover_write_read_and_unset() {
    let repo = init_repo();
    let read = ["config", "lock.shard_levels"];
    for args in [
        &["config", "lock.shard_levels", "1"][..],
        &read,
        &["config", "lock.shard_levels", "--unset"],
    ] {
        let out = gat(repo.path(), args);
        assert_ok(&out, "config lock.shard_levels");
        let text = stderr(&out);
        let (notice, confirmation) = text.split_once("\n\n").unwrap();
        assert!(notice.starts_with("! Experimental: `lock.shard_levels`"));
        assert_eq!(text.matches("Experimental:").count(), 1);
        if args == read {
            assert!(confirmation.is_empty(), "{text:?}");
            let value = stdout(&out);
            assert!(
                value.starts_with("✓ Config: lock.shard_levels\n"),
                "{value:?}"
            );
            assert!(!value.contains("Experimental"));
        } else {
            assert!(out.stdout.is_empty());
            assert!(confirmation.starts_with("✓ lock.shard_levels "), "{text:?}");
        }
    }
}
