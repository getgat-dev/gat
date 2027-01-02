//! Commands that change nothing create and write nothing below `.gat`. They
//! work in a read-only repository, and never finish a pending mount change.

use crate::common::{
    self, HOME_ENV_VAR, add_default_file_remote, assert_ok, commit_all, gat_with_env, init_repo,
    stderr, stdout,
};
use std::collections::BTreeMap;
use std::path::Path;
use test_support::TestRepo;

const COMMANDS: [&[&str]; 9] = [
    &["status"],
    &["status", "--remote"],
    &["diff"],
    &["diff", "HEAD", "HEAD"],
    &["ls-files", "--format", "raw"],
    &["ls-files", "--format", "raw", "--path", "data"],
    &["sync", "--dry-run"],
    &["sync", "--dry-run", "--rematerialize"],
    &["gc", "--dry-run"],
];

/// Every path below `.gat` with the bytes and modification time of its file.
fn local_files(root: &Path) -> BTreeMap<String, Option<(Vec<u8>, std::time::SystemTime)>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.join(".gat")];
    while let Some(path) = pending.pop() {
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            let children = std::fs::read_dir(&path).unwrap();
            pending.extend(children.map(|child| child.unwrap().path()));
        }
        let file = metadata.is_file().then(|| {
            let bytes = std::fs::read(&path).unwrap();
            (bytes, metadata.modified().unwrap())
        });
        found.insert(path.display().to_string(), file);
    }
    found
}

/// Two tracked files in one commit, both in the cache, on a remote and in the
/// working tree.
fn tracked_repository(remote: &Path) -> TestRepo {
    let repo = init_repo();
    let dir = repo.path();
    std::fs::create_dir(dir.join("data")).unwrap();
    std::fs::write(dir.join("data/a.bin"), b"a").unwrap();
    std::fs::write(dir.join("b.bin"), b"b").unwrap();
    add_default_file_remote(dir, remote);
    for args in [&["add", "data/a.bin", "b.bin"][..], &["sync"], &["push"]] {
        assert_ok(&common::gat(dir, args), "fixture");
    }
    commit_all(dir, "tracked files");
    repo
}

/// Rewrite `gat.lock` as a checkout does, leaving the mirror stale.
fn drop_one_entry(dir: &Path) {
    let lock = dir.join("gat.lock");
    let kept: String = std::fs::read_to_string(&lock)
        .unwrap()
        .split_inclusive('\n')
        .filter(|line| !line.ends_with("\tb.bin\n"))
        .collect();
    std::fs::write(lock, kept).unwrap();
}

fn run_all(dir: &Path, listed: &[&str]) {
    let home = tempfile::tempdir().unwrap();
    for args in COMMANDS {
        let before = local_files(dir);
        let output = gat_with_env(dir, args, &[(HOME_ENV_VAR, home.path().to_str())]);
        assert_ok(&output, &format!("{args:?}"));
        assert_eq!(local_files(dir), before, "{args:?} changed `.gat`");
        if args[0] == "ls-files" {
            let scoped = args.contains(&"--path");
            let output = stdout(&output);
            let paths = output.lines().map(|row| row.split_once('\t').unwrap().1);
            let expected = listed
                .iter()
                .copied()
                .filter(|path| !scoped || path.starts_with("data/"));
            assert!(paths.eq(expected), "{args:?}: {output}");
        }
    }
    assert!(!home.path().join(".gat").exists());
}

#[test]
fn read_only_commands_leave_local_files_untouched() {
    let remote = tempfile::tempdir().unwrap();
    let repo = tracked_repository(remote.path());
    let dir = repo.path();
    let database = dir.join(".gat/state/state.sqlite3");
    run_all(dir, &["b.bin", "data/a.bin"]);

    // Another process holds committed rows in the WAL.
    let writer = rusqlite::Connection::open(&database).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             UPDATE reconciliation_meta SET validation_required = 1;",
        )
        .unwrap();
    let wal = dir.join(".gat/state/state.sqlite3-wal");
    assert!(std::fs::metadata(wal).unwrap().len() > 0);
    run_all(dir, &["b.bin", "data/a.bin"]);
    drop(writer);

    drop_one_entry(dir);
    run_all(dir, &["data/a.bin"]);

    // A mirror that cannot be read costs only a read of the lock.
    std::fs::write(&database, b"not a database").unwrap();
    for args in &COMMANDS[..6] {
        let before = local_files(dir);
        assert_ok(&common::gat(dir, args), &format!("{args:?}"));
        assert_eq!(local_files(dir), before, "{args:?} changed `.gat`");
    }

    std::fs::remove_dir_all(dir.join(".gat/state")).unwrap();
    run_all(dir, &["data/a.bin"]);

    std::fs::remove_dir_all(dir.join(".gat")).unwrap();
    run_all(dir, &["data/a.bin"]);
    assert!(!dir.join(".gat").exists());
}

#[test]
fn read_only_commands_report_an_unfinished_mount_change() {
    let remote = tempfile::tempdir().unwrap();
    let repo = tracked_repository(remote.path());
    let dir = repo.path();
    let source = init_repo();
    std::fs::write(source.path().join("model.bin"), b"model").unwrap();
    assert_ok(&common::gat(source.path(), &["add", "model.bin"]), "source");
    commit_all(source.path(), "source");
    {
        let _fault = gat_core::fault::armed("mount.journaled");
        gat_command::mount(
            &test_support::repository(dir),
            gat_command::MountRequest::Add(gat_command::MountAddRequest {
                name: "vendor".into(),
                location: gat_core::git_location::GitLocationSpec::from_string(
                    source.path().display().to_string(),
                ),
                target: Some(gat_core::lexical_path::GatPath::parse_canonical("vendor").unwrap()),
                path: gat_core::lexical_path::GatSubpath::Root,
                revision: None,
                remote: None,
                no_setup: true,
                include: Vec::new(),
                exclude: Vec::new(),
                scope: gat_core::config::ConfigScope::Project,
            }),
            &gat_core::progress::NoopProgress,
        )
        .unwrap_err();
    }
    let before = local_files(dir);
    for args in COMMANDS {
        let output = common::gat(dir, args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let message = stderr(&output);
        assert!(message.contains("mount change is unfinished"), "{message}");
        assert!(message.contains("gat mount list"), "{message}");
        assert!(output.stdout.is_empty(), "{args:?} reported a mixed state");
        assert_eq!(local_files(dir), before, "{args:?} changed `.gat`");
    }

    assert_ok(&common::gat(dir, &["mount", "list"]), "the named command");
    let listed = common::gat(dir, &["ls-files"]);
    assert_ok(&listed, "after recovery");
    assert!(stdout(&listed).contains("vendor/model.bin"));
}

#[cfg(unix)]
#[test]
fn read_only_commands_work_in_a_read_only_repository() {
    use std::os::unix::fs::PermissionsExt as _;

    fn set_directories(directory: &Path, mode: u32) {
        // Readable and searchable in either mode, so the order is free.
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode)).unwrap();
        for child in std::fs::read_dir(directory).unwrap() {
            let child = child.unwrap();
            if child.file_type().unwrap().is_dir() {
                set_directories(&child.path(), mode);
            }
        }
    }

    if !test_support_git::permission_denial_is_enforced() {
        return;
    }
    let remote = tempfile::tempdir().unwrap();
    let repo = tracked_repository(remote.path());
    let dir = repo.path();
    for mirror in ["current", "stale", "absent"] {
        let listed = match mirror {
            "current" => &["b.bin", "data/a.bin"][..],
            "stale" => {
                drop_one_entry(dir);
                &["data/a.bin"][..]
            }
            _ => {
                std::fs::remove_dir_all(dir.join(".gat/state")).unwrap();
                &["data/a.bin"][..]
            }
        };
        set_directories(dir, 0o555);
        let result = std::panic::catch_unwind(|| run_all(dir, listed));
        // Restore access first, so that the fixture can be removed.
        set_directories(dir, 0o755);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}
