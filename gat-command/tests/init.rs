mod common;

use common::git;
use std::path::Path;

use gat_command::{
    InitConfigOutcome, InitGitIntegrationOutcome, InitHooksOutcome, InitOutcome, InitRequest, init,
};
use gat_engine::{ManagedHook, Repository};

/// Init runs in this process and reads the developer's own Git configuration,
/// so the repository pins the setting that init looks up there.
fn empty_git_repo() -> tempfile::TempDir {
    let tmp = test_support_git::empty_git_repo();
    let hooks = tmp.path().join(".git/hooks");
    git(
        tmp.path(),
        &[
            "config",
            "--local",
            "core.hooksPath",
            hooks.to_str().unwrap(),
        ],
    );
    tmp
}

/// A repository whose `.gitignore` Gat leaves alone, so that the merge
/// driver's entries are all its `info/attributes` block holds.
fn git_repo_with_unmanaged_gitignore() -> tempfile::TempDir {
    let tmp = empty_git_repo();
    std::fs::write(
        tmp.path().join("gat.yaml"),
        "git:\n  manage_gitignore: false\n",
    )
    .expect("gat.yaml");
    tmp
}

fn converge(repo: &Repository, request: InitRequest) -> InitOutcome {
    init(repo, request).expect("init")
}

fn hook_installed(root: &Path) -> bool {
    std::fs::read_to_string(root.join(".git/hooks/post-checkout"))
        .is_ok_and(|contents| contents.contains("gat hook post-checkout"))
}

fn merge_driver_installed(root: &Path) -> bool {
    std::fs::read_to_string(root.join(".git/config"))
        .is_ok_and(|contents| contents.contains("[merge \"gat-lock\"]"))
}

fn attributes_installed(root: &Path) -> bool {
    std::fs::read_to_string(root.join(".git/info/attributes"))
        .is_ok_and(|contents| contents.contains("gat-lock"))
}

#[test]
fn converges_all_hook_and_merge_driver_flag_combinations() {
    for (no_hooks, no_merge_driver) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let tmp = empty_git_repo();
        let repo = gat_engine::test_support::repository(tmp.path());
        converge(
            &repo,
            InitRequest {
                no_hooks,
                no_merge_driver,
                example_config: false,
            },
        );

        assert_eq!(hook_installed(tmp.path()), !no_hooks);
        assert_eq!(merge_driver_installed(tmp.path()), !no_merge_driver);
        assert_eq!(attributes_installed(tmp.path()), !no_merge_driver);
    }
}

#[test]
fn repeated_convergence_reports_stable_state() {
    let tmp = git_repo_with_unmanaged_gitignore();
    let repo = gat_engine::test_support::repository(tmp.path());
    converge(&repo, InitRequest::default());

    let installed = converge(&repo, InitRequest::default());
    assert_eq!(installed.hooks, InitHooksOutcome::AlreadyInstalled);
    assert_eq!(
        installed.merge_driver,
        InitGitIntegrationOutcome::AlreadyInstalled
    );
    assert_eq!(
        installed.attributes,
        InitGitIntegrationOutcome::AlreadyInstalled
    );

    let removal = InitRequest {
        no_hooks: true,
        no_merge_driver: true,
        example_config: false,
    };
    converge(&repo, removal);
    let absent = converge(&repo, removal);
    assert_eq!(absent.hooks, InitHooksOutcome::AlreadyAbsent);
    assert_eq!(
        absent.merge_driver,
        InitGitIntegrationOutcome::AlreadyAbsent
    );
    assert_eq!(absent.attributes, InitGitIntegrationOutcome::AlreadyAbsent);
}

#[test]
fn example_config_is_opt_in_and_never_overwrites() {
    let tmp = empty_git_repo();
    let repo = gat_engine::test_support::repository(tmp.path());
    let config_path = tmp.path().join("gat.yaml");

    let plain = converge(&repo, InitRequest::default());
    assert_eq!(plain.config, None);
    assert!(!config_path.exists());

    std::fs::write(&config_path, "version: 1\n").expect("seed config");
    let existing = converge(
        &repo,
        InitRequest {
            example_config: true,
            ..InitRequest::default()
        },
    );
    assert_eq!(existing.config, Some(InitConfigOutcome::AlreadyPresent));
    assert_eq!(
        std::fs::read_to_string(config_path).expect("read config"),
        "version: 1\n"
    );
}

#[test]
fn example_config_creation_is_inert() {
    let tmp = empty_git_repo();
    let repo = gat_engine::test_support::repository(tmp.path());
    let outcome = converge(
        &repo,
        InitRequest {
            example_config: true,
            ..InitRequest::default()
        },
    );

    assert_eq!(outcome.config, Some(InitConfigOutcome::Created));
    let contents = std::fs::read_to_string(tmp.path().join("gat.yaml")).expect("read config");
    assert!(
        contents
            .lines()
            .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
    );

    let example = contents
        .split_once("\n\n")
        .expect("header separated from example")
        .1
        .lines()
        .map(|line| line.strip_prefix("# ").expect("commented example line"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(tmp.path().join("gat.yaml"), example).expect("write uncommented example");
    let config = repo
        .load_config_scoped(gat_core::config::ConfigScope::Project)
        .expect("valid example config");
    assert!(config.remotes.default.is_none());
    assert_eq!(
        config.remotes.by_name["origin"].url.as_template_str(),
        "s3://bucket/prefix"
    );
    assert_eq!(
        config.cache.materialization_strategy.unwrap().modes(),
        &[
            gat_core::config::MaterializationMode::Hardlink,
            gat_core::config::MaterializationMode::Copy,
        ]
    );
    assert_eq!(config.sync.auto_fetch, Some(true));
    assert_eq!(config.sync.auto_repair, Some(true));
    let selection = config.selections.by_name["example"].clone();
    assert_eq!(selection.include[0].as_str(), "data/**");
    assert_eq!(selection.exclude[0].as_str(), "data/tmp/**");
    assert_eq!(
        config.lock.shard_levels,
        Some(gat_core::lock::LockShardLevels::FLAT)
    );
    assert_eq!(
        config.git.ignore_patterns.unwrap()[0].as_str(),
        "*.safetensors"
    );
}

#[test]
fn hook_and_git_content_survive_install_and_removal() {
    let tmp = git_repo_with_unmanaged_gitignore();
    let repo = gat_engine::test_support::repository(tmp.path());
    let hooks = tmp.path().join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("hooks dir");
    std::fs::write(hooks.join("post-checkout"), "#!/bin/sh\r\necho custom\r\n")
        .expect("custom hook");
    git(
        tmp.path(),
        &["config", "--local", "user.name", "Someone Else"],
    );
    let attributes = tmp.path().join(".git/info/attributes");
    std::fs::create_dir_all(attributes.parent().expect("attributes parent")).expect("info dir");
    std::fs::write(&attributes, "*.bin binary\r\n").expect("attributes");

    converge(&repo, InitRequest::default());
    converge(
        &repo,
        InitRequest {
            no_hooks: true,
            no_merge_driver: true,
            example_config: false,
        },
    );

    assert_eq!(
        std::fs::read_to_string(hooks.join("post-checkout")).expect("hook"),
        "#!/bin/sh\r\necho custom\r\n"
    );
    assert!(
        std::fs::read_to_string(tmp.path().join(".git/config"))
            .expect("git config")
            .contains("Someone Else")
    );
    assert_eq!(
        std::fs::read_to_string(attributes).expect("attributes"),
        "*.bin binary\r\n"
    );
}

#[test]
fn linked_worktree_uses_the_common_git_directory() {
    let tmp = empty_git_repo();
    git(
        tmp.path(),
        &["commit", "--allow-empty", "-q", "-m", "initial"],
    );
    let worktree_parent = tempfile::tempdir().expect("worktree parent");
    let worktree = worktree_parent.path().join("linked");
    git(
        tmp.path(),
        &[
            "worktree",
            "add",
            worktree.to_str().expect("utf8 path"),
            "-b",
            "linked",
        ],
    );
    let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
        .unwrap()
        .repository_at(worktree);

    converge(&repo, InitRequest::default());

    assert!(hook_installed(tmp.path()));
    assert!(merge_driver_installed(tmp.path()));
    assert!(attributes_installed(tmp.path()));
}

#[test]
fn explicit_cache_override_wins_over_the_global_config_without_ambient_environment() {
    let tmp = empty_git_repo();
    let home = tempfile::tempdir().expect("home");
    let global_cache = home.path().join("global-cache");
    std::fs::create_dir(home.path().join(".gat")).expect("global config dir");
    std::fs::write(
        home.path().join(".gat/gat.yaml"),
        format!("cache:\n  location: '{}'\n", global_cache.display()),
    )
    .expect("global config");
    let home_name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let request = InitRequest {
        no_hooks: true,
        no_merge_driver: true,
        example_config: false,
    };

    let global_only = gat_engine::Invocation::from_pairs([(home_name, home.path().as_os_str())])
        .unwrap()
        .repository_at(tmp.path().to_path_buf());
    assert_eq!(
        converge(&global_only, request).cache_location.as_path(),
        global_cache
    );

    let overridden = gat_engine::Invocation::from_pairs([
        (home_name, home.path().as_os_str()),
        ("GAT_CACHE_LOCATION", std::ffi::OsStr::new("explicit-cache")),
    ])
    .unwrap()
    .repository_at(tmp.path().to_path_buf());
    let loads = gat_engine::test_support::config_loads();
    assert_eq!(
        converge(&overridden, request).cache_location.as_path(),
        tmp.path().join("explicit-cache")
    );
    assert_eq!(gat_engine::test_support::config_loads() - loads, 1);
}

#[test]
fn removing_hooks_leaves_every_other_hook_alone_and_finds_gats_block_in_any_encoding() {
    let tmp = empty_git_repo();
    let repo = gat_engine::test_support::repository(tmp.path());
    converge(&repo, InitRequest::default());
    let hook = |name: &str| tmp.path().join(".git/hooks").join(name);
    let compiled = b"\x7fELF\xff\xfe";
    std::fs::write(hook("post-checkout"), compiled).expect("compiled hook");
    // The user extended Gat's hook in a legacy encoding.
    let latin1 = b"echo gepr\xfcft\n";
    let mut mixed = std::fs::read(hook("post-merge")).expect("installed hook");
    mixed.extend_from_slice(latin1);
    std::fs::write(hook("post-merge"), mixed).expect("mixed hook");

    let request = InitRequest {
        no_hooks: true,
        ..InitRequest::default()
    };
    assert_eq!(
        converge(&repo, request).hooks,
        InitHooksOutcome::Removed(vec![ManagedHook::PostMerge, ManagedHook::PostRewrite])
    );
    assert_eq!(
        converge(&repo, request).hooks,
        InitHooksOutcome::AlreadyAbsent
    );

    assert_eq!(
        std::fs::read(hook("post-checkout")).expect("hook"),
        compiled
    );
    assert_eq!(
        std::fs::read(hook("post-merge")).expect("hook"),
        [&b"#!/bin/sh\n"[..], latin1].concat()
    );
    assert!(!hook("post-rewrite").exists());
}

#[test]
fn a_hook_that_is_no_shell_script_is_reported_and_the_rest_is_initialized() {
    for hook in [
        &b"#!/usr/bin/env python3\nprint('custom')\n"[..],
        b"\x7fELF\xff\xfe",
    ] {
        let tmp = empty_git_repo();
        let repo = gat_engine::test_support::repository(tmp.path());
        // The last hook in installation order.
        let path = tmp.path().join(".git/hooks/post-rewrite");
        std::fs::create_dir_all(path.parent().expect("hook parent")).expect("hooks dir");
        std::fs::write(&path, hook).expect("foreign hook");

        let request = InitRequest {
            example_config: true,
            ..InitRequest::default()
        };
        let outcome = converge(&repo, request);

        assert_eq!(std::fs::read(&path).expect("hook"), hook);
        assert_eq!(outcome.hooks, InitHooksOutcome::Foreign { path });
        assert!(!hook_installed(tmp.path()));
        assert!(merge_driver_installed(tmp.path()));
        assert!(attributes_installed(tmp.path()));
        assert_eq!(outcome.config, Some(InitConfigOutcome::Created));
        assert!(outcome.gatignore_created);
    }
}

#[test]
fn hooks_git_would_ignore_are_reported_and_not_installed() {
    let tmp = empty_git_repo();
    let repo = gat_engine::test_support::repository(tmp.path());
    git(
        tmp.path(),
        &["config", "--local", "core.hooksPath", ".husky"],
    );

    let outcome = converge(&repo, InitRequest::default());

    let hooks_dir = tmp.path().join(".husky");
    assert!(!hooks_dir.exists());
    assert_eq!(outcome.hooks, InitHooksOutcome::Overridden { hooks_dir });
    assert!(!hook_installed(tmp.path()));
}

/// Git then looks for hooks in the root of the filesystem.
#[test]
fn an_empty_hooks_path_keeps_git_from_running_the_repositorys_hooks() {
    let tmp = empty_git_repo();
    let repo = gat_engine::test_support::repository(tmp.path());
    git(tmp.path(), &["config", "--local", "core.hooksPath", ""]);

    let outcome = converge(&repo, InitRequest::default());

    assert_eq!(
        outcome.hooks,
        InitHooksOutcome::Overridden {
            hooks_dir: "/".into()
        }
    );
    assert!(!hook_installed(tmp.path()));
}

/// Git skips a hook that is not executable, so init must not call it
/// installed.
#[cfg(unix)]
#[test]
fn a_hook_that_lost_its_execute_permission_is_repaired() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = empty_git_repo();
    let repo = gat_engine::test_support::repository(tmp.path());
    converge(&repo, InitRequest::default());
    let hook = tmp.path().join(".git/hooks/post-checkout");
    let contents = std::fs::read(&hook).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(
        converge(&repo, InitRequest::default()).hooks,
        InitHooksOutcome::Installed(vec![ManagedHook::PostCheckout])
    );

    let mode = std::fs::metadata(&hook).unwrap().permissions().mode();
    assert_ne!(mode & 0o100, 0);
    assert_eq!(std::fs::read(&hook).unwrap(), contents);
    assert_eq!(
        converge(&repo, InitRequest::default()).hooks,
        InitHooksOutcome::AlreadyInstalled
    );
}

#[test]
fn attributes_in_another_encoding_keep_their_bytes() {
    let tmp = git_repo_with_unmanaged_gitignore();
    let repo = gat_engine::test_support::repository(tmp.path());
    let attributes = tmp.path().join(".git/info/attributes");
    std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
    let user = b"caf\xe9.txt -text\n";
    std::fs::write(&attributes, user).unwrap();

    converge(&repo, InitRequest::default());
    let installed = std::fs::read(&attributes).unwrap();
    assert!(installed.starts_with(user) && installed.len() > user.len());

    converge(
        &repo,
        InitRequest {
            no_merge_driver: true,
            ..InitRequest::default()
        },
    );
    assert_eq!(std::fs::read(&attributes).unwrap(), user);
}

#[test]
fn marker_examples_and_malformed_blocks_survive_idempotent_init() {
    for user in [
        "#!/bin/sh\necho '# >>> gat >>>'\necho custom\necho '# <<< gat <<<'\n",
        "#!/bin/sh\n# <<< gat <<<\necho custom\n# >>> gat >>>\n",
    ] {
        let tmp = git_repo_with_unmanaged_gitignore();
        let repo = gat_engine::test_support::repository(tmp.path());
        let hook = tmp.path().join(".git/hooks/post-checkout");
        let attributes = tmp.path().join(".git/info/attributes");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
        std::fs::write(&hook, user).unwrap();
        std::fs::write(&attributes, user).unwrap();
        let absent = converge(
            &repo,
            InitRequest {
                no_hooks: true,
                no_merge_driver: true,
                example_config: false,
            },
        );
        assert_eq!(absent.hooks, InitHooksOutcome::AlreadyAbsent);
        assert_eq!(absent.attributes, InitGitIntegrationOutcome::AlreadyAbsent);
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), user);
        assert_eq!(std::fs::read_to_string(&attributes).unwrap(), user);
        converge(&repo, InitRequest::default());
        let again = converge(&repo, InitRequest::default());
        assert_eq!(again.hooks, InitHooksOutcome::AlreadyInstalled);
        assert_eq!(
            again.attributes,
            InitGitIntegrationOutcome::AlreadyInstalled
        );
        converge(
            &repo,
            InitRequest {
                no_hooks: true,
                no_merge_driver: true,
                example_config: false,
            },
        );
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), user);
        assert_eq!(std::fs::read_to_string(&attributes).unwrap(), user);
    }
}

#[test]
fn init_moves_a_stale_managed_hook_block_ahead_of_user_code() {
    let tmp = empty_git_repo();
    let repo = gat_engine::test_support::repository(tmp.path());
    let hooks = tmp.path().join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for hook in ManagedHook::ALL {
        let name = hook.as_str();
        std::fs::write(
            hooks.join(name),
            format!(
                "#!/bin/sh\necho before\n# >>> gat >>>\ngat hook {name} \"$@\" || exit $?\n# <<< gat <<<\necho after\n"
            ),
        )
        .unwrap();
    }

    let upgraded = converge(&repo, InitRequest::default());
    assert_eq!(
        upgraded.hooks,
        InitHooksOutcome::Installed(ManagedHook::ALL.to_vec())
    );
    for hook in ManagedHook::ALL {
        let name = hook.as_str();
        let contents = std::fs::read_to_string(hooks.join(name)).unwrap();
        assert!(contents.starts_with("#!/bin/sh\n# >>> gat >>>\n"));
        assert!(contents.ends_with("# <<< gat <<<\necho before\necho after\n"));
        assert_eq!(contents.matches("# >>> gat >>>").count(), 1, "{contents}");
        assert!(contents.contains("if command -v gat >/dev/null 2>&1; then\n"));
        assert!(contents.contains(&format!("    gat hook {name} \"$@\" || trap")));
        assert!(
            !contents.contains(&format!("\ngat hook {name}")),
            "{contents}"
        );
    }
    assert_eq!(
        converge(&repo, InitRequest::default()).hooks,
        InitHooksOutcome::AlreadyInstalled
    );

    converge(
        &repo,
        InitRequest {
            no_hooks: true,
            ..InitRequest::default()
        },
    );
    for hook in ManagedHook::ALL {
        assert_eq!(
            std::fs::read_to_string(hooks.join(hook.as_str())).unwrap(),
            "#!/bin/sh\necho before\necho after\n"
        );
    }
}

#[test]
fn integration_is_missing_only_with_a_lock_and_until_any_init_runs() {
    for (no_hooks, no_merge_driver) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let tmp = empty_git_repo();
        let repo = gat_engine::test_support::repository(tmp.path());
        assert!(
            !repo.git_integration_missing(),
            "a repository without gat.lock has nothing to set up"
        );
        std::fs::write(tmp.path().join("gat.lock"), "").unwrap();
        assert!(repo.git_integration_missing());

        converge(
            &repo,
            InitRequest {
                no_hooks,
                no_merge_driver,
                example_config: false,
            },
        );
        assert!(
            !repo.git_integration_missing(),
            "init with no_hooks={no_hooks} no_merge_driver={no_merge_driver} is a deliberate choice"
        );
    }
}

#[test]
fn gitignore_union_merge_follows_the_setting_not_the_merge_driver_flag() {
    let tmp = empty_git_repo();
    let repo = gat_engine::test_support::repository(tmp.path());
    let without_driver = InitRequest {
        no_merge_driver: true,
        ..InitRequest::default()
    };

    let managed = converge(&repo, without_driver);
    assert_eq!(
        managed.merge_driver,
        InitGitIntegrationOutcome::AlreadyAbsent
    );
    assert_eq!(managed.attributes, InitGitIntegrationOutcome::Installed);
    let attributes = tmp.path().join(".git/info/attributes");
    let text = std::fs::read_to_string(&attributes).expect("attributes");
    assert!(text.contains("/.gitignore merge=union") && !text.contains("gat-lock"));

    std::fs::write(
        tmp.path().join("gat.yaml"),
        "git:\n  manage_gitignore: false\n",
    )
    .expect("gat.yaml");
    let unmanaged = converge(&repo, without_driver);
    assert_eq!(unmanaged.attributes, InitGitIntegrationOutcome::Removed);
    assert!(!attributes.exists());
}
