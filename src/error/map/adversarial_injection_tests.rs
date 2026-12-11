//! Focused adversarial tests inject a control-character/newline payload
//! into every named dynamic surface (remote
//! name, mount name, route name, revision, config key, tracked path) through its real
//! typed error and mapper, and assert the resulting `Diagnostic` can
//! never forge an extra rendered line or raw control sequence.
//!
//! `UserLine`'s own construction-time escaping (`src/presentation.rs`)
//! is what actually guarantees this; these tests exist to prove each
//! named surface is wired through it end-to-end via its real mapper,
//! not to re-prove `UserLine`'s escaping itself. Path and progress-path
//! injection are covered by
//! `gc_repository_path_containing_raw_control_characters_is_always_escaped`
//! (`tests/cli_integration/error_leak_adversarial.rs`) and
//! `activity_line_escapes_control_characters_instead_of_collapsing_them`
//! (`src/output/progress.rs`) respectively.

use crate::error::Failure;
use gat_command::{ConfigError, MissingRemoteConfigError, MountError, OwnershipError, RouteError};
use gat_core::lexical_path::GatPath;
use gat_core::name::{MountName, RemoteName, RouteName};

const PAYLOAD: &str = "evil\x1b[31m\n\rinjected\x07pwned";

fn assert_no_forged_line(diagnostic: &crate::error::Diagnostic) {
    let lines = std::iter::once(diagnostic.summary().to_owned())
        .chain(diagnostic.subject().map(str::to_owned))
        .chain(diagnostic.detail())
        .chain(diagnostic.hints());
    for line in lines {
        for control in ['\n', '\r', '\x1b', '\x07'] {
            assert!(!line.contains(control), "{line:?}");
        }
    }
}

fn payload_path() -> GatPath {
    GatPath::parse_canonical(PAYLOAD).expect("control characters are valid path text")
}

#[test]
fn every_named_dynamic_surface_never_forges_an_extra_rendered_line() {
    let tmp = ::test_support::empty_git_repo();
    let repo = ::test_support::repository(tmp.path());
    let selection = gat_core::history::HistorySelection {
        roots: vec![gat_core::history::HistoryRoot::Revision(PAYLOAD.into())],
        ..Default::default()
    };
    let revision = repo
        .visit_history_commits::<gat_engine::HistoryError>(&selection, |_| Ok(()))
        .unwrap_err();

    let failures = [
        Failure::from(RouteError::UnknownRemote {
            remote: RemoteName::from_string(PAYLOAD.to_string()),
        }),
        Failure::from(RouteError::AlreadyExists {
            name: RouteName::from_string(PAYLOAD.to_string()),
        }),
        Failure::from(MountError::AlreadyExists {
            name: MountName::from_string(PAYLOAD.to_string()),
        }),
        Failure::from(ConfigError::UnknownKey {
            key: PAYLOAD.to_string(),
        }),
        Failure::from(revision),
        Failure::from(OwnershipError {
            path: payload_path(),
            mount: MountName::from_string(PAYLOAD.to_string()),
            target: payload_path(),
        }),
        Failure::from(MissingRemoteConfigError {
            path: payload_path(),
        }),
        Failure::from(gat_engine::PathPolicyError::UnknownRouteRemote {
            route_name: PAYLOAD.to_string(),
            route_path: PAYLOAD.to_string(),
            remote: PAYLOAD.to_string(),
        }),
        Failure::from(gat_engine::UnknownRemoteOverrideError {
            name: PAYLOAD.to_string(),
        }),
        Failure::from(gat_engine::RemoteCatalogError::UnknownDefault {
            name: PAYLOAD.to_string(),
        }),
        Failure::from(gat_engine::RepositoryError::UndefinedResourceRemote {
            name: RemoteName::from_string(PAYLOAD.to_string()),
        }),
    ];
    for failure in &failures {
        assert_no_forged_line(failure.diagnostic());
    }
    for kind in [
        gat_engine::RemoteOpenFailureKind::PermissionDenied,
        gat_engine::RemoteOpenFailureKind::ReadinessTimedOut {
            budget: std::time::Duration::from_secs(10),
        },
    ] {
        let diagnostic = super::remote::readiness_diagnostic(&kind, PAYLOAD)
            .expect("readiness failures have readiness wording");
        assert!(diagnostic.summary().contains("evil"));
        assert_no_forged_line(&diagnostic);
    }
}
