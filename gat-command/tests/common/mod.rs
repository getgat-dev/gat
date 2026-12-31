//! Shared fixtures for gat-command integration tests. Each test file is
//! compiled as its own crate and uses only some of these helpers, hence
//! `#![allow(dead_code)]`.
#![allow(dead_code)]

use gat_command::{
    AddRequest, ConfigAction, ConfigRequest, RemoveRequest, RemovedFiles, add, config, remove,
};
use gat_core::config::ConfigScope;
use gat_core::config_keys::SettingKey;
use gat_core::progress::NoopProgress;
#[allow(unused_imports)]
pub use gat_core::progress::test_support::RecordingProgress;
use gat_engine::Repository;
use std::path::PathBuf;

pub fn repository() -> (tempfile::TempDir, Repository) {
    let temp = test_support_git::empty_git_repo();
    test_support_git::run_git(
        temp.path(),
        &["commit", "-q", "--allow-empty", "-m", "initial"],
    );
    let repo = gat_engine::test_support::repository(temp.path());
    (temp, repo)
}

pub fn commit_all(root: &std::path::Path, message: &str) {
    test_support_git::commit_all(root, message);
}

pub fn git(root: &std::path::Path, args: &[&str]) {
    test_support_git::run_git(root, args);
}

pub fn add_paths(repo: &Repository, paths: &[PathBuf]) {
    add(
        repo,
        AddRequest {
            paths: paths
                .iter()
                .map(|path| repo.pathspec_base().pathspec(path))
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            force: false,
        },
        &NoopProgress,
        &|_| {},
    )
    .unwrap();
}

pub fn remove_paths(repo: &Repository, paths: &[PathBuf]) {
    remove(
        repo,
        RemoveRequest {
            paths: paths
                .iter()
                .map(|path| repo.pathspec_base().pathspec(path))
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            files: RemovedFiles::Keep,
        },
        &NoopProgress,
    )
    .unwrap();
}

pub fn set_lock_shard_levels(repo: &Repository, levels: u8) {
    config(
        repo,
        ConfigRequest::new(
            SettingKey::LockShardLevels,
            ConfigAction::Set(vec![levels.to_string()]),
            ConfigScope::Project,
        ),
        &|_| {},
    )
    .unwrap();
}
