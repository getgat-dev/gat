mod common;

use common::repository;
use gat_command::{
    AddError, AddOutcome, AddRequest, MoveError, MoveOutcome, MoveRequest, RemoveError,
    RemoveOutcome, RemoveRequest, RemovedFiles,
};
use gat_core::config::ConfigScope;
use gat_core::lexical_path::GatPath;
use gat_core::pathspec::{Pathspec, PathspecBase};
use gat_core::progress::NoopProgress;
use gat_engine::{Repository, RepositoryMutationError};

/// A relative argument, as resolved from the repository root.
fn spec(path: impl AsRef<std::path::Path>) -> Pathspec {
    PathspecBase::at_root("repo".into())
        .pathspec(path.as_ref())
        .unwrap()
}

fn add(repo: &Repository, request: AddRequest) -> Result<AddOutcome, AddError> {
    gat_command::add(repo, request, &NoopProgress, &|_| {})
}

fn move_path(repo: &Repository, request: MoveRequest) -> Result<MoveOutcome, MoveError> {
    gat_command::move_path(repo, request, &NoopProgress)
}

fn remove(repo: &Repository, request: RemoveRequest) -> Result<RemoveOutcome, RemoveError> {
    gat_command::remove(repo, request, &NoopProgress)
}

fn configure_mount(repo: &Repository, target: &str, scope: ConfigScope) {
    let mut config = repo.load_config_scoped(scope).unwrap();
    config.mounts.by_name.insert(
        "mounted".into(),
        gat_core::config::MountConfig {
            url: "unused".to_string().into(),
            target: GatPath::parse_canonical(target).unwrap(),
            path: gat_core::lexical_path::GatSubpath::Root,
            rev: None,
            rev_lock: None,
            include: Vec::new(),
            exclude: Vec::new(),
        },
    );
    repo.write_scoped_config_fixture(&config, scope).unwrap();
}

#[test]
fn typed_mutation_requests_share_one_authoritative_repository_path() {
    let (tmp, repo) = repository();
    let routing_before = gat_engine::test_support::policy_compilations();
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();

    let added = add(
        &repo,
        AddRequest {
            paths: vec![spec("a.bin")],
            force: false,
        },
    )
    .unwrap();
    assert_eq!(added.added_count, 1);

    let moved = move_path(
        &repo,
        MoveRequest {
            src: GatPath::normalize("a.bin").unwrap(),
            dst: GatPath::normalize("b.bin").unwrap(),
            force: false,
        },
    )
    .unwrap();
    assert_eq!(moved.src.as_str(), "a.bin");
    assert_eq!(moved.dst.as_str(), "b.bin");

    let removed = remove(
        &repo,
        RemoveRequest {
            paths: vec![spec("b.bin")],
            files: RemovedFiles::Delete,
        },
    )
    .unwrap();
    assert_eq!(
        removed
            .paths
            .iter()
            .map(gat_core::lexical_path::GatPath::as_str)
            .collect::<Vec<_>>(),
        vec!["b.bin"]
    );
    assert!(!tmp.path().join("b.bin").exists());
    assert_eq!(
        gat_engine::test_support::policy_compilations(),
        routing_before,
        "local mutations need mount ownership, not compiled remote routing"
    );
}

#[test]
fn add_reuses_one_cache_session_across_batches_and_skips_it_for_reuse() {
    let (tmp, repo) = repository();
    std::fs::create_dir(tmp.path().join("nested")).unwrap();
    std::fs::write(tmp.path().join("top.bin"), b"top").unwrap();
    std::fs::write(tmp.path().join("nested/child.bin"), b"child").unwrap();
    let request = AddRequest {
        paths: vec![spec("top.bin"), spec("nested")],
        force: false,
    };

    let cache_opens_before = gat_engine::test_support::cache_db_opens();
    let resolutions_before = gat_engine::test_support::cache_location_resolutions();
    let remote_opens_before = gat_engine::test_support::remote_opens();

    let outcome = add(&repo, request.clone()).unwrap();

    assert_eq!(outcome.added_count, 2);
    assert_eq!(
        gat_engine::test_support::cache_db_opens() - cache_opens_before,
        1,
        "one add invocation must reuse one proof client across multiple flushes"
    );
    assert_eq!(
        gat_engine::test_support::cache_location_resolutions() - resolutions_before,
        1,
        "one add invocation must resolve its cache location once"
    );
    assert_eq!(
        gat_engine::test_support::remote_opens(),
        remote_opens_before,
        "local add must not open a remote"
    );

    let materialized = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    assert_eq!(materialized.entries.len(), 2);
    assert!(
        materialized
            .entries
            .iter()
            .any(|entry| entry.path.as_str() == "top.bin")
    );
    assert!(
        materialized
            .entries
            .iter()
            .any(|entry| entry.path.as_str() == "nested/child.bin")
    );

    let cache_opens_before_reuse = gat_engine::test_support::cache_db_opens();
    let second = add(&repo, request).unwrap();

    assert_eq!(second.added_count, 2);
    assert_eq!(
        gat_engine::test_support::cache_db_opens(),
        cache_opens_before_reuse,
        "reuse-only add must not open the proof database"
    );
}

#[cfg(feature = "test-support")]
#[test]
fn add_checks_every_argument_before_it_stores_any_content() {
    let (tmp, repo) = repository();
    std::fs::create_dir(tmp.path().join("nested")).unwrap();
    std::fs::write(tmp.path().join("top.bin"), b"top").unwrap();
    std::fs::write(tmp.path().join("nested/child.bin"), b"child").unwrap();
    let cache_opens = gat_engine::test_support::cache_db_opens();

    for invalid in ["missing.bin", "gat.lock"] {
        let request = AddRequest {
            paths: vec![spec("top.bin"), spec("nested"), spec(invalid)],
            force: false,
        };
        // A window of one stores each file as soon as it is queued.
        let error = gat_command::test_support::add_with_window(
            &repo,
            request,
            std::num::NonZeroUsize::MIN,
            &NoopProgress,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            AddError::NoMatch { .. } | AddError::Path(_)
        ));
        assert_eq!(gat_engine::test_support::cache_db_opens(), cache_opens);
        assert!(!tmp.path().join(".gat/objects").exists());
    }
}

#[test]
fn an_unmatched_pattern_publishes_nothing_and_leaves_queued_files_unstored() {
    let (tmp, repo) = repository();
    std::fs::write(tmp.path().join("top.bin"), b"top").unwrap();
    let request = AddRequest {
        paths: vec![spec("top.bin"), spec("missing*")],
        force: false,
    };
    assert!(matches!(add(&repo, request), Err(AddError::NoMatch { .. })));
    assert!(!tmp.path().join(".gat/objects").exists());
    assert!(!tmp.path().join("gat.lock").exists());
}

#[test]
fn move_reports_the_typed_destination_collision_without_mutating_files() {
    let (tmp, repo) = repository();
    std::fs::write(tmp.path().join("a.bin"), b"source").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"destination").unwrap();
    add(
        &repo,
        AddRequest {
            paths: vec![spec("a.bin")],
            force: false,
        },
    )
    .unwrap();

    let error = move_path(
        &repo,
        MoveRequest {
            src: GatPath::normalize("a.bin").unwrap(),
            dst: GatPath::normalize("b.bin").unwrap(),
            force: false,
        },
    )
    .unwrap_err();

    assert!(matches!(
        error,
        MoveError::Worktree(error)
            if matches!(*error, gat_engine::WorktreeMoveError::DestinationExists { .. })
    ));
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"source");
    assert_eq!(
        std::fs::read(tmp.path().join("b.bin")).unwrap(),
        b"destination"
    );
}

#[test]
fn add_and_move_reject_a_tracked_parent_before_changing_the_repository() {
    let (tmp, repo) = repository();
    let root = tmp.path().join("root");
    let source = tmp.path().join("source");
    std::fs::write(&root, b"tracked").unwrap();
    std::fs::write(&source, b"source").unwrap();
    add(
        &repo,
        AddRequest {
            paths: vec![spec("root"), spec("source")],
            force: false,
        },
    )
    .unwrap();
    let original = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    std::fs::remove_file(&root).unwrap();
    std::fs::create_dir(&root).unwrap();

    let conflict = |error: &RepositoryMutationError| {
        matches!(
            error,
            RepositoryMutationError::DirectoryConflict { ancestor, descendant }
                if ancestor == "root" && descendant == "root/child"
        )
    };
    for force in [false, true] {
        let error = move_path(
            &repo,
            MoveRequest {
                src: GatPath::normalize("source").unwrap(),
                dst: GatPath::normalize("root/child").unwrap(),
                force,
            },
        )
        .unwrap_err();
        assert!(matches!(error, MoveError::RepositoryMutation(error) if conflict(&error)));
        assert_eq!(std::fs::read(&source).unwrap(), b"source");
        assert!(!root.join("child").exists());
    }

    std::fs::write(root.join("child"), b"new").unwrap();
    let error = add(
        &repo,
        AddRequest {
            paths: vec![spec("root/child")],
            force: false,
        },
    )
    .unwrap_err();
    assert!(matches!(error, AddError::RepositoryMutation(error) if conflict(&error)));
    assert_eq!(
        gat_engine::test_support::load_materialized_for_test(&repo).unwrap(),
        original
    );
}

#[test]
fn add_repairs_deleted_cache_objects_and_whole_cache() {
    let (tmp, repo) = repository();
    for name in ["a.bin", "b.bin"] {
        std::fs::write(tmp.path().join(name), b"shared payload").unwrap();
    }
    let request = AddRequest {
        paths: vec![spec("*.bin")],
        force: false,
    };
    add(&repo, request.clone()).unwrap();
    let materialized = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    let cache = gat_engine::test_support::cache_root(&repo);
    let oid = materialized.entries[0].oid;
    let object = cache.object_path_for_test(&oid);
    cache.make_object_writable_for_test(&oid).unwrap();
    std::fs::remove_file(&object).unwrap();
    let repaired = add(&repo, request.clone()).unwrap();
    assert_eq!(repaired.added_count, 2);
    assert_eq!(std::fs::read(&object).unwrap(), b"shared payload");
    cache.make_object_writable_for_test(&oid).unwrap();
    std::fs::remove_dir_all(cache.display_path()).unwrap();
    add(&repo, request).unwrap();
    assert_eq!(std::fs::read(&object).unwrap(), b"shared payload");
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
    let synced = gat_command::sync(
        &repo,
        gat_command::SyncRequest {
            selection: gat_core::selection::Selection::root().into(),
            force: false,
            dry_run: false,
            trust_state: false,
            fetch: false,
            repair: false,
            remote: None,
            rematerialize: false,
        },
        &NoopProgress,
    )
    .unwrap();
    assert!(synced.is_clean());
    assert_eq!(
        std::fs::read(tmp.path().join("a.bin")).unwrap(),
        b"shared payload"
    );
}

#[test]
fn add_counts_overlapping_selectors_once() {
    let (tmp, repo) = repository();
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    for name in ["a.bin", "b.bin"] {
        std::fs::write(tmp.path().join("data").join(name), name).unwrap();
    }
    let outcome = add(
        &repo,
        AddRequest {
            paths: ["data/a.bin", "data", "data/*.bin", "data/b.bin", "data"]
                .map(spec)
                .to_vec(),
            force: false,
        },
    )
    .unwrap();
    assert_eq!(outcome.added_count, 2);
    assert_eq!(
        outcome
            .rows
            .iter()
            .filter_map(|row| row.file_count)
            .sum::<usize>(),
        1
    );
}

#[test]
fn directory_coverage_respects_component_boundaries_and_root() {
    let (tmp, repo) = repository();
    for dir in ["data/inner", "data.old", "other"] {
        let directory = tmp.path().join(dir);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("file"), dir).unwrap();
    }
    let outcome = add(
        &repo,
        AddRequest {
            paths: ["data", "data/inner", "data.old", ".", "other"]
                .map(spec)
                .to_vec(),
            force: false,
        },
    )
    .unwrap();
    assert_eq!(outcome.added_count, 3);
    assert_eq!(
        outcome
            .rows
            .iter()
            .filter_map(|row| row.file_count)
            .collect::<Vec<_>>(),
        [1, 0, 1, 1, 0]
    );
}

#[test]
fn add_counts_ignored_entries_without_entering_pruned_directories() {
    let (tmp, repo) = repository();
    std::fs::write(tmp.path().join(".gatignore"), "*.bin\nblocked/\n").unwrap();
    std::fs::create_dir(tmp.path().join("blocked")).unwrap();
    std::fs::write(tmp.path().join("blocked/unseen.bin"), b"unseen").unwrap();
    for index in (0..20).rev() {
        std::fs::write(tmp.path().join(format!("{index:02}.bin")), b"ignored").unwrap();
    }
    let outcome = add(
        &repo,
        AddRequest {
            paths: vec![spec("**/*.bin")],
            force: false,
        },
    )
    .unwrap();
    assert_eq!(outcome.added_count, 0);
    let ignored = outcome
        .exclusions
        .iter()
        .find(|item| item.reason == gat_engine::AddExclusionReason::GatIgnore)
        .unwrap();
    assert_eq!(ignored.files, 20);
    assert_eq!(ignored.directories, 1);
}

#[test]
fn add_infrastructure_is_unconditional_but_nested_basenames_are_allowed() {
    let (tmp, repo) = repository();
    std::fs::create_dir(tmp.path().join("assets")).unwrap();
    std::fs::write(tmp.path().join("assets/gat.yaml"), b"ordinary").unwrap();
    std::fs::write(tmp.path().join("assets/gat.lock"), b"ordinary").unwrap();
    for path in ["gat.yaml", "gat.lock", ".gat", ".git"] {
        let error = add(
            &repo,
            AddRequest {
                paths: vec![spec(path)],
                force: true,
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            gat_command::AddError::Path(
                gat_engine::WorktreePathError::ForbiddenInfrastructurePath { .. }
            )
        ));
    }
    let outcome = add(
        &repo,
        AddRequest {
            paths: vec![spec("assets")],
            force: true,
        },
    )
    .unwrap();
    assert_eq!(outcome.added_count, 2);
}

#[cfg(feature = "test-support")]
#[test]
fn tiny_windows_bound_explicit_and_directory_preparation() {
    for selection in ["files", "directory", "directories", "globs"] {
        let tmp = test_support_git::empty_git_repo();
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        let paths: Vec<_> = (0..13)
            .map(|index| {
                let directory = format!("data/{index:02}");
                std::fs::create_dir(tmp.path().join(&directory)).unwrap();
                let path = format!("{directory}/file.bin");
                std::fs::write(tmp.path().join(&path), path.as_bytes()).unwrap();
                spec(path)
            })
            .collect();
        let request = AddRequest {
            paths: match selection {
                "files" => paths,
                "directory" => vec![spec("data")],
                "directories" => (0..13)
                    .map(|index| spec(format!("data/{index:02}")))
                    .collect(),
                "globs" => (0..13)
                    .map(|index| spec(format!("data/{index:02}/*.bin")))
                    .collect(),
                _ => unreachable!(),
            },
            force: false,
        };
        let repo = gat_engine::test_support::repository(tmp.path());
        for _ in 0..2 {
            let (result, high_water) = gat_command::test_support::add_with_window(
                &repo,
                request.clone(),
                std::num::NonZeroUsize::new(2).unwrap(),
                &NoopProgress,
            )
            .unwrap();
            assert_eq!(result.added_count, 13);
            assert_eq!(high_water, 2);
        }
    }
}

#[test]
fn add_rejects_nonregular_cache_objects_without_publishing() {
    let (tmp, repo) = repository();
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    let request = AddRequest {
        paths: vec![spec("a.bin")],
        force: false,
    };
    add(&repo, request.clone()).unwrap();
    let entries = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    let cache = gat_engine::test_support::cache_root(&repo);
    let oid = entries.entries[0].oid;
    let path = cache.object_path_for_test(&oid);
    cache.make_object_writable_for_test(&oid).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(add(&repo, request).is_err());
    assert_eq!(
        gat_engine::test_support::load_materialized_for_test(&repo).unwrap(),
        entries
    );
}

#[cfg(feature = "test-support")]
#[test]
fn add_repairs_external_cache_in_many_windows_after_state_loss() {
    let (tmp, repo) = repository();
    let external = tempfile::tempdir().unwrap();
    let mut config = repo.load_config().unwrap();
    config.cache.location = Some(
        gat_core::cache_location::CacheLocation::try_from_path(external.path().to_path_buf())
            .expect("nonempty cache location"),
    );
    repo.write_config_fixture(&config).unwrap();
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    for index in 0..9 {
        std::fs::write(
            tmp.path().join(format!("data/{index}.bin")),
            if index % 2 == 0 {
                b"even".as_slice()
            } else {
                b"odd".as_slice()
            },
        )
        .unwrap();
    }
    let request = AddRequest {
        paths: vec![spec("data")],
        force: false,
    };
    add(&repo, request.clone()).unwrap();
    let entries = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    let cache = gat_engine::test_support::cache_root(&repo);
    let missing = entries.entries[0].oid;
    cache.make_object_writable_for_test(&missing).unwrap();
    std::fs::remove_file(cache.object_path_for_test(&missing)).unwrap();
    std::fs::remove_file(tmp.path().join(".gat/state/state.sqlite3")).unwrap();
    std::fs::write(tmp.path().join("data/1.bin"), b"changed").unwrap();
    std::fs::write(tmp.path().join("data/new.bin"), b"new").unwrap();
    let before = gat_engine::test_support::cache_db_opens();
    let (outcome, high_water) = gat_command::test_support::add_with_window(
        &repo,
        request,
        std::num::NonZeroUsize::new(2).unwrap(),
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(outcome.added_count, 10);
    assert_eq!(high_water, 2);
    assert_eq!(gat_engine::test_support::cache_db_opens() - before, 1);
    let entries = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    for entry in entries.entries {
        assert_eq!(
            std::fs::read(cache.object_path_for_test(&entry.oid)).unwrap(),
            std::fs::read(tmp.path().join(entry.path.as_str())).unwrap()
        );
    }
}

#[test]
fn overlapping_add_selectors_process_each_file_once_but_count_exclusion_matches() {
    let (tmp, repo) = repository();
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    std::fs::write(tmp.path().join(".gatignore"), "ignored.bin\n").unwrap();
    std::fs::write(tmp.path().join("data/ignored.bin"), b"ignored").unwrap();
    let paths = vec![spec("data"), spec("data/*.bin")];
    for bytes in ["first", "first", "changed"] {
        std::fs::write(tmp.path().join("data/good.bin"), bytes).unwrap();
        let result = add(
            &repo,
            AddRequest {
                paths: paths.clone(),
                force: false,
            },
        )
        .unwrap();
        assert_eq!(result.added_count, 1);
        assert_eq!(result.exclusions.len(), 1);
        assert_eq!(result.exclusions[0].files, 2);
    }
    let mut unmatched = paths;
    unmatched.push(spec("data/*.csv"));
    let error = add(
        &repo,
        AddRequest {
            paths: unmatched,
            force: false,
        },
    )
    .unwrap_err();
    assert!(matches!(error, AddError::NoMatch { pattern } if pattern == "data/*.csv"));
}

#[test]
fn nonrecursive_unmatched_glob_is_not_blocked_by_an_ignored_subtree() {
    let (tmp, repo) = repository();
    std::fs::create_dir(tmp.path().join("blocked")).unwrap();
    std::fs::write(tmp.path().join(".gatignore"), "blocked/\n").unwrap();
    std::fs::write(tmp.path().join("blocked/unseen.bin"), b"ignored").unwrap();
    let error = add(
        &repo,
        AddRequest {
            paths: vec![spec("*.bin")],
            force: false,
        },
    )
    .unwrap_err();
    assert!(matches!(error, gat_command::AddError::NoMatch { .. }));
}

#[test]
fn unmatched_glob_does_not_count_an_incompatible_ignored_directory() {
    let (tmp, repo) = repository();
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    std::fs::write(tmp.path().join(".gatignore"), "data/\n").unwrap();
    std::fs::write(tmp.path().join("data/x.bin"), b"ignored").unwrap();
    let error = add(
        &repo,
        AddRequest {
            paths: vec![spec("d?/*.bin")],
            force: false,
        },
    )
    .unwrap_err();
    assert!(matches!(error, gat_command::AddError::NoMatch { pattern } if pattern == "d?/*.bin"));
}

#[test]
fn compatible_ignored_subtrees_still_explain_zero_adds() {
    let (tmp, repo) = repository();
    std::fs::create_dir_all(tmp.path().join("da/nested")).unwrap();
    std::fs::write(tmp.path().join(".gatignore"), "da/\n").unwrap();
    std::fs::write(tmp.path().join("da/nested/x.bin"), b"ignored").unwrap();
    for pattern in ["d?/*.bin", "d[ab]/*.bin", "d?/**/*.bin", "d?/**"] {
        let outcome = add(
            &repo,
            AddRequest {
                paths: vec![spec(pattern)],
                force: false,
            },
        )
        .unwrap();
        assert_eq!(outcome.added_count, 0);
        let ignored = outcome
            .exclusions
            .iter()
            .find(|item| item.reason == gat_engine::AddExclusionReason::GatIgnore)
            .unwrap();
        assert_eq!(ignored.files, 0);
        assert_eq!(ignored.directories, 1);
    }
}

#[test]
fn git_ignore_rules_do_not_narrow_an_add() {
    let (tmp, repo) = repository();
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    std::fs::write(tmp.path().join(".gitignore"), "data/\n*.bin\n").unwrap();
    std::fs::write(tmp.path().join("data/new.bin"), b"new content").unwrap();
    std::fs::write(tmp.path().join("top.bin"), b"top content").unwrap();

    let outcome = add(
        &repo,
        AddRequest {
            paths: vec![spec("**/*.bin")],
            force: false,
        },
    )
    .unwrap();

    assert_eq!(outcome.added_count, 2);
    assert!(outcome.exclusions.is_empty());
}

#[test]
fn remove_mixed_selectors_preserves_argument_order_and_unselected_files() {
    for cached in [false, true] {
        let (tmp, repo) = repository();
        std::fs::create_dir(tmp.path().join("branch")).unwrap();
        let paths = [
            "single",
            "branch/a",
            "branch/b",
            "branch/c",
            "match.log",
            "keep",
        ];
        for path in paths {
            std::fs::write(tmp.path().join(path), path.as_bytes()).unwrap();
        }
        add(
            &repo,
            AddRequest {
                paths: paths.iter().map(spec).collect(),
                force: false,
            },
        )
        .unwrap();
        let removed = remove(
            &repo,
            RemoveRequest {
                paths: ["single", "branch/a", "branch", "*.log", "single", "match.*"]
                    .iter()
                    .map(spec)
                    .collect(),
                files: if cached {
                    RemovedFiles::Keep
                } else {
                    RemovedFiles::Delete
                },
            },
        )
        .unwrap();
        assert_eq!(
            removed
                .paths
                .iter()
                .map(GatPath::as_str)
                .collect::<Vec<_>>(),
            ["single", "branch/a", "branch/b", "branch/c", "match.log"]
        );
        for path in &paths[..5] {
            assert_eq!(tmp.path().join(path).exists(), cached);
        }
        assert_eq!(std::fs::read(tmp.path().join("keep")).unwrap(), b"keep");
        let remaining = remove(
            &repo,
            RemoveRequest {
                paths: vec![spec(".")],
                files: RemovedFiles::Keep,
            },
        )
        .unwrap();
        assert_eq!(remaining.paths, vec![GatPath::normalize("keep").unwrap()]);
    }
}

#[test]
fn add_rechecks_mount_ownership_after_unlocked_preparation() {
    let (tmp, repo) = repository();
    let file = tmp.path().join("root");
    // Only a large file uses the configured strategy that add reports.
    std::fs::File::create(&file)
        .unwrap()
        .set_len(gat_engine::test_support::LARGE_FILE_INGEST_THRESHOLD + 1)
        .unwrap();
    let request = AddRequest {
        paths: vec![spec("root")],
        force: false,
    };

    // The ingest observation runs after preparation, before publication.
    // An empty mount changes ownership without changing the lock or ledger.
    let error = gat_command::add(&repo, request.clone(), &NoopProgress, &|_| {
        configure_mount(&repo, "root/vendor", ConfigScope::Project);
    })
    .unwrap_err();
    assert!(matches!(
        error,
        AddError::RepositoryMutation(error) if matches!(*error, RepositoryMutationError::Stale)
    ));
    assert!(!tmp.path().join("gat.lock").exists());
    assert!(
        gat_engine::test_support::load_materialized_for_test(&repo)
            .unwrap()
            .entries
            .is_empty()
    );
    assert!(file.is_file());
    assert!(matches!(add(&repo, request), Err(AddError::MountOwned(_))));
}

#[test]
fn add_keeps_parent_directories_available_for_an_empty_mount() {
    let (tmp, repo) = repository();
    configure_mount(&repo, "root/vendor", ConfigScope::Project);
    let root = tmp.path().join("root");
    std::fs::write(&root, b"blocking file").unwrap();
    let request = |path| AddRequest {
        paths: vec![spec(path)],
        force: true,
    };
    for path in ["root", "roo?", "."] {
        let error = add(&repo, request(path)).unwrap_err();
        assert!(matches!(
            error,
            AddError::MountOwned(error)
                if error.path == "root" && error.target == "root/vendor"
        ));
    }

    std::fs::remove_file(&root).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("vendor.bin"), b"sibling").unwrap();
    assert_eq!(add(&repo, request("root")).unwrap().added_count, 1);
}

#[test]
fn move_checks_the_projected_files_under_an_empty_mount() {
    let (tmp, repo) = repository();
    configure_mount(&repo, "root/vendor", ConfigScope::Project);
    let source = tmp.path().join("source");
    std::fs::create_dir_all(source.join("vendor")).unwrap();
    std::fs::write(source.join("vendor/file"), b"nested").unwrap();
    std::fs::write(source.join("local"), b"local").unwrap();
    add(
        &repo,
        AddRequest {
            paths: vec![spec("source")],
            force: false,
        },
    )
    .unwrap();
    let move_to_root = |src: &str| {
        move_path(
            &repo,
            MoveRequest {
                src: GatPath::normalize(src).unwrap(),
                dst: GatPath::normalize("root").unwrap(),
                force: true,
            },
        )
    };
    for (src, blocked) in [("source", "root/vendor/file"), ("source/local", "root")] {
        let error = move_to_root(src).unwrap_err();
        assert!(matches!(
            error,
            MoveError::MountOwned(error)
                if error.path == blocked && error.target == "root/vendor"
        ));
        assert!(!tmp.path().join("root").exists());
        assert!(source.join("local").is_file());
        assert!(source.join("vendor/file").is_file());
    }
    // The projected file is a sibling of the mount.
    move_to_root("source/vendor").unwrap();
    assert_eq!(
        std::fs::read(tmp.path().join("root/file")).unwrap(),
        b"nested"
    );
}

#[test]
fn remove_reports_the_first_owned_path_for_the_earliest_selector() {
    let (tmp, repo) = repository();
    let paths = ["mounted/a.bin", "mounted/b.log", "mounted/c.log"];
    std::fs::create_dir(tmp.path().join("mounted")).unwrap();
    for path in paths {
        std::fs::write(tmp.path().join(path), path).unwrap();
    }
    add(
        &repo,
        AddRequest {
            paths: vec![spec("mounted")],
            force: false,
        },
    )
    .unwrap();
    configure_mount(&repo, "mounted", ConfigScope::Project);

    let before = gat_core::lock::test_probes::owned_entries();
    let error = remove(
        &repo,
        RemoveRequest {
            paths: ["**/*.log", "**/*.bin"].into_iter().map(spec).collect(),
            files: RemovedFiles::Keep,
        },
    )
    .unwrap_err();
    assert!(matches!(
        error,
        gat_command::RemoveError::MountOwned(error) if error.path.as_str() == "mounted/b.log"
    ));
    // The error owns its path. No candidate needs a complete owned entry.
    assert_eq!(gat_core::lock::test_probes::owned_entries(), before);
    let mut remaining = Vec::new();
    gat_command::visit_ls_files(
        &repo,
        &gat_command::RequestedSelection::Configured,
        &NoopProgress,
        |entry| {
            remaining.push(entry.into_owned().path);
        },
    )
    .unwrap();
    assert_eq!(
        remaining.iter().map(GatPath::as_str).collect::<Vec<_>>(),
        paths
    );
}

/// Claims `target` for a mount in the shared global scope, as a command in
/// another repository can, once a mutation has read its configuration.
struct MountsMeanwhile<'a>(&'a Repository, &'a str);

impl gat_core::progress::ProgressReporter for MountsMeanwhile<'_> {
    fn begin(&self, spec: gat_core::progress::ProgressSpec) -> gat_core::progress::ProgressTask {
        if spec.operation() == gat_core::progress::ProgressOperation::ResolvingSelection {
            configure_mount(self.0, self.1, ConfigScope::Global);
        }
        NoopProgress.begin(spec)
    }
}

#[test]
fn moves_and_removals_refuse_a_global_mount_that_appears_while_they_prepare() {
    for target in ["file.bin", "moved.bin"] {
        let home = tempfile::tempdir().unwrap();
        let (tmp, _) = repository();
        let repo = gat_engine::test_support::repository_with_home(tmp.path(), home.path());
        let file = tmp.path().join("file.bin");
        std::fs::write(&file, b"payload").unwrap();
        common::add_paths(&repo, &["file.bin".into()]);
        let lock = std::fs::read(tmp.path().join("gat.lock")).unwrap();
        let progress = MountsMeanwhile(&repo, target);

        let stale = if target == "file.bin" {
            let request = RemoveRequest {
                paths: vec![spec("file.bin")],
                files: RemovedFiles::Delete,
            };
            match gat_command::remove(&repo, request, &progress) {
                Err(RemoveError::RepositoryMutation(error)) => error,
                result => panic!("expected a stale removal, got {result:?}"),
            }
        } else {
            let request = MoveRequest {
                src: GatPath::parse_canonical("file.bin").unwrap(),
                dst: GatPath::parse_canonical("moved.bin").unwrap(),
                force: false,
            };
            match gat_command::move_path(&repo, request, &progress) {
                Err(MoveError::RepositoryMutation(error)) => error,
                result => panic!("expected a stale move, got {result:?}"),
            }
        };
        assert!(matches!(*stale, RepositoryMutationError::Stale));
        assert_eq!(std::fs::read(&file).unwrap(), b"payload");
        assert_eq!(std::fs::read(tmp.path().join("gat.lock")).unwrap(), lock);
    }
}

/// Cancels the invocation when a mutation starts to prepare.
struct CancelledMeanwhile(gat_engine::TransferCancellation);

impl gat_core::progress::ProgressReporter for CancelledMeanwhile {
    fn begin(&self, spec: gat_core::progress::ProgressSpec) -> gat_core::progress::ProgressTask {
        use gat_core::progress::ProgressOperation::{Adding, ResolvingSelection};
        if matches!(spec.operation(), Adding | ResolvingSelection) {
            self.0.cancel();
        }
        NoopProgress.begin(spec)
    }
}

#[test]
fn a_mutation_cancelled_while_it_prepares_changes_nothing() {
    use gat_engine::{RepoSnapshotErrorKind, RepositoryStateError};

    let (tmp, repo) = repository();
    std::fs::write(tmp.path().join("file.bin"), b"payload").unwrap();
    std::fs::write(tmp.path().join("new.bin"), b"new payload").unwrap();
    common::add_paths(&repo, &["file.bin".into()]);
    let lock = std::fs::read(tmp.path().join("gat.lock")).unwrap();
    let cancellable = || {
        let invocation = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0]).unwrap();
        let progress = CancelledMeanwhile(invocation.cancellation());
        (invocation.repository_at(tmp.path().to_owned()), progress)
    };

    for path in ["new.bin", "."] {
        let (repo, progress) = cancellable();
        let request = AddRequest {
            paths: vec![spec(path)],
            force: false,
        };
        match gat_command::add(&repo, request, &progress, &|_| {}) {
            Err(AddError::RepositoryState(error)) => {
                assert!(matches!(*error, RepositoryStateError::Cancelled));
            }
            result => panic!("expected a cancelled add, got {result:?}"),
        }
    }
    for files in [RemovedFiles::Keep, RemovedFiles::ForceDelete] {
        let (repo, progress) = cancellable();
        let request = RemoveRequest {
            paths: vec![spec("file.bin")],
            files,
        };
        match gat_command::remove(&repo, request, &progress) {
            Err(RemoveError::Acquisition(error)) => {
                assert_eq!(*error.kind(), RepoSnapshotErrorKind::Cancelled);
            }
            result => panic!("expected a cancelled removal, got {result:?}"),
        }
    }
    let (repo, progress) = cancellable();
    let request = MoveRequest {
        src: GatPath::parse_canonical("file.bin").unwrap(),
        dst: GatPath::parse_canonical("moved.bin").unwrap(),
        force: false,
    };
    match gat_command::move_path(&repo, request, &progress) {
        Err(MoveError::Acquisition(error)) => {
            assert_eq!(*error.kind(), RepoSnapshotErrorKind::Cancelled);
        }
        result => panic!("expected a cancelled move, got {result:?}"),
    }

    assert_eq!(std::fs::read(tmp.path().join("gat.lock")).unwrap(), lock);
    assert_eq!(
        std::fs::read(tmp.path().join("file.bin")).unwrap(),
        b"payload"
    );
    assert!(!tmp.path().join("moved.bin").exists());
}

fn remove_file(repo: &Repository, path: &str, files: RemovedFiles) -> Result<(), RemoveError> {
    let paths = vec![spec(path)];
    remove(repo, RemoveRequest { paths, files }).map(|_| ())
}

#[test]
fn removal_refuses_to_lose_local_edits_before_it_changes_anything() {
    let (tmp, repo) = repository();
    let file = |name: &str| tmp.path().join("data").join(name);
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    for name in ["clean", "gone", "resized", "rewritten"] {
        std::fs::write(file(name), b"payload").unwrap();
    }
    common::add_paths(&repo, &["data".into()]);
    std::fs::remove_file(file("gone")).unwrap();
    std::fs::write(file("resized"), b"longer payload").unwrap();
    std::fs::write(file("rewritten"), b"PAYLOAD").unwrap();
    let lock = std::fs::read(tmp.path().join("gat.lock")).unwrap();

    match remove_file(&repo, "data", RemovedFiles::Delete) {
        Err(RemoveError::LocalEdits { paths }) => assert_eq!(
            paths.iter().map(GatPath::as_str).collect::<Vec<_>>(),
            ["data/resized", "data/rewritten"]
        ),
        result => panic!("expected a refusal, got {result:?}"),
    }
    assert_eq!(std::fs::read(tmp.path().join("gat.lock")).unwrap(), lock);
    assert_eq!(std::fs::read(file("clean")).unwrap(), b"payload");
    assert_eq!(std::fs::read(file("rewritten")).unwrap(), b"PAYLOAD");

    // Unedited and missing files need no force.
    remove_file(&repo, "data/clean", RemovedFiles::Delete).unwrap();
    remove_file(&repo, "data/gone", RemovedFiles::Delete).unwrap();
    remove_file(&repo, "data/resized", RemovedFiles::Keep).unwrap();
    assert_eq!(std::fs::read(file("resized")).unwrap(), b"longer payload");
    remove_file(&repo, "data/rewritten", RemovedFiles::ForceDelete).unwrap();
    assert!(!file("rewritten").exists());
}

/// A lock from Git can be ahead of the files the last sync placed.
#[test]
fn removal_accepts_both_the_locked_and_the_last_placed_content() {
    let (tmp, repo) = repository();
    let file = tmp.path().join("file.bin");
    let lock = tmp.path().join("gat.lock");
    let track = |bytes: &[u8]| {
        std::fs::write(&file, bytes).unwrap();
        common::add_paths(&repo, &["file.bin".into()]);
    };
    track(b"newer");
    let newer = std::fs::read(&lock).unwrap();
    for (content, accepted) in [(b"older", true), (b"newer", true), (b"mine!", false)] {
        track(b"older");
        std::fs::write(&lock, &newer).unwrap();
        std::fs::write(&file, content).unwrap();
        let result = remove_file(&repo, "file.bin", RemovedFiles::Delete);
        assert_eq!(result.is_ok(), accepted, "{result:?}");
        assert_eq!(file.exists(), !accepted);
    }
}

/// The answer depends on the files alone, not on what the cache still holds.
#[test]
fn removal_detects_edits_without_cached_objects() {
    let (tmp, repo) = repository();
    for name in ["a", "b"] {
        std::fs::write(tmp.path().join(name), b"shared").unwrap();
    }
    common::add_paths(&repo, &["a".into(), "b".into()]);
    std::fs::remove_dir_all(tmp.path().join(".gat/objects")).unwrap();
    std::fs::write(tmp.path().join("b"), b"edited").unwrap();
    match remove_file(&repo, ".", RemovedFiles::Delete) {
        Err(RemoveError::LocalEdits { paths }) => {
            assert_eq!(paths, [GatPath::normalize("b").unwrap()]);
        }
        result => panic!("expected a refusal, got {result:?}"),
    }
    assert!(!tmp.path().join(".gat/objects").exists());
    remove_file(&repo, "a", RemovedFiles::Delete).unwrap();
}
