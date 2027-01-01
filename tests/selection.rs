//! Shared default selection across command workflows, independent of the CLI.
mod common;

use gat_command::{
    DiffOutcome, DiffRequest, DiffTarget, RequestedSelection, SelectionScope, StatusOutcome,
    SyncRequest, TransferRequest, diff, fetch, hook, ls_files, pull, push, remote_status, status,
    sync,
};
use gat_core::config::{Config, SelectionConfig};
use gat_core::globs::GatGlobPattern;
use gat_core::progress::NoopProgress;
use gat_core::selection::Selection;
use std::path::PathBuf;
use test_support::{add, git_repo_with_initial_commit, remote_add_with_default};
use test_support_git::commit_all;

#[test]
fn selection_aware_commands_and_the_hook_share_the_default_and_explicit_root_replaces_it() {
    common::enter_remote_runtime!();
    let temp = git_repo_with_initial_commit();
    let repo = ::test_support::repository(temp.path());
    let paths = ["models/a.bin", "models/experimental/b.bin", "archive/c.bin"];
    for path in paths {
        let dest = temp.path().join(path);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(dest, path.as_bytes()).unwrap();
    }
    add(&repo, &paths.map(PathBuf::from), &NoopProgress).unwrap();
    repo.write_config_fixture(&Config {
        selections: gat_core::config::SelectionsConfig {
            default: Some("runtime".into()),
            by_name: std::collections::BTreeMap::from([(
                "runtime".into(),
                SelectionConfig {
                    path: gat_core::lexical_path::GatSubpath::normalize("models").unwrap(),
                    include: vec![GatGlobPattern::parse("**").unwrap()],
                    exclude: vec![GatGlobPattern::parse("experimental/**").unwrap()],
                },
            )]),
        },
        ..Default::default()
    })
    .unwrap();
    let root = Selection::root();
    for (selection, count, scope) in [
        (
            RequestedSelection::Configured,
            1,
            SelectionScope::Configured,
        ),
        (
            RequestedSelection::Named("runtime".into()),
            1,
            SelectionScope::Explicit,
        ),
        (root.clone().into(), 3, SelectionScope::Unrestricted),
    ] {
        let (listed_scope, entries) = ls_files(&repo, &selection, &NoopProgress, None).unwrap();
        let listed: Vec<_> = entries.entries().map(|row| row.path.to_owned()).collect();
        assert_eq!(listed.len(), count);
        assert_eq!(listed_scope, scope);
        let StatusOutcome::WorkingTree {
            rows,
            scope: status_scope,
            ..
        } = status(&repo, &selection, &NoopProgress).unwrap()
        else {
            panic!("expected rows")
        };
        assert_eq!(
            rows.entries()
                .map(|row| row.path.clone())
                .collect::<Vec<_>>(),
            listed
        );
        assert_eq!(status_scope, scope);
    }
    commit_all(temp.path(), "assets");
    for (selection, count) in [
        (RequestedSelection::Configured, 1),
        (root.clone().into(), 3),
    ] {
        let DiffOutcome::Changes { rows, .. } = diff(
            &repo,
            DiffRequest {
                from: "HEAD~1".into(),
                to: DiffTarget::Revision("HEAD".into()),
                selection,
            },
            &NoopProgress,
        )
        .unwrap() else {
            panic!("expected diff")
        };
        assert_eq!(rows.len(), count);
    }
    let remote = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote.path()),
    )
    .unwrap();
    let published = push(&repo, TransferRequest::default(), &NoopProgress).unwrap();
    assert_eq!(published.total, 1);
    for (selection, checked, missing) in [
        (RequestedSelection::Configured, 1, 0),
        (root.clone().into(), 3, 2),
    ] {
        let presence = remote_status(
            &repo,
            TransferRequest {
                selection,
                ..TransferRequest::default()
            },
            &NoopProgress,
        )
        .unwrap();
        assert_eq!(presence.checked, checked);
        assert_eq!(presence.missing.len(), missing);
    }
    let published = push(
        &repo,
        TransferRequest {
            selection: root.clone().into(),
            ..TransferRequest::default()
        },
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(published.total, 3);

    let lock = gat_io::LockStore::load_repository(&gat_io::RepositoryLayout::at(
        temp.path().to_path_buf(),
    ))
    .unwrap();
    let cache = gat_engine::test_support::cache_root(&repo);
    let clear = || {
        for entry in &lock.entries {
            let file = temp.path().join(entry.path.as_str());
            if file.exists() {
                std::fs::remove_file(file).unwrap();
            }
            let object = cache.object_path_for_test(&entry.oid);
            if object.exists() {
                cache.make_object_writable_for_test(&entry.oid).unwrap();
                std::fs::remove_file(object).unwrap();
            }
        }
    };
    let assert_materialized = |expected| {
        assert_eq!(paths.map(|path| temp.path().join(path).exists()), expected);
    };
    clear();
    for (selection, count) in [
        (RequestedSelection::Configured, 1),
        (root.clone().into(), 2),
    ] {
        let fetched = fetch(
            &repo,
            TransferRequest {
                selection,
                ..TransferRequest::default()
            },
            &NoopProgress,
        )
        .unwrap();
        assert_eq!(fetched.fetched, count);
    }
    let sync_request = |selection| SyncRequest {
        selection,
        force: false,
        dry_run: false,
        trust_state: false,
        fetch: false,
        repair: false,
        remote: None,
        rematerialize: false,
    };
    for (selection, expected) in [
        (RequestedSelection::Configured, [true, false, false]),
        (root.clone().into(), [true; 3]),
    ] {
        sync(&repo, sync_request(selection), &NoopProgress).unwrap();
        assert_materialized(expected);
    }
    clear();
    for (selection, fetched, expected) in [
        (RequestedSelection::Configured, 1, [true, false, false]),
        (root.into(), 2, [true; 3]),
    ] {
        let pulled = pull(
            &repo,
            TransferRequest {
                selection,
                ..TransferRequest::default()
            },
            &NoopProgress,
        )
        .unwrap();
        assert_eq!(pulled.fetched, fetched);
        assert_materialized(expected);
    }
    for path in paths {
        std::fs::remove_file(temp.path().join(path)).unwrap();
    }
    hook(&repo, &NoopProgress).unwrap();
    assert_materialized([true, false, false]);
}
