use gat_core::git::{GitCommitId, GitRevisionSpec};
use gat_core::lexical_path::GatPath;
use gat_core::lock::{Entry, Lock, LockShardLevels};
use gat_core::managed_block::Edit;
use gat_core::oid::Oid;
use gat_io::{GatIgnore, GitDiscovery, GitIntegration, GitReader, RepositoryLayout};

mod common;

fn git(root: &std::path::Path, args: &[&str]) {
    test_support_git::run_git(root, args);
}

fn repository() -> tempfile::TempDir {
    test_support_git::empty_git_repo()
}

fn layout(root: &std::path::Path) -> RepositoryLayout {
    RepositoryLayout::at(root.to_path_buf())
}

/// What a derivation that yields nothing beside its mutation returns.
type Derived = Result<(Edit, ()), gat_io::GitIgnoreFileError>;

#[test]
fn local_storage_writers_ignore_their_first_files_without_a_managed_rule() {
    for writer in [
        "state",
        "lock",
        "config",
        "journal",
        "cache",
        "cache-repair",
        "state-repair",
        "cache-proof",
        "cache-sweep",
    ] {
        let temp = repository();
        let layout = layout(temp.path());
        match writer {
            "state" => {
                gat_io::StateStore::open(&layout).unwrap();
            }
            "lock" => {
                gat_io::RepoLock::acquire_repository(&layout).unwrap();
            }
            "config" => gat_io::ConfigStore::save_scope(
                &layout,
                gat_core::config::ConfigScope::Local,
                None,
                &gat_core::config::Config::default(),
            )
            .unwrap(),
            "journal" => gat_io::MountJournal::open(&layout)
                .reset_staged_rows()
                .unwrap(),
            "cache" => {
                layout
                    .resolve_cache_root(None)
                    .writer()
                    .ingest(&b"content"[..])
                    .unwrap();
            }
            "cache-repair" => layout
                .resolve_cache_root(None)
                .maintenance()
                .rebuild_database()
                .unwrap(),
            "state-repair" => gat_io::rebuild_atomically(&layout).unwrap(),
            "cache-sweep" => {
                seed_unprotected_cache_object(temp.path());
                layout
                    .resolve_cache_root(None)
                    .maintenance()
                    .sweep(false, |_| {
                        Ok::<_, std::convert::Infallible>(gat_io::CacheSweepDecision::Delete)
                    })
                    .unwrap()
                    .unwrap();
                assert!(temp.path().join(".gat/objects/cache.sqlite3").is_file());
            }
            "cache-proof" => {
                std::fs::create_dir_all(temp.path().join(".gat/objects")).unwrap();
                let _client = layout.resolve_cache_root(None).open_client();
                assert!(temp.path().join(".gat/objects/cache.sqlite3").is_file());
            }
            _ => unreachable!(),
        }
        assert_eq!(
            std::fs::read(temp.path().join(".gat/.gitignore")).unwrap(),
            b"*\n",
            "{writer}"
        );
        std::fs::write(temp.path().join("visible"), b"visible").unwrap();
        let status = test_support_git::run_git(
            temp.path(),
            &["status", "--porcelain", "--untracked-files=all"],
        );
        assert_eq!(
            String::from_utf8(status.stdout).unwrap(),
            "?? visible\n",
            "{writer}"
        );
        git(temp.path(), &["add", "-A"]);
        let staged = test_support_git::run_git(temp.path(), &["ls-files"]);
        assert_eq!(
            String::from_utf8(staged.stdout).unwrap(),
            "visible\n",
            "{writer}"
        );
    }
}

#[test]
fn read_only_access_and_external_cache_writes_do_not_create_local_storage() {
    let temp = repository();
    let layout = layout(temp.path());
    assert!(
        gat_io::StateStore::open_if_exists(&layout)
            .unwrap()
            .is_none()
    );
    assert!(
        gat_io::MountJournal::open(&layout)
            .read()
            .unwrap()
            .is_none()
    );
    let _client = layout.resolve_cache_root(None).open_client();
    assert!(matches!(
        gat_io::inspect_database(&layout).unwrap(),
        gat_io::StateDatabaseHealth::Absent
    ));
    assert!(matches!(
        layout
            .resolve_cache_root(None)
            .maintenance()
            .inspect_database()
            .unwrap(),
        gat_io::CacheDatabaseHealth::Absent
    ));
    let external = tempfile::tempdir().unwrap();
    layout
        .resolve_cache_root(Some(
            &gat_core::cache_location::CacheLocation::try_from_path(std::path::PathBuf::from(
                external.path().as_os_str(),
            ))
            .expect("nonempty fixture cache path"),
        ))
        .writer()
        .ingest(&b"content"[..])
        .unwrap();
    assert!(!temp.path().join(".gat").exists());
    assert!(!external.path().join(".gitignore").exists());
}

fn seed_unprotected_cache_object(root: &std::path::Path) -> std::path::PathBuf {
    let oid = Oid::from_hex(&"aa".repeat(32)).unwrap();
    let object = root.join(".gat/objects").join(gat_io::object_key_oid(&oid));
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(&object, b"legacy object").unwrap();
    object
}

#[test]
fn cache_sweep_prepares_only_existing_storage_and_never_writes_in_dry_run() {
    let temp = repository();
    let layout = layout(temp.path());
    let cache = layout.resolve_cache_root(None);
    let keep = |_| Ok::<_, std::convert::Infallible>(gat_io::CacheSweepDecision::Keep);
    cache.maintenance().sweep(false, keep).unwrap().unwrap();
    assert!(!temp.path().join(".gat").exists());
    let object = seed_unprotected_cache_object(temp.path());
    cache.maintenance().sweep(false, keep).unwrap().unwrap();
    let uncertain = cache
        .maintenance()
        .sweep(false, |_| {
            Ok::<_, std::convert::Infallible>(gat_io::CacheSweepDecision::Uncertain)
        })
        .unwrap()
        .unwrap();
    assert_eq!(uncertain.uncertain, 1);
    assert!(
        cache
            .maintenance()
            .sweep(false, |_| { Err::<gat_io::CacheSweepDecision, _>(()) })
            .unwrap()
            .is_err()
    );
    cache
        .maintenance()
        .sweep(true, |_| {
            Ok::<_, std::convert::Infallible>(gat_io::CacheSweepDecision::Delete)
        })
        .unwrap()
        .unwrap();
    assert!(!temp.path().join(".gat/.gitignore").exists());
    assert!(!temp.path().join(".gat/objects/cache.sqlite3").exists());
    std::fs::write(temp.path().join(".gat/.gitignore"), b"!keep\n").unwrap();
    assert!(
        cache
            .maintenance()
            .sweep(false, |_| {
                Ok::<_, std::convert::Infallible>(gat_io::CacheSweepDecision::Delete)
            })
            .is_err()
    );
    assert!(object.is_file());
    assert!(!temp.path().join(".gat/objects/cache.sqlite3").exists());
}

#[test]
fn database_readers_fail_before_creating_sidecars_when_protection_is_invalid() {
    let temp = repository();
    let initial = layout(temp.path());
    drop(gat_io::StateStore::open(&initial).unwrap());
    initial
        .resolve_cache_root(None)
        .maintenance()
        .rebuild_database()
        .unwrap();
    let ignore = temp.path().join(".gat/.gitignore");
    std::fs::write(&ignore, b"!keep\n").unwrap();
    let layout = layout(temp.path());
    assert!(gat_io::StateStore::open_if_exists(&layout).is_err());
    assert!(gat_io::inspect_database(&layout).is_err());
    assert!(
        layout
            .resolve_cache_root(None)
            .maintenance()
            .inspect_database()
            .is_err()
    );
    for database in ["state/state.sqlite3", "objects/cache.sqlite3"] {
        for suffix in ["-wal", "-shm"] {
            assert!(
                !temp
                    .path()
                    .join(".gat")
                    .join(format!("{database}{suffix}"))
                    .exists()
            );
        }
    }
    assert_eq!(std::fs::read(ignore).unwrap(), b"!keep\n");
}

#[test]
fn existing_database_readers_protect_sqlite_sidecars_before_opening() {
    for reader in ["state", "state-health", "cache-health"] {
        let temp = repository();
        let initial = layout(temp.path());
        drop(gat_io::StateStore::open(&initial).unwrap());
        initial
            .resolve_cache_root(None)
            .maintenance()
            .rebuild_database()
            .unwrap();
        // Model existing storage that lacks the self-ignore file.
        std::fs::remove_file(temp.path().join(".gat/.gitignore")).unwrap();
        let layout = layout(temp.path());
        match reader {
            "state" => {
                let store = gat_io::StateStore::open_if_exists(&layout)
                    .unwrap()
                    .unwrap();
                assert!(temp.path().join(".gat/state/state.sqlite3-wal").exists());
                drop(store);
            }
            "state-health" => assert!(matches!(
                gat_io::inspect_database(&layout).unwrap(),
                gat_io::StateDatabaseHealth::Healthy { .. }
            )),
            "cache-health" => assert!(matches!(
                layout
                    .resolve_cache_root(None)
                    .maintenance()
                    .inspect_database()
                    .unwrap(),
                gat_io::CacheDatabaseHealth::Healthy
            )),
            _ => unreachable!(),
        }
        assert_eq!(
            std::fs::read(temp.path().join(".gat/.gitignore")).unwrap(),
            b"*\n",
            "{reader}"
        );
        let status = test_support_git::run_git(
            temp.path(),
            &["status", "--porcelain", "--untracked-files=all"],
        );
        assert!(status.stdout.is_empty(), "{reader}");
    }
}

#[test]
fn failed_ignore_initialization_prevents_state_and_cache_publication() {
    let temp = repository();
    let layout = layout(temp.path());
    std::fs::create_dir_all(temp.path().join(".gat/.gitignore")).unwrap();
    assert!(gat_io::StateStore::open(&layout).is_err());
    assert!(gat_io::RepoLock::acquire_repository(&layout).is_err());
    assert!(
        layout
            .resolve_cache_root(None)
            .writer()
            .begin_ingest()
            .is_err()
    );
    assert!(!temp.path().join(".gat/state").exists());
    assert!(!temp.path().join(".gat/objects").exists());
}

#[test]
fn linked_worktrees_ignore_local_storage_independently() {
    let temp = repository();
    git(
        temp.path(),
        &["commit", "--allow-empty", "-q", "-m", "initial"],
    );
    let linked_parent = tempfile::tempdir().unwrap();
    let linked = linked_parent.path().join("linked");
    test_support_git::GitCommand::new(temp.path(), &["worktree", "add", "-q", "-b", "linked"])
        .arg(&linked)
        .run();
    gat_io::StateStore::open(&layout(&linked)).unwrap();
    assert!(!temp.path().join(".gat").exists());
    let status =
        test_support_git::run_git(&linked, &["status", "--porcelain", "--untracked-files=all"]);
    assert!(status.stdout.is_empty());
    gat_io::StateStore::open(&layout(temp.path())).unwrap();
    assert_eq!(
        std::fs::read(temp.path().join(".gat/.gitignore")).unwrap(),
        b"*\n"
    );
}

#[test]
fn layout_binds_reusable_reader_revision_and_snapshot_access() {
    let temp = repository();
    let layout = layout(temp.path());
    let lock = Lock {
        entries: vec![Entry {
            path: GatPath::parse_canonical("data.bin").unwrap(),
            oid: Oid::from_hex(&"a".repeat(64)).unwrap(),
        }],
    };
    common::publish(&layout, &lock, LockShardLevels::FLAT).unwrap();
    git(temp.path(), &["add", "gat.lock"]);
    git(temp.path(), &["commit", "-q", "-m", "persist lock"]);

    let reader = GitReader::open(&layout).unwrap();
    for snapshot in [
        reader.staged_lock_snapshot().unwrap(),
        reader
            .lock_snapshot_at(&GitRevisionSpec::from("HEAD"))
            .unwrap(),
    ] {
        snapshot
            .with_ordered_rows(&gat_core::selection::Selection::root(), |rows| {
                assert_eq!(rows.next(), Some(lock.entries[0].as_borrowed()));
                assert!(rows.next().is_none());
                Ok::<_, gat_io::LockSnapshotError>(())
            })
            .unwrap();
    }
    let expected = test_support_git::GitCommand::new(temp.path(), &["rev-parse", "HEAD"]).run();
    let expected =
        GitCommitId::parse_hex(String::from_utf8(expected.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        gat_io::resolve_commit(&layout, &GitRevisionSpec::from("HEAD")).unwrap(),
        expected
    );
}

#[test]
fn staged_and_committed_shards_reject_misplaced_rows_before_selection() {
    use gat_core::lexical_path::GatSubpath;
    use gat_core::lock::{LockDomainError, LockError, LockShardId, ShardContentIdentity};
    use gat_core::selection::Selection;
    use gat_io::{LockSnapshotError, LockSnapshotErrorKind};
    use std::error::Error as _;

    let temp = repository();
    let levels = LockShardLevels::new(1).unwrap();
    let selected = GatPath::parse_canonical("a.bin").unwrap();
    let misplaced = GatPath::parse_canonical("z.bin").unwrap();
    let id = LockShardId::for_path(&selected, levels);
    assert_ne!(id, LockShardId::for_path(&misplaced, levels));
    let shard = temp.path().join(id.to_canonical_string());
    std::fs::create_dir(temp.path().join("gat.lock")).unwrap();
    let text = format!(
        "{0}\n{1}\ta.bin\n{1}\tz.bin\n",
        gat_core::lock::VERSION,
        "a".repeat(64)
    );
    std::fs::write(shard, text).unwrap();
    test_support_git::commit_all(temp.path(), "misplaced row");

    let reader = GitReader::open(&layout(temp.path())).unwrap();
    let selection = Selection::from_scope_patterns(GatSubpath::Path(selected), vec![], vec![]);
    for snapshot in [
        reader.staged_lock_snapshot().unwrap(),
        reader.lock_snapshot_at(&"HEAD".into()).unwrap(),
    ] {
        let shard = &snapshot.shards()[0];
        let filtered = snapshot.with_ordered_rows::<(), LockSnapshotError>(&selection, |_| {
            panic!("a misplaced row outside the selection must invalidate the shard")
        });
        let changed = snapshot.visit_changed_shard::<LockSnapshotError>(
            shard,
            Some(ShardContentIdentity::hash(b"different")),
            |_| panic!("a changed blob must pass placement validation"),
        );
        for error in [filtered.unwrap_err(), changed.unwrap_err()] {
            assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
            assert!(matches!(
                error.source().and_then(|source| source.downcast_ref::<LockError>()),
                Some(LockError::Domain(LockDomainError::MisplacedShardRow { path, .. }))
                    if path == "z.bin"
            ));
        }
    }
}

#[test]
fn intent_to_add_does_not_stage_a_lock_blob() {
    let temp = repository();
    let root = temp.path();
    let layout = layout(root);
    std::fs::write(root.join("gat.lock"), Lock::default().to_string()).unwrap();

    git(root, &["add", "--intent-to-add", "gat.lock"]);
    assert!(gat_io::LockSnapshot::staged(&layout).unwrap().is_empty());

    git(root, &["add", "gat.lock"]);
    assert_eq!(
        gat_io::LockSnapshot::staged(&layout)
            .unwrap()
            .shards()
            .len(),
        1
    );
}

// Set the Git mode directly so these tests need neither symlink privileges
// nor a filesystem that preserves Unix executable bits.
fn commit_index_entry(root: &std::path::Path, path: &str, mode: &str, revision: &str) {
    let output = test_support_git::run_git(root, &["rev-parse", revision]);
    let oid = String::from_utf8(output.stdout).unwrap();
    let entry = format!("{mode},{},{path}", oid.trim());
    git(root, &["update-index", "--add", "--cacheinfo", &entry]);
    git(root, &["commit", "-q", "-m", mode]);
}

#[test]
fn staged_and_committed_lock_leaves_reject_symlinks_and_gitlinks() {
    use gat_io::{LockError, LockSnapshotErrorKind, OnDiskKind};
    use std::error::Error as _;

    for path in ["gat.lock", "gat.lock/00/00.tsv"] {
        let temp = repository();
        let root = temp.path();
        std::fs::write(root.join("valid"), Lock::default().to_string()).unwrap();
        test_support_git::commit_all(root, "valid lock bytes");
        for (mode, revision, expected) in [
            ("120000", "HEAD:valid", OnDiskKind::Symlink),
            ("160000", "HEAD", OnDiskKind::NotRegularFile),
        ] {
            commit_index_entry(root, path, mode, revision);
            let reader = GitReader::open(&layout(root)).unwrap();
            for result in [
                reader.staged_lock_snapshot(),
                reader.lock_snapshot_at(&"HEAD".into()),
            ] {
                let Err(error) = result else {
                    panic!("{path} with Git mode {mode} must fail snapshot discovery")
                };
                assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
                assert!(matches!(
                    error.source().and_then(|source| source.downcast_ref::<LockError>()),
                    Some(LockError::UnsupportedOnDiskKind { path: actual, kind })
                        if actual == std::path::Path::new(path) && *kind == expected
                ));
            }
        }
    }
}

#[test]
fn sparse_index_lock_directories_match_committed_executable_shards() {
    let temp = repository();
    let root = temp.path();
    std::fs::write(root.join("valid"), Lock::default().to_string()).unwrap();
    test_support_git::commit_all(root, "valid lock bytes");
    commit_index_entry(root, "gat.lock/00/00.tsv", "100755", "HEAD:valid");
    git(
        root,
        &["sparse-checkout", "init", "--cone", "--sparse-index"],
    );

    let reader = GitReader::open(&layout(root)).unwrap();
    let staged = reader.staged_lock_snapshot().unwrap();
    let committed = reader.lock_snapshot_at(&"HEAD".into()).unwrap();
    assert_eq!(staged.shards(), committed.shards());
    assert_eq!(staged.shards().len(), 1);
    assert_eq!(staged.shards()[0].id, "gat.lock/00/00.tsv");
}

#[test]
fn staged_lock_rejects_unmerged_shards_but_ignores_unrelated_conflicts() {
    let temp = repository();
    let root = temp.path();
    let id = gat_core::lock::LockShardId::for_path(
        &GatPath::parse_canonical("a.bin").unwrap(),
        LockShardLevels::new(1).unwrap(),
    );
    std::fs::create_dir(root.join("gat.lock")).unwrap();
    for token in ["a", "b", "c"] {
        let text = format!("{}\n{}\ta.bin\n", gat_core::lock::VERSION, token.repeat(64));
        std::fs::write(root.join(id.to_canonical_string()), text).unwrap();
        std::fs::write(root.join("gat.lock.backup"), token).unwrap();
        test_support_git::commit_all(root, token);
    }
    // Populate stages 1, 2 and 3 without writing conflict markers to the worktree.
    git(root, &["read-tree", "-m", "HEAD~2", "HEAD", "HEAD^"]);
    let layout = layout(root);
    let error = gat_io::LockSnapshot::staged(&layout).err().unwrap();
    assert_eq!(error.kind(), gat_io::LockSnapshotErrorKind::UnmergedIndex);

    git(root, &["add", "gat.lock"]);
    let snapshot = gat_io::LockSnapshot::staged(&layout).unwrap();
    assert_eq!(snapshot.shards().len(), 1);
    assert_eq!(snapshot.shards()[0].id, id);
}

#[test]
fn committed_malformed_shard_identity_retains_the_semantic_source() {
    let temp = repository();
    let layout = layout(temp.path());
    let shard = temp.path().join("gat.lock").join("AB.tsv");
    std::fs::create_dir_all(shard.parent().unwrap()).unwrap();
    std::fs::write(&shard, b"").unwrap();
    git(temp.path(), &["add", "gat.lock"]);
    git(
        temp.path(),
        &["commit", "-q", "-m", "persist malformed lock"],
    );

    let Err(error) = GitReader::open(&layout)
        .unwrap()
        .lock_snapshot_at(&GitRevisionSpec::from("HEAD"))
    else {
        panic!("malformed shard identity must fail snapshot loading")
    };
    assert_eq!(error.kind(), gat_io::LockSnapshotErrorKind::InvalidSnapshot);
    assert!(
        std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<gat_core::lock::LockShardIdError>())
            .is_some()
    );
}

#[test]
fn gatignore_recognizes_a_byte_order_mark_only_at_the_start_of_the_file() {
    let temp = repository();
    std::fs::write(
        temp.path().join(".gatignore"),
        "\u{feff}first\n\u{feff}second\n",
    )
    .unwrap();
    let ignore = GatIgnore::load(&layout(temp.path())).unwrap();
    let ignored = |path| ignore.is_ignored(&GatPath::parse_canonical(path).unwrap());
    assert!(ignored("first"));
    assert!(!ignored("\u{feff}first"));
    assert!(!ignored("second"));
    assert!(ignored("\u{feff}second"));
}

#[test]
fn gatignore_preserves_significant_whitespace_and_escapes() {
    let temp = repository();
    std::fs::write(
        temp.path().join(".gatignore"),
        " secret\r\ntrailing\\ \r\nfile\r\n !file\r\n#comment\r\n",
    )
    .unwrap();
    let ignore = GatIgnore::load(&layout(temp.path())).unwrap();
    let ignored = |path| ignore.is_ignored(&GatPath::parse_canonical(path).unwrap());
    assert!(ignored(" secret"));
    assert!(!ignored("secret"));
    assert!(ignored("trailing "));
    assert!(!ignored("trailing"));
    assert!(ignored("file"));
    assert!(ignored(" !file"));
    assert!(!ignored("#comment"));
}

#[test]
fn layout_binds_discovery_ignore_integration_and_gitignore_access() {
    let temp = repository();
    let layout = layout(temp.path());
    std::fs::write(temp.path().join("tracked.bin"), b"tracked").unwrap();
    std::fs::write(temp.path().join(".gatignore"), "ignored.bin\n").unwrap();
    git(temp.path(), &["add", "tracked.bin"]);

    let tracked = GatPath::parse_canonical("tracked.bin").unwrap();
    assert!(GitDiscovery::open(&layout).unwrap().is_tracked(&tracked));
    let ignore = GatIgnore::load(&layout).unwrap();
    assert!(ignore.is_ignored(&GatPath::parse_canonical("ignored.bin").unwrap()));
    assert!(!ignore.is_ignored(&tracked));

    let integration = GitIntegration::open(&layout).unwrap();
    integration
        .set_merge_attributes(gat_io::MergeAttributes {
            lock: true,
            gitignore: true,
        })
        .unwrap();
    assert!(
        std::fs::read_to_string(temp.path().join(".git/info/attributes"))
            .unwrap()
            .contains("/gat.lock merge=gat-lock")
    );

    let (update, ()) = gat_io::mutate_gitignore(&layout, None, |_| {
        Derived::Ok((Edit::Replace("user-rule\n".to_string()), ()))
    })
    .unwrap();
    assert!(update.changed());
    assert_eq!(
        gat_io::read_gitignore(&layout).unwrap().as_deref(),
        Some("user-rule\n")
    );
}

#[test]
fn linked_worktree_git_integration_uses_the_common_git_directory() {
    let temp = repository();
    std::fs::write(temp.path().join("tracked"), b"tracked").unwrap();
    git(temp.path(), &["add", "tracked"]);
    git(temp.path(), &["commit", "-q", "-m", "initial"]);
    let linked_parent = tempfile::tempdir().unwrap();
    let linked = linked_parent.path().join("linked");
    test_support_git::GitCommand::new(temp.path(), &["worktree", "add", "-q", "-b", "linked"])
        .arg(&linked)
        .run();

    let layout = layout(&linked);
    GitIntegration::open(&layout)
        .unwrap()
        .set_merge_attributes(gat_io::MergeAttributes {
            lock: true,
            gitignore: false,
        })
        .unwrap();

    assert!(
        std::fs::read_to_string(temp.path().join(".git/info/attributes"))
            .unwrap()
            .contains("/gat.lock merge=gat-lock")
    );
    assert!(!linked.join(".git/info/attributes").exists());
}

#[test]
fn invalid_repository_errors_retain_the_requested_root() {
    let temp = tempfile::tempdir().unwrap();
    let layout = layout(temp.path());

    let Err(reader_error) = GitReader::open(&layout) else {
        panic!("non-repository must not open")
    };
    assert_eq!(reader_error.path(), temp.path());

    let discovery_error = GitDiscovery::open(&layout).unwrap_err();
    assert_eq!(discovery_error.root(), temp.path());
}

#[test]
fn gitignore_mutation_retries_when_a_regular_file_appears_after_observation() {
    let temp = repository();
    let layout = layout(temp.path());
    let gitignore = temp.path().join(".gitignore");
    let mut calls = 0;
    let (update, ()) = gat_io::mutate_gitignore(&layout, None, |contents| {
        calls += 1;
        if calls == 1 {
            assert!(contents.is_empty());
            // Simulate another writer between observation and revalidation.
            std::fs::write(&gitignore, "user-rule\n").unwrap();
        }
        Derived::Ok((Edit::Replace(format!("{contents}managed-rule\n")), ()))
    })
    .unwrap();
    assert!(update.changed());
    assert_eq!(calls, 2);
    assert_eq!(
        std::fs::read_to_string(&gitignore).unwrap(),
        "user-rule\nmanaged-rule\n"
    );
}

#[test]
fn gitignore_mutation_rejects_a_directory_that_appears_after_observation() {
    let temp = repository();
    let layout = layout(temp.path());
    let gitignore = temp.path().join(".gitignore");
    let error = gat_io::mutate_gitignore(&layout, None, |_| {
        std::fs::create_dir(&gitignore).unwrap();
        Derived::Ok((Edit::Replace("managed-rule\n".into()), ()))
    })
    .err()
    .unwrap();
    assert!(matches!(
        error,
        gat_io::GitIgnoreFileError::NotRegularFile { .. }
    ));
    assert!(gitignore.is_dir());
}

#[test]
#[cfg(unix)]
fn gitignore_mutation_never_replaces_or_removes_a_newly_appeared_symlink() {
    for dangling in [false, true] {
        for remove in [false, true] {
            let temp = repository();
            let layout = layout(temp.path());
            let gitignore = temp.path().join(".gitignore");
            let target = temp.path().join("user-file");
            if !dangling {
                std::fs::write(&target, b"user data").unwrap();
            }
            let error = gat_io::mutate_gitignore(&layout, None, |_| {
                std::os::unix::fs::symlink(&target, &gitignore).unwrap();
                Derived::Ok((
                    if remove {
                        Edit::Remove
                    } else {
                        Edit::Replace("managed-rule\n".into())
                    },
                    (),
                ))
            })
            .err()
            .unwrap();
            assert!(matches!(
                error,
                gat_io::GitIgnoreFileError::NotRegularFile { .. }
            ));
            assert_eq!(std::fs::read_link(&gitignore).unwrap(), target);
            if dangling {
                assert!(!target.exists());
            } else {
                assert_eq!(std::fs::read(&target).unwrap(), b"user data");
            }
        }
    }
}
