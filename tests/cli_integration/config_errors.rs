//! CLI-level characterization of malformed/invalid `gat.yaml` failures
//! through the typed `gat-command` error boundary.

use crate::common::{assert_no_low_level_error_leak, gat, init_repo, stderr, stdout};

/// Loads the project configuration from `contents` and asserts the command
/// fails with exit code 1, the typed repository diagnostic, no stdout, and
/// neither low-level vocabulary nor the YAML parser's own wording.
fn assert_config_load_fails_cleanly(contents: &str) -> String {
    let repo = init_repo();
    repo.write("gat.yaml", contents);

    let out = gat(repo.path(), &["config", "cache.materialization_strategy"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("Could not load the project gat.yaml"),
        "expected the typed repository diagnostic: {err}"
    );
    assert!(
        stdout(&out).is_empty(),
        "no stdout expected on this failure path"
    );
    assert_no_low_level_error_leak(&out, &["invalid type", "while parsing", "did not find"]);
    assert!(
        err.contains("gat.yaml`"),
        "the failing file is named: {err}"
    );
    err
}

#[test]
fn malformed_config_yaml_fails_cleanly_without_a_panic_or_raw_parser_text() {
    // An unterminated flow sequence is invalid YAML syntax.
    let err = assert_config_load_fails_cleanly("version: 1\nmounts: [this is not closed\n");
    assert!(err.contains("Invalid YAML syntax at line "), "{err}");
}

#[test]
fn invalid_config_value_fails_cleanly_without_a_panic_or_raw_parser_text() {
    // `cache.materialization_strategy` only accepts known mode names.
    let err = assert_config_load_fails_cleanly(
        "version: 1\ncache:\n  materialization_strategy: [not-a-real-mode]\n",
    );
    assert!(
        err.contains("Invalid value for `cache.materialization_strategy[0]`"),
        "{err}"
    );
}

#[test]
fn unsupported_config_version_fails_cleanly_without_a_panic_or_raw_parser_text() {
    let err = assert_config_load_fails_cleanly("version: 999999\n");
    assert!(err.contains("Found configuration version 999999"), "{err}");
}

#[test]
fn unknown_config_keys_are_named_with_their_full_key_path() {
    let err = assert_config_load_fails_cleanly("remotes:\n  origin:\n    urll: s3://x\n");
    assert!(err.contains("Unknown key `remotes.origin.urll`"), "{err}");
    assert!(err.contains("getgat.dev/references/configuration"), "{err}");
    let err = assert_config_load_fails_cleanly("foo: 1\n");
    assert!(
        err.contains("Unknown key `foo` at line 1, column 1"),
        "{err}"
    );
}
