use gat_core::lexical_path::GatPath;
use gat_core::lock::{Entry, Lock};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use gat_io::{ObjectVerification, RecoverySources, RepositoryLayout, VerifiedCacheEntry};

fn statuses(entries: Vec<VerifiedCacheEntry>) -> Vec<ObjectVerification> {
    entries
        .into_iter()
        .map(|entry| match entry {
            VerifiedCacheEntry::Valid(_) => ObjectVerification::Valid,
            VerifiedCacheEntry::Missing => ObjectVerification::Missing,
            VerifiedCacheEntry::Corrupt => ObjectVerification::Corrupt,
            VerifiedCacheEntry::Deferred => panic!("the search was withdrawn"),
        })
        .collect()
}

#[test]
fn withdrawing_a_search_between_pages_preserves_publications_and_allows_a_later_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = RepositoryLayout::at(tmp.path().to_owned());
    let cache = repo.resolve_cache_root(None);
    let client = cache.open_client();
    let [ready, stopped, pending] = ["ready", "stopped", "pending"]
        .map(|s| Oid::from_bytes(*blake3::hash(s.as_bytes()).as_bytes()));
    let mut lock = Lock::default();
    for (oid, content, count) in [
        (ready, "ready", 1),
        (stopped, "stopped", 70),
        (pending, "pending", 70),
    ] {
        for n in 0..count {
            let name = format!("{content}-{n:02}");
            if n == count - 1 {
                std::fs::write(tmp.path().join(&name), content).unwrap();
            }
            lock.entries.push(Entry {
                path: GatPath::parse_canonical(&name).unwrap(),
                oid,
            });
        }
    }
    std::fs::write(tmp.path().join("gat.lock"), lock.to_string()).unwrap();
    let lock = gat_io::LockStore::read_repository(&repo).unwrap();
    let selection = Selection::root();
    let mut sources =
        RecoverySources::from_lock(repo.worktree_client().source(), &lock, &selection, None);
    let mut work = client.prepare_verification(&[ready, stopped, pending]);
    let mut first = true;
    let ticket = loop {
        let mut ticket = work.verify(|| false).unwrap();
        if !first {
            ticket.retain_recovery(|oid| *oid == pending);
        }
        first = false;
        match ticket.prepare_recovery(&mut sources, |_| None).unwrap() {
            std::ops::ControlFlow::Continue(next) => work = next,
            std::ops::ControlFlow::Break(ticket) => break ticket,
        }
    };
    assert!(matches!(
        client.commit_verified_objects(ticket).unwrap().as_slice(),
        [
            VerifiedCacheEntry::Valid(_),
            VerifiedCacheEntry::Deferred,
            VerifiedCacheEntry::Valid(_)
        ]
    ));
    assert!(!cache.presence().contains(&stopped));

    // Dropping a request before the first page must also leave no stale
    // miss that could hide the last copy from a slower, earlier request.
    let mut ticket = client
        .prepare_verification(&[stopped])
        .verify(|| false)
        .unwrap();
    ticket.retain_recovery(|_| false);
    let ticket = ticket
        .prepare_recovery(&mut sources, |_| None)
        .unwrap()
        .break_value()
        .unwrap();
    assert!(matches!(
        client.commit_verified_objects(ticket).unwrap().as_slice(),
        [VerifiedCacheEntry::Deferred]
    ));
    let mut work = client.prepare_verification(&[stopped]);
    let ticket = loop {
        match work
            .verify(|| false)
            .unwrap()
            .prepare_recovery(&mut sources, |_| None)
            .unwrap()
        {
            std::ops::ControlFlow::Continue(next) => work = next,
            std::ops::ControlFlow::Break(ticket) => break ticket,
        }
    };
    assert_eq!(
        statuses(client.commit_verified_objects(ticket).unwrap()),
        [ObjectVerification::Valid]
    );
}

#[test]
fn alternate_recovery_can_only_publish_to_the_cache_that_issued_the_ticket() {
    let dest = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let root = RepositoryLayout::at(dest.path().to_owned()).resolve_cache_root(None);
    let other = RepositoryLayout::at(source.path().to_owned());
    let client = root.open_client();
    let content = b"available only in the other worktree";
    let oid = Oid::from_bytes(*blake3::hash(content).as_bytes());
    let mut lock = Lock::default();
    // Continue into a later page after absent paths and a mismatching file.
    for i in 0..70 {
        lock.entries.push(Entry {
            path: GatPath::parse_canonical(&format!("b-{i:02}")).unwrap(),
            oid,
        });
    }
    std::fs::write(source.path().join("b-00"), b"local modification").unwrap();
    std::fs::write(source.path().join("b-69"), content).unwrap();
    std::fs::write(source.path().join("gat.lock"), lock.to_string()).unwrap();
    let lock = gat_io::LockStore::read_repository(&other).unwrap();
    let selection = Selection::root();
    let mut sources =
        RecoverySources::from_lock(other.worktree_client().source(), &lock, &selection, None);
    // The recovery page is a sparse subset of the verification batch.
    // Its result belongs to both occurrences of the recovered object.
    let (present, _) = root.writer().ingest(&b"already cached"[..]).unwrap();
    let absent = Oid::from_bytes([6; 32]);
    let mut work = client.prepare_verification(&[present.oid, absent, oid, oid]);
    let ticket = loop {
        match work
            .verify(|| false)
            .unwrap()
            .prepare_recovery(&mut sources, |_| None)
            .unwrap()
        {
            std::ops::ControlFlow::Continue(next) => work = next,
            std::ops::ControlFlow::Break(ticket) => break ticket,
        }
    };
    assert_eq!(
        statuses(client.commit_verified_objects(ticket).unwrap()),
        [
            ObjectVerification::Valid,
            ObjectVerification::Missing,
            ObjectVerification::Valid,
            ObjectVerification::Valid,
        ]
    );
    assert_eq!(
        root.open_client().verify(&oid).unwrap(),
        ObjectVerification::Valid
    );
    assert!(!other.resolve_cache_root(None).presence().contains(&oid));
}

#[test]
fn foreign_ticket_is_verified_against_the_receiving_cache() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let a = RepositoryLayout::at(a.path().to_path_buf()).resolve_cache_root(None);
    let b = RepositoryLayout::at(b.path().to_path_buf()).resolve_cache_root(None);
    let (ingested, _) = a.writer().ingest(&b"present only in A"[..]).unwrap();
    let completed = a
        .open_client()
        .prepare_verification(&[ingested.oid])
        .verify(|| false)
        .unwrap();
    let receiver = b.open_client();
    assert_eq!(
        statuses(receiver.commit_verified_objects(completed).unwrap()),
        vec![ObjectVerification::Missing]
    );
    assert_eq!(
        receiver.verify(&ingested.oid).unwrap(),
        ObjectVerification::Missing
    );
}

#[test]
fn publication_invalidates_both_pending_and_memo_only_tickets() {
    let temp = tempfile::tempdir().unwrap();
    let root = RepositoryLayout::at(temp.path().to_path_buf()).resolve_cache_root(None);
    let client = root.open_client();
    let bytes = b"newly published";
    let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(bytes).as_bytes());
    let pending = client
        .prepare_verification(&[oid])
        .verify(|| false)
        .unwrap();
    assert_eq!(client.verify(&oid).unwrap(), ObjectVerification::Missing);
    let known = client
        .prepare_verification(&[oid])
        .verify(|| false)
        .unwrap();
    let (_, receipt) = root.writer().ingest(&bytes[..]).unwrap();
    client.record_publications(&[receipt]);
    for ticket in [pending, known] {
        assert_eq!(
            statuses(client.commit_verified_objects(ticket).unwrap()),
            vec![ObjectVerification::Valid]
        );
    }
    assert_eq!(client.verify(&oid).unwrap(), ObjectVerification::Valid);
}
