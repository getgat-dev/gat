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
    add_default_file_remote, assert_failure_code, assert_no_low_level_error_leak,
    assert_no_secret_leak, assert_ok, assert_stderr_contains, commit_all, gat, init_repo, stderr,
};

/// A regular file at the remote root, or above it, can never become a
/// directory, so no amount of retrying makes the remote valid. Configuring it
/// touches no storage, so the first transfer reports it.
#[test]
fn pushing_to_a_file_remote_blocked_by_a_regular_file_fails_cleanly() {
    for root in ["blocker", "blocker/remote_root"] {
        let tmp = init_repo();
        let dir = tmp.path();
        let storage = tempfile::tempdir().unwrap();
        std::fs::write(storage.path().join("blocker"), b"not a directory").unwrap();

        add_default_file_remote(dir, &storage.path().join(root));
        std::fs::write(dir.join("big.bin"), b"payload").unwrap();
        assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");

        let out = gat(dir, &["push"]);
        assert_failure_code(dir, &["push"], &out, 1);
        assert_stderr_contains(dir, &["push"], &out, "Could not open remote `origin`");
        assert_no_low_level_error_leak(&out, &[]);
    }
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

    assert_failure_code(dir, &["push"], &out, 1);
    assert_stderr_contains(
        dir,
        &["push"],
        &out,
        "Could not publish the file upload to remote `origin`: `big.bin`",
    );
    assert_stderr_contains(dir, &["push"], &out, "Permission denied.");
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

    // Let fetch take a shared lease so it reaches the failed object write.
    let cache = crate::common::layout(clone_dir).resolve_cache_root(None);
    drop(cache.lease().unwrap());
    let objects_dir = clone_dir.join(".gat/objects");
    std::fs::set_permissions(&objects_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let out = gat(clone_dir, &["fetch"]);

    // Restore permissions unconditionally so cleanup can proceed.
    std::fs::set_permissions(&objects_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_failure_code(clone_dir, &["fetch"], &out, 1);
    assert_stderr_contains(
        clone_dir,
        &["fetch"],
        &out,
        "Could not store the downloaded object: `big.bin`",
    );
    assert_stderr_contains(clone_dir, &["fetch"], &out, "Permission denied.");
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
