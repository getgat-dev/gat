//! Repository fixtures shared by the reconciliation unit tests.

use crate::repository::Repository as Repo;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;

pub(super) fn ingest(repo: &Repo, content: impl std::io::Read) -> gat_io::Ingested {
    repo.resolved_cache_root()
        .unwrap()
        .writer()
        .ingest(content)
        .unwrap()
        .0
}

/// Replace the live lock at the configured depth as a Git pull or checkout
/// would: the lock files change while the state mirror does not.
pub(super) fn checkout_lock(repo: &Repo, lock: &gat_core::lock::Lock) {
    gat_io::lock_test_support::write_lock_externally(
        repo.layout(),
        lock,
        repo.lock_shard_levels().unwrap(),
    )
    .unwrap();
}

/// Ingests `content` and records it at `path` in `gat.lock` without
/// touching desired or materialized state.
pub(super) fn track(repo: &Repo, path: &str, content: &[u8]) -> Entry {
    let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
    let entry = Entry {
        path: GatPath::parse_canonical(path).unwrap(),
        oid: ingest(repo, content).oid,
    };
    lock.upsert(entry.path.clone(), entry.oid);
    checkout_lock(repo, &lock);
    entry
}

/// Removes `path` from `gat.lock` without touching the working tree or
/// materialized state.
pub(super) fn untrack(repo: &Repo, path: &str) {
    let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
    lock.remove_prefix(&GatPath::parse_canonical(path).unwrap());
    checkout_lock(repo, &lock);
}

pub(super) fn set_strategy(repo: &Repo, strategy: &str) {
    repo.save_config(&gat_core::config::Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(
                strategy
                    .parse::<gat_core::config::MaterializationMode>()
                    .unwrap()
                    .into(),
            ),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
}
