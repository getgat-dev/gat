//! Repository fixtures shared by the reconciliation unit tests.

use crate::repository::Repository as Repo;
use crate::test_harness::TestRepo;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;

/// Opens `tmp` as a repository with no invocation overrides.
pub(super) fn repo_at(tmp: &TestRepo) -> Repo {
    crate::test_harness::repository(tmp.path())
}

pub(super) fn ingest(repo: &Repo, content: impl std::io::Read) -> gat_io::Ingested {
    repo.resolved_cache_root()
        .unwrap()
        .writer()
        .ingest(content)
        .unwrap()
        .0
}

/// Ingests `content` and records it at `path` in `gat.lock`.
pub(super) fn track(repo: &Repo, path: &str, content: &[u8]) -> Entry {
    let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
    let entry = Entry {
        path: GatPath::parse_canonical(path).unwrap(),
        oid: ingest(repo, content).oid,
    };
    lock.upsert(entry.path.clone(), entry.oid);
    repo.save_lock(&lock).unwrap();
    entry
}

/// Removes `path` from `gat.lock` without touching the working tree or
/// materialized state.
pub(super) fn untrack(repo: &Repo, path: &str) {
    let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
    lock.remove_prefix(&GatPath::parse_canonical(path).unwrap());
    repo.save_lock(&lock).unwrap();
}

pub(super) fn set_strategy(repo: &Repo, strategy: &str) {
    repo.save_config(&gat_core::config::Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(strategy.parse().unwrap()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
}
