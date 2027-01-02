//! The error surfaced when a `file://` remote is missing an object the
//! lock references. `file://` remotes are the default integration backend:
//! fast, hermetic, no network service required.

use crate::common::{
    add_default_file_remote, assert_no_low_level_error_leak, assert_ok, commit_all, gat, git,
    init_repo, stderr,
};

#[test]
fn fetch_fails_clearly_when_remote_object_is_missing() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();
    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");
    // Deliberately do NOT push, so the remote has no objects.

    let clone = tempfile::tempdir().unwrap();
    let clone_dir = clone.path();
    assert_ok(
        &git(
            dir,
            &[
                "clone",
                "-q",
                dir.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
        ),
        "git clone",
    );
    // The clone inherits `origin` from the committed project `gat.yaml`.
    assert_ok(&gat(clone_dir, &["init"]), "gat init in clone");

    let out = gat(clone_dir, &["fetch"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "fetch should fail when remote has no matching object: {}",
        stderr(&out)
    );
    let err = stderr(&out);
    assert!(
        err.contains("Object missing from remote `origin`: ") && err.contains("big.bin"),
        "expected the missing object named on stderr: {err}"
    );
    assert_no_low_level_error_leak(&out, &[]);
}

#[test]
fn a_late_routing_error_reports_only_new_uploads_and_downloads() {
    let repo = init_repo();
    let dir = repo.path();
    let remote = tempfile::tempdir().unwrap();
    let url = test_support::file_remote_url(remote.path());
    assert_ok(&gat(dir, &["remote", "add", "origin", &url]), "add remote");
    assert_ok(
        &gat(dir, &["route", "add", "first", "origin", "a.bin"]),
        "route only a.bin",
    );
    repo.write("a.bin", "routed");
    repo.write("z.bin", "no destination");
    assert_ok(&gat(dir, &["add", "a.bin", "z.bin"]), "add");
    // The first push drains the routed upload despite the later failure.
    // A repeat sees an existing copy, which must not count as a new upload.
    for uploaded in [true, false] {
        let out = gat(dir, &["push"]);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let text = stderr(&out);
        assert!(
            text.contains("No remote selected for this path: `z.bin`"),
            "{text}"
        );
        assert_eq!(
            text.matches("Uploaded 1 object copy").count(),
            usize::from(uploaded),
            "{text}"
        );
    }
    std::fs::remove_file(dir.join("a.bin")).unwrap();
    std::fs::remove_file(dir.join("z.bin")).unwrap();

    for command in ["fetch", "pull"] {
        std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();
        let out = gat(dir, &[command]);
        assert_eq!(out.status.code(), Some(1));
        let text = stderr(&out);
        assert!(
            text.contains("No remote selected for this path: `z.bin`"),
            "{text}"
        );
        assert_eq!(text.matches("Fetched 1 object").count(), 1, "{text}");
        assert!(!dir.join("a.bin").exists());
        assert!(!dir.join("z.bin").exists());
        let repeat = gat(dir, &["fetch", "--path", "a.bin"]);
        assert_ok(&repeat, "fetch cached object");
        assert!(stderr(&repeat).contains("0 objects fetched"));
    }
}

#[test]
fn failed_transfers_report_completed_downloads_once_and_only_sync_updates_files() {
    let repo = init_repo();
    let dir = repo.path();
    let remote = tempfile::tempdir().unwrap();
    add_default_file_remote(dir, remote.path());
    repo.write("a.bin", "a");
    repo.write("b.bin", "a");
    assert_ok(&gat(dir, &["add", "a.bin", "b.bin"]), "add shared object");
    assert_ok(&gat(dir, &["push"]), "push shared object");
    repo.write("z.bin", "unpublished");
    assert_ok(&gat(dir, &["add", "z.bin"]), "add unpublished object");
    for path in ["a.bin", "b.bin", "z.bin"] {
        std::fs::remove_file(dir.join(path)).unwrap();
    }

    for args in [&["fetch"][..], &["pull"], &["sync", "--fetch"]] {
        std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();
        let out = gat(dir, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty());
        let err = stderr(&out);
        let words = err.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(
            words.to_lowercase().matches("fetched 1 object").count(),
            1,
            "{err}"
        );
        assert!(
            words.contains("Object missing from remote `origin`: `z.bin`"),
            "{err}"
        );
        let synced = args[0] == "sync";
        assert_eq!(words.contains("restored 2 files"), synced, "{err}");
        for path in ["a.bin", "b.bin"] {
            assert_eq!(dir.join(path).exists(), synced);
            if synced {
                assert_eq!(repo.read(path), "a");
            }
        }
        assert!(!dir.join("z.bin").exists());
        assert_no_low_level_error_leak(&out, &[]);
    }
}

#[test]
fn sync_fetch_reports_applied_changes_once_when_a_remote_object_is_missing() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote = tempfile::tempdir().unwrap();
    add_default_file_remote(dir, remote.path());
    std::fs::write(dir.join("a.bin"), b"a").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin"]), "add a");
    std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();
    std::fs::remove_file(dir.join("a.bin")).unwrap();
    std::fs::write(dir.join("b.bin"), b"b").unwrap();
    assert_ok(&gat(dir, &["add", "b.bin"]), "add b");
    std::fs::remove_file(dir.join("b.bin")).unwrap();

    for restored in [true, false] {
        let out = gat(dir, &["sync", "--fetch"]);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let err = stderr(&out);
        assert_eq!(err.matches("✗ error:").count(), 1, "{err}");
        assert!(
            err.contains("Object missing from remote `origin`: `a.bin`"),
            "{err}"
        );
        assert_eq!(
            err.matches("restored 1 file").count(),
            usize::from(restored),
            "{err}"
        );
        assert!(err.contains("1 path missing cached content"));
        assert!(!dir.join("a.bin").exists());
        assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), b"b");
        assert_no_low_level_error_leak(&out, &[]);
    }
}

#[test]
fn retrying_a_preview_after_fetch_keeps_the_original_plan_options() {
    let repo = init_repo();
    let dir = repo.path();
    let remote = tempfile::tempdir().unwrap();
    add_default_file_remote(dir, remote.path());
    repo.write("data.bin", "original");
    assert_ok(&gat(dir, &["add", "data.bin"]), "add");
    assert_ok(&gat(dir, &["push"]), "push");
    std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();
    repo.write("data.bin", "local edit");
    let preview = ["sync", "--dry-run", "--force"];
    let before = gat(dir, &preview);
    assert_eq!(before.status.code(), Some(1));
    let text = stderr(&before)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("repeat the original preview with the same options"),
        "{text}"
    );
    assert_ok(&gat(dir, &["fetch"]), "fetch");
    // A bare preview now reports a conflict. The original options instead
    // preview the replacement and leave the working copy untouched.
    assert!(stderr(&gat(dir, &["sync", "--dry-run"])).contains("1 conflict"));
    let after = gat(dir, &preview);
    assert_ok(&after, "repeat original preview");
    assert!(stderr(&after).contains("would replace 1 file"));
    assert_eq!(repo.read("data.bin"), "local edit");
}

#[test]
fn sync_preview_and_execution_report_the_same_scope_and_different_effects() {
    let tmp = init_repo();
    let dir = tmp.path();
    for path in ["a.bin", "b.bin", "c.bin"] {
        std::fs::write(dir.join(path), path).unwrap();
    }
    assert_ok(&gat(dir, &["add", "a.bin", "b.bin", "c.bin"]), "add");
    for path in ["a.bin", "b.bin"] {
        std::fs::write(dir.join(path), b"local edit").unwrap();
    }
    std::fs::remove_file(dir.join("c.bin")).unwrap();

    for scope in [
        &["--path", "a.bin"][..],
        &["--include", "a*"][..],
        &["--exclude", "b.bin", "--exclude", "c.bin"][..],
    ] {
        let mut args = vec!["sync", "-o"];
        args.extend_from_slice(scope);
        let out = gat(dir, &args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1));
        assert!(err.contains("1 conflict"), "{err}");
        let joined = err.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(joined.contains("from the same directory with the same selection options"));
        assert!(!err.contains("gat sync --force"));
        assert!(!err.contains("b.bin"));
        assert!(!dir.join("c.bin").exists());
    }
    let preview = gat(dir, &["sync", "--dry-run"]);
    assert_eq!(preview.status.code(), Some(1));
    assert!(stderr(&preview).contains("! Sync preview: 2 conflicts, would restore 1 file"));
    assert!(!dir.join("c.bin").exists());
    let run = gat(dir, &["sync"]);
    assert_eq!(run.status.code(), Some(1));
    assert!(stderr(&run).contains("! Sync incomplete: 2 conflicts, restored 1 file"));
    assert_eq!(std::fs::read(dir.join("c.bin")).unwrap(), b"c.bin");

    let preview = gat(dir, &["sync", "--path", "a.bin", "--dry-run", "--force"]);
    assert_ok(&preview, "preview scoped replacement");
    assert!(stderr(&preview).contains("→ Sync preview: would replace 1 file"));
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"local edit");
    let run = gat(dir, &["sync", "--path", "a.bin", "--force"]);
    assert_ok(&run, "scoped replacement");
    assert!(stderr(&run).contains("✓ Sync complete: replaced 1 file"));
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"a.bin");
    assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), b"local edit");
}

#[test]
fn sync_recovery_preserves_explicit_root_and_subdirectory_selection_context() {
    let repo = init_repo();
    let dir = repo.path();
    repo.write("data/a.bin", "a");
    repo.write("b.bin", "b");
    assert_ok(&gat(dir, &["add", "data", "b.bin"]), "add");
    assert_ok(
        &gat(dir, &["selection", "add", "single", "--path", "b.bin"]),
        "selection add",
    );
    assert_ok(
        &gat(dir, &["selection", "default", "single"]),
        "selection default",
    );
    repo.write("data/a.bin", "local");
    repo.write("b.bin", "local");
    let child = dir.join("data");
    for (cwd, args, data, other) in [
        (dir, &["sync"][..], false, true),
        (dir, &["sync", "--path", "."][..], true, true),
        (child.as_path(), &["sync", "--path", "."][..], true, false),
        (
            child.as_path(),
            &["sync", "--selection", "single"][..],
            false,
            true,
        ),
    ] {
        let out = gat(cwd, args);
        assert_eq!(out.status.code(), Some(1));
        let text = stderr(&out);
        assert_eq!(text.contains("data/a.bin"), data, "{text}");
        assert_eq!(text.contains("b.bin"), other, "{text}");
        assert!(text.contains("from the same directory with the same selection options"));
        assert!(!text.contains("gat sync --force"));
    }
    assert_eq!(repo.read("data/a.bin"), "local");
    assert_eq!(repo.read("b.bin"), "local");
}

#[test]
fn an_unmounted_file_remote_stops_every_transfer_without_creating_its_directory() {
    let repo = init_repo();
    let dir = repo.path();
    let storage = tempfile::tempdir().unwrap();
    let root = storage.path().join("mount").join("gat");
    add_default_file_remote(dir, &root);
    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");

    for args in [
        &["push"][..],
        &["fetch"],
        &["status", "--remote"],
        &["gc", "--remote", "origin", "--unsafe"],
    ] {
        // Fetch has work to do only without the cached object.
        if args == ["fetch"] {
            std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();
        }
        let out = gat(dir, args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains("The file remote's directory does not exist"),
            "{args:?}: {err}"
        );
        assert!(!storage.path().join("mount").exists(), "{args:?}");
    }

    std::fs::create_dir_all(&root).unwrap();
    assert_ok(&gat(dir, &["sync"]), "restore the cache");
    assert_ok(&gat(dir, &["push"]), "push to an existing directory");
}
