use gat_core::{
    lexical_path::GatPath,
    lock::{
        Entry, Lock, LockDomainError, LockError, MalformedRowReason, VERSION,
        encoding::append_row,
        validated::{ValidatedLockFile, validate_sorted_paths},
    },
    oid::Oid,
};

#[test]
fn resident_and_file_validation_match_pairwise_tree_invariants() {
    let paths = [
        "a",
        "a-",
        "a--",
        "a.",
        "a.b",
        "a/b",
        "a/b/c",
        "a/b.c",
        "a0",
        "ab",
        "ab/c",
        "b",
        "b/c",
        "e",
        "é",
        "é/x",
        "ë",
        "日本語",
        "C:foo",
        "a\0",
        "a\n",
        "a\n/b",
        "a\t",
        "a\t-",
        "a\t/b",
        "a\"",
        " space ",
    ]
    .map(|p| GatPath::parse_canonical(p).unwrap());
    assert!(Lock::default().validate().is_ok());
    for a in &paths {
        for b in &paths {
            for c in &paths {
                let selected = [a, b, c];
                let valid = (0..3).all(|i| {
                    ((i + 1)..3).all(|j| {
                        !selected[i].is_or_under(selected[j])
                            && !selected[j].is_or_under(selected[i])
                    })
                });
                let lock = Lock {
                    entries: selected
                        .into_iter()
                        .map(|path| Entry {
                            path: path.clone(),
                            oid: Oid::from_bytes([1; 32]),
                        })
                        .collect(),
                };
                assert_eq!(lock.validate().is_ok(), valid, "{selected:?}");
                let text = lock.to_string();
                assert_eq!(
                    ValidatedLockFile::parse(&text).is_ok(),
                    valid,
                    "{selected:?}"
                );
                assert_eq!(Lock::parse(&text).is_ok(), valid, "{selected:?}");
            }
        }
    }
}

#[test]
fn order_errors_report_decoded_paths_and_file_locations() {
    let errors = |paths: &[&str]| {
        let mut text = format!("{VERSION}\n");
        for path in paths {
            let entry = Entry {
                path: GatPath::parse_canonical(path).unwrap(),
                oid: Oid::from_bytes([1; 32]),
            };
            append_row(&mut text, &entry);
        }
        [
            ValidatedLockFile::parse(&text).unwrap_err(),
            Lock::parse(&text).unwrap_err(),
        ]
    };

    for error in errors(&["é\t", "é\t"]) {
        assert!(matches!(
            error,
            LockError::Domain(LockDomainError::DuplicatePath { path, line: Some(3) })
                if path == "é\t"
        ));
    }
    assert!(matches!(
        validate_sorted_paths(["é\t", "é\t"].into_iter()),
        Err(LockError::Domain(LockDomainError::DuplicatePath { path, line: None }))
            if path == "é\t"
    ));

    for error in errors(&["é\t", "é\0"]) {
        assert!(matches!(
            error,
            LockError::Domain(LockDomainError::MalformedRow {
                line: 3,
                reason: MalformedRowReason::UnorderedPath { path },
            }) if path == "é\0"
        ));
    }

    // Pop two longer prefixes before recovering the escaped ancestor.
    for error in errors(&["é\t", "é\t-", "é\t--", "é\t---", "é\t/file"]) {
        assert!(matches!(
            error,
            LockError::Domain(LockDomainError::DirectoryPrefixConflict { ancestor, descendant })
                if ancestor == "é\t" && descendant == "é\t/file"
        ));
    }
}

#[test]
#[should_panic(expected = "paths must be in `str` order")]
fn sorted_path_validator_requires_ordered_input() {
    validate_sorted_paths(["z", "a"].into_iter()).unwrap();
}

#[test]
fn ordered_directory_validation_matches_pairwise_conflicts() {
    let pool = [
        "a", "a!", "a!/b", "a.b", "a/b", "a/b/c", "a0", "b", "é", "é\n", "é\n/x", "é/x",
    ];
    for mask in 0..(1usize << pool.len()) {
        let paths: std::collections::BTreeSet<_> = pool
            .iter()
            .enumerate()
            .filter(|(index, _)| mask & (1 << index) != 0)
            .map(|(_, path)| *path)
            .collect();
        let expected = paths.iter().find_map(|ancestor| {
            paths
                .iter()
                .find(|descendant| {
                    descendant
                        .strip_prefix(*ancestor)
                        .is_some_and(|suffix| suffix.starts_with('/'))
                })
                .map(|descendant| (*ancestor, *descendant))
        });
        match (validate_sorted_paths(paths.iter().copied()), expected) {
            (Ok(()), None) => {}
            (
                Err(LockError::Domain(LockDomainError::DirectoryPrefixConflict {
                    ancestor,
                    descendant,
                })),
                Some(_),
            ) => {
                assert!(paths.contains(ancestor.as_str()));
                assert!(paths.contains(descendant.as_str()));
                assert!(
                    descendant
                        .strip_prefix(&ancestor)
                        .is_some_and(|suffix| suffix.starts_with('/'))
                );
            }
            (actual, expected) => {
                panic!("mismatched validation for {paths:?}: {actual:?}, {expected:?}")
            }
        }
    }
}

#[test]
fn directory_upper_bound_matches_lexical_comparison() {
    use gat_core::lock::validated::exceeds_directory_upper_bound;

    let paths = [
        "a", "a-", "a/", "a/child", "a0", "a00", "ab", "è", "é", "é/child", "é0", "ê",
    ];
    for ancestor in paths {
        let bound = format!("{ancestor}0");
        for path in paths {
            assert_eq!(
                exceeds_directory_upper_bound(path, ancestor),
                path >= bound.as_str(),
                "{path:?} against {bound:?}"
            );
        }
    }
}
