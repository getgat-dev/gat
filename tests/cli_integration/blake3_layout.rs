//! End-to-end assertions that the whole finalized content-addressed
//! object layout -- `.gat/objects/blake3/xx/yy/oid` locally,
//! `blake3/xx/yy/oid` on a remote -- is what every full user-facing
//! command flow (add/push/fetch/sync, repair, local `gc`, remote `gc`)
//! actually produces and consumes, driven purely through the compiled
//! `gat` binary rather than internal helpers.

use gat_core::oid::Oid;
use gat_io::{OBJECT_HASH_NAMESPACE, RepositoryLayout, object_key_oid};

use crate::common::{
    add_default_file_remote, assert_ok, commit_all, corrupt_only_cached_object, count_files, gat,
    git, init_repo, only_tracked_oid, stderr,
};

#[test]
fn scoped_sync_recovers_a_lost_cache_even_with_warm_materialized_state() {
    let tmp = init_repo();
    let dir = tmp.path();
    let file = dir.join("big.bin");
    std::fs::write(&file, b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    let lock = std::fs::read(dir.join("gat.lock")).unwrap();
    let cache = RepositoryLayout::at(dir.to_path_buf()).resolve_cache_root(None);
    let oid = only_tracked_oid(dir);
    let object = cache.object_path_for_test(&oid);
    cache.make_object_writable_for_test(&oid).unwrap();
    std::fs::remove_dir_all(cache.display_path()).unwrap();

    let trusted = gat(dir, &["sync", "--path", ".", "--trust-state"]);
    assert_ok(&trusted, "gat sync --path . --trust-state");
    assert!(!object.exists());

    let preview = gat(dir, &["sync", "--path", ".", "--dry-run"]);
    assert_ok(&preview, "gat sync --path . --dry-run");
    assert!(preview.stdout.is_empty());
    assert!(stderr(&preview).contains("would recover 1 cache object from working files"));
    assert!(!object.exists());

    let sync = gat(dir, &["sync", "--path", "."]);
    assert_ok(&sync, "gat sync --path .");
    assert!(sync.stdout.is_empty());
    assert!(stderr(&sync).contains("recovered 1 cache object from working files"));
    assert_eq!(std::fs::read(&object).unwrap(), b"payload");
    assert_eq!(std::fs::read(&file).unwrap(), b"payload");
    assert_eq!(std::fs::read(dir.join("gat.lock")).unwrap(), lock);
}

#[test]
fn add_push_fetch_sync_only_ever_touch_the_blake3_namespaced_local_and_remote_paths() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");

    let oid = only_tracked_oid(dir);
    let cache_root = RepositoryLayout::at(dir.to_path_buf()).resolve_cache_root(None);
    let local_object_path = cache_root.object_path_for_test(&oid);
    assert!(
        local_object_path.is_file(),
        "expected `gat add` to have written the object at {}",
        local_object_path.display()
    );
    assert!(
        local_object_path.starts_with(cache_root.display_path().join(OBJECT_HASH_NAMESPACE)),
        "the added object must live under the blake3/ namespace"
    );

    commit_all(dir, "add big.bin");
    assert_ok(&gat(dir, &["push"]), "gat push");

    let remote_object_key = object_key_oid(&oid);
    assert!(
        remote_dir.path().join(&remote_object_key).is_file(),
        "expected `gat push` to have written the object at the blake3-namespaced remote key {remote_object_key}"
    );
    assert_eq!(
        count_files(remote_dir.path()),
        1,
        "the pushed object must be the only file on the remote"
    );

    // Simulate a second clone with an empty local cache.
    let clone = tempfile::tempdir().unwrap();
    let clone_dir = clone.path();
    assert_ok(
        &git(
            dir,
            &[
                "clone",
                "-q",
                dir.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
        ),
        "git clone",
    );
    assert_ok(&gat(clone_dir, &["init"]), "gat init in clone");
    // `origin` was already committed to the tracked `gat.yaml` project
    // config before the clone, so it's inherited here -- re-adding it
    // would be rejected as a duplicate remote.
    let clone_cache_root = RepositoryLayout::at(clone_dir.to_path_buf()).resolve_cache_root(None);
    let clone_local_object_path = clone_cache_root.object_path_for_test(&oid);
    assert!(
        !clone_local_object_path.exists(),
        "the clone's cache must start without the object"
    );
    assert_ok(&gat(clone_dir, &["fetch"]), "gat fetch");

    assert!(
        clone_local_object_path.is_file(),
        "expected `gat fetch` to have written the object at {}",
        clone_local_object_path.display()
    );

    assert_ok(&gat(clone_dir, &["sync"]), "gat sync");
    let content = std::fs::read_to_string(clone_dir.join("big.bin")).unwrap();
    assert_eq!(content, "payload");
}

#[test]
fn repair_re_fetches_a_corrupted_object_back_to_its_blake3_namespaced_path() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"original content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");
    assert_ok(&gat(dir, &["push"]), "gat push");

    let obj_path = corrupt_only_cached_object(dir);
    std::fs::remove_file(dir.join("big.bin")).unwrap();

    assert_ok(&gat(dir, &["sync", "--repair"]), "gat sync --repair");

    // Repaired content must land back at the exact same blake3-namespaced
    // path, verified against its content-addressed oid.
    assert!(obj_path.is_file());
    assert_eq!(std::fs::read(&obj_path).unwrap(), b"original content");
    assert_eq!(
        std::fs::read_to_string(dir.join("big.bin")).unwrap(),
        "original content"
    );
}

#[test]
fn local_gc_sweeps_an_orphan_from_and_keeps_a_reachable_object_under_the_blake3_namespace() {
    let tmp = init_repo();
    let dir = tmp.path();

    std::fs::write(dir.join("keep.bin"), b"keep-payload").unwrap();
    assert_ok(&gat(dir, &["add", "keep.bin"]), "gat add keep.bin");
    commit_all(dir, "add keep.bin");
    let kept_oid = only_tracked_oid(dir);

    // An orphaned object: an ordinary cache blob with no `gat.lock` row
    // referencing it in any commit's history or the current working
    // tree, exactly as `gc` must distinguish from a still-tracked one.
    let cache_root = RepositoryLayout::at(dir.to_path_buf()).resolve_cache_root(None);
    let orphan_oid = cache_root
        .writer()
        .ingest(std::io::Cursor::new(b"orphan-payload"))
        .unwrap()
        .0
        .oid;

    let kept_path = cache_root.object_path_for_test(&kept_oid);
    let orphan_path = cache_root.object_path_for_test(&orphan_oid);
    assert!(kept_path.is_file());
    assert!(orphan_path.is_file());

    assert_ok(&gat(dir, &["gc"]), "gat gc");

    assert!(
        kept_path.is_file(),
        "the still-reachable object must survive local gc"
    );
    assert!(
        !orphan_path.exists(),
        "the orphaned object under blake3/ must be swept by local gc"
    );
}

#[test]
fn remote_gc_sweeps_only_unreferenced_objects_under_the_remote_blake3_namespace() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("keep.bin"), b"keep-payload").unwrap();
    assert_ok(&gat(dir, &["add", "keep.bin"]), "gat add keep.bin");
    commit_all(dir, "add keep.bin");
    assert_ok(&gat(dir, &["push"]), "gat push");
    let kept_oid = only_tracked_oid(dir);

    // An orphaned remote object: written directly to the remote's
    // blake3-namespaced key, referenced by no lock at all.
    let orphan_oid = Oid::from_hex(&"9".repeat(64)).unwrap();
    let orphan_remote_key = object_key_oid(&orphan_oid);
    let orphan_remote_path = remote_dir.path().join(&orphan_remote_key);
    std::fs::create_dir_all(orphan_remote_path.parent().unwrap()).unwrap();
    std::fs::write(&orphan_remote_path, b"orphan").unwrap();

    let kept_remote_key = object_key_oid(&kept_oid);
    assert!(remote_dir.path().join(&kept_remote_key).is_file());
    assert!(orphan_remote_path.is_file());

    assert_ok(
        &gat(dir, &["gc", "--remote", "origin", "--unsafe"]),
        "gat gc --remote origin",
    );

    assert!(
        remote_dir.path().join(&kept_remote_key).is_file(),
        "the still-referenced remote object must survive remote gc"
    );
    assert!(
        !orphan_remote_path.exists(),
        "the orphaned remote object under blake3/ must be swept by remote gc"
    );
}
