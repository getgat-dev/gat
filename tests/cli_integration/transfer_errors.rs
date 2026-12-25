//! CLI-level characterization of typed `push`/`fetch`/`repair`
//! remote-transfer failures. These tests require a
//! clean, single, nonzero-exit failure with no panic and, critically, no raw
//! `opendal`/backend-internal wording or object-storage key reaching stderr.
//! That is the user-visible guarantee of the command/engine transfer errors
//! and root diagnostic mapping, independent of the lower-layer technical
//! source retained internally.

#[cfg(unix)]
use crate::common::git;
use crate::common::{
    add_default_file_remote, assert_no_low_level_error_leak, assert_no_secret_leak, assert_ok,
    commit_all, gat, init_repo, stderr,
};
use test_support::file_remote_url;

/// A remote root nested underneath what is, on disk, actually a *file*
/// (not a directory) can never be reached: the parent path segment itself
/// isn't a directory, so no amount of retrying makes it valid. This is
/// the "unreachable file remote" scenario, characterized here at `remote
/// add` time, whose validation rejects this eagerly, before any
/// push/fetch is ever attempted.
#[test]
fn adding_an_unreachable_file_remote_fails_cleanly() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_parent = tempfile::tempdir().unwrap();
    let blocking_file = remote_parent.path().join("not_a_directory");
    std::fs::write(&blocking_file, b"i am a file, not a directory").unwrap();
    let unreachable_root = blocking_file.join("remote_root");

    let out = gat(
        dir,
        &[
            "remote",
            "add",
            "origin",
            &file_remote_url(&unreachable_root),
        ],
    );
    assert!(
        !out.status.success(),
        "adding an unreachable file remote must fail"
    );
    assert!(
        !stderr(&out).is_empty(),
        "expected an error message on stderr"
    );
    assert_no_low_level_error_leak(&out, &[]);
}

/// A remote that was configured and reachable, then had its entire
/// backing directory removed before the transfer runs, characterizes an
/// "unavailable remote": distinct from "unreachable" (which was never
/// valid to begin with) in that the remote genuinely stopped being usable
/// between configuration and use.
#[test]
fn push_to_since_removed_remote_directory_fails_cleanly() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");

    // The remote becomes unavailable after configuration, before the
    // transfer that needs it: its directory is removed and replaced with
    // a plain file at the exact same path, so even a backend that
    // auto-vivifies missing directories on write cannot silently recover
    // -- that path segment can never become a directory again.
    std::fs::remove_dir_all(remote_dir.path()).unwrap();
    std::fs::write(remote_dir.path(), b"the remote is gone").unwrap();

    let out = gat(dir, &["push"]);
    assert!(
        !out.status.success(),
        "push to a since-removed remote directory must fail"
    );
    assert!(
        !stderr(&out).is_empty(),
        "expected an error message on stderr"
    );
    assert_no_low_level_error_leak(&out, &[]);
}

/// A remote directory that exists but denies write access characterizes
/// "remote permission failure where testable" -- skipped where Unix
/// permission bits are not enforced (for example, when running as root).
#[test]
#[cfg(unix)]
fn push_to_permission_denied_remote_fails_cleanly() {
    use std::os::unix::fs::PermissionsExt;

    if !test_support_git::permission_denial_is_enforced() {
        eprintln!("skipping: Unix permission bits are not enforced in this environment");
        return;
    }

    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");

    // Deny write (and traversal-for-write) access to the remote root.
    std::fs::set_permissions(remote_dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();

    let out = gat(dir, &["push"]);

    // Restore permissions unconditionally so the tempdir can still be
    // cleaned up by its `Drop` impl regardless of the assertions below.
    std::fs::set_permissions(remote_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        !out.status.success(),
        "push to a permission-denied remote must fail"
    );
    assert!(
        !stderr(&out).is_empty(),
        "expected an error message on stderr"
    );
    assert_no_low_level_error_leak(&out, &[]);
}

/// An object the lockfile references but that is not
/// present in the local cache is the "missing local object" scenario --
/// exercised here on `push`, where it is a semantic, expected condition
/// (the object simply hasn't been fetched into this working copy's cache
/// yet). The command returns an incomplete publication report and exits
/// nonzero, without adding a second fatal diagnostic.
#[test]
fn push_of_missing_local_object_is_reported_cleanly_not_as_a_backend_failure() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");

    // Neither the cache nor the worktree can supply the requested object.
    std::fs::remove_file(dir.join("big.bin")).unwrap();
    std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();
    std::fs::create_dir_all(dir.join(".gat/objects")).unwrap();

    let out = gat(dir, &["push"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.starts_with("! Push incomplete: remote `origin` · 1 object missing from cache"),
        "{err}"
    );
    assert!(!err.contains("error:"));
    assert!(err.contains("`gat system repair cache`"));
    assert!(!err.contains("`gat add <path>`"));
    assert!(err.contains("`gat fetch --remote <name>`"));
    assert!(
        err.contains("big.bin") && err.contains("uncached"),
        "expected the skipped item's path named on stderr: {err}"
    );
    assert_no_low_level_error_leak(&out, &[]);
}

#[test]
fn pull_reports_completed_local_recovery_when_another_object_is_unavailable() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote = tempfile::tempdir().unwrap();
    add_default_file_remote(dir, remote.path());
    std::fs::write(dir.join("a.bin"), b"local").unwrap();
    std::fs::write(dir.join("b.bin"), b"absent").unwrap();
    assert_ok(&gat(dir, &["add", "*.bin"]), "gat add");
    std::fs::remove_file(dir.join("b.bin")).unwrap();
    std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();

    let out = gat(dir, &["pull"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("Recovered 1 object locally before the operation stopped."),
        "{err}"
    );
    assert!(!err.contains("Fetched "), "{err}");
    assert_no_low_level_error_leak(&out, &[]);
}

/// A local cache directory that cannot be written to characterizes
/// "failed local cache write": `fetch` must report this as a clean,
/// local-filesystem failure -- distinct from any remote-side failure --
/// rather than a raw `std::io::Error`/panic. Skipped where permission bits
/// are not enforced, like the permission-denied-remote scenario.
#[test]
#[cfg(unix)]
fn fetch_with_unwritable_local_cache_fails_cleanly() {
    use std::os::unix::fs::PermissionsExt;

    if !test_support_git::permission_denial_is_enforced() {
        eprintln!("skipping: Unix permission bits are not enforced in this environment");
        return;
    }

    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");
    assert_ok(&gat(dir, &["push"]), "gat push");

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
    assert_ok(&gat(clone_dir, &["init"]), "gat init in clone");
    // `origin` was already committed to the tracked `gat.yaml` project
    // config before the clone, so it's inherited here -- re-adding it
    // would be rejected as a duplicate remote.

    let objects_dir = clone_dir.join(".gat/objects");
    std::fs::create_dir_all(&objects_dir).unwrap();
    std::fs::set_permissions(&objects_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let out = gat(clone_dir, &["fetch"]);

    // Restore permissions unconditionally so cleanup can proceed.
    std::fs::set_permissions(&objects_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        !out.status.success(),
        "fetch with an unwritable local cache directory must fail"
    );
    assert!(
        !stderr(&out).is_empty(),
        "expected an error message on stderr"
    );
    assert_no_low_level_error_leak(&out, &[]);
}

/// A remote URL with an embedded secret (here, a query-string token) must
/// never have that secret echoed back, even when `remote add` rejects the
/// URL. The unsupported `ftp://` scheme fails validation before any
/// network I/O is attempted.
#[test]
fn remote_add_with_embedded_secret_never_leaks_it_on_failure() {
    let tmp = init_repo();
    let dir = tmp.path();

    let secret = "s3kr1t-p4ssw0rd";
    let url = format!("ftp://host/path?token={secret}");

    let out = gat(dir, &["remote", "add", "origin", &url]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("Unsupported remote scheme"), "{err}");
    assert!(err.contains("token=REDACTED"), "{err}");
    assert_no_secret_leak(&out, &[secret]);
}

/// `push`/`fetch`'s successful path (via the file backend) never mentions
/// backend internals either.
#[test]
fn successful_push_and_fetch_never_mention_backend_internals_on_stderr() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");

    let push_out = gat(dir, &["push"]);
    assert_ok(&push_out, "gat push");
    assert_no_low_level_error_leak(&push_out, &[]);

    std::fs::remove_dir_all(dir.join(".gat/objects")).unwrap();
    let fetch_out = gat(dir, &["fetch"]);
    assert_ok(&fetch_out, "gat fetch");
    assert_no_low_level_error_leak(&fetch_out, &[]);
}

#[test]
fn invalid_network_settings_fail_before_any_repository_work() {
    use crate::common::gat_with_env;
    let tmp = init_repo();
    let env = [(
        "GAT_NETWORK_READINESS_TIMEOUT_SECONDS",
        Some("SYNTHETIC-SECRET"),
    )];
    for args in [&["status"][..], &["config", "cache.location"][..]] {
        let out = gat_with_env(tmp.path(), args, &env);
        assert!(!out.status.success());
        let err = stderr(&out);
        assert!(
            err.contains("GAT_NETWORK_READINESS_TIMEOUT_SECONDS"),
            "{err}"
        );
        assert_no_secret_leak(&out, &["SYNTHETIC-SECRET"]);
        assert_no_low_level_error_leak(&out, &[]);
    }
    assert_ok(
        &gat_with_env(tmp.path(), &["--help"], &env),
        "help bypasses environment validation",
    );
}

/// Unrecognized `GAT_*` variables are not settings and are ignored.
#[test]
fn unrecognized_gat_environment_variables_are_ignored() {
    use crate::common::gat_with_env;
    let tmp = init_repo();
    assert_ok(
        &gat_with_env(
            tmp.path(),
            &["status"],
            &[("GAT_CONNECT_TIMEOUT", Some("invalid"))],
        ),
        "unrecognized variable ignored",
    );
}
