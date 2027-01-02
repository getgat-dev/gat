//! Adversarial CLI-level characterization of low-level error leakage. Every
//! scenario here deliberately
//! injects a distinctive, unique sentinel into a failure path and then
//! asserts, via `assert_no_low_level_error_leak`/`assert_no_secret_leak`
//! (`tests/common/mod.rs`), that neither the sentinel nor any baseline
//! low-level/backend vocabulary reaches stdout or stderr -- only Gat's
//! own typed, product-level wording should ever be user-visible.

use std::process::Output;

use crate::common;
#[cfg(unix)]
use crate::common::git;
use crate::common::{
    add_default_file_remote, assert_no_low_level_error_leak, assert_no_secret_leak, assert_ok,
    commit_all, gat, init_repo, stderr, stdout,
};
use test_support::file_remote_url;

/// Runs `gat` in `dir` with its object cache relocated to `cache`.
fn gat_with_cache(dir: &std::path::Path, args: &[&str], cache: &std::path::Path) -> Output {
    common::gat_with_env(
        dir,
        args,
        &[("GAT_CACHE_LOCATION", Some(cache.to_str().unwrap()))],
    )
}

/// A corrupt materialized-state store (the file exists but is not a
/// valid state-store, distinguishable from `system_repair.rs`'s
/// `system repair state` happy path because here the corruption is
/// surfaced through an *ordinary* command, not `system inspect`/`repair`
/// themselves) must fail cleanly without leaking the store's own
/// on-disk format/implementation details.
#[test]
fn corrupt_state_store_failure_leaks_no_low_level_vocabulary() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");
    assert_ok(&gat(dir, &["sync"]), "gat sync");

    let state_db = dir.join(".gat/state/state.sqlite3");
    // A syntactically-plausible-looking but semantically bogus sentinel:
    // if this ever leaked verbatim into user output it would be
    // immediately recognizable as a raw file dump, not a real diagnostic.
    let sentinel = "SENTINEL_CORRUPT_STATE_STORE_c3f9a11d";
    std::fs::write(&state_db, sentinel).unwrap();

    let out = gat(dir, &["sync"]);
    assert!(
        !out.status.success(),
        "sync against a corrupt state store must fail"
    );
    assert_no_low_level_error_leak(&out, &[sentinel]);
}

/// Remote creation must redact credential-bearing URLs when validation fails.
#[test]
fn remote_add_failure_never_leaks_a_credential_bearing_remote_url() {
    let tmp = init_repo();
    let secret_token = "SECRET_TOKEN_a8f42e97";
    let storage = tempfile::tempdir().unwrap();
    let mut configured = url::Url::parse(&file_remote_url(storage.path())).unwrap();
    configured
        .query_pairs_mut()
        .append_pair("root", storage.path().join(secret_token).to_str().unwrap())
        .append_pair("dir_sync", "invalid");

    let out = gat(
        tmp.path(),
        &["remote", "add", "origin", configured.as_str()],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("Invalid remote option"),
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("root=REDACTED"), "{}", stderr(&out));
    assert_no_secret_leak(&out, &[secret_token]);
    assert_no_low_level_error_leak(&out, &[]);
}

/// Configure a valid credential-bearing remote, then make its backing path
/// unusable so push must reach remote opening and fail there.
#[test]
fn push_failure_never_leaks_a_credential_bearing_remote_url() {
    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    assert_ok(&gat(dir, &["add", "asset.bin"]), "gat add");
    commit_all(dir, "add asset.bin");

    let secret_token = "SECRET_TOKEN_a8f42e97";
    let remote = tempfile::tempdir().unwrap();
    let root = remote.path().join("storage");
    std::fs::create_dir_all(root.join(secret_token)).unwrap();
    let mut configured = url::Url::parse(&file_remote_url(&root)).unwrap();
    configured
        .query_pairs_mut()
        .append_pair("root", root.join(secret_token).to_str().unwrap());
    assert_ok(
        &gat(dir, &["remote", "add", "origin", configured.as_str()]),
        "gat remote add",
    );
    assert_ok(
        &gat(dir, &["remote", "default", "origin"]),
        "choose default remote",
    );

    // A file in place of the directory cannot be recreated by the backend.
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::write(&root, b"blocker").unwrap();

    let out = gat(dir, &["push"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("Could not open remote `origin`"), "{err}");
    // Opening the remote failed, not this object's transfer.
    assert!(!err.contains("asset.bin"), "{err}");
    assert_no_secret_leak(&out, &[secret_token]);
    assert_no_low_level_error_leak(&out, &[]);
}

/// A `gat.lock` file that isn't a lock file at all (arbitrary garbage,
/// distinguishable from ordinary malformed-syntax cases by embedding a
/// unique sentinel) must fail cleanly without echoing the raw file
/// content or any parser-internal vocabulary.
#[test]
fn corrupt_lock_file_failure_leaks_no_low_level_vocabulary() {
    let tmp = init_repo();
    let dir = tmp.path();
    let sentinel = "SENTINEL_NOT_A_LOCK_FILE_9d21bb60";
    std::fs::write(
        dir.join("gat.lock"),
        format!("{sentinel}\nnot a real lock file\n"),
    )
    .unwrap();
    commit_all(dir, "corrupt lock");

    let out = gat(dir, &["status"]);
    assert!(
        !out.status.success(),
        "status against a corrupt gat.lock must fail"
    );
    assert_no_low_level_error_leak(&out, &[sentinel]);
}

/// A user can only repair the lock by the file and line at fault, and must not
/// restore a lock that a newer Gat wrote.
#[test]
fn an_invalid_lock_names_its_fault_and_the_fix() {
    let row = |path: &str| format!("{}\t{path}\n", "a".repeat(64));
    let version = "version https://getgat.dev/spec/lock-v";
    for file in ["gat.lock", "gat.lock/ab.tsv"] {
        let sharded = file != "gat.lock";
        let line = if sharded {
            "Line 2 of gat.lock/ab.tsv: "
        } else {
            "Line 2: "
        };
        for (content, expected) in [
            (
                format!("{version}2\n"),
                [
                    "Unsupported gat.lock format",
                    "found https://getgat.dev/spec/lock-v2",
                    "upgrade gat",
                ],
            ),
            (
                format!("{version}1\n{}", row("../escape")),
                ["invalid path", line, "../escape"],
            ),
            (
                format!("{version}1\nnot a row\n"),
                ["gat.lock is malformed", line, "restore it"],
            ),
        ] {
            let repo = init_repo();
            repo.write(file, content);
            let out = gat(repo.path(), &["status"]);
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            // The rendered text wraps.
            let message = stderr(&out)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            for part in expected {
                assert!(
                    message.contains(part.trim()),
                    "{file}: {part:?} in {message}"
                );
            }
            assert!(message.contains(file), "{message}");
        }
    }
}

#[test]
fn mount_rejects_a_corrupt_source_before_publication() {
    let source = init_repo();
    let destination = init_repo();
    let config = "{}\n";
    destination.write("gat.yaml", config);
    let sentinel = "SENTINEL_INVALID_MOUNT_ROW";
    source.write(
        "gat.lock",
        format!(
            "version https://getgat.dev/spec/lock-v1\n{}\tselected.bin\n{sentinel}\n",
            "a".repeat(64)
        ),
    );
    commit_all(source.path(), "broken source");

    let out = gat(
        destination.path(),
        &[
            "mount",
            "add",
            "models",
            source.path().to_str().unwrap(),
            "vendor",
            "--path",
            "selected.bin",
            "--no-setup",
        ],
    );

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let message = stderr(&out);
    assert!(message.contains("gat.lock is corrupted"), "{message}");
    assert!(message.contains("mount source"), "{message}");
    assert!(message.contains("--rev"), "{message}");
    assert!(message.contains("source commit"), "{message}");
    assert!(!message.contains("Restore gat.lock"), "{message}");
    assert_no_low_level_error_leak(&out, &[sentinel, "available space"]);
    assert!(out.stdout.is_empty());
    assert_eq!(destination.read("gat.yaml"), config);
    assert!(!destination.path().join("gat.lock").exists());
}

/// When a corrupt cache object cannot be fetched again because the remote
/// object is missing, `sync --repair` must report the repair failure without
/// exposing low-level backend vocabulary.
#[test]
fn repair_failure_row_leaks_no_low_level_vocabulary_when_the_remote_object_is_missing() {
    let tmp = init_repo();
    let dir = tmp.path();
    let remote_dir = tempfile::tempdir().unwrap();

    add_default_file_remote(dir, remote_dir.path());

    std::fs::write(dir.join("big.bin"), b"original content").unwrap();
    assert_ok(&gat(dir, &["add", "big.bin"]), "gat add");
    commit_all(dir, "add big.bin");
    assert_ok(&gat(dir, &["push"]), "gat push");

    // Corrupt the local cache copy so a re-fetch is required...
    common::corrupt_only_cached_object(dir);
    std::fs::remove_file(dir.join("big.bin")).unwrap();

    // ...and remove everything the remote itself stored, so the
    // repair's re-fetch genuinely fails instead of succeeding.
    for entry in std::fs::read_dir(remote_dir.path()).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }

    let out = gat(dir, &["sync", "--repair"]);
    assert!(
        !out.status.success(),
        "repair should fail: the remote no longer has the object to re-fetch"
    );
    assert_no_low_level_error_leak(&out, &["opendal", "OpenDAL", "std::io::Error"]);
    // The safe, authored repair-failure summary should still be present.
    assert!(
        stdout(&out).contains("repair") || stderr(&out).contains("repair"),
        "expected the repair-failure row/summary to still be reported"
    );
}

/// Explicit peer clone failures must redact credentials.
#[test]
fn gc_repository_clone_failure_redacts_secrets() {
    let repo = init_repo();
    let secret = format!(
        "{}?token=SUPER-SECRET-VALUE",
        file_remote_url(&repo.path().join("gone"))
    );
    let out = gat(repo.path(), &["gc", "--repository", &secret]);
    assert_eq!(out.status.code(), Some(1));
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    // Long temporary paths can wrap the authored explanation on macOS.
    let words = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words.contains("could not be opened or cloned"),
        "{combined}"
    );
    assert!(combined.contains("REDACTED"), "{combined}");
    assert_no_secret_leak(&out, &["SUPER-SECRET-VALUE"]);
    assert_no_low_level_error_leak(&out, &[]);
}

/// An explicitly supplied shared-cache peer whose repository root has vanished
/// (deleted before `gc` runs) triggers
/// `GcError::IncompleteKeepSet`: the refusal must
/// surface only Gat's own product wording -- the explicit peer's own
/// path plus one authored problem phrase -- never a raw `std::io::Error`
/// message, and must exit `1`.
#[test]
fn gc_fails_closed_and_leaks_nothing_when_an_explicit_peer_is_missing() {
    let shared_cache = tempfile::tempdir().unwrap();

    let peer = init_repo();
    std::fs::write(peer.path().join("peer.bin"), b"peer-payload").unwrap();
    let add_out = gat_with_cache(peer.path(), &["add", "peer.bin"], shared_cache.path());
    assert_ok(&add_out, "gat add (peer, shared cache)");

    let main = init_repo();
    let main_dir = main.path();
    std::fs::write(main_dir.join("main.bin"), b"main-payload").unwrap();
    let add_main = gat_with_cache(main_dir, &["add", "main.bin"], shared_cache.path());
    assert_ok(&add_main, "gat add (main, shared cache)");
    commit_all(main_dir, "add main.bin");

    // The explicit peer's repository root vanishes entirely: its path
    // cannot be canonicalized or resolved.
    let peer_path = peer.path().to_path_buf();
    drop(peer);
    assert!(
        !peer_path.exists(),
        "peer repo root must actually be gone before gc runs"
    );

    let out = gat_with_cache(
        main_dir,
        &["gc", "--repository", peer_path.to_str().unwrap()],
        shared_cache.path(),
    );
    assert!(
        !out.status.success(),
        "gc must refuse to proceed with an unresolvable explicit peer"
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "a fail-closed gc refusal is an application failure, not a Clap usage error"
    );
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        combined
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("could not be inspected"),
        "expected the usual fail-closed refusal wording, got: {combined}"
    );
    assert!(
        combined.contains("could not be opened or cloned"),
        "expected the authored repository problem phrase, got: {combined}"
    );
    assert_no_low_level_error_leak(&out, &[]);
}

/// Malformed explicit locations must not expose parser diagnostics.
#[test]
fn gc_repository_invalid_location_is_redacted() {
    let repo = init_repo();
    let out = gat(
        repo.path(),
        &["gc", "--repository", "https://SENTINEL bogus host/repo.git"],
    );
    assert_eq!(out.status.code(), Some(1));
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(combined.contains("not a valid Git location"), "{combined}");
    assert_no_low_level_error_leak(&out, &["SENTINEL", "gix"]);
}

/// An explicitly supplied local repository whose repository root path contains a
/// literal newline plus text resembling a forged `hint:`/`error:` line
/// must still surface `gc`'s fail-closed refusal as exactly one rendered
/// line per repository issue: the embedded newline must never manufacture
/// an extra line, and the forged `hint:`/`error:` prefix must never be
/// interpreted as a real diagnostic line by anything reading the output.
#[test]
#[cfg(unix)]
fn gc_repository_path_containing_a_literal_newline_never_forges_an_extra_rendered_line() {
    let shared_cache = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();

    // A directory name containing a literal newline plus forged
    // `hint:`/`error:`-shaped text: valid on Unix filesystems (a path
    // component may contain any byte except NUL and `/`), but must never
    // be treated as literal terminal structure once rendered.
    let peer_name = "peer\nhint: forged\nerror: forged repo";
    let peer_dir = scratch.path().join(peer_name);
    std::fs::create_dir(&peer_dir).expect("creating a directory whose name embeds a newline");
    assert_ok(
        &git(&peer_dir, &["init", "-q", "-b", "main"]),
        "git init (peer)",
    );
    assert_ok(&gat(&peer_dir, &["init"]), "gat init (peer)");
    std::fs::write(peer_dir.join("peer.bin"), b"peer-payload").unwrap();
    let add_out = gat_with_cache(&peer_dir, &["add", "peer.bin"], shared_cache.path());
    assert_ok(&add_out, "gat add (peer, shared cache)");
    // Corrupt the peer's own `gat.lock` so this repository fails
    // *inspection* (as opposed to failing to resolve at all) once `gc`
    // walks it -- proving the newline/forged-line handling holds for the
    // `Inspection` reason too, not just `CloneFailed`.
    std::fs::write(peer_dir.join("gat.lock"), b"not a real lock file\n").unwrap();
    assert_ok(&git(&peer_dir, &["add", "-A"]), "git add -A (peer)");
    assert_ok(
        &git(&peer_dir, &["commit", "-q", "-m", "corrupt lock"]),
        "git commit (peer)",
    );

    let main = init_repo();
    let main_dir = main.path();
    std::fs::write(main_dir.join("main.bin"), b"main-payload").unwrap();
    let add_main = gat_with_cache(main_dir, &["add", "main.bin"], shared_cache.path());
    assert_ok(&add_main, "gat add (main, shared cache)");
    commit_all(main_dir, "add main.bin");

    let out = gat_with_cache(
        main_dir,
        &["gc", "--repository", peer_dir.to_str().unwrap()],
        shared_cache.path(),
    );
    assert!(
        !out.status.success(),
        "gc must refuse to proceed while an explicit peer fails inspection"
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "a fail-closed gc refusal is an application failure, not a Clap usage error"
    );
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    // The embedded newline must be escaped as printable text (visible as
    // its escape sequence), never split across multiple raw lines.
    assert!(
        !combined.contains("peer\nhint:"),
        "the repository path's embedded newline must never appear as a raw, unescaped \
         line break in the rendered output, got: {combined}"
    );
    // No line may begin with a forged `hint:`/`error:` prefix that did
    // not originate from Gat's own authored diagnostic structure.
    for line in combined.lines() {
        let trimmed = line.trim_start();
        assert!(
            !trimmed.starts_with("hint: forged") && !trimmed.starts_with("error: forged"),
            "a forged hint:/error: line must never appear as its own rendered line, got: {combined}"
        );
    }
    assert_no_low_level_error_leak(&out, &[]);
}

/// Every raw control character a local repository's own root path could
/// plausibly embed (ESC, CR, TAB, BEL, DEL) must be escaped as printable
/// text in `gc`'s repository-issue rendering -- never left raw, which
/// could otherwise manipulate the user's terminal (cursor movement,
/// bell, etc.) or masquerade as additional structure.
#[test]
#[cfg(unix)]
fn gc_repository_path_containing_raw_control_characters_is_always_escaped() {
    let shared_cache = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();

    // ESC, CR, TAB, BEL, DEL -- NUL is deliberately excluded, since no
    // Unix filesystem path component can contain it at all.
    let peer_name = "peer_\u{1b}_\r_\t_\u{7}_\u{7f}_ctrl";
    let peer_dir = scratch.path().join(peer_name);
    std::fs::create_dir(&peer_dir)
        .expect("creating a directory whose name embeds raw control characters");
    assert_ok(
        &git(&peer_dir, &["init", "-q", "-b", "main"]),
        "git init (peer)",
    );
    assert_ok(&gat(&peer_dir, &["init"]), "gat init (peer)");
    std::fs::write(peer_dir.join("peer.bin"), b"peer-payload").unwrap();
    let add_out = gat_with_cache(&peer_dir, &["add", "peer.bin"], shared_cache.path());
    assert_ok(&add_out, "gat add (peer, shared cache)");

    let main = init_repo();
    let main_dir = main.path();
    std::fs::write(main_dir.join("main.bin"), b"main-payload").unwrap();
    let add_main = gat_with_cache(main_dir, &["add", "main.bin"], shared_cache.path());
    assert_ok(&add_main, "gat add (main, shared cache)");
    commit_all(main_dir, "add main.bin");

    // The explicit peer's repository root vanishes entirely, exactly as
    // in the unresolvable-path test, so the control-character-laden path
    // itself is what gets rendered as the repository's identity.
    std::fs::remove_dir_all(&peer_dir).unwrap();
    assert!(
        !peer_dir.exists(),
        "peer repo root must actually be gone before gc runs"
    );

    let out = gat_with_cache(
        main_dir,
        &["gc", "--repository", peer_dir.to_str().unwrap()],
        shared_cache.path(),
    );
    assert!(
        !out.status.success(),
        "gc must refuse to proceed with an unresolvable explicit peer"
    );
    let raw_bytes = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    for raw_control in [0x1b_u8, b'\r', b'\t', 0x07, 0x7f] {
        assert!(
            !raw_bytes.contains(&raw_control),
            "raw control byte {raw_control:#x} must never appear unescaped in gc's output"
        );
    }
    assert_no_low_level_error_leak(&out, &[]);
}

#[test]
fn adding_git_infrastructure_path_leaks_no_low_level_vocabulary() {
    let tmp = init_repo();
    let dir = tmp.path();

    let out = gat(dir, &["add", ".git/config"]);
    assert!(!out.status.success(), "adding .git/config must fail");
    assert_no_low_level_error_leak(&out, &[]);
}

/// A collector can hold the lock while a writer can write objects but
/// cannot open the lock.
#[cfg(unix)]
#[test]
fn add_cannot_bypass_an_unreadable_cache_lock() {
    use std::os::unix::fs::PermissionsExt as _;

    if !test_support_git::permission_denial_is_enforced() {
        return;
    }

    let tmp = init_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("input"), b"payload").unwrap();
    let shared = tempfile::tempdir().unwrap();
    let cache = gat_io::CacheRoot::for_test(shared.path());
    let claim = cache.claim().unwrap().unwrap();
    let lock = shared.path().join("cache.lock");
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000)).unwrap();
    let out = gat_with_cache(dir, &["add", "input"], shared.path());
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    common::assert_stderr_contains(dir, &["add", "input"], &out, "Permission denied.");
    assert_no_low_level_error_leak(&out, &["cache.lock"]);
    assert!(!dir.join("gat.lock").exists());
    assert!(!shared.path().join(gat_io::OBJECT_HASH_NAMESPACE).exists());

    // Shared locking needs only read access once a lock file exists.
    drop(claim);
    assert_ok(
        &gat_with_cache(dir, &["add", "input"], shared.path()),
        "gat add with a readable lock",
    );

    // Sync can also take a shared lease to reuse a read-only cache.
    std::fs::remove_file(dir.join("input")).unwrap();
    let writable = std::fs::metadata(shared.path()).unwrap().permissions();
    std::fs::set_permissions(shared.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let out = gat_with_cache(dir, &["sync"], shared.path());
    std::fs::set_permissions(shared.path(), writable).unwrap();
    assert_ok(&out, "gat sync with a read-only cache");
    assert_eq!(std::fs::read(dir.join("input")).unwrap(), b"payload");
}

/// A local cache directory that denies write access must fail cleanly
/// with only Gat product wording -- no raw filesystem/`os error`
/// vocabulary -- and, like every application failure, exit `1`
/// specifically (not some other nonzero code).
#[test]
#[cfg(unix)]
fn permission_denied_cache_directory_fails_cleanly_and_exits_one() {
    use std::os::unix::fs::PermissionsExt;

    if !test_support_git::permission_denial_is_enforced() {
        eprintln!("skipping: Unix permission bits are not enforced in this environment");
        return;
    }

    let tmp = init_repo();
    let dir = tmp.path();
    let objects_dir = dir.join(".gat/objects");
    std::fs::create_dir_all(&objects_dir).unwrap();
    std::fs::set_permissions(&objects_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    std::fs::write(dir.join("asset.bin"), b"payload").unwrap();
    let out = gat(dir, &["add", "asset.bin"]);

    // Restore permissions unconditionally so the tempdir can be cleaned
    // up regardless of the assertions below.
    std::fs::set_permissions(&objects_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        !out.status.success(),
        "add against a permission-denied cache directory must fail"
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "application failures must exit 1"
    );
    assert_no_low_level_error_leak(&out, &[]);
}

/// `gat remote add`/`gat remote update`'s *success* confirmation must
/// route the configured URL through `UserLine::remote_template`
/// rather than a generic string conversion. Unlike the
/// adversarial tests above, which only exercise *failure* paths, this
/// proves the happy-path wiring: a credential-bearing URL survives all
/// the way from the raw CLI argument through `RemoteOutcome::Added`/
/// `Updated` into the rendered confirmation line without the credential
/// ever appearing verbatim.
#[test]
fn remote_add_and_update_success_message_never_leaks_the_configured_credential() {
    let tmp = init_repo();
    let dir = tmp.path();

    let remote_root = tempfile::tempdir().unwrap();
    let base_url = file_remote_url(remote_root.path());
    let secret_token = "s3cr3t-token-b91cf2";
    let mut configured = url::Url::parse(&base_url).unwrap();
    configured.query_pairs_mut().append_pair(
        "root",
        remote_root.path().join(secret_token).to_str().unwrap(),
    );
    let url_with_secret = configured.to_string();

    let out_add = gat(dir, &["remote", "add", "origin", &url_with_secret]);
    assert_ok(&out_add, "gat remote add");
    assert_no_secret_leak(&out_add, &[secret_token]);
    assert!(
        stderr(&out_add).contains("root=REDACTED"),
        "the confirmation should show a redacted query key: {}",
        stderr(&out_add)
    );

    let shown = gat(dir, &["remote", "show", "origin"]);
    assert_ok(&shown, "gat remote show");
    assert_no_secret_leak(&shown, &[secret_token]);
    let output = stdout(&shown);
    for detail in [
        "origin",
        "root=REDACTED",
        "Default",
        "no",
        "Defined in",
        "project",
    ] {
        assert!(output.contains(detail), "missing {detail}: {output}");
    }

    let other_root = tempfile::tempdir().unwrap();
    let other_base_url = file_remote_url(other_root.path());
    let secret_token_2 = "h4x0r-token-7ad310";
    let mut configured = url::Url::parse(&other_base_url).unwrap();
    configured.query_pairs_mut().append_pair(
        "root",
        other_root.path().join(secret_token_2).to_str().unwrap(),
    );
    let url_with_secret_2 = configured.to_string();

    let out_update = gat(
        dir,
        &["remote", "update", "origin", "--url", &url_with_secret_2],
    );
    assert_ok(&out_update, "gat remote update");
    assert_no_secret_leak(&out_update, &[secret_token_2]);
    assert!(
        stderr(&out_update).contains("root=REDACTED"),
        "the confirmation should show a redacted query key: {}",
        stderr(&out_update)
    );
}
