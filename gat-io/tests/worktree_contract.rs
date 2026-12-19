use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_io::{
    RecoveryMode, RepositoryLayout, WorktreeCheck, WorktreeDestinationKind, WorktreeEntryKind,
    WorktreePathError, WorktreeStatusKind, WorktreeValidation,
};

fn path(value: &str) -> GatPath {
    GatPath::parse_canonical(value).expect("canonical fixture path")
}

const fn assert_copy<T: Copy>() {}

fn desired(name: &str, content: &[u8]) -> Entry {
    Entry {
        path: path(name),
        oid: Oid::from_bytes(*blake3::hash(content).as_bytes()),
    }
}

#[test]
fn guarded_publication_preserves_edits_after_the_last_validation() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let worktree = layout.worktree_client();
    let cache = layout.resolve_cache_root(None);
    let client = cache.open_client();
    let content = b"managed";
    cache.writer().ingest(&content[..]).unwrap();
    let strategy = gat_core::config::MaterializationMode::Copy.into();

    for existing in [false, true] {
        let name = if existing { "existing" } else { "absent" };
        let entry = desired(name, content);
        let dest = temp.path().join(name);
        if existing {
            std::fs::write(&dest, content).unwrap();
        }
        let mut batch = worktree.source().verify_files(
            &client,
            &[WorktreeCheck::Desired {
                entry: &entry,
                prior: None,
            }],
            RecoveryMode::Publish,
            &mut WorktreeValidation::default(),
            || {},
        );
        let guard = batch.files.pop().unwrap().unwrap().guard();
        std::fs::write(&dest, b"concurrent edit").unwrap();
        assert!(matches!(
            worktree
                .checkout()
                .materialize(&client, &entry, &strategy, Some(guard))
                .unwrap(),
            gat_io::WorktreeMaterialization::Changed
        ));
        assert_eq!(std::fs::read(dest).unwrap(), b"concurrent edit");
    }
}

#[test]
fn guarded_retirement_leaves_an_already_vacated_leaf_alone() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let client = layout.resolve_cache_root(None).open_client();
    let worktree = layout.worktree_client();
    let entry = desired("file", b"managed");
    let dest = temp.path().join("file");
    std::fs::write(&dest, b"managed").unwrap();
    let mut batch = worktree.source().verify_files(
        &client,
        &[WorktreeCheck::Desired {
            entry: &entry,
            prior: None,
        }],
        RecoveryMode::Preview,
        &mut WorktreeValidation::default(),
        || {},
    );
    let guard = batch.files.pop().unwrap().unwrap().guard();
    std::fs::remove_file(&dest).unwrap();
    for directory in [false, true] {
        if directory {
            std::fs::create_dir(&dest).unwrap();
            std::fs::write(dest.join("user"), b"mine").unwrap();
        }
        assert!(matches!(
            worktree
                .checkout()
                .retire(&client, &entry.path, &[], Some(guard))
                .unwrap(),
            gat_io::WorktreeRetirement::Retired(None)
        ));
    }
    assert_eq!(std::fs::read(dest.join("user")).unwrap(), b"mine");
}

#[cfg(unix)]
#[test]
fn equivalent_cache_locations_preserve_managed_links_and_their_guards() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let worktree = layout.worktree_client();
    let cache = layout.resolve_cache_root(None);
    let entry = desired("link", b"managed");
    cache.writer().ingest(&b"managed"[..]).unwrap();
    let strategy = gat_core::config::MaterializationMode::Symlink.into();
    assert!(matches!(
        worktree
            .checkout()
            .materialize(&cache.open_client(), &entry, &strategy, None)
            .unwrap(),
        gat_io::WorktreeMaterialization::Published(_)
    ));
    let location = std::path::PathBuf::from("./.gat/objects")
        .try_into()
        .unwrap();
    let client = layout.resolve_cache_root(Some(&location)).open_client();
    let mut batch = worktree.source().verify_files(
        &client,
        &[WorktreeCheck::Desired {
            entry: &entry,
            prior: None,
        }],
        RecoveryMode::Preview,
        &mut WorktreeValidation::default(),
        || {},
    );
    let status = batch.files.pop().unwrap().unwrap();
    assert_eq!(status.kind(), WorktreeStatusKind::MatchesPendingCache);
    assert!(matches!(
        worktree
            .checkout()
            .materialize(&client, &entry, &strategy, Some(status.guard()))
            .unwrap(),
        gat_io::WorktreeMaterialization::Published(_)
    ));
    assert_eq!(std::fs::read(temp.path().join("link")).unwrap(), b"managed");
}

#[cfg(unix)]
#[test]
fn retirement_checks_the_exact_link_target_again_before_unlinking() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let worktree = layout.worktree_client();
    let cache = layout.resolve_cache_root(None);
    let client = cache.open_client();
    let entry = desired("link", b"managed");
    cache.writer().ingest(&b"managed"[..]).unwrap();
    let strategy = gat_core::config::MaterializationMode::Symlink.into();
    let gat_io::WorktreeMaterialization::Published(change) = worktree
        .checkout()
        .materialize(&client, &entry, &strategy, None)
        .unwrap()
    else {
        panic!("managed link was not created");
    };
    let mut store = gat_io::StateStore::open(&layout).unwrap();
    store.apply_batch(&[change]).unwrap();
    let row = store
        .materialized_rows_for([&entry.path])
        .unwrap()
        .pop()
        .unwrap();
    let mut batch = worktree.source().verify_files(
        &client,
        &[WorktreeCheck::Removed(&row)],
        RecoveryMode::Publish,
        &mut WorktreeValidation::default(),
        || {},
    );
    let status = batch.files.pop().unwrap().unwrap();
    assert_eq!(status.kind(), WorktreeStatusKind::Matches);
    let link = temp.path().join("link");
    let target = std::fs::read_link(&link).unwrap();
    for invalid in [target.join(""), target.join(".")] {
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&invalid, &link).unwrap();
        assert!(matches!(
            worktree
                .checkout()
                .retire(&client, &entry.path, &[], Some(status.guard()))
                .unwrap(),
            gat_io::WorktreeRetirement::Changed
        ));
        assert_eq!(
            std::fs::read_link(&link).unwrap().as_os_str(),
            invalid.as_os_str()
        );
    }
}

#[test]
fn recovery_observations_do_not_adopt_a_subsequently_edited_source() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let worktree = layout.worktree_client();
    let client = layout.resolve_cache_root(None).open_client();
    let entry = desired("a", b"desired");
    let lock = gat_core::lock::Lock {
        entries: vec![entry.clone()],
    };
    let selection = gat_core::selection::Selection::root();
    let checks = [WorktreeCheck::Desired {
        entry: &entry,
        prior: None,
    }];
    for mode in [RecoveryMode::Preview, RecoveryMode::Publish] {
        let mut sources =
            gat_io::RecoverySources::from_lock(worktree.source(), &lock, &selection, None)
                .for_validation();
        let dest = temp.path().join("a");
        std::fs::write(&dest, b"desired").unwrap();
        let recovered = client.recover_files(&mut sources, &[entry.oid], mode, |_, _| true);
        assert!(matches!(recovered.as_slice(), [Ok(true)]));
        std::fs::write(&dest, b"edited").unwrap();
        let mut batch = match mode {
            RecoveryMode::Preview => {
                sources.preview_files(&client, &checks, &mut WorktreeValidation::default(), || {})
            }
            RecoveryMode::Publish | RecoveryMode::PrepareCheckout => {
                assert!(client.prepare_checkout(sources).is_empty());
                worktree.source().verify_files(
                    &client,
                    &checks,
                    mode,
                    &mut WorktreeValidation::default(),
                    || {},
                )
            }
        };
        let status = batch.files.pop().unwrap().unwrap();
        assert_eq!(status.kind(), WorktreeStatusKind::Differs, "{mode:?}");
        assert!(status.into_state_change().is_none());
    }
}

#[test]
fn a_recovery_mismatch_expires_when_the_working_file_changes() {
    for mode in [RecoveryMode::Preview, RecoveryMode::Publish] {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_owned());
        let worktree = layout.worktree_client();
        let cache = layout.resolve_cache_root(None);
        let client = cache.open_client();
        let entry = desired("a", b"desired");
        let lock = gat_core::lock::Lock {
            entries: vec![entry.clone()],
        };
        let selection = gat_core::selection::Selection::root();
        let mut sources =
            gat_io::RecoverySources::from_lock(worktree.source(), &lock, &selection, None)
                .for_validation();
        let file = temp.path().join("a");
        std::fs::write(&file, b"local modification").unwrap();
        let recovered = client.recover_files(&mut sources, &[entry.oid], mode, |_, _| true);
        assert!(matches!(recovered.as_slice(), [Ok(false)]));
        assert!(!cache.presence().contains(&entry.oid));
        std::fs::write(&file, b"desired").unwrap();
        let checks = [WorktreeCheck::Desired {
            entry: &entry,
            prior: None,
        }];
        let batch = match mode {
            RecoveryMode::Preview => {
                sources.preview_files(&client, &checks, &mut WorktreeValidation::default(), || {})
            }
            RecoveryMode::Publish | RecoveryMode::PrepareCheckout => {
                assert!(client.prepare_checkout(sources).is_empty());
                worktree.source().verify_files(
                    &client,
                    &checks,
                    mode,
                    &mut WorktreeValidation::default(),
                    || {},
                )
            }
        };
        assert!(batch.recovered.contains(&entry.oid));
        assert_eq!(
            cache.presence().contains(&entry.oid),
            mode == RecoveryMode::Publish
        );
    }
}

#[test]
fn preview_proofs_cannot_substitute_for_publication_in_a_later_pass() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let worktree = layout.worktree_client();
    let cache = layout.resolve_cache_root(None);
    let client = cache.open_client();
    let entry = desired("a", b"desired");
    let lock = gat_core::lock::Lock {
        entries: vec![entry.clone()],
    };
    let selection = gat_core::selection::Selection::root();
    let mut sources =
        gat_io::RecoverySources::from_lock(worktree.source(), &lock, &selection, None)
            .for_validation();
    std::fs::write(temp.path().join("a"), b"desired").unwrap();
    let recovered =
        client.recover_files(&mut sources, &[entry.oid], RecoveryMode::Preview, |_, _| {
            true
        });
    assert!(matches!(recovered.as_slice(), [Ok(true)]));
    assert!(!cache.presence().contains(&entry.oid));

    let applied = worktree.source().verify_files(
        &client,
        &[WorktreeCheck::Desired {
            entry: &entry,
            prior: None,
        }],
        RecoveryMode::Publish,
        &mut WorktreeValidation::default(),
        || {},
    );
    assert!(applied.recovered.contains(&entry.oid));
    assert!(cache.presence().contains(&entry.oid));
}

#[test]
fn a_prior_proof_cannot_authorize_another_path_with_the_same_size_and_mtime() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let cache = layout.resolve_cache_root(None).open_client();
    let worktree = layout.worktree_client();
    let mut store = gat_io::StateStore::open(&layout).unwrap();
    let a = desired("a", b"good");
    let b = desired("b", b"good");
    let file = temp.path().join("a");
    std::fs::write(&file, b"good").unwrap();
    let mut batch = worktree.source().verify_files(
        &cache,
        &[WorktreeCheck::Desired {
            entry: &a,
            prior: None,
        }],
        RecoveryMode::Publish,
        &mut WorktreeValidation::default(),
        || {},
    );
    let change = batch
        .files
        .pop()
        .unwrap()
        .unwrap()
        .into_state_change()
        .unwrap();
    store.apply_batch(&[change]).unwrap();
    let row = store
        .materialized_rows_for([&a.path])
        .unwrap()
        .pop()
        .unwrap();
    let edit = temp.path().join("b");
    std::fs::write(&edit, b"edit").unwrap();
    std::fs::File::options()
        .write(true)
        .open(edit)
        .unwrap()
        .set_modified(std::fs::metadata(file).unwrap().modified().unwrap())
        .unwrap();

    let batch = worktree.source().verify_files(
        &cache,
        &[WorktreeCheck::Desired {
            entry: &b,
            prior: Some(&row),
        }],
        RecoveryMode::Preview,
        &mut WorktreeValidation::default(),
        || panic!("a different path cannot prove a match"),
    );
    let status = batch.files.into_iter().next().unwrap().unwrap();
    assert_eq!(status.kind(), WorktreeStatusKind::Differs);
    assert!(status.into_state_change().is_none());
}

#[test]
fn a_mismatching_first_source_does_not_prevent_recovery_from_a_sibling() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let root = layout.resolve_cache_root(None);
    let edited = desired("a", b"wanted");
    let matching = desired("b", b"wanted");
    std::fs::write(temp.path().join("a"), b"edited").unwrap();
    std::fs::write(temp.path().join("b"), b"wanted").unwrap();
    // A single worker deterministically gives the first attempt to a.
    let worker = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let batch = worker.install(|| {
        layout.worktree_client().source().verify_files(
            &root.open_client(),
            &[
                WorktreeCheck::Desired {
                    entry: &edited,
                    prior: None,
                },
                WorktreeCheck::Desired {
                    entry: &matching,
                    prior: None,
                },
            ],
            RecoveryMode::Publish,
            &mut WorktreeValidation::default(),
            || {},
        )
    });
    assert_eq!(
        batch.files[0].as_ref().unwrap().kind(),
        WorktreeStatusKind::Differs
    );
    assert_eq!(
        batch.files[1].as_ref().unwrap().kind(),
        WorktreeStatusKind::Matches
    );
    assert_eq!(batch.recovered, [matching.oid].into());
    assert_eq!(
        root.open_client().verify(&matching.oid).unwrap(),
        gat_io::ObjectVerification::Valid
    );
    assert!(!root.presence().contains(&desired("a", b"edited").oid));
}

#[cfg(feature = "test-support")]
#[test]
fn only_one_shared_copy_needs_staging_while_the_others_are_hashed() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_owned());
    let entries: Vec<_> = (0..12)
        .map(|i| {
            let name = format!("file-{i}");
            std::fs::write(temp.path().join(&name), b"shared").unwrap();
            desired(&name, b"shared")
        })
        .collect();
    let checks: Vec<_> = entries
        .iter()
        .map(|entry| WorktreeCheck::Desired { entry, prior: None })
        .collect();
    let (batch, hashes) = gat_io::with_exclusive_hash_file_call_count(|| {
        let client = layout.resolve_cache_root(None).open_client();
        let batch = layout.worktree_client().source().verify_files(
            &client,
            &checks,
            RecoveryMode::Publish,
            &mut WorktreeValidation::default(),
            || {},
        );
        (batch, gat_io::hash_file_call_count())
    });
    assert!(batch.files.iter().all(Result::is_ok));
    assert_eq!(batch.recovered, [entries[0].oid].into());
    assert_eq!(hashes, entries.len() as u64 - 1);
}

#[test]
fn removal_finishes_file_work_and_reports_the_first_input_order_error() {
    let temp = tempfile::tempdir().unwrap();
    // Native drive prefixes fail before filesystem I/O; elsewhere a
    // symlinked ancestor is the portable way to make a removal fail.
    #[cfg(windows)]
    let invalid = ["Z:/child/leaf", "A:/child/leaf"];
    #[cfg(not(windows))]
    let (outside, invalid) = {
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("child")).unwrap();
        std::fs::write(outside.path().join("child/leaf"), b"keep").unwrap();
        for link in ["a", "z"] {
            std::os::unix::fs::symlink(outside.path(), temp.path().join(link)).unwrap();
        }
        (outside, ["z/child/leaf", "a/child/leaf"])
    };
    std::fs::write(temp.path().join("file"), b"remove").unwrap();
    let layout = RepositoryLayout::at(temp.path().to_path_buf());
    let error = layout
        .worktree_client()
        .remove_and_prune(
            &[path(invalid[0]), path("file"), path(invalid[1])],
            &gat_core::progress::ProgressHandle::default(),
        )
        .unwrap_err();
    #[cfg(windows)]
    assert!(matches!(
        error,
        gat_io::RemovePathError::Path(WorktreePathError::NotMaterializable { path })
            if path == invalid[0]
    ));
    #[cfg(not(windows))]
    {
        assert!(matches!(
            error,
            gat_io::RemovePathError::Path(WorktreePathError::SymlinkAncestor { path, .. })
                if path == invalid[0]
        ));
        assert_eq!(
            std::fs::read(outside.path().join("child/leaf")).unwrap(),
            b"keep"
        );
    }
    assert!(!temp.path().join("file").exists());
}

#[test]
fn layout_creates_a_copyable_repository_bound_worktree_capability() {
    assert_copy::<gat_io::WorktreeClient<'_>>();

    let temp = tempfile::tempdir().expect("temporary worktree");
    std::fs::write(temp.path().join("source.bin"), b"payload").expect("write fixture");
    let layout = RepositoryLayout::at(temp.path().to_path_buf());
    let worktree = layout.worktree_client();

    assert_eq!(
        worktree.inspect(&path("source.bin")).unwrap(),
        WorktreeEntryKind::File
    );
    assert_eq!(
        worktree.inspect_destination(&path("nested")).unwrap(),
        WorktreeDestinationKind::Missing
    );

    worktree
        .move_path(&path("source.bin"), &path("nested/destination.bin"))
        .unwrap()
        .commit();
    assert_eq!(
        std::fs::read(temp.path().join("nested/destination.bin")).unwrap(),
        b"payload"
    );

    worktree
        .remove_and_prune(
            &[path("nested/destination.bin")],
            &gat_core::progress::ProgressHandle::default(),
        )
        .unwrap();
    assert!(!temp.path().join("nested").exists());
}

#[cfg(unix)]
#[test]
fn layout_capability_rejects_symlinked_mutation_ancestors() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("temporary worktree");
    let outside = tempfile::tempdir().expect("outside directory");
    symlink(outside.path(), temp.path().join("linked")).expect("create fixture symlink");
    let layout = RepositoryLayout::at(temp.path().to_path_buf());

    assert!(matches!(
        layout
            .worktree_client()
            .validate_mutation(&path("linked/file.bin")),
        Err(WorktreePathError::SymlinkAncestor { .. })
    ));
    assert!(!outside.path().join("file.bin").exists());
}

#[cfg(unix)]
#[test]
fn batch_preflight_does_not_authorize_later_symlinked_mutations() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_path_buf());
    let worktree = layout.worktree_client();
    let paths = [path("data/a"), path("data/b"), path("other/c")];
    std::fs::create_dir(temp.path().join("data")).unwrap();
    worktree.validate_mutations(&paths).unwrap();
    std::fs::remove_dir(temp.path().join("data")).unwrap();
    std::fs::write(outside.path().join("a"), b"untouched").unwrap();
    symlink(outside.path(), temp.path().join("data")).unwrap();

    assert!(matches!(
        worktree.validate_mutations(&paths),
        Err(WorktreePathError::SymlinkAncestor { .. })
    ));
    assert!(
        worktree
            .remove_and_prune(&paths, &gat_core::progress::ProgressHandle::default())
            .is_err()
    );
    assert_eq!(
        std::fs::read(outside.path().join("a")).unwrap(),
        b"untouched"
    );
}
