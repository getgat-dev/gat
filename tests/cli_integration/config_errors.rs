//! CLI-level characterization of malformed/invalid `gat.yaml` failures
//! through the typed `gat-command` error boundary.

use crate::common::{assert_no_low_level_error_leak, gat, init_repo, stderr, stdout};

/// Loads the project configuration from `contents` and asserts the command
/// fails with exit code 1, the typed repository diagnostic, no stdout, and
/// neither low-level vocabulary nor the YAML parser's own wording.
fn assert_config_load_fails_cleanly(contents: &str) {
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
}

#[test]
fn malformed_config_yaml_fails_cleanly_without_a_panic_or_raw_parser_text() {
    // An unterminated flow sequence is invalid YAML syntax.
    assert_config_load_fails_cleanly("version: 1\nmounts: [this is not closed\n");
}

#[test]
fn invalid_config_value_fails_cleanly_without_a_panic_or_raw_parser_text() {
    // `cache.materialization_strategy` only accepts known mode names.
    assert_config_load_fails_cleanly(
        "version: 1\ncache:\n  materialization_strategy: [not-a-real-mode]\n",
    );
}

#[test]
fn unsupported_config_version_fails_cleanly_without_a_panic_or_raw_parser_text() {
    assert_config_load_fails_cleanly("version: 999999\n");
}
