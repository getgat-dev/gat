use std::collections::BTreeMap;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use gat_core::cache_location::CacheLocation;
use gat_core::endpoint::RemoteUrlTemplate;
use gat_core::git::{GitRevisionSpec, GitTimestamp};
use gat_core::git_location::GitLocationSpec;
use gat_core::history::{HistoryRoot, HistorySelection, HistoryTraversal, TimeWindow};
use gat_core::lexical_path::GatPath;
use gat_core::lock::LockShardLevels;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::test_support::RecordingProgress;
use gat_core::progress::{NoopProgress, ProgressActivity, ProgressOperation, ProgressReporter};
use gat_engine::test_support::repository;
use gat_engine::{GcDecision, GcError, GcOptions, GcRepositoryFailureKind, Repository};
use gat_io::{CacheRoot, LockStore, RemoteClient, RepositoryLayout, object_key_oid};

fn cache_root(repo: &Repository) -> CacheRoot {
    gat_engine::test_support::cache_root(repo)
}

#[test]
fn explicit_repository_union_and_history_selection_match_for_both_targets() {
    gat_engine::initialize_backends();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    for remote_target in [false, true] {
        let storage = tempfile::tempdir().unwrap();
        let current = test_repo();
        let repo = repository(current.path());
        let remote_name = if remote_target {
            Some(use_remote(&repo, storage.path()))
        } else {
            use_shared_cache(&repo, storage.path());
            None
        };
        let current_oid = track(&repo, current.path(), "current.bin", b"current");
        let peer = test_repo();
        let peer_repo = repository(peer.path());
        let old = track(&peer_repo, peer.path(), "old.bin", b"old");
        commit_all(peer.path(), "old");
        untrack(&peer_repo, peer.path(), "old.bin");
        let tip = track(&peer_repo, peer.path(), "tip.bin", b"tip");
        commit_all(peer.path(), "tip");
        let uncommitted = track(&peer_repo, peer.path(), "uncommitted.bin", b"uncommitted");
        let second = test_repo();
        let second_repo = repository(second.path());
        let second_oid = track(&second_repo, second.path(), "second.bin", b"second");
        commit_all(second.path(), "second");
        let unseen = track(&second_repo, second.path(), "unseen.bin", b"unseen");
        let remote = remote_name.as_ref().map(|_| remote_for(&repo));
        // Reuse the repository history, restoring the swept inventory before
        // each selection so every mode starts with the same six objects.
        for mode in ["no-history", "tips", "all-history"] {
            let full_history = mode == "all-history";
            for (oid, bytes) in [
                (current_oid, b"current".as_slice()),
                (old, b"old"),
                (tip, b"tip"),
                (uncommitted, b"uncommitted"),
                (second_oid, b"second"),
                (unseen, b"unseen"),
            ] {
                if let Some(remote) = &remote {
                    remote.write(&object_key_oid(&oid), bytes).unwrap();
                } else {
                    assert_eq!(
                        cache_root(&repo)
                            .writer()
                            .ingest(std::io::Cursor::new(bytes))
                            .unwrap()
                            .0
                            .oid,
                        oid
                    );
                }
            }
            let peer_location = GitLocationSpec::from_string(peer.path().display().to_string());
            let repositories = [
                peer_location.clone(),
                peer_location,
                GitLocationSpec::from_string(test_support_git::file_remote_url(second.path())),
            ];
            let history = if full_history {
                HistorySelection::conservative_default()
            } else {
                HistorySelection::new(vec![HistoryRoot::Head], HistoryTraversal::Tips)
            };
            let report = repo
                .garbage_collect(
                    &GcOptions {
                        repositories: &repositories,
                        dry_run: false,
                        unsafe_override: remote_target,
                        remote: remote_name.as_ref(),
                        history: (mode != "no-history").then_some(&history),
                    },
                    &NoopProgress,
                )
                .unwrap();
            assert_eq!(report.deleted(), if full_history { 1 } else { 2 });
            for (oid, expected) in [
                (current_oid, true),
                (old, full_history),
                (tip, true),
                (uncommitted, true),
                (second_oid, true),
                (unseen, false),
            ] {
                let present = if let Some(remote) = &remote {
                    remote.exists(&object_key_oid(&oid)).unwrap()
                } else {
                    cache_root(&repo).presence().contains(&oid)
                };
                assert_eq!(
                    present, expected,
                    "remote={remote_target}, history={full_history}, oid={oid}"
                );
            }
        }
    }
}

/// An interrupted push leaves a staging file that no lock can reference, so
/// collection reclaims it independently of the keep set.
#[test]
fn remote_gc_reclaims_abandoned_uploads_only_when_deleting() {
    gat_engine::initialize_backends();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let storage = tempfile::tempdir().unwrap();
    let current = test_repo();
    let repo = repository(current.path());
    let name = use_remote(&repo, storage.path());
    let shard = storage.path().join("blake3/00/00");
    std::fs::create_dir_all(&shard).unwrap();
    let abandoned = shard.join(".gat-upload-abandoned");
    let month = std::time::Duration::from_hours(30 * 24);
    std::fs::File::create(&abandoned)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - month)
        .unwrap();
    let live = shard.join(".gat-upload-live");
    std::fs::write(&live, b"partial").unwrap();
    for dry_run in [true, false] {
        let report = repo
            .garbage_collect(
                &GcOptions {
                    repositories: &[],
                    dry_run,
                    unsafe_override: true,
                    remote: Some(&name),
                    history: None,
                },
                &NoopProgress,
            )
            .unwrap();
        assert_eq!((report.candidates, report.abandoned_uploads), (0, 1));
        assert_eq!(abandoned.exists(), dry_run);
        assert!(live.exists());
    }
}

#[test]
fn explicit_repository_failures_are_deduplicated_and_dry_runs_are_uncertain() {
    gat_engine::initialize_backends();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    for remote_target in [false, true] {
        let storage = tempfile::tempdir().unwrap();
        let current = test_repo();
        let repo = repository(current.path());
        let remote_name = remote_target.then(|| use_remote(&repo, storage.path()));
        let orphan = cache_root(&repo)
            .writer()
            .ingest(std::io::Cursor::new(b"orphan"))
            .unwrap()
            .0
            .oid;
        let remote = remote_name.as_ref().map(|_| remote_for(&repo));
        if let Some(remote) = &remote {
            remote.write(&object_key_oid(&orphan), b"orphan").unwrap();
        }
        let missing =
            GitLocationSpec::from_string(current.path().join("missing").display().to_string());
        let repositories = [missing.clone(), missing];
        let mut options = GcOptions {
            repositories: &repositories,
            dry_run: true,
            unsafe_override: false,
            remote: remote_name.as_ref(),
            history: None,
        };
        let report = repo.garbage_collect(&options, &NoopProgress).unwrap();
        assert_eq!(report.deleted(), 0);
        assert_eq!(report.candidates, 1);
        assert_eq!(report.decision(), GcDecision::ProtectUncertain);
        assert_eq!(
            report.incomplete_repositories,
            [GcRepositoryFailureKind::Unavailable]
        );
        options.dry_run = false;
        let error = repo.garbage_collect(&options, &NoopProgress).unwrap_err();
        if remote_target {
            assert!(
                matches!(&error, GcError::RemoteDeletionRequiresUnsafe { name } if Some(name) == remote_name.as_ref())
            );
        } else {
            assert!(matches!(error, GcError::IncompleteKeepSet { .. }));
        }
        assert!(cache_root(&repo).presence().contains(&orphan));
        if let Some(remote) = &remote {
            assert!(remote.exists(&object_key_oid(&orphan)).unwrap());
        }
        options.unsafe_override = true;
        let report = repo.garbage_collect(&options, &NoopProgress).unwrap();
        assert_eq!(report.deleted(), 1);
        assert_eq!(report.decision(), GcDecision::DeleteUncertain);
        assert_eq!(
            report.incomplete_repositories,
            [GcRepositoryFailureKind::Unavailable]
        );
    }
}

fn git(dir: &Path, args: &[&str]) {
    test_support_git::run_git(dir, args);
}

fn test_repo() -> tempfile::TempDir {
    let temp = test_support_git::empty_git_repo();
    git(temp.path(), &["config", "core.autocrlf", "false"]);
    std::fs::write(temp.path().join(".git/info/exclude"), ".gat/\n").unwrap();
    commit_all(temp.path(), "initial");
    temp
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
}

fn commit_all_at(dir: &Path, message: &str, seconds: i64) {
    git(dir, &["add", "-A"]);
    let date = format!("@{seconds} +0000");
    test_support_git::GitCommand::new(dir, &["commit", "-q", "--allow-empty", "-m", message])
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .run();
}

fn track(repo: &Repository, root: &Path, path: &str, bytes: &[u8]) -> Oid {
    std::fs::write(root.join(path), bytes).expect("write tracked fixture");
    let oid = cache_root(repo)
        .writer()
        .ingest(std::io::Cursor::new(bytes))
        .expect("ingest fixture")
        .0
        .oid;
    let layout = RepositoryLayout::at(root.to_path_buf());
    let mut lock = LockStore::load_repository(&layout).expect("load lock");
    lock.upsert(GatPath::normalize(path).expect("canonical path"), oid);
    repo.publish_lock_fixture(&lock).expect("save lock");
    oid
}

fn untrack(repo: &Repository, root: &Path, path: &str) {
    let layout = RepositoryLayout::at(root.to_path_buf());
    let mut lock = LockStore::load_repository(&layout).expect("load lock");
    let path = GatPath::parse_canonical(path).expect("canonical path");
    lock.entries.retain(|entry| entry.path != path);
    repo.publish_lock_fixture(&lock).expect("save lock");
    let _ = std::fs::remove_file(root.join(path.as_str()));
}

fn head(dir: &Path) -> String {
    let output = test_support_git::run_git(dir, &["rev-parse", "HEAD"]);
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn collect(
    repo: &Repository,
    history: &HistorySelection,
    dry_run: bool,
    unsafe_override: bool,
    remote: Option<&RemoteName>,
    progress: &dyn ProgressReporter,
) -> Result<gat_engine::GcReport, GcError> {
    repo.garbage_collect(
        &GcOptions {
            repositories: &[],
            dry_run,
            unsafe_override,
            remote,
            history: Some(history),
        },
        progress,
    )
}

fn use_shared_cache(repo: &Repository, path: &Path) {
    let mut config = repo
        .load_config_scoped(gat_core::config::ConfigScope::Project)
        .expect("load project config");
    config.cache.location =
        Some(CacheLocation::try_from_path(path.to_path_buf()).expect("nonempty cache location"));
    repo.write_scoped_config_fixture(&config, gat_core::config::ConfigScope::Project)
        .expect("save project config");
}

fn use_remote(repo: &Repository, remote_root: &Path) -> RemoteName {
    let name = RemoteName::from_string("origin".to_string());
    let mut config = repo
        .load_config_scoped(gat_core::config::ConfigScope::Project)
        .expect("load project config");
    config.remotes.default = Some(name.clone());
    config.remotes.by_name.insert(
        name.clone(),
        RemoteUrlTemplate::from_string(test_support_git::file_remote_url(remote_root)).into(),
    );
    repo.write_scoped_config_fixture(&config, gat_core::config::ConfigScope::Project)
        .expect("save project config");
    name
}

fn remote_for(repo: &Repository) -> RemoteClient {
    let config = repo.load_config().expect("load effective config");
    let name = config.remotes.default.as_ref().expect("default remote");
    let remote = config.remotes.by_name.get(name).expect("configured remote");
    RemoteClient::open_for_test(remote.url.as_template_str()).expect("open remote")
}

#[test]
fn tips_and_depth_bound_the_history_kept_by_gc() {
    let temp = test_repo();
    let repo = repository(temp.path());
    let oldest = track(&repo, temp.path(), "oldest.bin", b"oldest");
    commit_all(temp.path(), "add oldest");
    untrack(&repo, temp.path(), "oldest.bin");
    commit_all(temp.path(), "remove oldest");
    let middle = track(&repo, temp.path(), "middle.bin", b"middle");
    commit_all(temp.path(), "add middle");
    let newest = track(&repo, temp.path(), "newest.bin", b"newest");
    commit_all(temp.path(), "add newest");
    let revision = GitRevisionSpec::from(head(temp.path()));

    collect(
        &repo,
        &HistorySelection::new(
            vec![HistoryRoot::Revision(revision.clone())],
            HistoryTraversal::Ancestors {
                per_root: NonZeroUsize::new(2),
            },
        ),
        false,
        false,
        None,
        &NoopProgress,
    )
    .unwrap();

    assert!(!cache_root(&repo).presence().contains(&oldest));
    assert!(cache_root(&repo).presence().contains(&middle));
    assert!(cache_root(&repo).presence().contains(&newest));

    let old_again = cache_root(&repo)
        .writer()
        .ingest(std::io::Cursor::new(b"oldest"))
        .unwrap()
        .0
        .oid;
    collect(
        &repo,
        &HistorySelection::new(
            vec![HistoryRoot::Revision(revision)],
            HistoryTraversal::Tips,
        ),
        false,
        false,
        None,
        &NoopProgress,
    )
    .unwrap();
    assert!(!cache_root(&repo).presence().contains(&old_again));
}

#[test]
fn depth_is_consumed_before_time_filtering() {
    let temp = test_repo();
    let repo = repository(temp.path());
    let ancient = track(&repo, temp.path(), "ancient.bin", b"ancient");
    commit_all_at(temp.path(), "add ancient", 1_000);
    untrack(&repo, temp.path(), "ancient.bin");
    commit_all_at(temp.path(), "remove ancient", 500);
    let newest = track(&repo, temp.path(), "newest.bin", b"newest");
    commit_all_at(temp.path(), "add newest", 1_500);

    collect(
        &repo,
        &HistorySelection {
            time: TimeWindow::new(Some(GitTimestamp::from(900)), None).unwrap(),
            ..HistorySelection::new(
                vec![HistoryRoot::Revision(GitRevisionSpec::from(head(
                    temp.path(),
                )))],
                HistoryTraversal::Ancestors {
                    per_root: NonZeroUsize::new(2),
                },
            )
        },
        false,
        false,
        None,
        &NoopProgress,
    )
    .unwrap();

    assert!(!cache_root(&repo).presence().contains(&ancient));
    assert!(cache_root(&repo).presence().contains(&newest));
}

#[test]
fn all_refs_keeps_custom_commit_refs_and_ignores_blob_refs() {
    let temp = test_repo();
    let repo = repository(temp.path());
    let branch_oid = track(&repo, temp.path(), "branch.bin", b"branch");
    commit_all(temp.path(), "branch");
    let branch_tip = head(temp.path());
    let custom_oid = track(&repo, temp.path(), "custom.bin", b"custom");
    commit_all(temp.path(), "custom");
    let custom_tip = head(temp.path());
    git(
        temp.path(),
        &["update-ref", "refs/custom/kept", &custom_tip],
    );
    git(temp.path(), &["reset", "--hard", &branch_tip]);
    let mut child =
        test_support_git::GitCommand::new(temp.path(), &["hash-object", "-w", "--stdin"])
            .into_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"not a commit")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git hash-object failed");
    let blob = String::from_utf8(output.stdout).unwrap().trim().to_string();
    git(temp.path(), &["update-ref", "refs/custom/blob", &blob]);
    let lock_text = test_support_git::run_git(temp.path(), &["show", "refs/custom/kept:gat.lock"]);
    assert!(
        String::from_utf8(lock_text.stdout)
            .unwrap()
            .contains(&custom_oid.to_string())
    );

    let selection = HistorySelection::new(
        vec![HistoryRoot::AllRefs],
        HistoryTraversal::Ancestors { per_root: None },
    );
    let mut historical = Vec::new();
    repo.visit_history_lock_files::<Box<dyn std::error::Error>>(&selection, |file| {
        historical.extend(file.oids());
        Ok(())
    })
    .unwrap();
    assert!(historical.contains(&custom_oid));

    collect(&repo, &selection, false, false, None, &NoopProgress).unwrap();

    assert!(cache_root(&repo).presence().contains(&branch_oid));
    assert!(cache_root(&repo).presence().contains(&custom_oid));
}

/// Every file below `dir` with its contents.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(self::files(&path));
        } else {
            let contents = std::fs::read(&path).unwrap();
            files.insert(path, contents);
        }
    }
    files
}

#[test]
fn default_history_keeps_snapshots_that_no_branch_reaches() {
    let shared = tempfile::tempdir().unwrap();
    let source = test_repo();
    let root = source.path();
    let repo = repository(root);
    use_shared_cache(&repo, shared.path());
    commit_all(root, "configure");
    let mut kept = Vec::new();

    let base = head(root);
    kept.push(track(&repo, root, "tracking.bin", b"tracking"));
    commit_all(root, "remote-tracking branch only");
    git(root, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
    git(root, &["reset", "-q", "--hard", &base]);

    let linked_parent = tempfile::tempdir().unwrap();
    let linked = linked_parent.path().join("linked");
    let path = linked.to_str().unwrap();
    git(root, &["worktree", "add", "-q", "--detach", path]);
    let linked_repo = repository(&linked);
    for (checkout, checkout_root) in [(&repo, root), (&linked_repo, linked.as_path())] {
        git(checkout_root, &["checkout", "-q", "--detach"]);
        let name = if checkout_root == root {
            "main"
        } else {
            "linked"
        };
        kept.push(track(checkout, checkout_root, "old.bin", name.as_bytes()));
        commit_all(checkout_root, "detached");
        untrack(checkout, checkout_root, "old.bin");
        commit_all(checkout_root, "detached tip");
    }

    for name in ["first.bin", "second.bin"] {
        kept.push(track(&repo, root, name, name.as_bytes()));
        git(root, &["stash", "-q", "--include-untracked"]);
    }

    let collector = test_repo();
    let collector_repo = repository(collector.path());
    use_shared_cache(&collector_repo, shared.path());
    let peers = [GitLocationSpec::from_string(root.display().to_string())];
    let history = HistorySelection::conservative_default();
    let before = files(&root.join(".git"));
    for (repo, repositories) in [(&repo, &[][..]), (&collector_repo, &peers)] {
        let (orphan, _) = cache_root(repo)
            .writer()
            .ingest(std::io::Cursor::new(b"orphan"))
            .unwrap();
        let report = repo
            .garbage_collect(
                &GcOptions {
                    repositories,
                    dry_run: false,
                    unsafe_override: false,
                    remote: None,
                    history: Some(&history),
                },
                &NoopProgress,
            )
            .unwrap();
        assert_eq!(report.deleted(), 1);
        let present = cache_root(repo).presence();
        assert!(!present.contains(&orphan.oid));
        for oid in &kept {
            assert!(present.contains(oid), "{oid} was deleted");
        }
    }
    assert!(
        before == files(&root.join(".git")),
        "collection wrote to Git"
    );
}

#[test]
fn working_locks_of_every_local_worktree_are_kept_or_stop_the_collection() {
    let shared = tempfile::tempdir().unwrap();
    let source = test_repo();
    let root = source.path();
    let main = repository(root);
    use_shared_cache(&main, shared.path());
    commit_all(root, "configure");
    let linked_parent = tempfile::tempdir().unwrap();
    let add = |name: &str| {
        let path = linked_parent.path().join(name);
        let text = path.to_str().unwrap();
        git(root, &["worktree", "add", "-q", "--detach", text]);
        path
    };
    let (linked, _without_lock, gone) = (add("linked"), add("without-lock"), add("gone"));
    let gone_repo = repository(&gone);
    let committed = track(&gone_repo, &gone, "committed.bin", b"committed");
    commit_all(&gone, "reachable from a worktree HEAD only");
    std::fs::rename(&gone, linked_parent.path().join("moved")).unwrap();
    let linked_repo = repository(&linked);
    let kept = [
        track(&main, root, "main.bin", b"main"),
        track(&linked_repo, &linked, "linked.bin", b"linked"),
        committed,
    ];

    let collector = test_repo();
    let collector_repo = repository(collector.path());
    use_shared_cache(&collector_repo, shared.path());
    let peers = [GitLocationSpec::from_string(root.display().to_string())];
    let history = HistorySelection::conservative_default();
    let gc = |repo: &Repository, repositories, history| {
        repo.garbage_collect(
            &GcOptions {
                repositories,
                dry_run: false,
                unsafe_override: false,
                remote: None,
                history,
            },
            &NoopProgress,
        )
    };
    let collections = [
        (&main, &[][..]),
        (&linked_repo, &[][..]),
        (&collector_repo, &peers[..]),
    ];
    let before = (files(root), files(linked_parent.path()));
    for (repo, repositories) in collections {
        assert_eq!(gc(repo, repositories, Some(&history)).unwrap().deleted(), 0);
    }
    assert!(
        before == (files(root), files(linked_parent.path())),
        "gc wrote to a worktree"
    );

    for (broken, others) in [
        (linked.as_path(), [collections[0], collections[2]]),
        (root, [collections[1], collections[2]]),
    ] {
        let lock = broken.join("gat.lock");
        let valid = std::fs::read(&lock).unwrap();
        std::fs::write(&lock, "<<<<<<< ours\n").unwrap();
        for (repo, repositories) in others {
            match gc(repo, repositories, None).unwrap_err() {
                GcError::WorktreeLock(error) => {
                    assert!(repositories.is_empty());
                    assert_eq!(
                        error.root.canonicalize().unwrap(),
                        broken.canonicalize().unwrap()
                    );
                }
                GcError::IncompleteKeepSet { issues, .. } => {
                    assert!(!repositories.is_empty());
                    assert_eq!(issues[0].kind(), GcRepositoryFailureKind::Inspection);
                }
                error => panic!("unexpected failure: {error:?}"),
            }
        }
        std::fs::write(&lock, valid).unwrap();
    }
    let present = cache_root(&main).presence();
    assert!(kept.iter().all(|oid| present.contains(oid)));

    // Without history, only the working locks and the indexes count. Git keeps
    // the index of a worktree whose directory is gone until it is pruned.
    assert_eq!(gc(&linked_repo, &[], None).unwrap().deleted(), 0);
    git(root, &["worktree", "prune"]);
    assert_eq!(gc(&linked_repo, &[], None).unwrap().deleted(), 1);
    let present = cache_root(&main).presence();
    assert_eq!(kept.map(|oid| present.contains(&oid)), [true, true, false]);
}

/// A removable drive can be unmounted while its empty mount point remains.
#[test]
fn an_unavailable_locked_worktree_protects_its_unstaged_objects() {
    let source = test_repo();
    let root = source.path();
    let main = repository(root);
    let shared = tempfile::tempdir().unwrap();
    use_shared_cache(&main, shared.path());
    commit_all(root, "share cache");
    let drive = tempfile::tempdir().unwrap();
    let linked = drive.path().join("checkout");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "--lock",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    let oid = track(&repository(&linked), &linked, "new.bin", b"unstaged");
    let history = HistorySelection::conservative_default();
    let gc = || collect(&main, &history, false, false, None, &NoopProgress);
    assert_eq!(gc().unwrap().deleted(), 0);

    std::fs::rename(&linked, drive.path().join("offline")).unwrap();
    std::fs::create_dir(&linked).unwrap();
    assert!(matches!(gc(), Err(GcError::History(error)) if
        error.kind() == gat_engine::HistoryErrorKind::UnavailableWorktree));
    assert!(cache_root(&main).presence().contains(&oid));
}

/// A commit would record the staged version, not the working one.
#[test]
fn versions_recorded_only_in_an_index_are_kept_or_stop_the_collection() {
    let shared = tempfile::tempdir().unwrap();
    let source = test_repo();
    let root = source.path();
    let main = repository(root);
    use_shared_cache(&main, shared.path());
    commit_all(root, "configure");
    let linked_parent = tempfile::tempdir().unwrap();
    let linked = linked_parent.path().join("linked");
    let path = linked.to_str().unwrap();
    git(root, &["worktree", "add", "-q", "--detach", path]);
    let linked_repo = repository(&linked);

    let mut kept = Vec::new();
    for (name, bytes) in [("base", b"base"), ("ours", b"ours"), ("them", b"them")] {
        kept.push(track(&main, root, "a.bin", bytes));
        git(root, &["add", "gat.lock"]);
        git(root, &["commit", "-q", "-m", name]);
        git(root, &["tag", name]);
    }
    // Leave all three only in the index, as the stages of a conflict.
    git(root, &["read-tree", "--empty"]);
    git(root, &["read-tree", "-i", "-m", "base", "ours", "them"]);
    kept.push(track(&main, root, "a.bin", b"working"));
    kept.push(track(&linked_repo, &linked, "a.bin", b"staged"));
    git(&linked, &["add", "gat.lock"]);
    kept.push(track(&linked_repo, &linked, "a.bin", b"edited"));

    let collector = test_repo();
    let collector_repo = repository(collector.path());
    use_shared_cache(&collector_repo, shared.path());
    let peers = [GitLocationSpec::from_string(root.display().to_string())];
    let gc = |repo: &Repository, repositories| {
        repo.garbage_collect(
            &GcOptions {
                repositories,
                dry_run: false,
                unsafe_override: false,
                remote: None,
                history: None,
            },
            &NoopProgress,
        )
    };
    let collections = [
        (&main, &[][..]),
        (&linked_repo, &[][..]),
        (&collector_repo, &peers[..]),
    ];
    for (repo, repositories) in collections {
        let orphan = cache_root(repo)
            .writer()
            .ingest(std::io::Cursor::new(b"orphan"))
            .unwrap()
            .0
            .oid;
        assert_eq!(gc(repo, repositories).unwrap().deleted(), 1);
        let present = cache_root(repo).presence();
        assert!(!present.contains(&orphan));
        assert!(kept.iter().all(|oid| present.contains(oid)));
    }

    std::fs::write(root.join(".git/index"), "not an index").unwrap();
    for (repo, repositories) in collections {
        match gc(repo, repositories).unwrap_err() {
            GcError::WorktreeLock(error) => {
                assert!(repositories.is_empty());
                assert!(matches!(
                    error.source,
                    gat_engine::WorktreeLockFailure::Index(_)
                ));
                assert_eq!(
                    error.root.canonicalize().unwrap(),
                    root.canonicalize().unwrap()
                );
            }
            GcError::IncompleteKeepSet { issues, .. } => {
                assert!(!repositories.is_empty());
                assert_eq!(issues[0].kind(), GcRepositoryFailureKind::Inspection);
            }
            error => panic!("unexpected failure: {error:?}"),
        }
    }
    let present = cache_root(&main).presence();
    assert!(kept.iter().all(|oid| present.contains(oid)));
}

#[test]
fn dangling_ref_aborts_before_any_object_is_deleted() {
    let temp = test_repo();
    let repo = repository(temp.path());
    let kept = track(&repo, temp.path(), "kept.bin", b"kept");
    commit_all(temp.path(), "kept");
    let orphan = cache_root(&repo)
        .writer()
        .ingest(std::io::Cursor::new(b"orphan"))
        .unwrap()
        .0
        .oid;
    let ref_path = temp.path().join(".git/refs/gat-tests/dangling");
    std::fs::create_dir_all(ref_path.parent().unwrap()).unwrap();
    std::fs::write(ref_path, "0123456789abcdef0123456789abcdef01234567\n").unwrap();

    let error = collect(
        &repo,
        &HistorySelection::conservative_default(),
        false,
        false,
        None,
        &NoopProgress,
    )
    .unwrap_err();
    assert!(
        matches!(&error, GcError::History(failure) if failure.kind() == gat_engine::HistoryErrorKind::UnreadableRef),
        "an unresolvable ref must fail keep-set marking, not a later phase: {error:?}"
    );
    assert!(cache_root(&repo).presence().contains(&kept));
    assert!(cache_root(&repo).presence().contains(&orphan));
}

#[test]
fn current_lock_is_always_kept_across_flat_and_sharded_history() {
    let temp = test_repo();
    let repo = repository(temp.path());
    let flat = track(&repo, temp.path(), "flat.bin", b"flat");
    commit_all(temp.path(), "flat");
    let mut config = repo
        .load_config_scoped(gat_core::config::ConfigScope::Project)
        .unwrap();
    config.lock.shard_levels = Some(LockShardLevels::new(2).unwrap());
    repo.write_scoped_config_fixture(&config, gat_core::config::ConfigScope::Project)
        .unwrap();
    let sharded = track(&repo, temp.path(), "sharded.bin", b"sharded");
    commit_all(temp.path(), "sharded");
    let workspace = track(&repo, temp.path(), "workspace.bin", b"workspace");

    collect(
        &repo,
        &HistorySelection::new(
            vec![HistoryRoot::Revision(GitRevisionSpec::from(head(
                temp.path(),
            )))],
            HistoryTraversal::Tips,
        ),
        false,
        false,
        None,
        &NoopProgress,
    )
    .unwrap();

    for oid in [flat, sharded, workspace] {
        assert!(cache_root(&repo).presence().contains(&oid));
    }
}

#[test]
fn previews_preserve_shallow_history_and_peer_failures_for_each_target() {
    gat_engine::initialize_backends();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let source = test_repo();
    let source_repo = repository(source.path());
    let old = track(&source_repo, source.path(), "old.bin", b"old");
    commit_all(source.path(), "old");
    untrack(&source_repo, source.path(), "old.bin");
    commit_all(source.path(), "untrack old");

    let target = tempfile::tempdir().unwrap();
    let clone = target.path().join("clone");
    git(
        source.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &test_support_git::file_remote_url(source.path()),
            clone.to_str().unwrap(),
        ],
    );
    let repo = repository(&clone);
    let storage = tempfile::tempdir().unwrap();
    let name = use_remote(&repo, storage.path());
    let remote = remote_for(&repo);
    remote.write(&object_key_oid(&old), b"old").unwrap();
    cache_root(&repo)
        .writer()
        .ingest(std::io::Cursor::new(b"old"))
        .unwrap();

    let missing = [GitLocationSpec::from_string(
        clone.join("missing").display().to_string(),
    )];
    let history = HistorySelection::conservative_default();
    for shallow in [true, false] {
        if !shallow {
            git(&clone, &["fetch", "--unshallow"]);
        }
        for destination in [None, Some(&name)] {
            for repositories in [&[][..], &missing[..]] {
                for unsafe_override in [false, true] {
                    let report = repo
                        .garbage_collect(
                            &GcOptions {
                                repositories,
                                dry_run: true,
                                unsafe_override,
                                remote: destination,
                                history: Some(&history),
                            },
                            &NoopProgress,
                        )
                        .unwrap();
                    assert_eq!(report.shallow, shallow);
                    assert_eq!(report.incomplete_repositories.len(), repositories.len());
                    let decision = match (shallow || !repositories.is_empty(), unsafe_override) {
                        (false, _) => GcDecision::Delete,
                        (true, false) => GcDecision::ProtectUncertain,
                        (true, true) => GcDecision::DeleteUncertain,
                    };
                    assert_eq!(report.decision(), decision);
                    assert_eq!(report.deleted(), usize::from(shallow && unsafe_override));
                    assert_eq!(report.candidates, usize::from(shallow));
                    assert!(cache_root(&repo).presence().contains(&old));
                    assert!(remote.exists(&object_key_oid(&old)).unwrap());
                }
            }
        }
    }
}

#[test]
fn shallow_clone_with_crlf_lock_fails_closed() {
    let shared = tempfile::tempdir().unwrap();
    let source = test_repo();
    let source_repo = repository(source.path());
    use_shared_cache(&source_repo, shared.path());
    track(&source_repo, source.path(), "kept.bin", b"kept");
    commit_all(source.path(), "kept");
    commit_all(source.path(), "new shallow tip");

    let clone_parent = tempfile::tempdir().unwrap();
    let clone = clone_parent.path().join("clone");
    let source_url = test_support_git::file_remote_url(source.path());
    test_support_git::run_git(
        source.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            "--no-checkout",
            &source_url,
            clone.to_str().unwrap(),
        ],
    );
    git(&clone, &["config", "core.autocrlf", "true"]);
    git(&clone, &["checkout", "-q"]);
    let lock_text = std::fs::read_to_string(clone.join("gat.lock")).unwrap();
    assert!(lock_text.contains("\r\n"));
    let repo = repository(&clone);

    assert!(matches!(
        collect(
            &repo,
            &HistorySelection::conservative_default(),
            false,
            false,
            None,
            &NoopProgress,
        ),
        Err(GcError::ShallowHistory { .. })
    ));
}

#[test]
fn remote_gc_keeps_explicit_peer_and_reuses_one_listing_pass() {
    gat_engine::initialize_backends();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let remote_root = tempfile::tempdir().unwrap();

    let first = test_repo();
    let first_repo = repository(first.path());
    let remote_name = use_remote(&first_repo, remote_root.path());
    let first_oid = track(&first_repo, first.path(), "first.bin", b"first");
    commit_all(first.path(), "first");
    let remote = remote_for(&first_repo);
    remote.write(&object_key_oid(&first_oid), b"first").unwrap();

    let second = test_repo();
    let second_repo = repository(second.path());
    use_remote(&second_repo, remote_root.path());
    let second_oid = track(&second_repo, second.path(), "second.bin", b"second");
    commit_all(second.path(), "second");
    let second_remote = remote_for(&second_repo);
    second_remote
        .write(&object_key_oid(&second_oid), b"second")
        .unwrap();

    let orphan = Oid::from_hex(&"f".repeat(64)).unwrap();
    remote.write(&object_key_oid(&orphan), b"orphan").unwrap();
    let progress = RecordingProgress::default();

    let repositories = [GitLocationSpec::from_string(
        second.path().display().to_string(),
    )];
    let selection = HistorySelection::conservative_default();
    let report = first_repo
        .garbage_collect(
            &GcOptions {
                repositories: &repositories,
                dry_run: false,
                unsafe_override: true,
                remote: Some(&remote_name),
                history: Some(&selection),
            },
            &progress,
        )
        .unwrap();

    assert_eq!(report.deleted(), 1);
    assert!(remote.exists(&object_key_oid(&first_oid)).unwrap());
    assert!(remote.exists(&object_key_oid(&second_oid)).unwrap());
    assert!(!remote.exists(&object_key_oid(&orphan)).unwrap());
    assert_eq!(
        progress.operations(),
        [
            ProgressOperation::ComputingReachability,
            ProgressOperation::GarbageCollecting,
        ]
    );
    assert_eq!(progress.max_active_tasks(), 1);
    let reachability = progress.only(ProgressOperation::ComputingReachability);
    assert_eq!((reachability.position, reachability.total), (0, None));
    let sweep = progress.only(ProgressOperation::GarbageCollecting);
    // Two retained objects and one deletion share one inventory counter.
    assert_eq!((sweep.position, sweep.total), (3, None));
    for activity in [
        ProgressActivity::ListingRemoteObjects,
        ProgressActivity::DeletingRemoteObjects,
    ] {
        assert!(sweep.activities.contains(&activity), "{activity:?}");
    }
}

#[test]
fn no_history_gc_rejects_malformed_current_lock() {
    let temp = test_repo();
    let repo = repository(temp.path());
    let orphan = track(&repo, temp.path(), "file.bin", b"payload");
    std::fs::write(temp.path().join("gat.lock"), "invalid lock contents\n").unwrap();
    for dry_run in [true, false] {
        let error = repo
            .garbage_collect(
                &GcOptions {
                    repositories: &[],
                    dry_run,
                    unsafe_override: false,
                    remote: None,
                    history: None,
                },
                &NoopProgress,
            )
            .unwrap_err();
        assert!(
            matches!(&error, GcError::Snapshot(_)),
            "dry_run={dry_run}: a malformed current lock must fail keep-set marking: {error:?}"
        );
        assert!(cache_root(&repo).presence().contains(&orphan));
    }
}
