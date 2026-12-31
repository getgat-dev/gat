mod common;

use common::repository;
use gat_command::{GcError, GcRequest, gc};
use gat_core::history::HistoryRequest;
use gat_core::name::RemoteName;
use gat_core::progress::NoopProgress;

#[test]
fn gc_maps_engine_report_into_command_outcome() {
    let (_temp, repo) = repository();
    let outcome = gc(
        &repo,
        GcRequest {
            repositories: Vec::new(),
            dry_run: true,
            unsafe_override: false,
            remote: None,
            history: HistoryRequest::CommandDefault,
        },
        &NoopProgress,
    )
    .unwrap();

    assert!(outcome.dry_run);
    assert!(outcome.remote.is_none());
    assert_eq!(outcome.report.candidates, 0);
    assert_eq!(outcome.report.decision(), gat_engine::GcDecision::Delete);
}

#[test]
fn gc_preserves_typed_remote_errors() {
    let (_temp, repo) = repository();
    for dry_run in [false, true] {
        let error = gc(
            &repo,
            GcRequest {
                repositories: Vec::new(),
                dry_run,
                unsafe_override: false,
                remote: Some(RemoteName::from_string("missing".to_string())),
                history: HistoryRequest::CommandDefault,
            },
            &NoopProgress,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            GcError::RemoteCatalog(gat_engine::RemoteCatalogError::UnknownOverride(_))
        ));
    }
}
