//! `gat system` maintenance namespace: inspecting and repairing a
//! corrupt state database, cache metadata database, or a stale managed
//! `.gitignore` block.

use crate::common::{
    assert_no_low_level_error_leak, assert_ok, gat, init_repo, only_cached_object_path, stderr,
    stdout,
};

#[test]
fn system_inspect_reports_a_healthy_repo() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");

    let out = gat(dir, &["system", "inspect"]);
    assert_ok(&out, "gat system inspect");
    let report = stdout(&out);
    assert!(report.contains("System state: healthy"), "{report}");
    assert!(report.contains("Lock"), "{report}");
    assert!(report.contains("State"), "{report}");
    assert!(report.contains("Cache"), "{report}");
    assert!(report.contains("Git"), "{report}");
}

#[test]
fn maintenance_accepts_the_empty_shard_directory_left_by_the_last_removal() {
    let repo = init_repo();
    let dir = repo.path();
    assert_ok(
        &gat(dir, &["config", "lock.shard_levels", "1"]),
        "gat config lock.shard_levels",
    );
    repo.write("asset.bin", "payload");
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");
    assert_ok(
        &gat(dir, &["rm", "--cached", "asset.bin"]),
        "gat rm --cached",
    );
    assert_eq!(std::fs::read_dir(dir.join("gat.lock")).unwrap().count(), 0);

    for scope in ["all", "git"] {
        let out = gat(dir, &["system", "inspect", scope, "-o"]);
        assert_ok(&out, "gat system inspect");
        let report = stdout(&out);
        assert!(report.contains("System state: healthy"), "{report}");
        assert!(
            report
                .lines()
                .any(|line| line.contains(".gitignore") && line.ends_with("current")),
            "{report}"
        );
    }

    assert_ok(
        &gat(dir, &["system", "repair", "all"]),
        "gat system repair all",
    );
    assert_eq!(repo.read("asset.bin"), "payload");
}

#[test]
fn system_repair_preserves_and_reports_an_invalid_lock_before_other_domains() {
    let tmp = init_repo();
    let dir = tmp.path();
    let invalid = b"not a gat lock\n";
    std::fs::write(dir.join("gat.lock"), invalid).unwrap();
    for scope in ["lock", "all"] {
        for full in [false, true] {
            let mut args = vec!["system", "repair", scope];
            if full {
                args.push("-o");
            }
            let out = gat(dir, &args);
            assert_eq!(out.status.code(), Some(1));
            let report = stdout(&out);
            assert!(report.contains("System repair: incomplete"), "{report}");
            assert!(report.contains("✗  gat.lock"), "{report}");
            assert!(report.contains("gat.lock:"), "{report}");
            assert!(!report.contains("no repair needed"), "{report}");
            assert!(
                report.contains("hint: Restore gat.lock from a trusted"),
                "{report}"
            );
            assert_eq!(
                report.contains("Skipped State, Cache and Git"),
                scope == "all"
            );
            assert!(!report.contains("hint: Skipped"), "{report}");
            assert!(!report.contains("not a gat lock"), "{report}");
            assert_eq!(std::fs::read(dir.join("gat.lock")).unwrap(), invalid);
            assert_no_low_level_error_leak(&out, &["not a gat lock"]);
        }
    }
}

#[test]
fn incompatible_schemas_fail_repair_but_allow_other_domains_to_finish() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");
    let gitignore = dir.join(".gitignore");
    std::fs::write(&gitignore, "# preserve me\n").unwrap();
    let databases = [
        dir.join(".gat/state/state.sqlite3"),
        dir.join(".gat/objects/cache.sqlite3"),
    ];
    for db in &databases {
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        rusqlite::Connection::open(db)
            .unwrap()
            .pragma_update(None, "user_version", 999_i64)
            .unwrap();
    }

    for (action, expected_status) in [("inspect", 0), ("repair", 1)] {
        let out = gat(dir, &["system", action, "all"]);
        let report = stdout(&out);
        assert_eq!(out.status.code(), Some(expected_status), "{report}");
        assert!(report.contains("newer schema"), "{report}");
        assert!(
            report.contains("cache metadata") && report.contains("unsupported"),
            "{report}"
        );
        assert_eq!(
            report.matches("metadata format version 999").count(),
            2,
            "{report}"
        );
        assert!(!report.contains("Skipped"), "{report}");
        if action == "repair" {
            assert!(report.contains("System repair: incomplete"), "{report}");
            assert!(report.contains("rebuilt"), "{report}");
            assert!(
                std::fs::read_to_string(&gitignore)
                    .unwrap()
                    .contains("asset.bin")
            );
        } else {
            assert_eq!(
                std::fs::read_to_string(&gitignore).unwrap(),
                "# preserve me\n"
            );
        }
    }
    for db in &databases {
        let version: i64 = rusqlite::Connection::open(db)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 999);
    }
}

#[test]
fn system_repair_state_rebuilds_a_corrupt_database() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");
    let state_db = dir.join(".gat/state/state.sqlite3");
    std::fs::write(&state_db, b"not a sqlite database").unwrap();

    let inspect = gat(dir, &["system", "inspect", "state"]);
    assert_ok(&inspect, "gat system inspect state");
    assert!(stdout(&inspect).contains("unreadable"));

    let repair = gat(dir, &["system", "repair", "state"]);
    assert_ok(&repair, "gat system repair state");
    let reinspect = gat(dir, &["system", "inspect", "state"]);
    assert_ok(&reinspect, "gat system inspect state (after repair)");
    for report in [stdout(&repair), stdout(&reinspect)] {
        let report = report.split_whitespace().collect::<Vec<_>>().join(" ");
        let (preview, apply) = report.split_once("`gat sync --path . --dry-run`").unwrap();
        assert!(preview.contains("From the repository root"), "{report}");
        assert!(
            apply.contains("overriding any default selection"),
            "{report}"
        );
        assert!(apply.contains("`gat sync --path .`"), "{report}");
    }
    assert!(stdout(&reinspect).contains("desired"));
    assert!(stdout(&reinspect).contains("current"));
    std::fs::remove_file(dir.join("asset.bin")).unwrap();
    let preview = gat(dir, &["sync", "--path", ".", "--dry-run"]);
    assert_ok(&preview, "preview working tree validation");
    assert!(stderr(&preview).contains("would restore 1 file"));
    assert!(!dir.join("asset.bin").exists());
    assert_ok(&gat(dir, &["sync", "--path", "."]), "validate working tree");
    assert_eq!(tmp.read("asset.bin"), "payload");
}

#[test]
fn maintenance_reports_earlier_changes_when_git_fails() {
    let repo = init_repo();
    let dir = repo.path();
    repo.write("asset.bin", "payload");
    assert_ok(&gat(dir, &["add", "asset.bin"]), "add");
    let object = only_cached_object_path(dir);
    std::fs::remove_file(dir.join(".gitignore")).unwrap();
    std::fs::create_dir(dir.join(".gitignore")).unwrap();
    let temporary = dir.join(".gat/objects/tmp-unfinished");
    std::fs::write(&temporary, b"temporary").unwrap();
    let clean = gat(
        dir,
        &[
            "system",
            "clean",
            "all",
            "--purge-temporary",
            "--purge-objects",
        ],
    );
    assert_eq!(clean.status.code(), Some(1));
    assert!(clean.stdout.is_empty());
    let text = stderr(&clean);
    assert!(text.contains(".gitignore is not a regular file"), "{text}");
    for kind in ["temporary", "cached"] {
        assert_eq!(
            text.matches(&format!("Already removed 1 {kind} object."))
                .count(),
            1,
            "{text}"
        );
    }
    assert!(!temporary.exists());
    assert!(!object.exists());

    let db = dir.join(".gat/state/state.sqlite3");
    std::fs::write(&db, b"broken-state-db").unwrap();
    for action in ["inspect", "repair"] {
        let out = gat(dir, &["system", action, "all"]);
        let text = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{text}");
        assert!(text.contains(".gitignore is not a regular file"), "{text}");
        assert_eq!(
            text.contains("State metadata was rebuilt"),
            action == "repair",
            "{text}"
        );
        assert_eq!(
            std::fs::read(&db).unwrap() == b"broken-state-db",
            action == "inspect"
        );
        assert_no_low_level_error_leak(&out, &["broken-state-db"]);
    }
}

#[test]
fn system_repair_cache_rebuilds_a_corrupt_metadata_database() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");
    let cache_db = dir.join(".gat/objects/cache.sqlite3");
    std::fs::write(&cache_db, b"not a sqlite database").unwrap();

    let inspect = gat(dir, &["system", "inspect", "cache"]);
    assert_ok(&inspect, "gat system inspect cache");
    assert!(stdout(&inspect).contains("disabled"));

    assert_ok(
        &gat(dir, &["system", "repair", "cache"]),
        "gat system repair cache",
    );
    let reinspect = gat(dir, &["system", "inspect", "cache"]);
    assert_ok(&reinspect, "gat system inspect cache (after repair)");
    assert!(stdout(&reinspect).contains("cache metadata"));
    assert!(stdout(&reinspect).contains("healthy"));
}

#[test]
fn repair_cache_uses_the_lock_and_any_matching_copy_without_adopting_edits() {
    let tmp = init_repo();
    let dir = tmp.path();
    for (name, bytes) in [("a.bin", "shared"), ("b.bin", "shared"), ("c.bin", "other")] {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    assert_ok(&gat(dir, &["add", "*.bin"]), "gat add");
    let layout = gat_io::RepositoryLayout::at(dir.to_owned());
    let cache = layout.resolve_cache_root(None);
    let before = gat_io::LockStore::load_repository(&layout).unwrap();
    std::fs::remove_file(dir.join("a.bin")).unwrap();
    std::fs::write(dir.join("c.bin"), b"local").unwrap();
    std::fs::remove_dir_all(dir.join(".gat")).unwrap();

    let repair = gat(dir, &["system", "repair", "cache", "-o"]);
    assert_ok(&repair, "gat system repair cache");
    let report = stdout(&repair);
    assert!(
        report.contains("recovered 1 object from working files"),
        "{report}"
    );
    assert!(report.contains("1 missing"), "{report}");
    assert!(report.contains("gat fetch"), "{report}");
    assert_eq!(gat_io::LockStore::load_repository(&layout).unwrap(), before);
    assert!(!dir.join("a.bin").exists());
    assert_eq!(std::fs::read(dir.join("c.bin")).unwrap(), b"local");
    for entry in &before.entries {
        let object = cache.object_path_for_test(&entry.oid);
        if entry.path.as_str() == "c.bin" {
            assert!(!object.exists());
        } else {
            assert_eq!(std::fs::read(object).unwrap(), b"shared");
        }
    }
}

#[test]
fn failed_cache_repair_reports_metadata_and_objects_already_restored() {
    let tmp = init_repo();
    let dir = tmp.path();
    for name in ["a.bin", "b.bin"] {
        std::fs::write(dir.join(name), name).unwrap();
    }
    assert_ok(&gat(dir, &["add", "*.bin"]), "gat add");
    let layout = gat_io::RepositoryLayout::at(dir.to_owned());
    let cache = layout.resolve_cache_root(None);
    let lock = gat_io::LockStore::load_repository(&layout).unwrap();
    let object = |index: usize| cache.object_path_for_test(&lock.entries[index].oid);
    std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();
    std::fs::create_dir_all(object(1)).unwrap();

    let result = gat(dir, &["system", "repair", "cache"]);
    let text = stderr(&result);
    assert_eq!(result.status.code(), Some(1), "{text}");
    assert!(text.contains("Cache metadata was rebuilt."), "{text}");
    assert!(
        text.contains("Recovered 1 cache object from working files."),
        "{text}"
    );
    assert!(dir.join(".gat/objects/cache.sqlite3").is_file());
    assert_eq!(std::fs::read(object(0)).unwrap(), b"a.bin");
    assert!(object(1).is_dir());
}

#[test]
fn system_repair_cache_leaves_healthy_metadata_untouched() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");
    let cache_db = dir.join(".gat/objects/cache.sqlite3");
    assert_ok(
        &gat(dir, &["system", "repair", "cache"]),
        "initial gat system repair cache",
    );
    let before = std::fs::read(&cache_db).unwrap();

    for (args, state) in [
        (vec!["system", "repair", "cache"], "valid"),
        (vec!["system", "repair", "cache", "-o"], "already valid"),
    ] {
        let repair = gat(dir, &args);
        assert_ok(&repair, "gat system repair cache");
        assert!(
            stdout(&repair)
                .lines()
                .any(|line| line.starts_with("   cache metadata") && line.ends_with(state))
        );
        assert_eq!(
            std::fs::read(&cache_db).unwrap(),
            before,
            "repair must not rewrite healthy shared cache metadata"
        );
    }
}

#[test]
fn system_clean_cache_refuses_before_purging_temporary_files_for_unsupported_schema() {
    let tmp = init_repo();
    let dir = tmp.path();
    let objects = dir.join(".gat/objects");
    std::fs::create_dir_all(&objects).unwrap();
    let cache_db = objects.join("cache.sqlite3");
    {
        let conn = rusqlite::Connection::open(&cache_db).unwrap();
        conn.pragma_update(None, "user_version", 999_i64).unwrap();
    }
    let temporary = objects.join("tmp-in-progress");
    std::fs::write(&temporary, b"partial").unwrap();

    let clean = gat(
        dir,
        &[
            "system",
            "clean",
            "cache",
            "--purge-temporary",
            "--purge-objects",
        ],
    );

    assert!(!clean.status.success());
    assert!(
        temporary.exists(),
        "unsupported cache metadata must be rejected before any destructive cleanup"
    );
}

#[test]
fn system_repair_git_regenerates_the_managed_gitignore_block() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");

    std::fs::write(dir.join(".gitignore"), "# user-managed\n").unwrap();
    let inspect = gat(dir, &["system", "inspect", "git"]);
    assert_ok(&inspect, "gat system inspect git");
    assert!(stdout(&inspect).contains("stale"));

    assert_ok(
        &gat(dir, &["system", "repair", "git"]),
        "gat system repair git",
    );
    let gitignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
    assert!(gitignore.contains("# >>> gat >>>"));
    assert!(gitignore.contains("asset.bin"));
    assert!(gitignore.contains("# user-managed"));
}

#[test]
fn system_clean_git_removes_only_the_legacy_block_even_without_a_root_block() {
    let tmp = init_repo();
    let dir = tmp.path();
    let exclude = dir.join(".git/info/exclude");
    let legacy = "# >>> gat >>>\r\n/old.bin\r\n# <<< gat <<<\r\n";
    std::fs::write(&exclude, format!("before\r\n{legacy}after")).unwrap();

    let inspected = || {
        let output = gat(dir, &["system", "inspect", "git"]);
        assert_ok(&output, "gat system inspect git");
        stdout(&output).contains("legacy block")
    };
    assert!(inspected());
    let clean = || {
        let output = gat(dir, &["system", "clean", "git"]);
        assert_ok(&output, "gat system clean git");
        stdout(&output).contains("info/exclude")
    };
    assert!(clean());
    assert_eq!(std::fs::read(&exclude).unwrap(), b"before\r\nafter");
    assert!(!inspected());
    assert!(!clean());
    assert_eq!(std::fs::read(&exclude).unwrap(), b"before\r\nafter");

    std::fs::write(&exclude, format!("\r\n{legacy}")).unwrap();
    assert!(clean());
    assert_eq!(std::fs::read(&exclude).unwrap(), b"\r\n");

    std::fs::write(&exclude, legacy).unwrap();
    assert!(clean());
    assert!(!exclude.exists());
    assert!(!inspected());

    // Git accepts patterns that are not UTF-8, so inspection must too.
    std::fs::write(&exclude, [b"\xff\n", legacy.as_bytes()].concat()).unwrap();
    assert!(inspected());
}

/// With `git.manage_gitignore` off, the Git domain reports that it has
/// nothing to judge, and neither repairs nor removes the block left behind.
#[test]
fn system_git_leaves_an_unmanaged_gitignore_alone() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");
    assert_ok(
        &gat(dir, &["config", "git.manage_gitignore", "false"]),
        "gat config",
    );
    let stale = "# >>> gat >>>\n/gone.bin\n# <<< gat <<<\n";
    std::fs::write(dir.join(".gitignore"), stale).unwrap();

    for action in ["inspect", "repair", "clean"] {
        let output = gat(dir, &["system", action, "git"]);
        assert_ok(&output, action);
        assert!(stdout(&output).contains("unmanaged"), "{action}");
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            stale,
            "{action}"
        );
    }
}

/// A cache metadata database file that opens as `SQLite` but fails its
/// `PRAGMA integrity_check` (as opposed to being unopenable garbage
/// bytes, covered by `system_repair_cache_rebuilds_a_corrupt_metadata_database`
/// above) must be reported without leaking raw `SQLite` vocabulary.
#[test]
fn system_inspect_cache_integrity_check_failure_leaks_no_low_level_vocabulary() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");

    let cache_db = dir.join(".gat/objects/cache.sqlite3");
    std::fs::create_dir_all(cache_db.parent().unwrap()).unwrap();
    corrupt_sqlite_page_data(&cache_db);

    let inspect = gat(dir, &["system", "inspect", "cache"]);
    assert_ok(&inspect, "gat system inspect cache");
    assert!(
        stdout(&inspect).contains("System state: attention required"),
        "{}",
        stdout(&inspect)
    );
    assert_no_low_level_error_leak(&inspect, &[]);
}

/// A state database file that opens as `SQLite` but fails its integrity
/// check must be reported without leaking raw `SQLite` vocabulary.
#[test]
fn system_inspect_state_integrity_check_failure_leaks_no_low_level_vocabulary() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");

    let state_db = dir.join(".gat/state/state.sqlite3");
    corrupt_sqlite_page_data(&state_db);

    let inspect = gat(dir, &["system", "inspect", "state"]);
    assert_ok(&inspect, "gat system inspect state");
    assert!(
        stdout(&inspect).contains("System state: attention required"),
        "{}",
        stdout(&inspect)
    );
    assert_no_low_level_error_leak(&inspect, &[]);
}

/// Overwrites the tail of a valid `SQLite` file with garbage, leaving the
/// header intact so the database *opens* successfully but fails its
/// `PRAGMA integrity_check` -- distinct from the "garbage bytes,
/// unopenable" case exercised elsewhere in this file.
fn corrupt_sqlite_page_data(path: &std::path::Path) {
    use std::io::{Seek, SeekFrom, Write};
    // Create a minimal, genuinely valid SQLite file at this path first, so
    // opening it engages SQLite rather than the "unopenable garbage"
    // branch already covered by the tests above.
    {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute("CREATE TABLE t (x INTEGER)", []).unwrap();
        conn.execute("INSERT INTO t (x) VALUES (1)", []).unwrap();
    }
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let len = file.metadata().unwrap().len();
    // SQLite's header occupies the first 100 bytes; corrupt everything
    // past it so the file is still recognized as SQLite but its actual
    // page data is garbage.
    let corrupt_from = 100.min(len);
    file.seek(SeekFrom::Start(corrupt_from)).unwrap();
    let garbage = vec![
        0xFFu8;
        usize::try_from(len - corrupt_from)
            .expect("corruption range must fit in usize")
    ];
    file.write_all(&garbage).unwrap();
}

/// A `gat.lock` that Gat cannot parse (see
/// `error_leak_adversarial::corrupt_lock_file_failure_leaks_no_low_level_vocabulary`)
/// also makes `gat system inspect git`'s validation step take
/// its error path (it depends on resolving Gat's lock state to compute
/// the expected managed block); it must report this without
/// leaking parser-internal vocabulary.
#[test]
fn system_inspect_git_validation_failure_leaks_no_low_level_vocabulary() {
    let tmp = init_repo();
    let dir = tmp.path();
    let sentinel = "SENTINEL_GIT_INSPECT_LOCK_3fa08e21";
    std::fs::write(
        dir.join("gat.lock"),
        format!("{sentinel}\nnot a real lock file\n"),
    )
    .unwrap();
    crate::common::commit_all(dir, "corrupt lock");

    let inspect = gat(dir, &["system", "inspect", "git"]);
    assert_ok(&inspect, "gat system inspect git");
    assert!(
        stdout(&inspect).contains("System state: attention required"),
        "{}",
        stdout(&inspect)
    );
    assert_no_low_level_error_leak(&inspect, &[sentinel]);
}
