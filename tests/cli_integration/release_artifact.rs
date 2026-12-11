//! Release artifact acceptance subset.
//!
//! Every test in this module is prefixed `release_artifact_` so the
//! release workflow can select exactly this subset (e.g. via
//! `cargo nextest run -E 'test(release_artifact_)'`) and run it against
//! the binary extracted from a candidate release archive, by setting
//! `GAT_TEST_BIN` rather than
//! relying on `CARGO_BIN_EXE_gat`. Ordinary `cargo test`/nextest runs
//! execute these same tests unmodified against Cargo's own compiled
//! binary, so there is exactly one implementation of this behavior, not
//! a second shell/PowerShell copy.
//!
//! This subset intentionally reuses the same helpers and the same
//! `file://` remote round-trip pattern as the rest of this crate,
//! rather than re-implementing setup: the goal is to prove the
//! packaged binary exhibits the same behavior already characterized
//! elsewhere, not to add a new scenario.

use crate::common::{
    add_default_file_remote, assert_ok, commit_all, count_files, gat, has_any_file,
    init_repo_spawned, stdout,
};

#[test]
fn release_artifact_version_flag_reports_package_version_and_exits_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let out = gat(tmp.path(), &["--version"]);
    assert_ok(&out, "gat --version");
    assert_eq!(
        stdout(&out),
        concat!("gat ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

#[test]
fn release_artifact_help_flag_exits_zero_and_lists_top_level_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let out = gat(tmp.path(), &["--help"]);
    assert_ok(&out, "gat --help");
    let text = stdout(&out);
    for cmd in [
        "init", "add", "rm", "status", "diff", "push", "fetch", "sync", "remote",
    ] {
        assert!(text.contains(cmd), "--help output missing `{cmd}`: {text}");
    }
}

#[test]
fn release_artifact_init_configure_remote_add_push_pull_round_trip() {
    // Real Git repo initialization, then `gat init` run through the
    // packaged binary under test itself ([`init_repo_spawned`]) -- not
    // the in-process `TestRepo::empty_gat_repo` fixture every other test
    // file uses -- so this round trip proves the packaged binary's own
    // `gat init` (not merely its later commands) actually works.
    let tmp = init_repo_spawned();
    let dir = tmp.path();

    // The packaged binary's `gat init` must have actually installed the
    // artifacts a real `gat init` produces: Git hooks (post-checkout/
    // post-merge/post-rewrite dispatcher lines) and the `gat.lock`
    // semantic merge driver (local config + `info/attributes`
    // selector). A broken packaged `gat init` that silently no-ops must
    // fail here, not be masked by falling through to in-process fixture
    // setup for the rest of this test.
    let hooks_dir = dir.join(".git").join("hooks");
    for hook in ["post-checkout", "post-merge", "post-rewrite"] {
        let contents = std::fs::read_to_string(hooks_dir.join(hook))
            .unwrap_or_else(|e| panic!("packaged `gat init` did not install the {hook} hook: {e}"));
        assert!(
            contents.contains(&format!("gat hook {hook}")),
            "installed {hook} hook is missing its gat dispatcher line: {contents}"
        );
    }
    let git_config = std::fs::read_to_string(dir.join(".git").join("config"))
        .expect("reading .git/config after packaged `gat init`");
    assert!(
        git_config.contains("gat-lock"),
        "packaged `gat init` did not register the gat.lock merge driver in .git/config: \
         {git_config}"
    );
    let attributes = std::fs::read_to_string(dir.join(".git").join("info").join("attributes"))
        .expect("reading .git/info/attributes after packaged `gat init`");
    assert!(
        attributes.contains("merge=gat-lock"),
        "packaged `gat init` did not select the gat-lock merge driver in \
         .git/info/attributes: {attributes}"
    );

    // `file://` remote configuration.
    let remote_dir = tempfile::tempdir().unwrap();
    add_default_file_remote(dir, remote_dir.path());

    // `add` + commit + `push`.
    std::fs::write(dir.join("tracked.bin"), b"hello world").unwrap();
    assert_ok(&gat(dir, &["add", "tracked.bin"]), "gat add");
    commit_all(dir, "add tracked.bin");
    assert_ok(&gat(dir, &["push"]), "gat push");

    // Removal of the local working-tree object.
    std::fs::remove_file(dir.join("tracked.bin")).unwrap();
    assert!(!dir.join("tracked.bin").exists());

    // `pull` restores the file with the expected content.
    assert_ok(&gat(dir, &["pull"]), "gat pull");
    let content = std::fs::read_to_string(dir.join("tracked.bin")).unwrap();
    assert_eq!(content, "hello world");
}

/// Release-artifact counterpart of
/// `environment::spawned_ordinary_commands_ignore_a_conflicting_global_config_elsewhere`:
/// the packaged binary honors a conflicting global configuration only when
/// a test explicitly points `HOME` at it, and an ordinary packaged
/// `gat init`/`gat add` resolves to the repo-local default cache.
#[test]
fn release_artifact_ordinary_commands_ignore_a_conflicting_global_config_elsewhere() {
    let conflicting_home = crate::common::ConflictingHome::new();
    let conflicting_cache = conflicting_home.cache_location();

    let honoring_repo = init_repo_spawned();
    std::fs::write(honoring_repo.path().join("big.bin"), b"payload").unwrap();
    assert_ok(
        &crate::common::gat_with_env(
            honoring_repo.path(),
            &["add", "big.bin"],
            &[conflicting_home.env()],
        ),
        "packaged gat add with an explicit conflicting home",
    );
    assert!(
        has_any_file(&conflicting_cache),
        "expected the packaged binary to honor the explicit conflicting home's global cache.location"
    );
    let conflicting_count_before = count_files(&conflicting_cache);

    let ordinary_repo = init_repo_spawned();
    std::fs::write(ordinary_repo.path().join("big.bin"), b"payload").unwrap();
    assert_ok(
        &gat(ordinary_repo.path(), &["add", "big.bin"]),
        "ordinary packaged gat add",
    );
    let default_cache = ordinary_repo.path().join(".gat").join("objects");
    assert!(
        has_any_file(&default_cache),
        "expected the ordinary packaged command to use the repo-local default cache: {}",
        default_cache.display()
    );
    assert_eq!(
        count_files(&conflicting_cache),
        conflicting_count_before,
        "ordinary packaged command must not have used the conflicting global cache.location"
    );
}
