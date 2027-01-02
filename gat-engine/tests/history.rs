use gat_core::history::{HistoryRoot, HistorySelection, HistoryTraversal};
use gat_core::lexical_path::GatPath;
use gat_core::lock::Lock;
use gat_core::oid::Oid;

#[test]
fn history_observes_cancellation_even_when_commits_reuse_a_lock() {
    let temp = test_support_git::empty_git_repo();
    let root = temp.path();
    std::fs::write(
        root.join("gat.lock"),
        format!("{}\n", gat_core::lock::VERSION),
    )
    .unwrap();
    test_support_git::commit_all(root, "first lock");
    std::fs::write(root.join("unrelated"), "change").unwrap();
    test_support_git::commit_all(root, "same lock");

    let assert_cancelled = |traversal, before_walk: bool| {
        let selection = HistorySelection::new(vec![HistoryRoot::Head], traversal);
        let invocation = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0]).unwrap();
        let repo = invocation.repository_at(root.to_owned());
        let cancellation = invocation.cancellation();
        if before_walk {
            cancellation.cancel();
        }
        let mut calls = 0;
        let error = repo
            .visit_history_lock_files::<Box<dyn std::error::Error>>(&selection, |_| {
                calls += 1;
                cancellation.cancel();
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<gat_engine::RepositoryError>(),
            Some(gat_engine::RepositoryError::Cancelled)
        ));
        assert_eq!(calls, usize::from(!before_walk));
    };
    let ancestors = HistoryTraversal::Ancestors { per_root: None };
    assert_cancelled(ancestors, true);
    assert_cancelled(ancestors, false);
    assert_cancelled(HistoryTraversal::Tips, false);

    // A final cancellation check alone would miss a second callback.
    std::fs::write(
        root.join("gat.lock"),
        format!("{}\n{}\ta.bin\n", gat_core::lock::VERSION, "1".repeat(64)),
    )
    .unwrap();
    test_support_git::commit_all(root, "distinct lock");
    assert_cancelled(ancestors, false);
}

#[test]
fn history_visitor_preserves_callback_errors_and_stops_immediately() {
    let temp = test_support_git::empty_git_repo();
    let repo = gat_engine::test_support::repository(temp.path());
    let mut lock = Lock::default();
    for path in ["a.bin", "b.bin"] {
        lock.upsert(
            GatPath::parse_canonical(path).unwrap(),
            Oid::from_hex(&"1".repeat(64)).unwrap(),
        );
        repo.publish_lock_fixture(&lock).unwrap();
        test_support_git::commit_all(temp.path(), path);
    }
    let selection = HistorySelection::new(
        vec![HistoryRoot::Head],
        HistoryTraversal::Ancestors { per_root: None },
    );
    let error = Box::new(std::io::Error::other("callback stopped"));
    let original = std::ptr::from_ref(error.as_ref());
    let mut error: Option<Box<dyn std::error::Error>> = Some(error);
    let mut calls = 0;
    let returned = repo
        .visit_history_lock_files(&selection, |_| {
            calls += 1;
            Err(error.take().unwrap())
        })
        .unwrap_err();
    assert_eq!(calls, 1);
    assert!(std::ptr::eq(
        original,
        returned.downcast_ref::<std::io::Error>().unwrap()
    ));
}
