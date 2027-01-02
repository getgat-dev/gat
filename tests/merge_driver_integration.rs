//! End-to-end integration tests driving the actual `gat` binary and a
//! real `git` binary together for the `gat.lock` semantic merge driver
//! -- the pure three-way merge rule itself is exhaustively
//! unit-tested in `gat-core/src/lock/merge.rs`, and the merge-driver
//! protocol service in `gat-engine/src/merge_driver.rs` -- what these
//! tests add is proof that real `git merge` actually invokes the
//! installed driver and gets the expected semantic result (or a real
//! conflict) rather than Git's own line-oriented text merge.

#[path = "common/mod.rs"]
mod common;
use common::{assert_ok, commit_all, gat, gat_with_env, git, git_with_env, init_repo, stdout};

fn read(dir: &std::path::Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap()
}

/// `gat init` on `main`, with an initial commit tracking `a.bin` and
/// `d.bin` via gat -- the shared ancestor every scenario branches from.
fn setup() -> test_support::TestRepo {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("a.bin"), b"a").unwrap();
    std::fs::write(dir.join("d.bin"), b"d").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin", "d.bin"]), "gat add");
    commit_all(dir, "initial");
    tmp
}

fn checkout(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut full = vec!["checkout"];
    full.extend_from_slice(args);
    git(dir, &full)
}

fn branch(dir: &std::path::Path, name: &str) {
    assert_ok(&checkout(dir, &["-q", "-b", name]), "branch");
}

/// From `main`, commits `b.bin` on `feature-b` and `c.bin` on `feature-c`
/// -- both sort into the same gap between `a.bin` and `d.bin` -- and leaves
/// `feature-b` checked out, ready to merge `feature-c`.
fn diverge_with_insertions_into_the_same_gap(dir: &std::path::Path) {
    branch(dir, "feature-b");
    std::fs::write(dir.join("b.bin"), b"b").unwrap();
    assert_ok(&gat(dir, &["add", "b.bin"]), "gat add b.bin");
    commit_all(dir, "add b");

    assert_ok(&checkout(dir, &["-q", "main"]), "back to main");
    branch(dir, "feature-c");
    std::fs::write(dir.join("c.bin"), b"c").unwrap();
    assert_ok(&gat(dir, &["add", "c.bin"]), "gat add c.bin");
    commit_all(dir, "add c");

    assert_ok(&checkout(dir, &["-q", "feature-b"]), "checkout b");
}

/// The `gat.lock` line tracking `path`.
fn lock_row(dir: &std::path::Path, path: &str) -> String {
    read(dir, "gat.lock")
        .lines()
        .find(|line| line.ends_with(&format!("\t{path}")))
        .unwrap_or_else(|| panic!("no gat.lock row for {path}"))
        .to_owned()
}

/// Scenario 1: two branches insert independent rows into the same
/// sorted textual gap of a flat `gat.lock` (both `b.bin`/`c.bin` sort
/// between `a.bin` and `d.bin`). Git's default line-oriented merge would
/// report a false conflict here; the installed `gat-lock` driver must
/// merge them cleanly into the union of all four paths.
#[test]
fn independent_insertions_into_the_same_sorted_gap_merge_cleanly() {
    let tmp = setup();
    let dir = tmp.path();

    diverge_with_insertions_into_the_same_gap(dir);
    let merge = git(dir, &["merge", "-q", "--no-ff", "feature-c"]);
    assert_ok(&merge, "merge feature-c into feature-b");

    let lock = read(dir, "gat.lock");
    let parsed = gat_core::lock::Lock::parse(&lock).expect("canonical merged lock");
    assert_eq!(
        parsed
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["a.bin", "b.bin", "c.bin", "d.bin"]
    );
    // Both branches extended Gat's block in `.gitignore` at the same spot
    // too; the union merge installed beside the driver keeps every rule.
    assert_eq!(
        read(dir, ".gitignore"),
        common::managed_gitignore("/a.bin\n/b.bin\n/c.bin\n/d.bin\n")
    );
}

/// A structurally invalid union must fail the Git driver protocol without
/// replacing `%A`, even though each input is a valid lock document.
#[test]
fn single_file_prefix_conflict_exits_nonzero_without_changing_ours() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    let header = gat_core::lock::VERSION;
    let digest = "a".repeat(64);
    std::fs::write(dir.join("O"), format!("{header}\n")).unwrap();
    let before = format!("{header}\r\n{digest}\tfoo\r\n");
    std::fs::write(dir.join("A"), &before).unwrap();
    std::fs::write(
        dir.join("B"),
        format!("{header}\n{digest}\tfoo.bar\n{digest}\tfoo/bar\n"),
    )
    .unwrap();

    let output = gat(dir, &["merge-driver", "O", "A", "B"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(std::fs::read(dir.join("A")).unwrap(), before.as_bytes());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("file and its descendant"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("foo/bar"), "{diagnostic}");
}

/// Scenario 2: two branches modify two different existing tracked
/// paths -- an ordinary case that a plain text merge would already
/// handle, but must keep working through the semantic driver too.
#[test]
fn independent_modifications_to_distinct_existing_paths_merge_cleanly() {
    let tmp = setup();
    let dir = tmp.path();

    let original_a = lock_row(dir, "a.bin");
    branch(dir, "feature-a");
    std::fs::write(dir.join("a.bin"), b"a-modified").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin"]), "gat add a.bin");
    commit_all(dir, "modify a");
    let modified_a = lock_row(dir, "a.bin");
    assert_ne!(modified_a, original_a);

    assert_ok(&checkout(dir, &["-q", "main"]), "back to main");
    let original_d = lock_row(dir, "d.bin");
    branch(dir, "feature-d");
    std::fs::write(dir.join("d.bin"), b"d-modified").unwrap();
    assert_ok(&gat(dir, &["add", "d.bin"]), "gat add d.bin");
    commit_all(dir, "modify d");
    let modified_d = lock_row(dir, "d.bin");
    assert_ne!(modified_d, original_d);

    assert_ok(&checkout(dir, &["-q", "feature-a"]), "checkout a");
    let merge = git(dir, &["merge", "-q", "--no-ff", "feature-d"]);
    assert_ok(&merge, "merge feature-d into feature-a");

    assert_eq!(lock_row(dir, "a.bin"), modified_a);
    assert_eq!(lock_row(dir, "d.bin"), modified_d);
}

/// Scenario 3: both branches change the *same* tracked path to
/// different content/OIDs -- a genuine conflict that must remain
/// unresolved, never silently picking one side.
#[test]
fn same_path_changed_differently_on_both_sides_stays_conflicted() {
    let tmp = setup();
    let dir = tmp.path();

    branch(dir, "feature-x");
    std::fs::write(dir.join("a.bin"), b"from-x").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin"]), "gat add a.bin (x)");
    commit_all(dir, "x changes a");

    assert_ok(&checkout(dir, &["-q", "main"]), "back to main");
    branch(dir, "feature-y");
    std::fs::write(dir.join("a.bin"), b"from-y").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin"]), "gat add a.bin (y)");
    commit_all(dir, "y changes a");

    assert_ok(&checkout(dir, &["-q", "feature-x"]), "checkout x");
    let merge = git(dir, &["merge", "--no-ff", "feature-y"]);
    assert!(
        !merge.status.success(),
        "merge of genuinely conflicting gat.lock changes must fail"
    );

    let status = git(dir, &["status", "--porcelain"]);
    assert!(
        stdout(&status).contains("gat.lock"),
        "gat.lock must be left as an unresolved conflict: {}",
        stdout(&status)
    );

    assert_ok(&git(dir, &["merge", "--abort"]), "merge --abort");
}

/// `gat init` installs the hooks plus a local `merge.gat-lock.*` Git config
/// registered via `info/attributes` -- both required for real `git merge`
/// to invoke the driver at all, and both checked directly here rather than
/// only inferred from a successful merge above.
#[test]
fn init_installs_local_merge_config_and_attributes() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    assert_ok(&gat(dir, &["init"]), "gat init");

    assert!(read(dir, ".git/hooks/post-checkout").contains("gat hook post-checkout"));
    let config = read(dir, ".git/config");
    assert!(config.contains("[merge \"gat-lock\"]"));
    assert!(config.contains("driver = gat merge-driver %O %A %B"));

    let attrs = read(dir, ".git/info/attributes");
    assert!(attrs.contains("/gat.lock merge=gat-lock text eol=lf"));
    assert!(attrs.contains("/gat.lock/** merge=gat-lock text eol=lf"));
    assert!(attrs.contains("/.gitignore merge=union"));
    let checked = git(
        dir,
        &[
            "check-attr",
            "text",
            "eol",
            "--",
            "gat.lock",
            "gat.lock/shard.lock",
        ],
    );
    assert_ok(&checked, "git check-attr");
    assert_eq!(
        stdout(&checked),
        "gat.lock: text: set\ngat.lock: eol: lf\ngat.lock/shard.lock: text: set\ngat.lock/shard.lock: eol: lf\n"
    );
}

/// `gat init --no-hooks` must still install the merge driver and
/// attributes -- only the actual Git hooks are skipped.
#[test]
fn init_no_hooks_still_installs_merge_driver_and_attributes() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    assert_ok(&gat(dir, &["init", "--no-hooks"]), "gat init --no-hooks");

    assert!(!dir.join(".git/hooks/post-checkout").exists());
    let config = read(dir, ".git/config");
    assert!(config.contains("[merge \"gat-lock\"]"));
    let attrs = read(dir, ".git/info/attributes");
    assert!(attrs.contains("merge=gat-lock"));
}

/// `gat init --no-merge-driver` installs hooks but skips the merge
/// driver and attributes entirely.
#[test]
fn init_no_merge_driver_still_installs_hooks_but_skips_merge_integration() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    assert_ok(
        &gat(dir, &["init", "--no-merge-driver"]),
        "gat init --no-merge-driver",
    );

    assert!(dir.join(".git/hooks/post-checkout").exists());
    let config = read(dir, ".git/config");
    assert!(!config.contains("gat-lock"));
    // The union merge of `.gitignore` follows `git.manage_gitignore`, not
    // this flag.
    let attrs = read(dir, ".git/info/attributes");
    assert!(!attrs.contains("gat-lock"));
    assert!(attrs.contains("/.gitignore merge=union"));
}

/// The root `.gitignore` merges by union exactly while Gat manages it, and
/// rerunning `gat init` follows the setting either way.
#[test]
fn init_merges_gitignore_by_union_only_while_gat_manages_it() {
    let tmp = setup();
    let dir = tmp.path();
    assert!(read(dir, ".git/info/attributes").contains("/.gitignore merge=union"));

    assert_ok(
        &gat(dir, &["config", "git.manage_gitignore", "false"]),
        "gat config",
    );
    assert_ok(&gat(dir, &["init"]), "gat init");
    let attrs = read(dir, ".git/info/attributes");
    assert!(attrs.contains("/gat.lock merge=gat-lock"));
    assert!(!attrs.contains(".gitignore"));

    assert_ok(
        &gat(dir, &["init", "--no-merge-driver"]),
        "gat init --no-merge-driver",
    );
    assert!(!dir.join(".git/info/attributes").exists());

    assert_ok(
        &gat(dir, &["config", "git.manage_gitignore", "true"]),
        "gat config",
    );
    assert_ok(&gat(dir, &["init"]), "gat init");
    assert!(read(dir, ".git/info/attributes").contains("/.gitignore merge=union"));
}

/// `gat init --no-hooks` on a repo where everything is already installed
/// removes only the hooks, leaving the installed merge driver and
/// attributes in place.
#[test]
fn init_no_hooks_leaves_merge_integration_installed() {
    let tmp = setup();
    let dir = tmp.path();

    assert_ok(&gat(dir, &["init", "--no-hooks"]), "gat init --no-hooks");

    assert!(!dir.join(".git/hooks/post-checkout").exists());
    let config = read(dir, ".git/config");
    assert!(config.contains("[merge \"gat-lock\"]"));
    let attrs = read(dir, ".git/info/attributes");
    assert!(attrs.contains("merge=gat-lock"));
}

/// `gat init --no-hooks --no-merge-driver` on a repo where everything is
/// already installed removes the complete integration it installed:
/// hooks, merge-driver config, and attributes, proving `gat init` truly
/// converges (removes, not merely skips) rather than just suppressing a
/// fresh install.
#[test]
fn init_no_hooks_no_merge_driver_removes_the_complete_integration() {
    let tmp = setup();
    let dir = tmp.path();

    assert_ok(
        &gat(dir, &["init", "--no-hooks", "--no-merge-driver"]),
        "gat init --no-hooks --no-merge-driver",
    );

    assert!(!dir.join(".git/hooks/post-checkout").exists());
    let config = read(dir, ".git/config");
    assert!(!config.contains("gat-lock"));
    assert!(!read(dir, ".git/info/attributes").contains("gat-lock"));
}

/// Re-running `gat init` is idempotent: it doesn't duplicate the
/// `merge.gat-lock` config section or the `info/attributes` managed
/// block.
#[test]
fn reinstalling_does_not_duplicate_config_or_attributes() {
    let tmp = setup();
    let dir = tmp.path();

    assert_ok(&gat(dir, &["init"]), "gat init");

    let config = read(dir, ".git/config");
    assert_eq!(config.matches("[merge \"gat-lock\"]").count(), 1);
    let attrs = read(dir, ".git/info/attributes");
    assert_eq!(attrs.matches("merge=gat-lock").count(), 2);
}

/// Existing, unrelated Git config entries and `info/attributes` content
/// gat never owned survive both install and removal untouched.
#[test]
fn unrelated_config_and_attributes_content_is_preserved_across_install_and_removal() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    assert_ok(
        &git(dir, &["config", "user.name", "Preexisting User"]),
        "seed unrelated config",
    );
    std::fs::create_dir_all(dir.join(".git/info")).unwrap();
    std::fs::write(dir.join(".git/info/attributes"), "*.psd -text\n").unwrap();

    assert_ok(&gat(dir, &["init"]), "gat init");
    let config = read(dir, ".git/config");
    assert!(config.contains("Preexisting User"));
    let attrs = read(dir, ".git/info/attributes");
    assert!(attrs.contains("*.psd -text"));

    assert_ok(
        &gat(dir, &["init", "--no-hooks", "--no-merge-driver"]),
        "gat init --no-hooks --no-merge-driver",
    );
    let config = read(dir, ".git/config");
    assert!(config.contains("Preexisting User"));
    assert!(!config.contains("gat-lock"));
    let attrs = read(dir, ".git/info/attributes");
    assert!(attrs.contains("*.psd -text"));
    assert!(!attrs.contains("gat-lock"));
}

/// `gat init --no-merge-driver` followed by a plain `gat init` must
/// actually reinstall a *working* semantic merge driver -- not merely
/// restore the config strings -- so a merge that only the `gat-lock`
/// driver can resolve cleanly (independent insertions into the same
/// sorted gap) still resolves cleanly after the disable/reenable cycle.
#[test]
fn reinstalling_after_no_merge_driver_restores_working_merge_semantics() {
    let tmp = setup();
    let dir = tmp.path();

    assert_ok(
        &gat(dir, &["init", "--no-merge-driver"]),
        "gat init --no-merge-driver",
    );
    assert!(!read(dir, ".git/config").contains("gat-lock"));
    assert_ok(&gat(dir, &["init"]), "gat init (reinstall)");

    diverge_with_insertions_into_the_same_gap(dir);
    let merge = git(dir, &["merge", "-q", "--no-ff", "feature-c"]);
    assert_ok(&merge, "merge feature-c into feature-b after reinstall");

    let lock = read(dir, "gat.lock");
    for path in ["a.bin", "b.bin", "c.bin", "d.bin"] {
        assert!(
            lock.contains(path),
            "expected {path} in merged lock after reinstall:\n{lock}"
        );
    }
    assert!(
        !lock.contains("<<<<<<<"),
        "no conflict markers expected after reinstall:\n{lock}"
    );
}

/// Disabled-state counterpart to the reinstall test above: with the
/// merge driver actually removed (`gat init --no-merge-driver`), the
/// exact same independent-insertions scenario that the driver resolves
/// cleanly must instead surface as a real Git conflict, proving the
/// driver's absence is genuine (not merely a config string gat happens
/// not to check) rather than inferred only from `.git/config`/
/// `info/attributes` content.
#[test]
fn no_merge_driver_disabled_state_leaves_a_real_conflict_for_git_to_resolve() {
    let tmp = setup();
    let dir = tmp.path();

    assert_ok(
        &gat(dir, &["init", "--no-merge-driver"]),
        "gat init --no-merge-driver",
    );

    diverge_with_insertions_into_the_same_gap(dir);
    let merge = git(dir, &["merge", "-q", "--no-ff", "feature-c"]);
    assert!(
        !merge.status.success(),
        "merge should conflict without the gat-lock driver installed: {}",
        stdout(&merge)
    );
    let lock = read(dir, "gat.lock");
    assert!(
        lock.contains("<<<<<<<"),
        "expected raw Git conflict markers with the driver absent:\n{lock}"
    );

    assert_ok(&git(dir, &["merge", "--abort"]), "abort conflicted merge");
}

/// Sharded `gat.lock/` shard files must use the same driver -- each
/// shard file is itself a self-contained lock document, so independent
/// insertions landing in the same shard must merge exactly like the flat
/// case above.
#[test]
fn sharded_lock_shards_merge_through_the_same_driver() {
    let tmp = test_support_git::empty_git_repo();
    let dir = tmp.path();
    assert_ok(&gat(dir, &["init"]), "gat init");
    assert_ok(
        &gat(dir, &["config", "lock.shard_levels", "1"]),
        "gat config lock.shard_levels",
    );
    std::fs::write(dir.join("a.bin"), b"a").unwrap();
    assert_ok(&gat(dir, &["add", "a.bin"]), "gat add a.bin");
    commit_all(dir, "initial sharded");
    assert!(dir.join("gat.lock").is_dir(), "gat.lock must be sharded");

    diverge_with_insertions_into_the_same_gap(dir);
    let merge = git(dir, &["merge", "-q", "--no-ff", "feature-c"]);
    assert_ok(&merge, "merge feature-c into feature-b");

    let status = gat(dir, &["ls-files"]);
    assert_ok(&status, "gat ls-files");
    let files = stdout(&status);
    for path in ["a.bin", "b.bin", "c.bin"] {
        assert!(files.contains(path), "expected {path} in {files}");
    }
}

/// Linked worktrees resolve the common Git dir (shared `config` and
/// `info/attributes`), not the per-worktree one -- installing from the
/// linked worktree must still land in the main repo's common dir.
#[test]
fn linked_worktrees_use_the_common_git_dir_for_merge_integration() {
    let tmp = setup();
    let dir = tmp.path();
    let worktree_parent = tempfile::tempdir().unwrap();
    let worktree_dir = worktree_parent.path().join("linked-worktree");

    assert_ok(
        &git(
            dir,
            &[
                "worktree",
                "add",
                "-q",
                worktree_dir.to_str().unwrap(),
                "-b",
                "wt-branch",
            ],
        ),
        "git worktree add",
    );

    assert_ok(&gat(&worktree_dir, &["init"]), "init from worktree");

    // The common `.git/config`/`.git/info/attributes` (in the main
    // worktree) picked up the integration -- not some per-worktree copy.
    let config = read(dir, ".git/config");
    assert!(config.contains("[merge \"gat-lock\"]"));
    let attrs = read(dir, ".git/info/attributes");
    assert!(attrs.contains("merge=gat-lock"));

    // The hook dispatcher also lands in the main worktree's `.git/hooks`,
    // not the linked worktree's own `.git` (which is just a file pointing
    // back at the main repo, so a per-worktree hooks dir doesn't exist).
    let hook = read(dir, ".git/hooks/post-checkout");
    assert!(hook.contains("gat hook post-checkout"));
    assert!(
        !worktree_dir.join(".git").is_dir(),
        "a linked worktree's .git is a file, not a directory"
    );
}

/// Git common-dir resolution ignores `GIT_COMMON_DIR`/`GIT_CONFIG_GLOBAL`/
/// `GIT_CONFIG_SYSTEM` overrides, not just `HOME`/`USERPROFILE`: merge-driver,
/// attributes, and hook installation all still resolve the *real* common
/// Git dir -- from a linked worktree, the harder case -- even when the child
/// process's environment carries conflicting values that would redirect a
/// non-isolated repository open (or a naive `git` invocation) elsewhere.
#[test]
fn linked_worktree_integration_ignores_a_conflicting_ambient_git_common_dir_and_config() {
    let tmp = setup();
    let dir = tmp.path();
    let worktree_parent = tempfile::tempdir().unwrap();
    let worktree_dir = worktree_parent.path().join("linked-worktree");

    assert_ok(
        &git(
            dir,
            &[
                "worktree",
                "add",
                "-q",
                worktree_dir.to_str().unwrap(),
                "-b",
                "wt-branch-conflicting-env",
            ],
        ),
        "git worktree add",
    );

    // A conflicting `GIT_COMMON_DIR` (pointing nowhere real) and
    // conflicting `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM` (pointing at an
    // otherwise-empty decoy config) that a non-isolated open would honor.
    let decoy_common_dir = worktree_parent.path().join("decoy-common-dir");
    std::fs::create_dir_all(&decoy_common_dir).unwrap();
    let decoy_config = worktree_parent.path().join("decoy-gitconfig");
    std::fs::write(&decoy_config, "[user]\nname = decoy\n").unwrap();
    let conflicting_env: &[(&str, Option<&str>)] = &[
        ("GIT_COMMON_DIR", Some(decoy_common_dir.to_str().unwrap())),
        ("GIT_CONFIG_GLOBAL", Some(decoy_config.to_str().unwrap())),
        ("GIT_CONFIG_SYSTEM", Some(decoy_config.to_str().unwrap())),
    ];

    assert_ok(
        &gat_with_env(&worktree_dir, &["init"], conflicting_env),
        "init from worktree with conflicting ambient env",
    );

    // Everything still landed in the main worktree's real common dir --
    // not the decoy `GIT_COMMON_DIR`, and unaffected by the decoy global
    // config.
    let config = read(dir, ".git/config");
    assert!(config.contains("[merge \"gat-lock\"]"));
    let attrs = read(dir, ".git/info/attributes");
    assert!(attrs.contains("merge=gat-lock"));
    let hook = read(dir, ".git/hooks/post-checkout");
    assert!(hook.contains("gat hook post-checkout"));
    assert!(
        !decoy_common_dir.join("hooks").exists(),
        "must not have written hooks into the decoy GIT_COMMON_DIR"
    );
}

/// `git merge` runs the installed `gat merge-driver %O %A %B` as its own
/// child, inheriting the `git` process's environment. The driver must merge
/// cleanly both under the default isolated child environment
/// ([`common::git`]) and when the `git` child is handed a deliberately
/// conflicting home, global Gat configuration, and `GAT_CACHE_LOCATION`
/// ([`git_with_env`]). The driver reads only the three files Git hands it,
/// so this guards the invocation itself, not ambient-state handling.
#[test]
fn merge_driver_still_merges_cleanly_under_an_explicit_conflicting_child_environment() {
    let tmp = setup();
    let dir = tmp.path();

    diverge_with_insertions_into_the_same_gap(dir);

    // A deliberately conflicting home/global-config/cache-relocation
    // environment, handed to the `git merge` child that in turn invokes
    // `gat merge-driver`.
    let conflicting_home = common::ConflictingHome::new();
    let conflicting_cache_dir = tempfile::tempdir().unwrap();
    let conflicting_env: &[(&str, Option<&str>)] = &[
        conflicting_home.env(),
        (
            "GAT_CACHE_LOCATION",
            Some(conflicting_cache_dir.path().to_str().unwrap()),
        ),
    ];

    let merge = git_with_env(
        dir,
        &["merge", "-q", "--no-ff", "feature-c"],
        conflicting_env,
    );
    assert_ok(
        &merge,
        "merge feature-c into feature-b under a conflicting child environment",
    );

    let lock = read(dir, "gat.lock");
    for path in ["a.bin", "b.bin", "c.bin", "d.bin"] {
        assert!(
            lock.contains(path),
            "expected {path} in merged lock:\n{lock}"
        );
    }
    assert!(
        !lock.contains("<<<<<<<"),
        "no conflict markers expected:\n{lock}"
    );
}
