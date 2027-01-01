use gat_command::{
    MountAddRequest, MountError, MountOutcome, MountRequest, MountUpdateRequest, mount,
};
use gat_core::config::{Config, ConfigScope, MountConfig};
use gat_core::git_location::GitLocationSpec;
use gat_core::lexical_path::{GatPath, GatSubpath};
use gat_core::lock::{Entry, Lock};
use gat_core::name::{MountName, RemoteName};
use gat_core::oid::Oid;
use gat_core::progress::NoopProgress;
use gat_engine::{Repository, RepositoryError};
use test_support_git::{commit_all, run_git};

fn gp(path: &str) -> GatPath {
    GatPath::parse_canonical(path).unwrap()
}

fn mount_config(target: &str) -> MountConfig {
    MountConfig {
        url: GitLocationSpec::from_string("https://example.invalid/source.git".to_string()),
        target: gp(target),
        path: GatSubpath::Root,
        rev: None,
        rev_lock: None,
        include: Vec::new(),
        exclude: Vec::new(),
    }
}

fn git_repo() -> tempfile::TempDir {
    let dir = test_support_git::empty_git_repo();
    std::fs::write(dir.path().join("README"), "fixture").unwrap();
    commit_all(dir.path(), "initial");
    dir
}

fn source_repo(entries: &[(&str, char)]) -> tempfile::TempDir {
    // Consumers need a committed source snapshot, not intermediate history.
    let dir = test_support_git::empty_git_repo();
    std::fs::write(dir.path().join("README"), "fixture").unwrap();
    let repo = gat_engine::test_support::repository(dir.path());
    publish_lock(&repo, entries);
    commit_all(dir.path(), "source lock");
    dir
}

fn publish_lock(repo: &Repository, entries: &[(&str, char)]) {
    repo.publish_lock_fixture(&Lock {
        entries: entries
            .iter()
            .map(|(path, digit)| Entry {
                path: gp(path),
                oid: Oid::from_hex(&digit.to_string().repeat(64)).unwrap(),
            })
            .collect(),
    })
    .unwrap();
}

fn add_request(source: &std::path::Path, target: Option<&str>, scope: ConfigScope) -> MountRequest {
    MountRequest::Add(add_fields(source, target, scope))
}

fn add_fields(
    source: &std::path::Path,
    target: Option<&str>,
    scope: ConfigScope,
) -> MountAddRequest {
    MountAddRequest {
        name: MountName::from_string("vendor".to_string()),
        location: GitLocationSpec::from_string(source.display().to_string()),
        target: target.map(gp),
        path: GatSubpath::Root,
        revision: None,
        remote: None,
        no_setup: false,
        include: Vec::new(),
        exclude: Vec::new(),
        scope,
    }
}

fn update_fields(target: Option<&str>) -> MountUpdateRequest {
    MountUpdateRequest {
        name: "vendor".into(),
        location: None,
        target: target.map(gp),
        path: None,
        revision: None,
        remote: None,
        no_setup: false,
        include: None,
        exclude: None,
        scope: ConfigScope::Project,
    }
}

fn desired_paths(repo: &Repository) -> Vec<GatPath> {
    let lock = repo.load_lock_fixture().unwrap();
    let mut paths: Vec<_> = lock.entries.into_iter().map(|entry| entry.path).collect();
    paths.sort();
    paths
}

#[test]
fn add_show_list_update_and_remove_share_the_authoritative_path() {
    let source = source_repo(&[("a.bin", 'a'), ("nested/b.bin", 'b')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());

    let added = mount(
        &repo,
        add_request(source.path(), Some("vendor"), ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();
    assert!(matches!(
        added,
        MountOutcome::Added {
            entries: 2,
            ref target,
            ..
        } if target == &gp("vendor")
    ));
    assert_eq!(
        desired_paths(&repo),
        vec![gp("vendor/a.bin"), gp("vendor/nested/b.bin")]
    );

    let listed = mount(&repo, MountRequest::List, &NoopProgress).unwrap();
    assert!(matches!(listed, MountOutcome::List(records) if records.len() == 1));

    let shown = mount(
        &repo,
        MountRequest::Show {
            name: MountName::from_string("vendor".to_string()),
        },
        &NoopProgress,
    )
    .unwrap();
    assert!(matches!(
        shown,
        MountOutcome::Show(details) if details.tracked_rows == 2 && details.target == gp("vendor") && details.scope == ConfigScope::Project
    ));

    let updated = mount(
        &repo,
        MountRequest::Update(update_fields(Some("third-party"))),
        &NoopProgress,
    )
    .unwrap();
    assert!(matches!(
        updated,
        MountOutcome::Updated {
            removed: 2,
            added: 2,
            ref target,
            ..
        } if target == &gp("third-party")
    ));
    assert_eq!(
        desired_paths(&repo),
        vec![gp("third-party/a.bin"), gp("third-party/nested/b.bin")]
    );

    let removed = mount(
        &repo,
        MountRequest::Remove {
            name: MountName::from_string("vendor".to_string()),
            detach_only: false,
            scope: ConfigScope::Project,
        },
        &NoopProgress,
    )
    .unwrap();
    assert!(matches!(
        removed,
        MountOutcome::Removed {
            owned_rows: 2,
            detach_only: false,
            ..
        }
    ));
    assert!(desired_paths(&repo).is_empty());
}

#[test]
fn show_reads_the_lock_without_state_or_repository_authority() {
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    let mut config = Config::default();
    config
        .mounts
        .by_name
        .insert("vendor".into(), mount_config("data"));
    repo.write_config_fixture(&config).unwrap();
    let entries = ["data.bin", "data/a.bin", "data/b/c.bin", "database/d.bin"]
        .map(|path| Entry {
            path: gp(path),
            oid: Oid::from_bytes([7; 32]),
        })
        .to_vec();
    std::fs::write(
        destination.path().join("gat.lock"),
        Lock { entries }.to_string(),
    )
    .unwrap();

    let show = |name: &str| {
        mount(
            &repo,
            MountRequest::Show { name: name.into() },
            &NoopProgress,
        )
    };
    let MountOutcome::Show(details) = show("vendor").unwrap() else {
        panic!("expected mount details");
    };
    assert_eq!(details.tracked_rows, 2);
    assert!(matches!(show("other"), Err(MountError::NotFound { .. })));
    // Neither the repository lock file nor the state database.
    assert!(!destination.path().join(".gat").exists());
}

#[test]
fn clearing_mount_filters_expands_the_snapshot_and_preserves_the_other_list() {
    use gat_core::globs::GatGlobPattern;
    let source = source_repo(&[("a.bin", 'a'), ("other.txt", 'b'), ("nested/b.bin", 'c')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    let mut request = add_fields(source.path(), Some("vendor"), ConfigScope::Project);
    request
        .include
        .push(GatGlobPattern::parse("**/*.bin").unwrap());
    request
        .exclude
        .push(GatGlobPattern::parse("nested/**").unwrap());
    mount(&repo, MountRequest::Add(request), &NoopProgress).unwrap();
    assert_eq!(desired_paths(&repo), vec![gp("vendor/a.bin")]);

    for (clear_include, clear_exclude, expected) in [
        (false, false, vec!["vendor/a.bin"]),
        (true, false, vec!["vendor/a.bin", "vendor/other.txt"]),
        (
            false,
            true,
            vec!["vendor/a.bin", "vendor/nested/b.bin", "vendor/other.txt"],
        ),
    ] {
        mount(
            &repo,
            MountRequest::Update(MountUpdateRequest {
                no_setup: true,
                include: clear_include.then(Vec::new),
                exclude: clear_exclude.then(Vec::new),
                ..update_fields(None)
            }),
            &NoopProgress,
        )
        .unwrap();
        assert_eq!(
            desired_paths(&repo),
            expected.into_iter().map(gp).collect::<Vec<_>>()
        );
        let MountOutcome::Show(details) = mount(
            &repo,
            MountRequest::Show {
                name: "vendor".into(),
            },
            &NoopProgress,
        )
        .unwrap() else {
            panic!("expected mount details");
        };
        assert_eq!(details.exclude.is_empty(), clear_exclude);
        assert_eq!(details.include.is_empty(), clear_include || clear_exclude);
    }
}

#[test]
fn environment_settings_govern_the_ignore_file_of_a_mount_change() {
    let source = source_repo(&[("a.bin", 'a')]);
    for (variable, value, expected) in [
        ("GAT_GIT_MANAGE_GITIGNORE", "false", None),
        ("GAT_GIT_IGNORE_PATTERNS", "[\"*.tmp\"]", Some("*.tmp")),
    ] {
        let destination = git_repo();
        let repo = gat_engine::Invocation::from_pairs([(variable, value)])
            .unwrap()
            .repository_at(destination.path().to_path_buf());
        let ignore = destination.path().join(".gitignore");
        let check = |step| {
            let text = std::fs::read_to_string(&ignore).unwrap_or_default();
            match expected {
                None => assert!(!ignore.exists(), "{step}: {text}"),
                Some(pattern) => {
                    assert!(text.lines().any(|line| line == pattern), "{step}: {text}");
                }
            }
        };
        let add = add_request(source.path(), Some("vendor"), ConfigScope::Project);
        mount(&repo, add, &NoopProgress).unwrap();
        check("add");
        let update = MountRequest::Update(update_fields(Some("moved")));
        mount(&repo, update, &NoopProgress).unwrap();
        check("update");
        let persisted = repo.load_config_scoped(ConfigScope::Project).unwrap();
        assert_eq!(persisted.git, Config::default().git);
    }
}

#[test]
fn add_infers_the_repository_name_and_explicit_target_wins() {
    let parent = tempfile::tempdir().unwrap();
    let source_path = parent.path().join("source-name.git");
    std::fs::create_dir(&source_path).unwrap();
    run_git(&source_path, &["init", "-q", "-b", "main"]);
    std::fs::write(source_path.join("README"), "fixture").unwrap();
    commit_all(&source_path, "initial");
    let source = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
        .unwrap()
        .repository_at(source_path.clone());
    publish_lock(&source, &[("asset.bin", 'c')]);
    commit_all(&source_path, "source lock");

    let inferred_dir = git_repo();
    let inferred_repo = gat_engine::test_support::repository(inferred_dir.path());
    let outcome = mount(
        &inferred_repo,
        add_request(&source_path, None, ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();
    assert!(matches!(
        outcome,
        MountOutcome::Added { ref target, .. } if target == &gp("source-name")
    ));

    let explicit_dir = git_repo();
    let explicit_repo = gat_engine::test_support::repository(explicit_dir.path());
    let outcome = mount(
        &explicit_repo,
        add_request(&source_path, Some("chosen"), ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();
    assert!(matches!(
        outcome,
        MountOutcome::Added { ref target, .. } if target == &gp("chosen")
    ));
}

#[test]
fn mount_rejects_reserved_targets_and_projected_git_metadata_before_publication() {
    let dest = git_repo();
    let repo = gat_engine::test_support::repository(dest.path());
    let empty = git_repo();
    let reject = |request: MountRequest, expected: &str| {
        let error = mount(&repo, request, &NoopProgress).unwrap_err();
        let MountError::Workflow(source) = error else {
            panic!("unexpected failure: {error:?}");
        };
        assert!(matches!(
            *source,
            gat_engine::MountWorkflowError::Path(
                gat_engine::WorktreePathError::ForbiddenInfrastructurePath { path }
            ) if path == expected
        ));
        assert!(!dest.path().join(".gat/mount-transaction.json").exists());
        assert!(!dest.path().join(".gat/mount-transaction-rows").exists());
    };
    reject(
        add_request(empty.path(), Some(".GaT"), ConfigScope::Project),
        ".GaT",
    );
    assert!(
        repo.load_config_scoped(ConfigScope::Project)
            .unwrap()
            .mounts
            .by_name
            .is_empty()
    );

    let source = source_repo(&[("model.bin", 'a')]);
    mount(
        &repo,
        add_request(source.path(), Some("old"), ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();
    let config = repo.load_config_scoped(ConfigScope::Project).unwrap();
    let broken = source_repo(&[("nested/.Git/config", 'b')]);
    let request = MountUpdateRequest {
        location: Some(broken.path().display().to_string().into()),
        ..update_fields(Some("new"))
    };
    reject(MountRequest::Update(request), "new/nested/.Git/config");
    assert_eq!(
        repo.load_config_scoped(ConfigScope::Project).unwrap(),
        config
    );
    assert_eq!(desired_paths(&repo), [gp("old/model.bin")]);
}

#[test]
fn a_preexisting_mount_on_a_reserved_target_can_still_be_removed() {
    let dest = git_repo();
    let repo = gat_engine::test_support::repository(dest.path());
    let mut config = Config::default();
    config
        .mounts
        .by_name
        .insert("vendor".into(), mount_config(".gat"));
    repo.write_config_fixture(&config).unwrap();
    publish_lock(&repo, &[(".gat/file", 'a')]);
    let request = MountRequest::Remove {
        name: "vendor".into(),
        scope: ConfigScope::Project,
        detach_only: false,
    };
    mount(&repo, request, &NoopProgress).unwrap();
    assert!(desired_paths(&repo).is_empty());
    assert!(
        repo.load_config_scoped(ConfigScope::Project)
            .unwrap()
            .mounts
            .by_name
            .is_empty()
    );
}

#[test]
fn add_rejects_root_owned_rows_without_mutating_config() {
    let source = source_repo(&[("asset.bin", 'd')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    publish_lock(&repo, &[("vendor/local.bin", 'e')]);

    for target in [
        "vendor",
        "vendor/local.bin",
        "vendor/local.bin/deeper/assets",
    ] {
        let error = mount(
            &repo,
            add_request(source.path(), Some(target), ConfigScope::Project),
            &NoopProgress,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            MountError::RootOwnedAssets { ref path } if path == &gp(target)
        ));
    }
    assert!(
        repo.load_config_scoped(ConfigScope::Project)
            .unwrap()
            .mounts
            .by_name
            .is_empty()
    );
    assert_eq!(desired_paths(&repo), vec![gp("vendor/local.bin")]);
}

#[test]
fn update_can_move_beneath_its_own_rows_but_rejects_root_owned_ancestors() {
    let source = source_repo(&[("asset.bin", 'd')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    publish_lock(&repo, &[("root", 'e')]);
    mount(
        &repo,
        add_request(source.path(), Some("vendor"), ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();
    let before = repo.load_config().unwrap();
    let update = |target| {
        mount(
            &repo,
            MountRequest::Update(update_fields(Some(target))),
            &NoopProgress,
        )
    };
    let error = update("root/vendor").unwrap_err();
    assert!(matches!(
        error,
        MountError::RootOwnedAssets { ref path } if path == &gp("root/vendor")
    ));
    assert_eq!(repo.load_config().unwrap(), before);
    assert_eq!(desired_paths(&repo), [gp("root"), gp("vendor/asset.bin")]);

    update("vendor/asset.bin/nested").unwrap();
    assert_eq!(
        desired_paths(&repo),
        [gp("root"), gp("vendor/asset.bin/nested/asset.bin")]
    );
    update("vendor").unwrap();
    assert_eq!(desired_paths(&repo), [gp("root"), gp("vendor/asset.bin")]);
}

#[test]
fn empty_mount_still_checks_ancestors_of_its_current_target() {
    let source = source_repo(&[]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    mount(
        &repo,
        add_request(source.path(), Some("root/vendor"), ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();
    // A tracked file can appear above a configured mount with no rows.
    publish_lock(&repo, &[("root", 'e')]);
    let before = repo.load_config().unwrap();
    for target in [None, Some("root/vendor/nested")] {
        let error = mount(
            &repo,
            MountRequest::Update(update_fields(target)),
            &NoopProgress,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            MountError::RootOwnedAssets { ref path } if path == &gp(target.unwrap_or("root/vendor"))
        ));
    }
    assert_eq!(repo.load_config().unwrap(), before);
    assert_eq!(desired_paths(&repo), [gp("root")]);
}

#[test]
fn scope_precedence_errors_remain_typed_through_the_public_command() {
    let source = source_repo(&[("asset.bin", 'f')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    let name = MountName::from_string("vendor".to_string());
    let mut project = Config::default();
    project
        .mounts
        .by_name
        .insert(name.clone(), mount_config("project-vendor"));
    repo.write_scoped_config_fixture(&project, ConfigScope::Project)
        .unwrap();
    let mut local = Config::default();
    local
        .mounts
        .by_name
        .insert(name.clone(), mount_config("local-vendor"));
    repo.write_scoped_config_fixture(&local, ConfigScope::Local)
        .unwrap();

    let error = mount(
        &repo,
        MountRequest::Update(MountUpdateRequest {
            name: name.clone(),
            location: Some(GitLocationSpec::from_string(
                source.path().display().to_string(),
            )),
            ..update_fields(None)
        }),
        &NoopProgress,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        MountError::ShadowedOnMutate {
            shadowing_scope: ConfigScope::Local,
            ..
        }
    ));

    let error = mount(
        &repo,
        add_request(source.path(), Some("new-target"), ConfigScope::Local),
        &NoopProgress,
    )
    .unwrap_err();
    assert!(matches!(error, MountError::AlreadyExists { .. }));

    let error = mount(
        &repo,
        MountRequest::Remove {
            name,
            detach_only: false,
            scope: ConfigScope::Global,
        },
        &NoopProgress,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        MountError::WrongScope {
            actual_scope: ConfigScope::Local,
            ..
        }
    ));
}

#[test]
fn invalid_additions_fail_before_preparing_the_source() {
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    let mut local = Config::default();
    local.mounts.by_name.insert(
        MountName::from_string("vendor".to_string()),
        mount_config("local-vendor"),
    );
    repo.write_scoped_config_fixture(&local, ConfigScope::Local)
        .unwrap();
    let missing_source = destination.path().join("missing-source");
    for scope in [ConfigScope::Local, ConfigScope::Project] {
        let error = mount(
            &repo,
            add_request(&missing_source, Some("vendor"), scope),
            &NoopProgress,
        )
        .unwrap_err();
        match scope {
            ConfigScope::Local => assert!(matches!(error, MountError::AlreadyExists { .. })),
            ConfigScope::Project => assert!(matches!(error, MountError::ShadowedOnAdd { .. })),
            ConfigScope::Global => unreachable!(),
        }
    }
}

#[test]
fn invalid_updates_fail_before_preparing_the_source() {
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    let name = MountName::from_string("vendor".to_string());
    let mut project = Config::default();
    let mut local = Config::default();

    for case in 0..3 {
        if case == 1 {
            local
                .mounts
                .by_name
                .insert(name.clone(), mount_config("local-vendor"));
            repo.write_scoped_config_fixture(&local, ConfigScope::Local)
                .unwrap();
        } else if case == 2 {
            project
                .mounts
                .by_name
                .insert(name.clone(), mount_config("project-vendor"));
            repo.write_scoped_config_fixture(&project, ConfigScope::Project)
                .unwrap();
        }
        let error = mount(
            &repo,
            MountRequest::Update(MountUpdateRequest {
                name: name.clone(),
                location: Some(GitLocationSpec::from_string(
                    destination
                        .path()
                        .join("missing-source")
                        .display()
                        .to_string(),
                )),
                ..update_fields(None)
            }),
            &NoopProgress,
        )
        .unwrap_err();
        match case {
            0 => assert!(matches!(error, MountError::NotFound { .. })),
            1 => assert!(matches!(
                error,
                MountError::WrongScope {
                    actual_scope: ConfigScope::Local,
                    ..
                }
            )),
            2 => assert!(matches!(
                error,
                MountError::ShadowedOnMutate {
                    shadowing_scope: ConfigScope::Local,
                    ..
                }
            )),
            _ => unreachable!(),
        }
    }
}

#[test]
fn malformed_effective_mounts_fail_without_touching_desired_rows() {
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    publish_lock(&repo, &[("vendor/nested/file.bin", 'a')]);
    let mut project = Config::default();
    project.mounts.by_name.insert(
        MountName::from_string("parent".to_string()),
        mount_config("vendor"),
    );
    project.mounts.by_name.insert(
        MountName::from_string("child".to_string()),
        mount_config("vendor/nested"),
    );
    repo.write_scoped_config_fixture(&project, ConfigScope::Project)
        .unwrap();

    let source = source_repo(&[]);
    let update = MountRequest::Update(MountUpdateRequest {
        name: "parent".into(),
        location: Some(GitLocationSpec::from_string(
            source.path().display().to_string(),
        )),
        ..update_fields(Some("other"))
    });
    let remove = |detach_only| MountRequest::Remove {
        name: "parent".into(),
        detach_only,
        scope: ConfigScope::Project,
    };
    for request in [MountRequest::List, update, remove(false)] {
        let error = mount(&repo, request, &NoopProgress).unwrap_err();
        assert!(matches!(
            error,
            MountError::Repository(source)
                if matches!(*source, RepositoryError::InvalidEffectiveMounts(_))
        ));
        assert_eq!(
            repo.load_config_scoped(ConfigScope::Project).unwrap(),
            project
        );
        assert_eq!(desired_paths(&repo), [gp("vendor/nested/file.bin")]);
    }
    // Detaching the parent repairs the overlap without deleting the child's rows.
    mount(&repo, remove(true), &NoopProgress).unwrap();
    assert_eq!(desired_paths(&repo), [gp("vendor/nested/file.bin")]);
}

#[test]
fn detach_only_removes_configuration_but_preserves_owned_rows() {
    let source = source_repo(&[("asset.bin", '1')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    mount(
        &repo,
        add_request(source.path(), Some("vendor"), ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();

    let outcome = mount(
        &repo,
        MountRequest::Remove {
            name: MountName::from_string("vendor".to_string()),
            detach_only: true,
            scope: ConfigScope::Project,
        },
        &NoopProgress,
    )
    .unwrap();
    assert!(matches!(
        outcome,
        MountOutcome::Removed {
            owned_rows: 1,
            detach_only: true,
            ..
        }
    ));
    assert_eq!(desired_paths(&repo), vec![gp("vendor/asset.bin")]);
    assert!(
        repo.load_config_scoped(ConfigScope::Project)
            .unwrap()
            .mounts
            .by_name
            .is_empty()
    );
}

fn source_with_default_remote(source: &std::path::Path) -> Config {
    let remote = RemoteName::from_string("archive".to_string());
    let mut source_config = Config::default();
    source_config.remotes.default = Some(remote.clone());
    source_config.remotes.by_name.insert(
        remote,
        gat_core::endpoint::RemoteUrlTemplate::from_string(test_support_git::file_remote_url(
            source,
        ))
        .into(),
    );
    source_config
}

#[test]
fn mount_reads_configuration_and_rows_from_the_resolved_commit() {
    let source = source_repo(&[("original.bin", 'a')]);
    let checkout = gat_engine::test_support::repository(source.path());
    let head = || {
        let bytes = run_git(source.path(), &["rev-parse", "HEAD"]).stdout;
        gat_core::git::GitCommitId::parse_hex(std::str::from_utf8(&bytes).unwrap().trim()).unwrap()
    };
    let original = head();
    run_git(source.path(), &["branch", "approved"]);
    publish_lock(&checkout, &[("latest.bin", 'b')]);
    checkout
        .write_scoped_config_fixture(
            &source_with_default_remote(source.path()),
            ConfigScope::Project,
        )
        .unwrap();
    commit_all(source.path(), "new lock and default remote");
    let latest = head();
    publish_lock(&checkout, &[("uncommitted.bin", 'c')]);

    for location in [
        source.path().display().to_string(),
        test_support_git::file_remote_url(source.path()),
    ] {
        let dest = git_repo();
        let repo = gat_engine::test_support::repository(dest.path());
        let request = MountAddRequest {
            location: GitLocationSpec::from_string(location),
            revision: Some("approved".into()),
            ..add_fields(source.path(), Some("vendor"), ConfigScope::Project)
        };
        mount(&repo, MountRequest::Add(request), &NoopProgress).unwrap();
        let config = repo.load_config_scoped(ConfigScope::Project).unwrap();
        assert_eq!(config.mounts.by_name["vendor"].rev_lock, Some(original));
        assert!(config.remotes.by_name.is_empty());
        assert_eq!(desired_paths(&repo), [gp("vendor/original.bin")]);

        let request = MountUpdateRequest {
            revision: Some("HEAD".into()),
            ..update_fields(None)
        };
        mount(&repo, MountRequest::Update(request), &NoopProgress).unwrap();
        let config = repo.load_config_scoped(ConfigScope::Project).unwrap();
        assert_eq!(config.mounts.by_name["vendor"].rev_lock, Some(latest));
        assert_eq!(config.routes.by_name["vendor"].remote.as_str(), "archive");
        assert_eq!(desired_paths(&repo), [gp("vendor/latest.bin")]);
    }
}

#[test]
fn mount_recovery_preserves_conflicting_checkouts_and_accepts_replayed_rows() {
    let source = source_repo(&[("a.bin", 'a'), ("b.bin", 'b')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    {
        let _fault = gat_core::fault::armed("mount.journaled");
        let request = add_request(source.path(), Some("root/vendor"), ConfigScope::Project);
        assert!(mount(&repo, request, &NoopProgress).is_err());
    }
    let journal = destination.path().join(".gat/mount-transaction.json");
    let lock = destination.path().join("gat.lock");
    for path in ["root", "root/vendor/file", "root/vendor/b.bin"] {
        let checkout = Lock {
            entries: vec![Entry {
                path: gp(path),
                oid: Oid::from_bytes([7; 32]),
            }],
        }
        .to_string();
        std::fs::write(&lock, &checkout).unwrap();
        assert!(matches!(
            repo.mounts().recover_pending(&NoopProgress),
            Err(gat_engine::MountWorkflowError::RecoveryConflict)
        ));
        assert!(journal.exists());
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), checkout);
        assert!(
            repo.load_config_scoped(ConfigScope::Project)
                .unwrap()
                .mounts
                .by_name
                .is_empty()
        );
    }
    // A previous attempt can have published only some of the shards.
    publish_lock(&repo, &[("root/vendor/b.bin", 'b')]);
    repo.mounts().recover_pending(&NoopProgress).unwrap();
    assert!(!journal.exists());
    assert_eq!(
        desired_paths(&repo),
        [gp("root/vendor/a.bin"), gp("root/vendor/b.bin")]
    );
}

fn interrupted_retarget(fault: &'static str) -> (tempfile::TempDir, Repository) {
    let source = source_repo(&[("a.bin", 'a')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    mount(
        &repo,
        add_request(source.path(), Some("old"), ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();
    let _fault = gat_core::fault::armed(fault);
    let request = MountRequest::Update(update_fields(Some("root/vendor")));
    assert!(mount(&repo, request, &NoopProgress).is_err());
    (destination, repo)
}

#[test]
fn recovery_checks_the_new_target_before_removing_the_old_mount() {
    let (destination, repo) = interrupted_retarget("mount.journaled");
    let config = repo.load_config_scoped(ConfigScope::Project).unwrap();
    publish_lock(&repo, &[("old/a.bin", 'a'), ("root", 'b')]);
    let lock = destination.path().join("gat.lock");
    let before = std::fs::read(&lock).unwrap();
    assert!(matches!(
        repo.mounts().recover_pending(&NoopProgress),
        Err(gat_engine::MountWorkflowError::RecoveryConflict)
    ));
    assert_eq!(std::fs::read(&lock).unwrap(), before);
    assert_eq!(
        repo.load_config_scoped(ConfigScope::Project).unwrap(),
        config
    );

    publish_lock(&repo, &[("old/a.bin", 'a')]);
    repo.mounts().recover_pending(&NoopProgress).unwrap();
    assert_eq!(desired_paths(&repo), [gp("root/vendor/a.bin")]);
}

#[test]
fn recovery_leaves_a_different_checkout_and_its_files_untouched() {
    let (destination, repo) = interrupted_retarget("mount.journaled");
    repo.write_config_fixture(&Default::default()).unwrap();
    publish_lock(&repo, &[("old/user.bin", 'b')]);
    let lock = destination.path().join("gat.lock");
    let before = std::fs::read(&lock).unwrap();
    assert!(matches!(
        repo.mounts().recover_pending(&NoopProgress),
        Err(gat_engine::MountWorkflowError::RecoveryConflict)
    ));
    assert_eq!(std::fs::read(&lock).unwrap(), before);
    assert_eq!(
        repo.load_config_scoped(ConfigScope::Project).unwrap(),
        Default::default()
    );
}

fn assert_recovery_preserves_checkout(repo: &Repository) {
    let configs = || {
        [ConfigScope::Project, ConfigScope::Local]
            .map(|scope| repo.load_config_scoped(scope).unwrap())
    };
    let before = configs();
    let paths = desired_paths(repo);
    assert!(matches!(
        repo.mounts().recover_pending(&NoopProgress),
        Err(gat_engine::MountWorkflowError::RecoveryConflict)
    ));
    assert_eq!(configs(), before);
    assert_eq!(desired_paths(repo), paths);
}

#[test]
fn recovery_rechecks_ownership_before_deleting_and_before_importing() {
    for (fault, name, target) in [
        ("mount.journaled", "vendor", "other"),
        ("mount.config_published", "vendor", "other"),
        ("mount.journaled", "nested", "old/child"),
    ] {
        let (_destination, repo) = interrupted_retarget(fault);
        publish_lock(&repo, &[("old/child/user.bin", 'b')]);
        let mut local = Config::default();
        local
            .mounts
            .by_name
            .insert(name.into(), mount_config(target));
        repo.write_scoped_config_fixture(&local, ConfigScope::Local)
            .unwrap();
        assert_recovery_preserves_checkout(&repo);

        repo.write_scoped_config_fixture(&Config::default(), ConfigScope::Local)
            .unwrap();
        repo.mounts().recover_pending(&NoopProgress).unwrap();
        assert!(desired_paths(&repo).contains(&gp("root/vendor/a.bin")));
    }
}

#[test]
fn recovery_rechecks_lower_priority_mounts_on_add_and_remove() {
    let source = source_repo(&[("a.bin", 'a')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    let mut project = Config::default();
    project
        .mounts
        .by_name
        .insert("vendor".into(), mount_config("data"));
    publish_lock(&repo, &[("data/user.bin", 'b')]);
    {
        let _fault = gat_core::fault::armed("mount.journaled");
        let request = add_request(source.path(), Some("old"), ConfigScope::Local);
        assert!(mount(&repo, request, &NoopProgress).is_err());
    }
    repo.write_config_fixture(&project).unwrap();
    assert_recovery_preserves_checkout(&repo);
    repo.write_config_fixture(&Config::default()).unwrap();
    repo.mounts().recover_pending(&NoopProgress).unwrap();
    assert_eq!(desired_paths(&repo), [gp("data/user.bin"), gp("old/a.bin")]);
    {
        let _fault = gat_core::fault::armed("mount.journaled");
        let request = MountRequest::Remove {
            name: "vendor".into(),
            detach_only: false,
            scope: ConfigScope::Local,
        };
        assert!(mount(&repo, request, &NoopProgress).is_err());
    }
    repo.write_config_fixture(&project).unwrap();
    assert_recovery_preserves_checkout(&repo);
    repo.write_config_fixture(&Config::default()).unwrap();
    repo.mounts().recover_pending(&NoopProgress).unwrap();
    assert_eq!(desired_paths(&repo), [gp("data/user.bin")]);
}

#[test]
fn updates_retry_only_when_the_saved_source_changes_during_preparation() {
    use gat_core::progress::{ProgressOperation, ProgressReporter, ProgressSpec, ProgressTask};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Simulate a checkout while reading the source, before locking the destination.
    // Bound a bad retry without hanging the test or depending on a timer.
    struct DuringLoad<'a> {
        root: &'a std::path::Path,
        replace: Option<&'a Config>,
        loads: AtomicUsize,
    }

    impl ProgressReporter for DuringLoad<'_> {
        fn begin(&self, spec: ProgressSpec) -> ProgressTask {
            if spec.operation() == ProgressOperation::LoadingState {
                let prior = self.loads.fetch_add(1, Ordering::Relaxed);
                assert!(
                    prior < 2 + usize::from(self.replace.is_some()),
                    "source retry loop"
                );
                if prior == 0
                    && let Some(config) = self.replace
                {
                    gat_engine::test_support::repository(self.root)
                        .write_config_fixture(config)
                        .unwrap();
                }
            }
            NoopProgress.begin(spec)
        }
    }

    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    let source = destination.path().join("vendor-src");
    run_git(
        destination.path(),
        &["init", "-q", "-b", "main", "vendor-src"],
    );
    let upstream = gat_engine::test_support::repository(&source);
    publish_lock(&upstream, &[("a.bin", 'd')]);
    commit_all(&source, "committed snapshot");
    let other = source_repo(&[("other.bin", 'b')]);

    let project = |url| {
        let mut project = Config::default();
        project.mounts.by_name.insert(
            "vendor".into(),
            MountConfig {
                url: GitLocationSpec::from_string(url),
                ..mount_config("data")
            },
        );
        project
    };
    let changed = project(other.path().display().to_string());
    for (replace, expected) in [(None, "data/a.bin"), (Some(&changed), "data/other.bin")] {
        repo.write_config_fixture(&project("./vendor-src".into()))
            .unwrap();
        let progress = DuringLoad {
            root: destination.path(),
            replace,
            loads: AtomicUsize::new(0),
        };
        mount(&repo, MountRequest::Update(update_fields(None)), &progress).unwrap();
        assert_eq!(desired_paths(&repo), [gp(expected)]);
        if replace.is_none() {
            assert_eq!(
                repo.load_config_scoped(ConfigScope::Project)
                    .unwrap()
                    .mounts
                    .by_name["vendor"]
                    .url
                    .as_location_str(),
                "vendor-src"
            );
        }
    }
}

#[test]
fn recovering_removal_preserves_a_mount_when_the_revealed_target_has_a_tracked_parent() {
    let source = source_repo(&[("a.bin", 'a')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    publish_lock(&repo, &[("assets", 'b')]);
    let add = add_request(source.path(), Some("old"), ConfigScope::Local);
    mount(&repo, add, &NoopProgress).unwrap();
    {
        let _fault = gat_core::fault::armed("mount.journaled");
        let request = MountRequest::Remove {
            name: "vendor".into(),
            detach_only: false,
            scope: ConfigScope::Local,
        };
        assert!(mount(&repo, request, &NoopProgress).is_err());
    }

    let mut project = Config::default();
    project
        .mounts
        .by_name
        .insert("vendor".into(), mount_config("assets/models"));
    repo.write_config_fixture(&project).unwrap();
    assert_recovery_preserves_checkout(&repo);

    repo.write_config_fixture(&Config::default()).unwrap();
    repo.mounts().recover_pending(&NoopProgress).unwrap();
    assert_eq!(desired_paths(&repo), [gp("assets")]);
}

#[test]
fn removing_a_local_mount_cannot_expose_a_target_below_a_tracked_file() {
    let source = source_repo(&[("a.bin", 'a')]);
    let destination = git_repo();
    let repo = gat_engine::test_support::repository(destination.path());
    publish_lock(&repo, &[("assets", 'b')]);
    let add = add_request(source.path(), Some("old"), ConfigScope::Local);
    mount(&repo, add, &NoopProgress).unwrap();
    let mut project = Config::default();
    project
        .mounts
        .by_name
        .insert("vendor".into(), mount_config("assets/models"));
    repo.write_config_fixture(&project).unwrap();

    for detach_only in [false, true] {
        let request = MountRequest::Remove {
            name: "vendor".into(),
            detach_only,
            scope: ConfigScope::Local,
        };
        assert!(matches!(
            mount(&repo, request, &NoopProgress),
            Err(MountError::RemovalWouldRevealOwnershipChange { .. })
        ));
        assert_eq!(desired_paths(&repo), [gp("assets"), gp("old/a.bin")]);
    }
}

#[test]
fn removal_can_reveal_overlapping_targets_only_when_it_deletes_the_conflicting_rows() {
    let source = source_repo(&[("child/a.bin", 'a')]);
    for (old, revealed) in [("assets", "assets/child"), ("assets/child", "assets")] {
        let destination = git_repo();
        let repo = gat_engine::test_support::repository(destination.path());
        publish_lock(&repo, &[("other.bin", 'b')]);
        let add = add_request(source.path(), Some(old), ConfigScope::Local);
        mount(&repo, add, &NoopProgress).unwrap();
        let mut project = Config::default();
        project
            .mounts
            .by_name
            .insert("vendor".into(), mount_config(revealed));
        repo.write_config_fixture(&project).unwrap();
        let remove = |detach_only| MountRequest::Remove {
            name: "vendor".into(),
            detach_only,
            scope: ConfigScope::Local,
        };
        assert!(matches!(
            mount(&repo, remove(true), &NoopProgress),
            Err(MountError::RemovalWouldRevealOwnershipChange { .. })
        ));
        let before = desired_paths(&repo);
        assert_eq!(before, [gp(&format!("{old}/child/a.bin")), gp("other.bin")]);
        {
            let _fault = gat_core::fault::armed("mount.journaled");
            assert!(mount(&repo, remove(false), &NoopProgress).is_err());
        }
        assert_eq!(desired_paths(&repo), before);
        repo.mounts().recover_pending(&NoopProgress).unwrap();
        assert_eq!(desired_paths(&repo), [gp("other.bin")]);
    }
}

#[test]
fn recovery_does_not_repeat_deletion_after_publishing_the_new_target() {
    let (_destination, repo) = interrupted_retarget("mount.config_published");
    publish_lock(&repo, &[("old/user.bin", 'b')]);
    repo.mounts().recover_pending(&NoopProgress).unwrap();
    assert_eq!(
        desired_paths(&repo),
        [gp("old/user.bin"), gp("root/vendor/a.bin")]
    );
}

#[test]
fn default_mount_ignores_uncommitted_source_edits() {
    let source = source_repo(&[("committed.bin", 'a')]);
    std::fs::write(source.path().join("gat.yaml"), "invalid: [").unwrap();
    std::fs::remove_file(source.path().join("gat.lock")).unwrap();
    let dest = git_repo();
    let repo = gat_engine::test_support::repository(dest.path());
    mount(
        &repo,
        add_request(source.path(), Some("vendor"), ConfigScope::Project),
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(desired_paths(&repo), [gp("vendor/committed.bin")]);
}

#[test]
fn automatic_setup_imports_reuses_and_can_be_skipped() {
    let source = source_repo(&[("asset.bin", '2')]);
    let source_repo = gat_engine::test_support::repository(source.path());
    let remote = RemoteName::from("archive");
    let source_config = source_with_default_remote(source.path());
    source_repo
        .write_scoped_config_fixture(&source_config, ConfigScope::Project)
        .unwrap();
    commit_all(source.path(), "source config");

    for (existing_name, no_setup, expected_name) in [
        (None, false, "archive"),
        (Some("mirror"), false, "mirror"),
        (Some("archive"), false, "archive-2"),
        (None, true, "archive"),
    ] {
        let destination = git_repo();
        let repo = gat_engine::test_support::repository(destination.path());
        if let Some(name) = existing_name {
            let mut config = Config::default();
            config.remotes.by_name.insert(
                name.into(),
                if name == "archive" {
                    gat_core::endpoint::RemoteUrlTemplate::from_string(format!(
                        "file://{}",
                        destination.path().display()
                    ))
                    .into()
                } else {
                    source_config.remotes.by_name[&remote].clone()
                },
            );
            config.remotes.default = Some(name.into());
            repo.write_config_fixture(&config).unwrap();
        }
        let expected_default = existing_name.map(RemoteName::from);
        let expected_count = if existing_name == Some("archive") {
            2
        } else {
            1
        };
        let request = MountAddRequest {
            no_setup,
            ..add_fields(source.path(), Some("vendor"), ConfigScope::Project)
        };
        mount(&repo, MountRequest::Add(request), &NoopProgress).unwrap();
        let config = repo.load_config().unwrap();
        assert_eq!(config.remotes.default, expected_default);
        if no_setup {
            assert!(config.remotes.by_name.is_empty());
            assert!(config.routes.by_name.is_empty());
        } else {
            assert_eq!(config.remotes.by_name.len(), expected_count);
            assert_eq!(
                config.routes.by_name["vendor"].remote.as_str(),
                expected_name
            );
        }

        mount(
            &repo,
            MountRequest::Update(MountUpdateRequest {
                no_setup: true,
                ..update_fields(None)
            }),
            &NoopProgress,
        )
        .unwrap();
        let after_skip = repo.load_config().unwrap();
        assert_eq!(after_skip.remotes, config.remotes);
        assert_eq!(after_skip.routes, config.routes);

        // Only the initially opted-out case needs setup enabled afterward.
        // The other cases already verified setup during Add and preservation
        // during the skipped Update above.
        if no_setup {
            // An opt-out is invocation-only: a later update can set storage up.
            mount(
                &repo,
                MountRequest::Update(update_fields(None)),
                &NoopProgress,
            )
            .unwrap();
        }
        let config = repo.load_config().unwrap();
        assert_eq!(config.remotes.by_name.len(), expected_count);
        assert_eq!(
            config.routes.by_name["vendor"].remote.as_str(),
            expected_name
        );
        assert_eq!(config.remotes.default, expected_default);
    }
}

/// The project configuration is shared, but a narrower one is not.
#[test]
fn automatic_setup_reuses_only_remotes_visible_wherever_the_mount_is() {
    let source = source_repo(&[("asset.bin", '2')]);
    let source_config = source_with_default_remote(source.path());
    gat_engine::test_support::repository(source.path())
        .write_scoped_config_fixture(&source_config, ConfigScope::Project)
        .unwrap();
    commit_all(source.path(), "source config");
    let definition = &source_config.remotes.by_name[&RemoteName::from("archive")];

    for (local_name, scope, expected, imported) in [
        ("mirror", ConfigScope::Project, "archive", true),
        ("archive", ConfigScope::Project, "archive-2", true),
        ("mirror", ConfigScope::Local, "mirror", false),
    ] {
        let destination = git_repo();
        let repo = gat_engine::test_support::repository(destination.path());
        let mut local = Config::default();
        local
            .remotes
            .by_name
            .insert(local_name.into(), definition.clone());
        repo.write_scoped_config_fixture(&local, ConfigScope::Local)
            .unwrap();

        let request = add_request(source.path(), Some("vendor"), scope);
        mount(&repo, request, &NoopProgress).unwrap();

        let written = repo.load_config_scoped(scope).unwrap();
        assert_eq!(written.routes.by_name["vendor"].remote.as_str(), expected);
        assert_eq!(written.remotes.by_name[expected], *definition);
        assert_eq!(
            imported,
            !repo
                .load_config_scoped(ConfigScope::Local)
                .unwrap()
                .remotes
                .by_name
                .contains_key(expected)
        );
    }
}

#[test]
fn automatic_setup_requires_matching_project_and_effective_remote_urls() {
    let source = source_repo(&[("asset.bin", '2')]);
    let source_config = source_with_default_remote(source.path());
    gat_engine::test_support::repository(source.path())
        .write_scoped_config_fixture(&source_config, ConfigScope::Project)
        .unwrap();
    commit_all(source.path(), "source config");
    let archive = &source_config.remotes.by_name["archive"];
    let empty = tempfile::tempdir().unwrap();
    let other = test_support_git::file_remote_url(empty.path()).into();

    for (name, project, local, expected) in [
        ("mirror", archive, &other, "archive"),
        ("archive", archive, &other, "archive-2"),
        ("mirror", &other, archive, "archive"),
        ("mirror", archive, archive, "mirror"),
    ] {
        let destination = git_repo();
        let repo = gat_engine::test_support::repository(destination.path());
        for (scope, remote) in [(ConfigScope::Project, project), (ConfigScope::Local, local)] {
            let mut config = Config::default();
            config.remotes.by_name.insert(name.into(), remote.clone());
            repo.write_scoped_config_fixture(&config, scope).unwrap();
        }

        let request = add_request(source.path(), Some("vendor"), ConfigScope::Project);
        mount(&repo, request, &NoopProgress).unwrap();

        let written = repo.load_config_scoped(ConfigScope::Project).unwrap();
        let effective = repo.load_config().unwrap();
        assert_eq!(written.remotes.by_name[name], *project);
        assert_eq!(effective.remotes.by_name[name], *local);
        for config in [written, effective] {
            let route = &config.routes.by_name["vendor"];
            assert_eq!(route.remote.as_str(), expected);
            assert_eq!(config.remotes.by_name[&route.remote], *archive);
        }
    }
}

#[test]
fn an_update_replaces_unedited_files_and_a_removal_leaves_them() {
    let source = git_repo();
    let source_repo = gat_engine::test_support::repository(source.path());
    let dest = git_repo();
    let repo = gat_engine::test_support::repository(dest.path());
    let release = |entries: &[(&str, &str)]| {
        let writer = gat_engine::test_support::cache_root(&repo).writer();
        let entries = entries
            .iter()
            .map(|(path, bytes)| Entry {
                path: gp(path),
                oid: writer.ingest(bytes.as_bytes()).unwrap().0.oid,
            })
            .collect();
        source_repo.publish_lock_fixture(&Lock { entries }).unwrap();
        commit_all(source.path(), "release");
    };
    let update = |target| {
        let request = MountRequest::Update(update_fields(target));
        mount(&repo, request, &NoopProgress).unwrap();
    };
    let sync = || {
        let request = gat_command::SyncRequest {
            selection: gat_core::selection::Selection::root().into(),
            force: false,
            dry_run: false,
            trust_state: false,
            fetch: false,
            repair: false,
            remote: None,
            rematerialize: false,
        };
        gat_command::sync(&repo, request, &NoopProgress)
            .unwrap()
            .outcome
    };
    let read = |path: &str| std::fs::read_to_string(dest.path().join(path)).ok();

    release(&[("changed", "one"), ("dropped", "one"), ("edited", "one")]);
    let add = add_request(source.path(), Some("vendor"), ConfigScope::Project);
    mount(&repo, add, &NoopProgress).unwrap();
    assert!(sync().is_clean());
    std::fs::write(dest.path().join("vendor/edited"), "mine").unwrap();

    release(&[("changed", "two"), ("edited", "two")]);
    update(None);
    assert_eq!(sync().conflicts, [gp("vendor/edited")]);
    assert_eq!(read("vendor/changed").as_deref(), Some("two"));
    assert_eq!(read("vendor/dropped"), None);
    assert_eq!(read("vendor/edited").as_deref(), Some("mine"));

    std::fs::write(dest.path().join("vendor/edited"), "two").unwrap();
    assert!(sync().is_clean());
    update(Some("moved"));
    assert!(sync().is_clean());
    assert_eq!(read("vendor/changed"), None);
    assert_eq!(read("moved/changed").as_deref(), Some("two"));

    let remove = MountRequest::Remove {
        name: "vendor".into(),
        detach_only: false,
        scope: ConfigScope::Project,
    };
    mount(&repo, remove, &NoopProgress).unwrap();
    assert!(sync().is_clean());
    assert_eq!(read("moved/changed").as_deref(), Some("two"));
}
