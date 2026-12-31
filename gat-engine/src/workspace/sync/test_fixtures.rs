//! Repository fixtures shared by the reconciliation unit tests.

use super::preview::PreviewState;
use super::{Obstruction, Result, SyncOptions, SyncOutcome, sync_from_snapshot};
use crate::repository::Repository as Repo;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;

/// Simulate a same-size edit within a single filesystem timestamp tick.
pub(super) fn edit_preserving_stat(path: &std::path::Path, bytes: &[u8]) {
    let metadata = std::fs::metadata(path).unwrap();
    assert_eq!(metadata.len(), bytes.len() as u64);
    std::fs::write(path, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(metadata.modified().unwrap())
        .unwrap();
}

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
        repo.load_config().unwrap().lock.shard_levels(),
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
    let path = GatPath::parse_canonical(path).unwrap();
    lock.entries.retain(|entry| !entry.path.is_or_under(&path));
    checkout_lock(repo, &lock);
}

pub(super) fn set_strategy(repo: &Repo, strategy: &str) {
    repo.write_config_fixture(&gat_core::config::Config {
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

/// Reconcile a fixture repository using a fresh operation snapshot.
pub(crate) fn sync(repo: &Repo, opts: &SyncOptions) -> Result<SyncOutcome> {
    sync_in_session(repo, opts, crate::session::Session::for_test())
}

/// Like [`sync`], with test-chosen resource bounds instead of the production
/// defaults.
pub(crate) fn sync_with_limits(
    repo: &Repo,
    opts: &SyncOptions,
    limits: crate::limits::ExecutionLimits,
) -> Result<SyncOutcome> {
    sync_in_session(repo, opts, crate::session::Session::with_limits(limits))
}

pub(super) fn sync_in_session(
    repo: &Repo,
    opts: &SyncOptions,
    session: crate::session::Session,
) -> Result<SyncOutcome> {
    sync_from_snapshot(&mut test_operation(repo, session), opts, None)
}

/// Preview a fixture repository exactly as `gat sync --dry-run` does.
pub(crate) fn preview(repo: &Repo, opts: &SyncOptions) -> Result<SyncOutcome> {
    preview_with_limits(repo, opts, crate::limits::ExecutionLimits::default())
}

pub(crate) fn preview_with_limits(
    repo: &Repo,
    opts: &SyncOptions,
    limits: crate::limits::ExecutionLimits,
) -> Result<SyncOutcome> {
    let config = repo.load_config().expect("load test repository config");
    let preview = PreviewState::open(repo, None)?.plan(
        &config,
        &repo.resolved_cache_root_from(&config),
        &limits,
        opts,
        None,
    )?;
    Ok(preview.outcome)
}

pub(super) fn sync_or_preview(
    dry_run: bool,
    repo: &Repo,
    opts: &SyncOptions,
) -> Result<SyncOutcome> {
    sync_or_preview_with_limits(
        dry_run,
        repo,
        opts,
        crate::limits::ExecutionLimits::default(),
    )
}

pub(super) fn sync_or_preview_with_limits(
    dry_run: bool,
    repo: &Repo,
    opts: &SyncOptions,
    limits: crate::limits::ExecutionLimits,
) -> Result<SyncOutcome> {
    if dry_run {
        preview_with_limits(repo, opts, limits)
    } else {
        sync_with_limits(repo, opts, limits)
    }
}

/// An operation over `repo`'s current config and desired revision.
pub(super) fn test_operation(
    repo: &Repo,
    session: crate::session::Session,
) -> crate::operation::Operation<'_> {
    let cfg = repo.load_config().expect("load test repository config");
    let desired = repo
        .current_desired_identity()
        .expect("observe the test desired state");
    let config = crate::operation_config::OperationConfig::compile(repo, cfg)
        .expect("compile the test operation configuration");
    crate::operation::Operation::new(repo, config, desired, session)
}

pub(super) fn materialized_row(repo: &Repo, path: &str) -> Option<gat_io::MaterializedRow> {
    gat_io::StateStore::open(repo.layout())
        .unwrap()
        .load_all_raw()
        .unwrap()
        .into_iter()
        .find(|row| row.path() == path)
}

pub(super) fn materialized_has_proof(repo: &Repo, path: &str) -> bool {
    materialized_row(repo, path)
        .as_ref()
        .is_some_and(gat_io::state_materialized_row_has_proof_for_test)
}

pub(super) fn scoped_to(path: &str) -> SyncOptions {
    SyncOptions {
        selection: gat_core::selection::Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::normalize(path).unwrap(),
            Vec::new(),
            Vec::new(),
        ),
        ..Default::default()
    }
}

pub(super) fn evict(repo: &Repo, entry: &Entry) -> std::path::PathBuf {
    let root = repo.resolved_cache_root().unwrap();
    root.make_object_writable_for_test(&entry.oid).unwrap();
    let object = root.object_path_for_test(&entry.oid);
    std::fs::remove_file(&object).unwrap();
    object
}

pub(super) fn one_row_windows() -> crate::limits::ExecutionLimits {
    let mut limits = crate::limits::ExecutionLimits::tiny();
    limits.sync.merge_window = std::num::NonZeroUsize::MIN;
    limits
}

pub(super) fn both_policies() -> [crate::ReconciliationPolicy; 2] {
    [
        crate::ReconciliationPolicy::default(),
        crate::ReconciliationPolicy::TrustState,
    ]
}

pub(super) fn materialized_paths(repo: &Repo) -> Vec<String> {
    crate::repository_mutation::load_materialized_for_test(repo)
        .unwrap()
        .entries
        .iter()
        .map(|entry| entry.path.to_string())
        .collect()
}

pub(super) fn obstructed(entries: &[(&str, Obstruction)]) -> Vec<(GatPath, Obstruction)> {
    entries
        .iter()
        .map(|(path, obstruction)| (GatPath::parse_canonical(path).unwrap(), *obstruction))
        .collect()
}

/// Previews `opts`, executes them, and requires the preview to have
/// predicted every count and unresolved path.
pub(super) fn previewed_sync(
    repo: &Repo,
    opts: &SyncOptions,
    limits: crate::limits::ExecutionLimits,
    context: &str,
) -> SyncOutcome {
    let preview = preview_with_limits(repo, opts, limits).unwrap();
    let executed = sync_with_limits(repo, opts, limits).unwrap();
    let summary = |outcome: &SyncOutcome| {
        (
            outcome.materialized,
            outcome.replaced,
            outcome.rematerialized,
            outcome.removed,
            outcome.recovered,
            outcome.missing.clone(),
            outcome.conflicts.clone(),
            outcome.obstructed.clone(),
        )
    };
    assert_eq!(summary(&preview), summary(&executed), "{context}");
    executed
}
