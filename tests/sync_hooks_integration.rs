//! End-to-end integration tests driving the actual `gat` binary and a real
//! `git` binary together, covering the Git-hook wiring itself (installed
//! dispatcher scripts actually firing on real Git operations) -- the
//! reconciliation algorithm itself is unit-tested in `gat-engine`; what
//! these tests add is proof that `post-checkout`/
//! `post-merge`/`post-rewrite` really do call back into `gat sync`, and
//! that the documented gaps (`git reset --hard`, `git restore`) really do
//! require a manual `gat sync`.

#[path = "common/mod.rs"]
mod common;
use common::{assert_ok, commit_all, count_files, gat, gat_with_env, git, git_with_env, init_repo};

/// A repo with gat initialized (hooks installed) and one committed,
/// gat-tracked file on `main`.
fn setup() -> test_support::TestRepo {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("big.bin"), b"main content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "initial");
    tmp
}

#[test]
fn init_installs_hooks_that_are_executable() {
    let tmp = test_support_git::empty_git_repo();
    assert_ok(&gat(tmp.path(), &["init"]), "gat init");
    let hook = tmp.path().join(".git/hooks/post-checkout");
    assert!(hook.exists());
    let contents = std::fs::read_to_string(&hook).unwrap();
    assert!(contents.contains("gat hook post-checkout"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&hook).unwrap().permissions().mode();
        assert_ne!(mode & 0o100, 0, "the owner can execute the hook");
        assert_eq!(mode & 0o111, (mode & 0o444) >> 2);
    }
}

#[test]
fn branch_checkout_with_lock_change_materializes_new_content() {
    let tmp = setup();
    let dir = tmp.path();
    assert_ok(&git(dir, &["checkout", "-q", "-b", "feature"]), "branch");
    std::fs::write(dir.join("big.bin"), b"feature content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "feature");

    assert_ok(&git(dir, &["checkout", "-q", "main"]), "checkout main");
    assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"main content");

    assert_ok(
        &git(dir, &["checkout", "-q", "feature"]),
        "checkout feature",
    );
    assert_eq!(
        std::fs::read(dir.join("big.bin")).unwrap(),
        b"feature content"
    );
}

/// After `gat rm --cached` keeps a file on disk while dropping it from
/// `gat.lock`, a later Git hook (here, `post-rewrite` firing on `commit
/// --amend`) must not turn around and delete that file via `gat sync`
/// -- materialized state, not just `gat.lock`, has to forget the path
/// too.
#[test]
fn rm_cached_survives_a_later_hook_triggered_sync() {
    let tmp = setup();
    let dir = tmp.path();
    assert_ok(&gat(dir, &["rm", "--cached", "big.bin"]), "gat rm --cached");
    assert!(
        dir.join("big.bin").exists(),
        "rm --cached must keep the file on disk"
    );
    commit_all(dir, "untrack big.bin");

    // `commit --amend` fires `post-rewrite`, which calls back into `gat
    // sync`; that must not delete `big.bin` just because materialized
    // state still (incorrectly) remembered it as gat-owned.
    assert_ok(
        &git(dir, &["commit", "-q", "--amend", "--no-edit"]),
        "amend",
    );
    assert!(
        dir.join("big.bin").exists(),
        "a hook-triggered sync must not delete a file `rm --cached` kept on disk"
    );
}

#[test]
fn branch_checkout_without_lock_change_leaves_tracked_content_unchanged() {
    let tmp = setup();
    let dir = tmp.path();
    assert_ok(&git(dir, &["checkout", "-q", "-b", "docs-only"]), "branch");
    std::fs::write(dir.join("readme.txt"), b"unrelated").unwrap();
    commit_all(dir, "docs");

    let out = git(dir, &["checkout", "-q", "main"]);
    assert_ok(&out, "checkout main");
    assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"main content");
}

#[test]
fn detached_head_checkout_still_materializes_correctly() {
    let tmp = setup();
    let dir = tmp.path();
    std::fs::write(dir.join("big.bin"), b"v2").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "v2");
    let log = git(dir, &["rev-parse", "HEAD~1"]);
    let first_commit = String::from_utf8_lossy(&log.stdout).trim().to_string();

    assert_ok(
        &git(dir, &["checkout", "-q", &first_commit]),
        "detached checkout",
    );
    assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"main content");
}

#[test]
fn merge_materializes_the_merged_in_content() {
    let tmp = setup();
    let dir = tmp.path();
    assert_ok(&git(dir, &["checkout", "-q", "-b", "feature"]), "branch");
    std::fs::write(dir.join("big.bin"), b"merged content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "feature");
    assert_ok(&git(dir, &["checkout", "-q", "main"]), "back to main");

    assert_ok(
        &git(dir, &["merge", "-q", "--no-ff", "feature", "-m", "merge"]),
        "merge",
    );
    assert_eq!(
        std::fs::read(dir.join("big.bin")).unwrap(),
        b"merged content"
    );
}

#[test]
fn merge_conflict_skips_the_hook_but_manual_sync_still_works() {
    let tmp = setup();
    let dir = tmp.path();
    assert_ok(&git(dir, &["checkout", "-q", "-b", "feature"]), "branch");
    std::fs::write(dir.join("conflict.txt"), "feature\n").unwrap();
    commit_all(dir, "feature");
    assert_ok(&git(dir, &["checkout", "-q", "main"]), "back to main");
    std::fs::write(dir.join("conflict.txt"), "main\n").unwrap();
    commit_all(dir, "main-side");

    let out = git(dir, &["merge", "feature", "-m", "merge"]);
    assert!(!out.status.success(), "merge should conflict");

    // Resolve the conflict by hand, exactly like a user would.
    std::fs::write(dir.join("conflict.txt"), "resolved\n").unwrap();
    assert_ok(&git(dir, &["add", "-A"]), "git add resolve");
    assert_ok(&git(dir, &["commit", "-q", "--no-edit"]), "finish merge");

    // gat's own tracked file is untouched by the unrelated conflict; a
    // manual sync still reports success.
    assert_ok(&gat(dir, &["sync"]), "manual sync after conflict");
    assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"main content");
}

/// A rebase that actually rewrites commits fires Gat's hooks, which restore
/// a gat-managed file removed from the working tree beforehand (Git does
/// not track it, so only a hook-triggered sync can bring it back).
#[test]
fn rebase_hooks_reconcile_the_working_tree() {
    let tmp = setup();
    let dir = tmp.path();
    assert_ok(&git(dir, &["checkout", "-q", "-b", "feature"]), "branch");
    std::fs::write(dir.join("big.bin"), b"rebase content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "feature");
    assert_ok(&git(dir, &["checkout", "-q", "main"]), "back to main");
    std::fs::write(dir.join("readme.txt"), b"unrelated").unwrap();
    commit_all(dir, "main moves on");
    assert_ok(
        &git(dir, &["checkout", "-q", "feature"]),
        "checkout feature",
    );

    std::fs::remove_file(dir.join("big.bin")).unwrap();
    assert_ok(&git(dir, &["rebase", "-q", "main"]), "rebase");
    assert_eq!(
        std::fs::read(dir.join("big.bin")).unwrap(),
        b"rebase content"
    );
}

/// `commit --amend` fires only `post-rewrite` among Gat's hooks; its sync
/// restores a gat-managed file removed from the working tree beforehand.
#[test]
fn commit_amend_triggers_post_rewrite() {
    let tmp = setup();
    let dir = tmp.path();
    std::fs::remove_file(dir.join("big.bin")).unwrap();

    assert_ok(
        &git(dir, &["commit", "-q", "--amend", "--no-edit"]),
        "amend",
    );
    assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"main content");
}

/// Git pipes the rewritten commits to `post-rewrite`, where the user's own
/// code below Gat's block may need them.
#[test]
fn gat_leaves_the_rewritten_commits_to_the_users_hook() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    let hook = dir.join(".git/hooks/post-rewrite");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ncat > rewritten\n").unwrap();
    assert_ok(&gat(dir, &["init"]), "gat init");
    commit_all(dir, "initial");

    assert_ok(
        &git(dir, &["commit", "-q", "--amend", "-m", "amended"]),
        "amend",
    );

    let rewritten = std::fs::read_to_string(dir.join("rewritten")).unwrap();
    assert_eq!(rewritten.split_whitespace().count(), 2, "{rewritten:?}");
}

#[test]
fn reset_hard_is_not_covered_by_hooks_but_manual_sync_recovers() {
    let tmp = setup();
    let dir = tmp.path();
    assert_ok(&git(dir, &["checkout", "-q", "-b", "feature"]), "branch");
    std::fs::write(dir.join("big.bin"), b"feature content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "feature");

    assert_ok(
        &git(dir, &["reset", "-q", "--hard", "HEAD~1"]),
        "reset --hard",
    );
    // Documented gap: no post-reset hook exists, so the file is stale here.
    assert_eq!(
        std::fs::read(dir.join("big.bin")).unwrap(),
        b"feature content"
    );

    assert_ok(&gat(dir, &["sync"]), "manual sync after reset --hard");
    assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"main content");
}

/// Observational/unrelated commands (`status`, `ls-files`, `remote list`,
/// `gc --dry-run`) must never write to `.gitignore`: only commands that can
/// change `gat.lock` (`add`/`rm`/`mv`), reconcile the working tree against
/// it (`sync`/`pull`), or a hook-triggered sync should touch it.
#[test]
fn observational_commands_never_touch_gitignore() {
    let tmp = setup();
    let dir = tmp.path();
    let gitignore_path = dir.join(".gitignore");
    let before = std::fs::read_to_string(&gitignore_path).unwrap();

    assert_ok(&gat(dir, &["status"]), "gat status");
    assert_ok(&gat(dir, &["ls-files"]), "gat ls-files");
    assert_ok(&gat(dir, &["remote", "list"]), "gat remote");
    assert_ok(&gat(dir, &["gc", "--dry-run"]), "gat gc --dry-run");

    let after = std::fs::read_to_string(&gitignore_path).unwrap();
    assert_eq!(before, after);
}

/// `gat sync --dry-run` must never write `.gitignore`, even when a
/// newly-tracked path would need to be added to it.
#[test]
fn sync_dry_run_never_writes_gitignore() {
    let tmp = setup();
    let dir = tmp.path();
    std::fs::write(dir.join("new.bin"), b"new content").unwrap();
    assert_ok(&gat(dir, &["add", "new.bin"]), "gat add new.bin");

    let gitignore_path = dir.join(".gitignore");
    // Manually blank the managed block so a real sync would have to
    // rewrite it, then confirm `--dry-run` leaves it untouched.
    std::fs::write(&gitignore_path, "").unwrap();
    let before = std::fs::read_to_string(&gitignore_path).unwrap();

    assert_ok(&gat(dir, &["sync", "--dry-run"]), "gat sync --dry-run");

    let after = std::fs::read_to_string(&gitignore_path).unwrap();
    assert_eq!(before, after);
}

/// `gat sync --dry-run` on a repo that has never had a real
/// (non-dry-run) sync run against it must not create the
/// materialized-state `SQLite` database as a side effect of merely
/// planning -- an absent database is treated as empty, not created. Uses
/// a freshly `gat init`ed repo rather than [`setup`], since `gat add`
/// itself already opens (and so creates) the database.
#[test]
fn sync_dry_run_never_creates_the_materialized_state_database() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    assert_ok(&gat(dir, &["init"]), "gat init");
    std::fs::write(dir.join("README"), "hi").unwrap();
    commit_all(dir, "init");

    let db_path = dir.join(".gat/state/state.sqlite3");
    assert!(
        !db_path.exists(),
        "no sync/add has run yet, so the database must not exist before this test's dry-run"
    );

    assert_ok(&gat(dir, &["sync", "--dry-run"]), "gat sync --dry-run");

    assert!(
        !db_path.exists(),
        "--dry-run must never create the materialized-state database"
    );
}

#[test]
fn restore_is_not_covered_by_hooks_but_manual_sync_recovers() {
    let tmp = setup();
    let dir = tmp.path();
    assert_ok(&git(dir, &["checkout", "-q", "-b", "feature"]), "branch");
    std::fs::write(dir.join("big.bin"), b"feature content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "feature");
    assert_ok(&git(dir, &["checkout", "-q", "main"]), "back to main");

    assert_ok(
        &git(dir, &["restore", "--source", "feature", "gat.lock"]),
        "git restore",
    );
    // `git restore` isn't a hook Gat installs for and isn't guaranteed to
    // reconcile the working tree (its hook-firing behavior varies across
    // Git versions) -- a manual `gat sync` must always finish the job.
    assert_ok(&gat(dir, &["sync"]), "manual sync after restore");
    assert_eq!(
        std::fs::read(dir.join("big.bin")).unwrap(),
        b"feature content"
    );
}

#[test]
fn linked_worktree_shares_hooks_but_has_its_own_materialized_state() {
    // Sharing the object cache across worktrees is opt-in (`GAT_CACHE_LOCATION`
    // or `cache.location`); without it each
    // worktree's default `.gat/objects` is its own, so use a shared cache
    // dir here the way a real multi-worktree setup would.
    let shared_cache = tempfile::tempdir().unwrap();
    let cache_env: &[(&str, Option<&str>)] = &[(
        "GAT_CACHE_LOCATION",
        Some(shared_cache.path().to_str().unwrap()),
    )];

    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    assert_ok(&gat(dir, &["init"]), "gat init");
    std::fs::write(dir.join("big.bin"), b"main content").unwrap();
    assert_ok(
        &gat_with_env(dir, &["add", "big.bin"], cache_env),
        "gat add",
    );
    commit_all(dir, "initial");

    let worktree_parent = tempfile::tempdir().unwrap();
    let worktree_dir = worktree_parent.path().join("wt");

    assert_ok(&git(dir, &["checkout", "-q", "-b", "feature"]), "branch");
    assert_ok(&git(dir, &["checkout", "-q", "main"]), "back to main");
    assert_ok(
        &git(
            dir,
            &[
                "worktree",
                "add",
                "-q",
                worktree_dir.to_str().unwrap(),
                "feature",
            ],
        ),
        "worktree add",
    );

    // Linked worktrees aren't populated by `git worktree add` itself (no
    // hook covers it); `gat pull`/`gat sync` bootstraps this worktree, and
    // it gets its own `.gat/state`, independent of the main working tree's.
    assert_ok(
        &gat_with_env(&worktree_dir, &["sync"], cache_env),
        "sync in worktree",
    );
    assert_eq!(
        std::fs::read(worktree_dir.join("big.bin")).unwrap(),
        b"main content"
    );
    assert!(worktree_dir.join(".gat/state/state.sqlite3").exists());
    assert!(dir.join(".gat/state/state.sqlite3").exists());
}

#[test]
fn init_cooperates_with_a_pre_existing_hook() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    let hooks_dir = dir.join(".git/hooks");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    std::fs::write(
        hooks_dir.join("post-checkout"),
        "#!/bin/sh\necho pre-existing-hook-ran >> hook.log\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            hooks_dir.join("post-checkout"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }

    assert_ok(&gat(dir, &["init"]), "gat init");
    std::fs::write(dir.join("big.bin"), b"content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "c");
    assert_ok(&git(dir, &["checkout", "-q", "-b", "other"]), "branch");
    assert_ok(&git(dir, &["checkout", "-q", "main"]), "back to main");

    // The pre-existing hook still ran (twice: once per checkout above)...
    let log = std::fs::read_to_string(dir.join("hook.log")).unwrap();
    assert_eq!(log.matches("pre-existing-hook-ran").count(), 2);
    // ...and gat's own reconciliation still ran alongside it.
    assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"content");
}

/// Gat's block runs ahead of a user hook that exits early, and its failure
/// reaches Git without keeping the user's code from running.
#[test]
fn gat_runs_before_an_exiting_user_hook_and_never_skips_it() {
    let legacy = "# >>> gat >>>\ngat hook post-checkout \"$@\" || exit $?\n# <<< gat <<<\n";
    for (shebang, previous) in [
        ("#!/bin/sh", ""),
        ("#!/bin/sh -e", ""),
        ("#!/bin/sh", legacy),
    ] {
        let tmp = setup();
        let dir = tmp.path();
        assert_ok(&git(dir, &["checkout", "-q", "-b", "other"]), "branch");
        std::fs::write(dir.join("big.bin"), b"other content").unwrap();
        assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
        commit_all(dir, "other");
        let hook = dir.join(".git/hooks/post-checkout");
        std::fs::write(
            &hook,
            format!("{shebang}\necho ran >> .git/hook.log\nexit 0\n{previous}"),
        )
        .unwrap();
        assert_ok(&gat(dir, &["init"]), "gat init");

        assert_ok(&git(dir, &["checkout", "-q", "main"]), "checkout main");
        assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"main content");

        assert_ok(&git(dir, &["checkout", "-q", "-b", "broken"]), "branch");
        std::fs::write(dir.join("gat.lock"), "not a lock\n").unwrap();
        commit_all(dir, "broken");
        assert_ok(&git(dir, &["checkout", "-q", "other"]), "checkout other");
        let failed = git(dir, &["checkout", "-q", "broken"]);
        assert!(
            !failed.status.success(),
            "{shebang}: Git learns of the failure"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".git/hook.log")).unwrap(),
            "ran\n".repeat(4),
            "{shebang}"
        );
    }
}

/// `gat init --no-hooks` removes Gat's dispatcher from a hook it shares
/// with user content, leaving the user's own script in place.
#[test]
fn init_no_hooks_removes_only_gats_managed_block() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    let hook_path = dir.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook_path.parent().unwrap()).unwrap();
    let user_hook = "#!/bin/sh\necho pre-existing-hook-ran >> hook.log\n";
    std::fs::write(&hook_path, user_hook).unwrap();
    assert_ok(&gat(dir, &["init"]), "gat init");
    assert!(
        std::fs::read_to_string(&hook_path)
            .unwrap()
            .contains("gat hook post-checkout")
    );

    assert_ok(&gat(dir, &["init", "--no-hooks"]), "gat init --no-hooks");
    assert_eq!(std::fs::read_to_string(&hook_path).unwrap(), user_hook);
}

/// `gat init --no-hooks` followed by a plain `gat init` must actually
/// reinstall a *working* `post-checkout` dispatcher -- not merely
/// recreate the script file -- so a branch switch that changes tracked
/// content still triggers `gat sync` (via the regenerated hook's `gat
/// hook post-checkout "$@"` dispatch) and rematerializes the right
/// content after the disable/reenable cycle.
#[test]
fn reinstalling_after_no_hooks_dispatches_and_materializes_again() {
    let tmp = setup();
    let dir = tmp.path();

    assert_ok(&gat(dir, &["init", "--no-hooks"]), "gat init --no-hooks");
    assert!(!dir.join(".git/hooks/post-checkout").exists());
    assert_ok(&gat(dir, &["init"]), "gat init (reinstall)");
    assert!(dir.join(".git/hooks/post-checkout").exists());

    assert_ok(&git(dir, &["checkout", "-q", "-b", "feature"]), "branch");
    std::fs::write(dir.join("big.bin"), b"feature content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "feature");

    assert_ok(&git(dir, &["checkout", "-q", "main"]), "checkout main");
    assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"main content");

    assert_ok(
        &git(dir, &["checkout", "-q", "feature"]),
        "checkout feature",
    );
    assert_eq!(
        std::fs::read(dir.join("big.bin")).unwrap(),
        b"feature content"
    );
}

/// Regression test for the indirect Git-to-Gat isolation hole: the
/// installed `post-checkout` dispatcher is executed by the spawned `git`
/// process, so the hook-triggered `gat sync` is isolated from ambient Gat
/// state only if the `git` child that fires it is too (see
/// `tests/common/mod.rs`'s `isolated_child_env`).
///
/// A checkout through [`git_with_env`] with an explicit conflicting home
/// first proves the hook-triggered sync honors that home's global
/// configuration, so the ordinary checkout's isolation is not vacuous.
#[test]
fn hook_triggered_sync_ignores_a_conflicting_global_config_elsewhere() {
    let tmp = setup();
    let dir = tmp.path();
    let conflicting_home = common::ConflictingHome::new();
    let conflicting_cache = conflicting_home.cache_location();

    // Ingest the second branch's object only into the conflicting cache, so
    // materializing it proves the hook-triggered sync used that cache.
    assert_ok(&git(dir, &["checkout", "-q", "-b", "honoring"]), "branch");
    std::fs::write(dir.join("big.bin"), b"honoring content").unwrap();
    assert_ok(
        &gat_with_env(dir, &["add", "big.bin"], &[conflicting_home.env()]),
        "gat add with an explicit conflicting home",
    );
    commit_all(dir, "honoring");
    assert_ok(&git(dir, &["checkout", "-q", "main"]), "checkout main");

    assert_ok(
        &git_with_env(
            dir,
            &["checkout", "-q", "honoring"],
            &[conflicting_home.env()],
        ),
        "git checkout honoring with an explicit conflicting home",
    );
    assert_eq!(
        std::fs::read(dir.join("big.bin")).unwrap(),
        b"honoring content",
        "expected the hook-triggered gat sync to honor the conflicting home \
         passed to the git child that fired it"
    );

    let conflicting_count_before = count_files(&conflicting_cache);
    assert_ok(
        &git(dir, &["checkout", "-q", "main"]),
        "ordinary checkout back to main",
    );
    assert_eq!(
        std::fs::read(dir.join("big.bin")).unwrap(),
        b"main content",
        "ordinary hook-triggered sync must still materialize main's own content"
    );
    assert_eq!(
        count_files(&conflicting_cache),
        conflicting_count_before,
        "ordinary hook-triggered gat sync must not have used the conflicting \
         global cache.location"
    );
}

/// `PATH` without any directory that provides a `gat` executable, so an
/// installed hook behaves as it would under a GUI Git client that does not
/// inherit the user's shell `PATH`. Set only on the spawned child.
fn path_without_gat() -> String {
    let path = common::path_with_gat();
    let dirs = std::env::split_paths(&path)
        .filter(|dir| !dir.join("gat").exists() && !dir.join("gat.exe").exists());
    std::env::join_paths(dirs)
        .unwrap()
        .into_string()
        .expect("test PATH is valid UTF-8")
}

#[test]
fn hooks_tolerate_gat_missing_from_path_and_keep_running_user_code() {
    let tmp = setup();
    let dir = tmp.path();
    let hook = dir.join(".git/hooks/post-checkout");
    let mut contents = std::fs::read_to_string(&hook).unwrap();
    contents.push_str("echo after-gat-block >> hook.log\n");
    std::fs::write(&hook, contents).unwrap();
    let path = path_without_gat();

    let out = git_with_env(
        dir,
        &["checkout", "-q", "-b", "other"],
        &[("PATH", Some(&path))],
    );
    assert_ok(&out, "checkout with gat missing from PATH");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr,
        "gat: not found on PATH; skipped automatic sync. Run \"gat sync\" once gat is available.\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("hook.log")).unwrap(),
        "after-gat-block\n"
    );

    // With gat resolvable, the same block dispatches as before.
    assert_ok(&git(dir, &["checkout", "-q", "main"]), "checkout with gat");
    assert_eq!(
        std::fs::read_to_string(dir.join("hook.log")).unwrap(),
        "after-gat-block\nafter-gat-block\n"
    );
}

/// A fresh clone of a Gat repository works without `gat init`, but its
/// hooks and merge driver are missing; everyday commands say so once on
/// stderr until any `gat init` (including a full opt-out) has run.
#[test]
fn fresh_clone_suggests_init_until_any_init_runs() {
    const HINT: &str = "hint: Git integration is not set up in this clone. Run `gat init`";
    let origin = setup();
    let parent = tempfile::tempdir().unwrap();
    let clone = parent.path().join("clone");
    assert_ok(
        &git(
            parent.path(),
            &[
                "clone",
                "-q",
                origin.path().to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        ),
        "git clone",
    );

    let status = gat(&clone, &["status"]);
    assert_ok(&status, "gat status");
    let stderr = common::stderr(&status);
    assert_eq!(stderr.matches(HINT).count(), 1, "{stderr}");
    assert!(!common::stdout(&status).contains(HINT));
    for args in [
        &["ls-files"][..],
        &["hook", "post-checkout", "0", "0", "1"][..],
    ] {
        let out = gat(&clone, args);
        assert_ok(&out, "command without the hint");
        assert!(!common::stderr(&out).contains(HINT), "{args:?}");
        assert!(!common::stdout(&out).contains(HINT), "{args:?}");
    }

    let init = gat(&clone, &["init", "--no-hooks", "--no-merge-driver"]);
    assert_ok(&init, "gat init --no-hooks --no-merge-driver");
    assert!(!common::stderr(&init).contains(HINT));
    let after_opt_out = gat(&clone, &["status"]);
    assert_ok(&after_opt_out, "gat status after opting out");
    assert!(!common::stderr(&after_opt_out).contains(HINT));
    let init = gat(&clone, &["init"]);
    assert_ok(&init, "gat init");
    assert!(common::stderr(&init).contains("`gat remote list`"));
    assert!(common::stderr(&init).contains("`gat pull`"));
    assert!(!common::stderr(&gat(&clone, &["status"])).contains(HINT));

    // A plain Git repository without gat.lock has nothing to set up.
    let plain = test_support_git::empty_git_repo();
    let out = gat(plain.path(), &["status"]);
    assert_ok(&out, "gat status without gat.lock");
    assert!(!common::stderr(&out).contains("hint:"));
}
