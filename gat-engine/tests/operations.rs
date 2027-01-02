use gat_core::config::ConfigScope;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Lock;
use gat_core::oid::Oid;
use gat_core::progress::NoopProgress;
use gat_core::selection::Selection;
use gat_engine::{
    DesiredOperation, Repository, RepositoryStateError, acquire_operation_without_desired_state,
};

fn repository() -> (tempfile::TempDir, Repository) {
    let temp = test_support_git::empty_git_repo();
    std::fs::write(temp.path().join("README"), "fixture\n").expect("write initial file");
    test_support_git::commit_all(temp.path(), "initial");
    let repo = gat_engine::test_support::repository(temp.path());
    (temp, repo)
}

fn lock_with(path: &str, byte: char) -> Lock {
    let mut lock = Lock::default();
    lock.upsert(
        GatPath::parse_canonical(path).expect("canonical fixture path"),
        Oid::from_hex(&byte.to_string().repeat(64)).expect("valid fixture object id"),
    );
    lock
}

#[test]
fn git_maintenance_holds_the_repository_lock_until_publication() {
    use gat_io::gitignore_test_support as hooks;
    use std::cell::Cell;
    use std::rc::Rc;

    let (temp, repo) = repository();
    repo.publish_lock_fixture(&lock_with("data.bin", '1'))
        .unwrap();
    let lock = std::fs::File::options()
        .write(true)
        .open(temp.path().join(".gat/state/sync.lock"))
        .unwrap();
    let publications = Rc::new(Cell::new(0));
    let observed = Rc::clone(&publications);
    hooks::set_before_revalidate(move |_| {
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        observed.set(observed.get() + 1);
    });
    repo.maintenance().repair_git().unwrap();
    repo.publish_lock_fixture(&lock_with("other.bin", '2'))
        .unwrap();
    repo.maintenance().clean_git().unwrap();
    hooks::clear_before_revalidate();
    assert_eq!(publications.get(), 2);
}

#[test]
fn desired_operation_exposes_one_coherent_view_and_finishes_into_its_operation() {
    let (_temp, repo) = repository();
    repo.publish_lock_fixture(&lock_with("data.bin", '1'))
        .expect("publish desired state");

    let desired = DesiredOperation::acquire(&repo, &NoopProgress).expect("acquire operation");
    let mut seen = Vec::new();
    desired
        .desired_view()
        .visit_entries(&Selection::root(), |entry| {
            seen.push(entry.into_owned().path);
            Ok::<(), RepositoryStateError>(())
        })
        .expect("visit desired entries");
    assert_eq!(seen, vec![GatPath::parse_canonical("data.bin").unwrap()]);

    let operation = desired.finish_selection();
    assert!(std::ptr::eq(operation.repo(), &raw const repo));
    assert_eq!(operation.config().sync.trust_state, None);
}

#[test]
fn acquired_operations_keep_their_config_snapshot() {
    let (_temp, repo) = repository();
    let desired = DesiredOperation::acquire(&repo, &NoopProgress).expect("acquire operation");
    assert_eq!(desired.operation().config().sync.trust_state, None);

    let mut config = repo
        .load_config_scoped(ConfigScope::Project)
        .expect("load project config");
    config.sync.trust_state = Some(true);
    repo.write_scoped_config_fixture(&config, ConfigScope::Project)
        .expect("save project config");

    assert_eq!(desired.operation().config().sync.trust_state, None);
    let next = DesiredOperation::acquire(&repo, &NoopProgress).expect("reacquire operation");
    assert_eq!(next.operation().config().sync.trust_state, Some(true));
}

#[cfg(feature = "test-support")]
#[test]
fn public_acquisition_paths_load_config_once_without_reobserving_warm_desired_state() {
    let (_temp, repo) = repository();
    repo.publish_lock_fixture(&lock_with("data.bin", '3'))
        .expect("publish desired state");

    DesiredOperation::acquire(&repo, &NoopProgress).expect("warm desired state");
    gat_engine::test_support::reset_canonical_observations();
    let before = gat_engine::test_support::config_loads();
    DesiredOperation::acquire(&repo, &NoopProgress).expect("acquire desired operation");
    assert_eq!(gat_engine::test_support::config_loads() - before, 1);
    assert_eq!(gat_engine::test_support::canonical_observations(), 0);

    // Without a refresh identity to reuse, the desired-free path observes
    // the revision exactly once.
    gat_engine::test_support::reset_canonical_observations();
    let before = gat_engine::test_support::config_loads();
    let operation = acquire_operation_without_desired_state(&repo, &NoopProgress)
        .expect("acquire desired-free operation");
    assert_eq!(gat_engine::test_support::config_loads() - before, 1);
    assert_eq!(gat_engine::test_support::canonical_observations(), 1);
    assert!(std::ptr::eq(operation.repo(), &raw const repo));
}
