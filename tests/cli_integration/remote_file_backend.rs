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
        err.contains("Could not read the object from remote `origin`") && err.contains("big.bin"),
        "expected the missing object named on stderr: {err}"
    );
    assert_no_low_level_error_leak(&out, &[]);
}
