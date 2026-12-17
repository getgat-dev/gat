//! Corrupt cache entries: a cached object's bytes do not match its
//! content-addressed hash, and `gat` must detect and report the
//! corruption rather than materializing bad content into the worktree.

use crate::common::{
    assert_no_low_level_error_leak, assert_ok, commit_all, corrupt_only_cached_object, gat,
    init_repo, stderr,
};

#[test]
fn sync_reports_error_when_cached_object_content_is_corrupted() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("big.bin"), b"original content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");

    corrupt_only_cached_object(dir);

    // Force a re-materialization to surface the corruption.
    std::fs::remove_file(dir.join("big.bin")).unwrap();
    let out = gat(dir, &["sync", "--repair"]);
    // Cached object content is verified against its content-addressed oid
    // before materialization; corruption introduced directly in the cache
    // (bypassing gat entirely, as done above) is detected. `--repair`
    // attempts to re-fetch the corrupted object, which fails here because
    // no remote is configured, so the overall sync reports an error and
    // the corrupted content is never materialized into the worktree.
    assert!(
        !out.status.success(),
        "sync --repair should fail: no remote is configured to repair the corrupted object"
    );
    assert!(
        stderr(&out).contains("corrupted"),
        "expected the corrupted object to be reported on stderr, got: {}",
        stderr(&out)
    );
    assert!(
        !dir.join("big.bin").exists(),
        "corrupted cache content must not be materialized into the worktree"
    );
    // The per-object repair failure must not leak low-level vocabulary.
    assert_no_low_level_error_leak(&out, &[]);

    // Adding a remote does not select it. Only an explicit override attempts
    // the repair, and its failure names that remote without exposing the URL.
    let remote = tempfile::tempdir().unwrap();
    let url = test_support::file_remote_url(remote.path());
    assert_ok(&gat(dir, &["remote", "add", "archive", &url]), "remote add");
    let unselected = gat(dir, &["sync", "--repair"]);
    assert_eq!(unselected.status.code(), Some(1));
    let text = stderr(&unselected);
    assert!(text.contains("no remote selected for this path"), "{text}");
    assert!(text.contains("gat remote list"), "{text}");
    assert!(text.contains("gat fetch --remote <name>"), "{text}");
    assert!(!text.contains("Check the remote"), "{text}");
    let selected = gat(dir, &["sync", "--repair", "--remote", "archive"]);
    assert_eq!(selected.status.code(), Some(1));
    let text = stderr(&selected);
    assert!(
        text.contains("object missing from remote `archive`"),
        "{text}"
    );
    assert!(!text.contains(&url));
    assert!(!dir.join("big.bin").exists());
}
