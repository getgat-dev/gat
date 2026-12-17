//! Pure use-case orchestration for `gat`.
//!
//! `gat-command` accepts semantic requests from the root application shell,
//! coordinates repository services from `gat-engine`, and returns typed
//! outcomes. CLI parsing, physical persistence, failure mapping, and
//! presentation remain outside this crate.

mod add;
mod config;
mod diff;
mod fetch;
mod gc;
mod init;
#[path = "move.rs"]
mod move_cmd;
mod ownership;
mod push;
mod remote_status;
mod remove;
mod repair;
mod selection;
mod status;
mod sync;
mod system;
mod transfer;
mod transfer_routes;

pub use add::{AddError, AddOutcome, AddRequest, AddedRow, add};
pub use config::{
    ConfigAction, ConfigChange, ConfigError, ConfigOutcome, ConfigRequest, ConfigScalarValue,
    ConfigSource, ResourceAction, config,
};
pub use diff::{DiffChange, DiffError, DiffOutcome, DiffRequest, DiffRow, DiffTarget, diff};
pub use fetch::{FetchError, FetchOutcome, fetch};
// Configuration-resource workflows and the Git merge driver are owned by
// the engine.
pub use gat_engine::{
    MergeDriverError, MountAddRequest, MountDetails, MountError, MountOutcome, MountRecord,
    MountRequest, MountRouteBootstrap, MountUpdateRequest, RemoteDefault, RemoteError,
    RemoteOutcome, RemoteRecord, RemoteRequest, ResourceKind, ResourceScopeError, RouteError,
    RouteOutcome, RouteRecord, RouteRequest, SavedSelectionError, SelectionDefault,
    SelectionOutcome, SelectionRecord, SelectionRequest, UndefinedDefault, merge_driver, mount,
    named_selection, remote, route, saved_selection,
};
pub use gc::{
    GcEngineError, GcError, GcFailure, GcFailureKind, GcOutcome, GcRepositoryFailureKind,
    GcRepositoryIssue, GcRequest, gc,
};
pub use init::{
    InitConfigOutcome, InitError, InitGitIntegrationOutcome, InitHooksOutcome, InitOutcome,
    InitRequest, init,
};
pub use move_cmd::{MoveError, MoveOutcome, MoveRequest, move_path};
pub use ownership::OwnershipError;
pub use push::{
    MountExclusion, PushCounts, PushError, PushOutcome, PushSkip, PushSkipReason, push,
};
pub use remote_status::{
    MissingRemoteObject, RemoteStatusError, RemoteStatusOutcome, remote_status,
};
pub use remove::{RemoveError, RemoveOutcome, RemoveRequest, remove};
pub use repair::{RepairError, RepairFailure};
pub use selection::SelectionScope;
pub use status::{
    CachePresence, LsFilesError, LsFilesRequest, StatusChange, StatusError, StatusOutcome,
    StatusRequest, StatusRow, status, visit_ls_files,
};
pub use sync::{SyncChanges, SyncError, SyncOutcome, SyncRequest, hook, pull, sync};
pub use system::{
    CacheClean, CacheDbState, CacheFact, CacheInspect, CacheRepair, CandidateInvalidReason,
    CandidateOutcome, DbUnreadableReason, DomainFact, GitClean, GitFact, GitIgnoreClean,
    GitIgnoreInspect, GitInspect, GitRepair, LiveLockInvalidReason, LiveLockState, LockClean,
    LockFact, LockRepair, LockState, PreparedTxnStatus, RecoveryChoice, RecoverySelectionFailure,
    StateClean, StateDbState, StateFact, StateInspect, StateRepair, SystemError, SystemOutcome,
    SystemRequest, SystemScope, SystemVerb, TemporaryCleanOutcome, TransactionKind,
    TransactionMalformedReason, TransactionState, system,
};

pub use transfer::TransferRequest;
pub use transfer_routes::MissingRemoteConfigError;

/// Test seams for other crates' tests: entry points that take an
/// already-acquired operation (or, for `add`, an explicit ingest window size),
/// and instrumentation counters.
/// Not part of the product API.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    pub use crate::add::add_with_window;
    pub use crate::fetch::fetch_with_desired_operation;
    pub use crate::push::push_with_desired_operation;
    pub use crate::remote_status::remote_status_with_desired_operation;
    pub use crate::repair::{RepairOutcome, RepairRequest, repair_with_operation};
    pub use crate::sync::{pull_with_desired_operation, sync_with_operation};
}
