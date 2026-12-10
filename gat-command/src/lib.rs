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
mod merge_driver;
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
mod transfer_routes;

pub use add::{AddError, AddOutcome, AddRequest, AddedRow, add};
pub use config::{
    ConfigAction, ConfigError, ConfigOutcome, ConfigRequest, ConfigScalarValue, ConfigSource,
    config,
};
pub use diff::{DiffChange, DiffError, DiffOutcome, DiffRequest, DiffRow, DiffTarget, diff};
pub use fetch::{FetchError, FetchOutcome, FetchRequest, FetchSource, fetch};
// Configuration-resource workflows are owned by the engine.
pub use gat_engine::{
    DefaultRemoteRoute, MatchedRoute, MountDetails, MountError, MountOutcome, MountRecord,
    MountRequest, MountRouteBootstrap, RemoteDefault, RemoteError, RemoteOutcome, RemoteRecord,
    RemoteRequest, ResourceKind, ResourceScopeError, RouteDetails, RouteError, RouteOutcome,
    RouteRecord, RouteRequest, SavedSelectionError, SelectionDefault, SelectionOutcome,
    SelectionRecord, SelectionRequest, mount, named_selection, remote, route, saved_selection,
};
pub use gc::{
    GcEngineError, GcError, GcFailure, GcFailureKind, GcOutcome, GcRepositoryFailureKind,
    GcRepositoryIssue, GcRequest, gc,
};
pub use init::{
    InitConfigOutcome, InitError, InitGitIntegrationOutcome, InitHooksOutcome, InitOutcome,
    InitRequest, init,
};
pub use merge_driver::{MergeDriverError, MergeDriverOutcome, MergeDriverRequest, merge_driver};
pub use move_cmd::{MoveError, MoveOutcome, MoveRequest, move_path};
pub use ownership::OwnershipError;
pub use push::{PushError, PushOutcome, PushRequest, PushSkip, PushSkipReason, PushSource, push};
pub use remote_status::{
    MissingRemoteObject, RemoteStatusError, RemoteStatusOutcome, RemoteStatusRequest, remote_status,
};
pub use remove::{RemoveError, RemoveOutcome, RemoveRequest, remove};
pub use repair::{RepairError, RepairFailure};
pub use selection::SelectionScope;
pub use status::{
    CachePresence, LsFilesError, LsFilesRequest, StatusChange, StatusError, StatusOutcome,
    StatusRequest, StatusRow, status, visit_ls_files,
};
pub use sync::{HookRequest, PullRequest, SyncError, SyncOutcome, SyncRequest, hook, pull, sync};
pub use system::{
    CacheClean, CacheDbState, CacheFact, CacheInspect, CacheRepair, CandidateInvalidReason,
    CandidateOutcome, DbUnreadableReason, DomainFact, GitClean, GitFact, GitInspect, GitRepair,
    LiveLockInvalidReason, LiveLockState, LockClean, LockFact, LockRepair, LockState,
    PreparedTxnStatus, RecoveryChoice, RecoverySelectionFailure, StateClean, StateDbState,
    StateFact, StateInspect, StateRepair, SystemError, SystemOutcome, SystemRequest, SystemScope,
    SystemVerb, TemporaryCleanOutcome, TransactionKind, TransactionMalformedReason,
    TransactionState, system,
};

pub use transfer_routes::MissingRemoteConfigError;

/// Test seams for other crates' tests: entry points that inject an
/// already-acquired operation or bounded window, and instrumentation counters.
/// Not part of the product API.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    pub use crate::add::add_with_window;
    pub use crate::fetch::fetch_with_desired_operation;
    pub use crate::push::push_with_desired_operation;
    pub use crate::push::test_support::{push_window_calls, push_window_high_water};
    pub use crate::remote_status::remote_status_with_desired_operation;
    pub use crate::repair::{RepairOutcome, RepairRequest, repair_with_operation};
    pub use crate::sync::{pull_with_desired_operation, sync_with_operation};
}
