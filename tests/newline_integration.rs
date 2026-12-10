//! End-to-end newline (LF/CRLF) regression coverage: proves
//! the repo-wide newline policy actually holds across the real, whole-
//! command boundaries that matter -- not just each parser in isolation.
//!
//! These tests spawn the real `git`/`gat` binaries against real
//! repositories, the same way
//! `cli_integration.rs`/`sync_hooks_integration.rs` do. Unlike those
//! files, several tests here *intentionally* opt into `core.autocrlf`
//! conversion (`git config core.autocrlf true` in the repo under test) to
//! actually exercise CRLF content on disk -- `tests/common`'s isolation
//! from the ambient/global git config only means ordinary tests don't
//! inherit a stray global setting; it does not prevent a test from opting
//! a specific repo into CRLF behavior on purpose.

#[path = "common/mod.rs"]
mod common;
use common::{add_default_file_remote, assert_ok, commit_all, gat, git, init_repo};

fn read(dir: &std::path::Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap()
}

/// Clones `dir` with `core.autocrlf true` set before the only checkout, so
/// Git converts `gat.lock`'s LF line endings to CRLF on disk exactly as a
/// Windows checkout with that common global default would. (Setting it after
/// an ordinary checkout is a no-op: Git only converts files it writes.)
fn autocrlf_clone(dir: &std::path::Path) -> tempfile::TempDir {
    let clone = tempfile::tempdir().unwrap();
    let clone_dir = clone.path();
    assert_ok(
        &git(
            dir,
            &[
                "clone",
                "-q",
                "--no-checkout",
                dir.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
        ),
        "git clone --no-checkout",
    );
    assert_ok(
        &git(clone_dir, &["config", "core.autocrlf", "true"]),
        "git config core.autocrlf true",
    );
    assert_ok(
        &git(clone_dir, &["checkout", "-q", "main"]),
        "git checkout main",
    );
    let lock_text = read(clone_dir, "gat.lock");
    assert!(
        lock_text.contains("\r\n"),
        "fixture must actually produce a CRLF gat.lock, got {lock_text:?}"
    );
    clone
}

fn allow_committed_crlf(dir: &std::path::Path) {
    // These fixtures intentionally model historical, noncanonical Git blobs.
    let mut attributes = read(dir, ".git/info/attributes");
    attributes.push_str("/gat.lock -text\n");
    std::fs::write(dir.join(".git/info/attributes"), attributes).unwrap();
}

/// Before `gat init` installs local LF attributes, a clone checked out
/// with `core.autocrlf true` converts lock text to CRLF. A fresh clone
/// onto a CRLF-converting checkout is a realistic way a working tree ends up
/// with a CRLF `gat.lock` even though gat always *writes* canonical LF.
/// `gat status`/`gat add` must still work against that CRLF file exactly
/// as they would against the canonical LF one.
#[test]
fn add_and_status_tolerate_a_crlf_gat_lock_from_an_autocrlf_checkout() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("a.bin"), b"a").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin"]), "gat add a.bin");
    commit_all(dir, "add a.bin");

    let clone = autocrlf_clone(dir);
    let clone_dir = clone.path();

    assert_ok(&gat(clone_dir, &["init"]), "gat init in clone");

    // `gat status`/`gat add` must succeed against the CRLF `gat.lock`
    // exactly as they would against the canonical LF one.
    assert_ok(&gat(clone_dir, &["status"]), "gat status on CRLF lock");
    std::fs::write(clone_dir.join("b.bin"), b"b").unwrap();
    assert_ok(&gat(clone_dir, &["add", "b.bin"]), "gat add b.bin in clone");

    // gat always re-serializes gat.lock in canonical LF, regardless of
    // what line endings the file it read had.
    let rewritten = read(clone_dir, "gat.lock");
    assert!(
        !rewritten.contains('\r'),
        "gat must always rewrite gat.lock in canonical LF, got {rewritten:?}"
    );
    assert!(rewritten.contains("a.bin"));
    assert!(rewritten.contains("b.bin"));
}

/// `gat sync` must materialize the correct working-tree content from a
/// committed lock/config that a `core.autocrlf=true` checkout delivered
/// as CRLF -- the shallow-clone/GC-relevant "clone consuming committed
/// CRLF metadata" scenario.
#[test]
fn sync_materializes_correctly_from_a_crlf_checkout_of_gat_lock() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();
    add_default_file_remote(dir, remote_dir.path());
    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add big.bin");
    commit_all(dir, "add big.bin");
    assert_ok(&gat(dir, &["push"]), "gat push");

    let clone = autocrlf_clone(dir);
    let clone_dir = clone.path();

    // The clone inherits `origin` from the committed project `gat.yaml`.
    assert_ok(&gat(clone_dir, &["init"]), "gat init in clone");
    assert_ok(&gat(clone_dir, &["fetch"]), "gat fetch");
    assert_ok(&gat(clone_dir, &["sync"]), "gat sync");

    assert_eq!(read(clone_dir, "big.bin"), "payload");
}

/// `gat mount add` against a source whose committed `gat.lock` is itself
/// CRLF (a committed CRLF blob on the source side) must
/// import the same rows as against an LF source, and this repo's own
/// `gat.lock` (which mount add writes into) must stay canonical LF.
#[test]
fn mount_add_tolerates_a_crlf_gat_lock_from_the_source_repository() {
    let source = init_repo();
    let source_dir = source.path();
    std::fs::write(source_dir.join("weights.bin"), b"weights").unwrap();
    assert_ok(&gat(source_dir, &["add", "weights.bin"]), "gat add");
    commit_all(source_dir, "add weights.bin");

    // Rewrite the source's own committed gat.lock blob to CRLF, so the
    // object `gat mount add` reads is itself CRLF, not merely
    // checkout-converted.
    allow_committed_crlf(source_dir);
    let crlf_lock = read(source_dir, "gat.lock").replace('\n', "\r\n");
    std::fs::write(source_dir.join("gat.lock"), &crlf_lock).unwrap();
    assert_ok(&git(source_dir, &["add", "gat.lock"]), "git add gat.lock");
    assert_ok(
        &git(source_dir, &["commit", "-q", "-m", "crlf lock"]),
        "git commit",
    );

    let dest = init_repo();
    let dest_dir = dest.path();
    assert_ok(
        &gat(
            dest_dir,
            &[
                "mount",
                "add",
                "vendor",
                source_dir.to_str().unwrap(),
                "vendor",
            ],
        ),
        "gat mount add",
    );

    let lock_text = read(dest_dir, "gat.lock");
    assert!(
        !lock_text.contains('\r'),
        "gat must always write gat.lock in canonical LF, got {lock_text:?}"
    );
    assert!(lock_text.contains("vendor/weights.bin"));
}

/// `gat diff rev1 rev2` merge-walks both revisions' persisted `gat.lock`
/// state ([`gat_io::LockSnapshot::with_shard_rows_pull`]
/// under the hood) to report changed rows. This must produce the same
/// result whether the compared commits' `gat.lock` blobs are canonical
/// LF or CRLF.
#[test]
fn diff_merge_walks_two_crlf_committed_lock_revisions_correctly() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("a.bin"), b"a").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin"]), "gat add a.bin");
    commit_all(dir, "base");
    allow_committed_crlf(dir);
    let crlf_base = read(dir, "gat.lock").replace('\n', "\r\n");
    std::fs::write(dir.join("gat.lock"), &crlf_base).unwrap();
    assert_ok(&git(dir, &["add", "gat.lock"]), "git add gat.lock");
    assert_ok(
        &git(dir, &["commit", "-q", "--amend", "-m", "base (crlf lock)"]),
        "git commit --amend",
    );

    std::fs::write(dir.join("b.bin"), b"b").unwrap();
    assert_ok(&gat(dir, &["add", "b.bin"]), "gat add b.bin");
    commit_all(dir, "add b.bin");
    let crlf_head = read(dir, "gat.lock").replace('\n', "\r\n");
    std::fs::write(dir.join("gat.lock"), &crlf_head).unwrap();
    assert_ok(&git(dir, &["add", "gat.lock"]), "git add gat.lock");
    assert_ok(
        &git(
            dir,
            &["commit", "-q", "--amend", "-m", "add b.bin (crlf lock)"],
        ),
        "git commit --amend",
    );

    let out = gat(dir, &["diff", "HEAD~1", "HEAD"]);
    assert_ok(&out, "gat diff HEAD~1 HEAD");
    let text = common::stdout(&out);
    assert!(text.contains("b.bin"), "diff output: {text}");
    assert!(!text.contains("a.bin"), "diff output: {text}");
}

/// The `gat.lock` merge driver must resolve a merge the same
/// way whether the two branches' `gat.lock` blobs use `LF` or `CRLF` --
/// Git hands the driver whatever bytes are in the repository (not
/// necessarily checkout-converted), so the driver's own parsing (via
/// `Lock::parse`) must tolerate both.
#[test]
fn merge_driver_resolves_a_crlf_committed_lock_cleanly() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("a.bin"), b"a").unwrap();
    std::fs::write(dir.join("d.bin"), b"d").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin", "d.bin"]), "gat add");
    commit_all(dir, "base");

    // Rewrite the just-committed gat.lock blob to CRLF and amend, so the
    // shared ancestor blob itself is CRLF (not merely checkout-converted).
    allow_committed_crlf(dir);
    let crlf_lock = read(dir, "gat.lock").replace('\n', "\r\n");
    std::fs::write(dir.join("gat.lock"), &crlf_lock).unwrap();
    assert_ok(&git(dir, &["add", "gat.lock"]), "git add gat.lock");
    assert_ok(
        &git(dir, &["commit", "-q", "--amend", "-m", "base (crlf lock)"]),
        "git commit --amend",
    );

    assert_ok(
        &git(dir, &["switch", "-c", "feature"]),
        "git switch -c feature",
    );
    std::fs::write(dir.join("b.bin"), b"b").unwrap();
    assert_ok(&gat(dir, &["add", "b.bin"]), "gat add b.bin on feature");
    commit_all(dir, "feature adds b.bin");

    assert_ok(&git(dir, &["switch", "main"]), "git switch main");
    std::fs::write(dir.join("c.bin"), b"c").unwrap();
    assert_ok(&gat(dir, &["add", "c.bin"]), "gat add c.bin on main");
    commit_all(dir, "main adds c.bin");

    let merge = git(dir, &["merge", "-q", "--no-edit", "feature"]);
    assert_ok(&merge, "git merge feature");

    let merged = read(dir, "gat.lock");
    assert!(
        !merged.contains('\r'),
        "merged gat.lock must be canonical LF"
    );
    for path in ["a.bin", "b.bin", "c.bin", "d.bin"] {
        assert!(
            merged.contains(path),
            "merged lock missing {path}: {merged}"
        );
    }
}
