//! Root integration characterization for typed remote-status commands.

use gat_core::history::HistorySelection;
use gat_core::name::RemoteName;
use gat_core::selection::Selection;

mod common;

use common::{RecordingProgress, file_remote, gp, layout, push, scoped_selection};
use gat_core::progress::{NoopProgress, ProgressActivity, ProgressOperation};
use gat_engine::test_support as engine_test_support;
use gat_io::object_key_oid;
use std::path::{Path, PathBuf};

use ::test_support::add;
use test_support::{git_repo_with_initial_commit as test_repo, route_add};
use test_support_git::commit_all;

fn request(
    selection: &Selection,
    remote: Option<&RemoteName>,
    history: Option<&HistorySelection>,
) -> gat_command::TransferRequest {
    gat_command::TransferRequest {
        selection: selection.clone().into(),
        remote: remote.cloned(),
        history: history.cloned(),
    }
}

#[test]
fn current_state_remote_status_reports_the_one_unpushed_object() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");

    std::fs::write(tmp.path().join("a.bin"), b"a-content").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"b-content").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    // deliberately no commit: current-state remote status must see
    // `gat add`ed files immediately.

    let selection = scoped_selection(Path::new("a.bin"));
    push(&repo, Some(&selection), None, &NoopProgress).unwrap();

    let selection = Selection::root();
    let outcome =
        gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress).unwrap();
    assert_eq!(outcome.checked, 2);
    assert_eq!(outcome.missing.len(), 1);
    assert_eq!(outcome.missing[0].representative_path, "b.bin");
    assert!(!outcome.shallow);
}

#[test]
fn current_state_remote_status_path_scope_restricts_the_selection() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");

    std::fs::create_dir_all(tmp.path().join("data")).unwrap();
    std::fs::write(tmp.path().join("data/a.bin"), b"a-content").unwrap();
    std::fs::write(tmp.path().join("other.bin"), b"other-content").unwrap();
    add(
        &repo,
        &[PathBuf::from("data/a.bin"), PathBuf::from("other.bin")],
        &NoopProgress,
    )
    .unwrap();

    let selection = scoped_selection(Path::new("data"));
    let rows = gat_io::state_test_support::snapshot().candidate_rows;
    let parses = gat_io::lock_test_support::file_validation_parses();
    let outcome =
        gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress).unwrap();
    assert_eq!(
        gat_io::state_test_support::snapshot().candidate_rows - rows,
        1
    );
    assert_eq!(gat_io::lock_test_support::file_validation_parses(), parses);
    assert_eq!(outcome.checked, 1);
    assert_eq!(outcome.missing.len(), 1);
    assert_eq!(outcome.missing[0].representative_path, "data/a.bin");
}

#[test]
fn remote_status_discards_buffered_rows_when_a_later_mirror_row_is_invalid() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");
    let paths = ["data/a.bin", "data/b.bin", "other.bin"];
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    for path in paths {
        std::fs::write(tmp.path().join(path), path).unwrap();
    }
    add(&repo, &paths.map(PathBuf::from), &NoopProgress).unwrap();

    // Make the first buffered path distinguishable from its lock row.
    // The second path fails decoding while the lock itself is still valid.
    rusqlite::Connection::open(tmp.path().join(".gat/state/state.sqlite3"))
        .unwrap()
        .execute_batch(
            "UPDATE state SET path = 'data/first.bin' WHERE path = 'data/a.bin';
             UPDATE state SET path = 'data/last/../bad.bin' WHERE path = 'data/b.bin';",
        )
        .unwrap();
    let selection = scoped_selection(Path::new("data"));
    let reads = gat_io::state_test_support::snapshot().candidate_rows;
    let opens = engine_test_support::remote_open_count_for("origin");
    let outcome =
        gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress).unwrap();
    assert_eq!(
        gat_io::state_test_support::snapshot().candidate_rows - reads,
        2
    );
    assert_eq!(
        engine_test_support::remote_open_count_for("origin") - opens,
        1
    );
    assert_eq!(outcome.checked, 2);
    assert!(
        outcome
            .missing
            .iter()
            .map(|copy| copy.representative_path.as_str())
            .eq(["data/a.bin", "data/b.bin"])
    );
}

#[test]
fn remote_status_reports_a_corrupt_lock_before_selection_errors_or_remote_work() {
    use gat_command::{RemoteStatusError::Setup, RequestedSelection, TransferSetupError};

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");
    std::fs::write(tmp.path().join("a.bin"), b"a-content").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let unknown = gat_command::TransferRequest {
        selection: RequestedSelection::Named("unknown".into()),
        ..Default::default()
    };
    let before = engine_test_support::remote_open_count_for("origin");
    assert!(matches!(
        gat_command::remote_status(&repo, unknown.clone(), &NoopProgress),
        Err(Setup(TransferSetupError::Repository(error)))
            if matches!(*error, gat_engine::RepositoryError::UnknownSelection { .. })
    ));

    // The known selection is still valid. An unrelated, malformed row in
    // the live lock must invalidate the old mirror and fail the whole read.
    let lock = tmp.path().join("gat.lock");
    let mut bytes = std::fs::read(&lock).unwrap();
    bytes.extend_from_slice(b"z.bin\tinvalid\n");
    std::fs::write(&lock, bytes).unwrap();
    let known = scoped_selection(Path::new("a.bin"));
    let history = HistorySelection::conservative_default();
    for request in [
        request(&known, None, None),
        request(&known, None, Some(&history)),
        gat_command::TransferRequest {
            history: Some(history),
            ..unknown.clone()
        },
        unknown,
    ] {
        assert!(matches!(
            gat_command::remote_status(&repo, request, &NoopProgress),
            Err(Setup(TransferSetupError::Acquisition(error)))
                if matches!(error.kind(), gat_engine::RepoSnapshotErrorKind::Lock(_))
        ));
    }
    assert_eq!(engine_test_support::remote_open_count_for("origin"), before);
}

/// Route-consistent remote resolution: an empty selection performs no
/// path-based remote work, so neither a bare `status --remote` (which routes
/// each path independently) nor an explicit, validated `--remote NAME` may
/// open a remote, even though a `remotes.default` remote is configured.
#[test]
fn remote_status_never_opens_a_remote_for_an_empty_selection() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");
    // Deliberately no `gat add`: the selection has nothing to check.

    let origin = RemoteName::from_string("origin".to_string());
    for remote in [None, Some(&origin)] {
        let before = engine_test_support::remote_open_count_for("origin");
        let selection = Selection::root();
        let outcome =
            gat_command::remote_status(&repo, request(&selection, remote, None), &NoopProgress)
                .unwrap();
        let after = engine_test_support::remote_open_count_for("origin");

        assert_eq!(outcome.checked, 0, "{remote:?}");
        assert_eq!(
            after, before,
            "{remote:?}: a selection with no work must stay on the network-free path"
        );
    }
}

#[test]
fn history_selection_reports_an_older_revision_missing_while_current_is_clean() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");

    std::fs::write(tmp.path().join("a.bin"), b"version-a").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version a");

    std::fs::write(tmp.path().join("a.bin"), b"version-b-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version b");

    // Only the current (B) content is on the remote.
    push(&repo, None, None, &NoopProgress).unwrap();

    let path_selection = Selection::root();
    let current =
        gat_command::remote_status(&repo, request(&path_selection, None, None), &NoopProgress)
            .unwrap();
    assert_eq!(current.missing.len(), 0);

    let selection = gat_core::history::HistorySelection::new(
        vec![gat_core::history::HistoryRoot::Revision(
            "HEAD~1".to_string().into(),
        )],
        gat_core::history::HistoryTraversal::Ancestors { per_root: None },
    );
    let path_selection = Selection::root();
    let scans = gat_io::lock_test_support::shard_stat_passes;
    let before = scans();
    let historical = gat_command::remote_status(
        &repo,
        request(&path_selection, None, Some(&selection)),
        &NoopProgress,
    )
    .unwrap();
    // History checks need the generation, not all current rows.
    assert_eq!(scans() - before, 1);
    assert_eq!(historical.checked, 1);
    assert_eq!(historical.missing.len(), 1);
    assert_eq!(historical.missing[0].representative_path, "a.bin");
}

#[test]
fn duplicate_oid_across_selected_rows_produces_one_selected_object() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");

    std::fs::write(tmp.path().join("a.bin"), b"same-content").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"same-content").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();

    let selection = Selection::root();
    let outcome =
        gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress).unwrap();
    assert_eq!(outcome.checked, 1);
    assert_eq!(outcome.missing.len(), 1);
}

#[test]
fn remote_status_progress_reports_selection_resolution_and_remote_checks() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");
    let progress = RecordingProgress::new();
    let selection = gat_core::history::HistorySelection::new(
        vec![gat_core::history::HistoryRoot::Revision(
            "HEAD".to_string().into(),
        )],
        gat_core::history::HistoryTraversal::Ancestors { per_root: None },
    );

    let path_selection = Selection::root();
    let outcome = gat_command::remote_status(
        &repo,
        request(&path_selection, None, Some(&selection)),
        &progress,
    )
    .unwrap();

    // File remotes have no readiness phase. Selection and object checks
    // share the current logical task without a Connecting activity.
    assert_eq!(progress.count_of(ProgressOperation::RemoteStatus), 1);
    let task = progress.only(ProgressOperation::RemoteStatus);
    assert_eq!(
        task.activities,
        vec![
            ProgressActivity::ResolvingSelection,
            ProgressActivity::CheckingRemote,
        ]
    );
    assert_eq!(task.position, outcome.checked as u64);
    assert_eq!(progress.max_active_tasks(), 1);
}

/// With distinct objects the path and check counts agree. Exercise tiny
/// limits so no batch boundary can hide an extra progress increment.
#[test]
fn remote_status_position_equals_checked_count_and_is_never_doubled() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");

    // Grow one repository between cases; each operation still checks the
    // three times the in-flight limit plus one object.
    let mut seeded = 0;
    for in_flight in [1usize, 2, 3, 5] {
        let count = in_flight * 3 + 1;
        let mut paths = Vec::new();
        for i in seeded..count {
            let path = format!("obj-{i}.bin");
            std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
            paths.push(PathBuf::from(path));
        }
        add(&repo, &paths, &NoopProgress).unwrap();
        seeded = count;

        let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
        let progress = RecordingProgress::new();
        let config_loads_before = gat_engine::test_support::config_loads();
        let selection = Selection::root();
        let outcome = gat_command::test_support::remote_status_with_limits(
            &repo,
            limits,
            request(&selection, None, None),
            &progress,
        )
        .unwrap();

        let task = progress.only(ProgressOperation::RemoteStatus);
        assert_eq!(
            task.position, outcome.checked as u64,
            "in-flight limit {in_flight}: final position must equal the exact checked count, \
             never a multiple of it"
        );
        assert_eq!(
            task.activities.last(),
            Some(&gat_core::progress::ProgressActivity::CheckingRemote)
        );
        assert_eq!(outcome.checked, count);
        assert_eq!(
            gat_engine::test_support::config_loads() - config_loads_before,
            1,
            "in-flight limit {in_flight}: one remote-status operation must load effective config once"
        );
    }
}

/// An end-to-end `gat status --remote`,
/// driven under deliberately tiny positive `ExecutionLimits` over a
/// selection several times the in-flight limit, with some objects present
/// on the remote and some missing interleaved, must still report the exact
/// correct
/// missing set -- the same observable behavior a production-limits
/// run produces.
#[test]
fn remote_status_with_tiny_limits_reports_the_correct_missing_set_across_many_refills() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = file_remote(&repo, "origin");

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    let count = in_flight * 2 + 1;
    let mut paths = Vec::new();
    for i in 0..count {
        let path = format!("obj-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    // After the push, remove every other object's file straight from
    // the remote's storage directory, so "missing from remote"
    // entries are interleaved with present ones rather than contiguous.
    let expected_missing: std::collections::BTreeSet<usize> =
        (0..count).filter(|i| i % 2 != 0).collect();
    for i in &expected_missing {
        let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
            .unwrap()
            .entries
            .iter()
            .find(|e| e.path == format!("obj-{i}.bin"))
            .unwrap()
            .oid;
        let key = object_key_oid(&oid);
        let _ = std::fs::remove_file(remote_dir.path().join(key));
    }

    let selection = Selection::root();
    let outcome = gat_command::test_support::remote_status_with_limits(
        &repo,
        limits,
        request(&selection, None, None),
        &NoopProgress,
    )
    .unwrap();

    assert_eq!(outcome.checked, count);
    let reported_missing: std::collections::BTreeSet<usize> = outcome
        .missing
        .iter()
        .map(|obj| {
            obj.representative_path
                .as_str()
                .trim_start_matches("obj-")
                .trim_end_matches(".bin")
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(
        reported_missing, expected_missing,
        "the exact missing set must be reported under tiny limits"
    );
}

/// The engine scheduler can report results out of input order (covered by
/// its deterministic reversed-completion unit test). This command-level
/// test covers the other half of the contract: a concurrent status check
/// still emits `missing` in original selection order, never callback order.
#[test]
fn remote_status_missing_output_preserves_selection_order_regardless_of_presence_completion_order()
{
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "origin");

    let count = 16;
    let mut paths = Vec::new();
    for i in 0..count {
        let path = format!("obj-{i:02}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();

    // Every object is missing from the remote (nothing pushed), so
    // `missing` covers the entire selection: any accidental
    // completion-order leak would be immediately visible as a
    // non-ascending sequence.
    let selection = Selection::root();
    let outcome =
        gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress).unwrap();

    assert_eq!(outcome.checked, count);
    assert_eq!(outcome.missing.len(), count);
    let reported_order: Vec<usize> = outcome
        .missing
        .iter()
        .map(|obj| {
            obj.representative_path
                .as_str()
                .trim_start_matches("obj-")
                .trim_end_matches(".bin")
                .parse()
                .unwrap()
        })
        .collect();
    let expected_order: Vec<usize> = (0..count).collect();
    assert_eq!(
        reported_order, expected_order,
        "missing objects must be reported in original selection order, \
         never in remote-presence completion order"
    );
}

/// Route-consistent remote resolution: a repository with only
/// per-path routes configured (no `remotes.default` at all) must
/// still support a bare `gat status --remote` -- the same
/// `EffectivePathPolicy::resolved_remote_for_path` precedence
/// `push`/`fetch` already rely on applies here too, so the absence
/// of a default remote is not an error as long as every selected
/// path resolves through some route.
#[test]
fn remote_status_resolves_a_route_only_repository_with_no_default_remote() {
    use gat_core::config::RouteConfig;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote_dir = file_remote(&repo, "routed");

    let mut cfg = repo.load_config().unwrap();
    cfg.remotes.default = None;
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("a.bin".to_string()),
        RouteConfig {
            path: gp("a.bin"),
            remote: gat_core::name::RemoteName::from_string("routed".to_string()),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();

    let selection = Selection::root();
    let outcome =
        gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress).unwrap();
    assert_eq!(outcome.checked, 1);
    assert_eq!(outcome.missing.len(), 1);
    assert_eq!(outcome.missing[0].representative_path, "a.bin");
    assert_eq!(outcome.missing[0].remote_name.as_str(), "routed");
}

/// Route-consistent remote resolution: a path with no configured
/// route and no `remotes.default` produces the same actionable,
/// path-specific "no remote configured" error `push`/`fetch` already
/// surface, not a generic/blank failure.
#[test]
fn remote_status_errors_on_a_path_with_no_route_and_no_default_remote() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    // Deliberately no remote configured at all.

    let selection = Selection::root();
    let err = gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress)
        .unwrap_err();
    assert!(
        err.to_string().contains("a.bin"),
        "error must name the specific unrouted path, got: {err}"
    );
}

/// Route-consistent remote resolution: the same oid selected via two
/// paths that route to two *different* remotes must produce two
/// distinct `(remote, oid)` checks (never deduplicated purely by
/// oid), while missing/present status is tracked independently per
/// remote.
#[test]
fn remote_status_same_oid_on_two_routes_produces_two_distinct_checks() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _origin_dir = file_remote(&repo, "origin");
    let _backup_dir = file_remote(&repo, "backup");

    route_add(&repo, "b.bin", "backup", "b.bin").unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"shared-bytes").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"shared-bytes").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();

    // Only present on `origin`, so `a.bin` (routed to `origin`) is
    // clean while `b.bin` (routed to `backup`) is still missing --
    // proving the two routes were checked independently rather than
    // deduplicated by oid alone.
    let selection = scoped_selection(Path::new("a.bin"));
    push(&repo, Some(&selection), None, &NoopProgress).unwrap();

    let selection = Selection::root();
    let outcome =
        gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress).unwrap();
    assert_eq!(
        outcome.checked, 2,
        "the same oid routed to two different remotes must count as two checks"
    );
    assert_eq!(outcome.missing.len(), 1);
    assert_eq!(outcome.missing[0].representative_path, "b.bin");
    assert_eq!(outcome.missing[0].remote_name.as_str(), "backup");
}

/// Route-consistent remote resolution: a configured remote that no
/// selected path routes to must never be opened by a bare `status
/// --remote`, mirroring `push_never_opens_a_configured_remote_that_no_object_routes_to`.
#[test]
fn remote_status_never_opens_a_configured_remote_that_no_object_routes_to() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();

    let _origin_dir = file_remote(&repo, "origin");
    let _unused_dir = file_remote(&repo, "unused");

    let origin_before = engine_test_support::remote_open_count_for("origin");
    let unused_before = engine_test_support::remote_open_count_for("unused");

    let selection = Selection::root();
    gat_command::remote_status(&repo, request(&selection, None, None), &NoopProgress).unwrap();

    assert_eq!(
        engine_test_support::remote_open_count_for("origin") - origin_before,
        1,
        "the default `origin` remote must be opened exactly once for the one checked object"
    );
    assert_eq!(
        engine_test_support::remote_open_count_for("unused") - unused_before,
        0,
        "a configured remote with no routed/default obligation must never be opened"
    );
}

/// An explicit `gat status --remote NAME` naming an unknown remote
/// must fail with an actionable error naming that remote, the same
/// as `push`/`fetch`'s explicit-name validation.
#[test]
fn remote_status_explicit_unknown_remote_name_errors() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let selection = Selection::root();
    let remote = RemoteName::from_string("does-not-exist".to_string());
    let err = gat_command::remote_status(
        &repo,
        request(&selection, Some(&remote), None),
        &NoopProgress,
    )
    .unwrap_err();
    assert!(err.to_string().contains("does-not-exist"));
}

/// Route-consistent remote resolution: an explicit `--remote NAME`
/// has strictly higher precedence than path routing, exactly as it
/// does for `push`/`fetch`. With two paths routed to two different
/// configured remotes, `gat status --remote override` must check
/// *both* against the explicitly named `override` remote, never
/// against either path's configured route -- opening `override` and
/// leaving both routed remotes untouched.
#[test]
fn remote_status_explicit_name_overrides_both_paths_configured_routes() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let _first_route_dir = file_remote(&repo, "route-a");
    let _second_route_dir = file_remote(&repo, "route-b");
    let _override_dir = file_remote(&repo, "override");
    route_add(&repo, "a.bin", "route-a", "a.bin").unwrap();
    route_add(&repo, "b.bin", "route-b", "b.bin").unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"a-content").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"b-content").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    // Deliberately never pushed anywhere: both objects are missing
    // from every remote, including `override`.

    let first_route_opens_before = engine_test_support::remote_open_count_for("route-a");
    let second_route_opens_before = engine_test_support::remote_open_count_for("route-b");
    let override_before = engine_test_support::remote_open_count_for("override");

    let selection = Selection::root();
    let remote = RemoteName::from_string("override".to_string());
    let outcome = gat_command::remote_status(
        &repo,
        request(&selection, Some(&remote), None),
        &NoopProgress,
    )
    .unwrap();

    assert_eq!(
        outcome.checked, 2,
        "both selected objects must be checked, both against the override remote"
    );
    assert_eq!(outcome.missing.len(), 2);
    for missing in &outcome.missing {
        assert_eq!(
            missing.remote_name.as_str(),
            "override",
            "an explicit --remote NAME must override both paths' configured routes"
        );
        assert_eq!(
            missing.route, None,
            "an explicit override is not a route -- route must be None"
        );
    }

    assert_eq!(
        engine_test_support::remote_open_count_for("override") - override_before,
        1,
        "the explicitly named override remote must be opened exactly once"
    );
    assert_eq!(
        engine_test_support::remote_open_count_for("route-a") - first_route_opens_before,
        0,
        "a.bin's configured route must never be opened when --remote override wins"
    );
    assert_eq!(
        engine_test_support::remote_open_count_for("route-b") - second_route_opens_before,
        0,
        "b.bin's configured route must never be opened when --remote override wins"
    );
}

/// An earlier object's presence failure takes precedence over a later walk
/// failure, and an earlier walk failure over a later object's presence
/// failure, at every in-flight limit.
#[test]
fn remote_status_reports_the_earlier_of_a_walk_and_a_presence_failure() {
    common::enter_remote_runtime!();
    let selection = Selection::root();
    for in_flight in [1, 8] {
        let status = |files: &[&str]| {
            let fixture = common::precedence_repo(files);
            let limits = gat_engine::ExecutionLimits::for_test(in_flight, 4096, 8, 4);
            gat_command::test_support::remote_status_with_limits(
                &fixture.repo,
                limits,
                request(&selection, None, None),
                &NoopProgress,
            )
            .unwrap_err()
            .to_string()
        };
        let error = status(&["a-bad.bin", "b-good.bin", "m-unrouted.bin"]);
        assert!(
            error.contains("bad") && !error.contains("m-unrouted.bin"),
            "limit {in_flight}: {error}"
        );
        let error = status(&["b-good.bin", "m-unrouted.bin", "z-bad.bin"]);
        assert!(
            error.contains("m-unrouted.bin"),
            "limit {in_flight}: {error}"
        );
    }
}
