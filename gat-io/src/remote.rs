//! Remote object storage behind one client.
//!
//! `file://` remotes use admitted synchronous filesystem capabilities; network
//! remotes use `OpenDAL`. After template expansion, `Operator::from_uri`
//! selects a network backend by scheme and parses its options. `OpenDAL` owns
//! provider-specific settings and credential lookup.
//!
//! `remotes.<name>.url` retains the configured `${VAR}` template. Callers
//! expand it before validation or use; read-only display does not resolve
//! environment variables.

use crate::directory_sync::DirectorySync;
use futures::StreamExt;
use gat_core::endpoint::RemoteScheme;
use mea::semaphore::{OwnedSemaphorePermit, Semaphore};
use opendal::layers::{ConcurrentLimitLayer, RetryLayer};
use opendal::{ErrorKind, Operator};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

mod deadline;
mod file;
mod file_gc;
mod file_url;
pub use file_gc::{AbandonedUploads, FileDeleteBatch, FileDeleteOutcome, FileGc, FileObjectScan};
mod interpolate;
mod transfer;
mod tuning;
pub use transfer::{
    AsyncRemoteWriter, DOWNLOAD_BUFFER_BYTES, PreparedObjectRead, PreparedObjectWrite,
    PreparedRemoteRead, PreparedRemoteWrite, RemoteRead, TRANSFER_CHUNK_SIZE,
};

pub use file::{
    FileReceiveError, FileUploadError, FileWriteError, FileWritePhase, PreparedFilePresence,
    PreparedFileRead, PreparedFileWrite,
};
pub use interpolate::InterpolateError;
pub(crate) use interpolate::interpolate_with;
pub(crate) use tuning::upload_buffer_bytes;

/// Shared operation-scoped remote request budget for network remotes.
///
/// `OpenDAL`'s per-reader/per-writer concurrency controls remain responsible
/// for intra-object parallelism. The operation limit bounds `OpenDAL` operations,
/// while the HTTP limit bounds aggregate physical requests shared by every
/// remote operator opened through one operation.
#[derive(Clone)]
pub struct RemoteRequestBudget {
    layer: ConcurrentLimitLayer<ObservedSemaphore>,
    #[cfg(test)]
    http_semaphore: ObservedSemaphore,
}

impl std::fmt::Debug for RemoteRequestBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRequestBudget")
            .finish_non_exhaustive()
    }
}

impl RemoteRequestBudget {
    /// Bounds concurrent `OpenDAL` operations by `operation_limit` and
    /// concurrent physical HTTP requests by `http_limit`.
    #[must_use]
    pub fn new(operation_limit: NonZeroUsize, http_limit: NonZeroUsize) -> Self {
        Self::with_http_semaphore(operation_limit, ObservedSemaphore::new(http_limit))
    }

    fn with_http_semaphore(
        operation_limit: NonZeroUsize,
        http_semaphore: ObservedSemaphore,
    ) -> Self {
        Self {
            #[cfg(test)]
            http_semaphore: http_semaphore.clone(),
            layer: ConcurrentLimitLayer::with_semaphore(ObservedSemaphore::new(operation_limit))
                .with_http_semaphore(http_semaphore),
        }
    }

    #[cfg(test)]
    fn with_test_observer(
        operation_limit: NonZeroUsize,
        http_limit: NonZeroUsize,
    ) -> (Self, Arc<RequestOccupancy>) {
        let occupancy = Arc::new(RequestOccupancy::default());
        let http_semaphore = ObservedSemaphore {
            semaphore: Arc::new(Semaphore::new(http_limit.get())),
            occupancy: Some(Arc::clone(&occupancy)),
        };
        (
            Self::with_http_semaphore(operation_limit, http_semaphore),
            occupancy,
        )
    }
}

#[derive(Clone)]
struct ObservedSemaphore {
    semaphore: Arc<Semaphore>,
    #[cfg(test)]
    occupancy: Option<Arc<RequestOccupancy>>,
}

impl ObservedSemaphore {
    fn new(limit: NonZeroUsize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(limit.get())),
            #[cfg(test)]
            occupancy: None,
        }
    }
}

struct ObservedPermit {
    // Fields drop in declaration order. Decrement the observer before releasing
    // capacity, which can immediately wake and count another request.
    #[cfg(test)]
    _occupancy: Option<RequestOccupancyGuard>,
    _permit: OwnedSemaphorePermit,
}

impl opendal::layers::ConcurrentLimitSemaphore for ObservedSemaphore {
    type Permit = ObservedPermit;

    async fn acquire(&self) -> Self::Permit {
        let permit = self.semaphore.clone().acquire_owned(1).await;
        #[cfg(test)]
        let occupancy = self.occupancy.as_ref().map(|occupancy| {
            occupancy.acquire();
            RequestOccupancyGuard {
                occupancy: Arc::clone(occupancy),
            }
        });
        ObservedPermit {
            _permit: permit,
            #[cfg(test)]
            _occupancy: occupancy,
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct RequestOccupancy {
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl RequestOccupancy {
    fn acquire(&self) {
        use std::sync::atomic::Ordering;

        let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak.fetch_max(active, Ordering::AcqRel);
    }
}

#[cfg(test)]
struct RequestOccupancyGuard {
    occupancy: Arc<RequestOccupancy>,
}

#[cfg(test)]
impl Drop for RequestOccupancyGuard {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;

        self.occupancy.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Retains the backend error for developer inspection without exposing its
/// potentially secret-bearing formatting or concrete `OpenDAL` type.
pub struct RemoteBackendError(opendal::Error);

impl std::fmt::Debug for RemoteBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RemoteBackendError")
    }
}

impl std::fmt::Display for RemoteBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote backend operation failed")
    }
}

impl std::error::Error for RemoteBackendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// How many times [`RetryLayer`] retries an operation opendal itself
/// classifies as temporary (`opendal::Error::is_temporary`, e.g. rate
/// limiting, a dropped connection, or an expired request deadline) before
/// giving up and surfacing the error. Kept small
/// and bounded (never unlimited) so a persistently unreachable remote
/// still fails in a predictable, bounded amount of time rather than
/// retrying forever.
const REMOTE_RETRY_MAX_TIMES: usize = 3;

/// Floor and ceiling for [`RetryLayer`]'s exponential backoff between
/// attempts. `min_delay` avoids hammering a remote that's merely
/// momentarily rate-limiting; `max_delay` keeps the bounded number of
/// retries above from still adding up to an unreasonably long total wait.
const REMOTE_RETRY_MIN_DELAY: Duration = Duration::from_millis(200);
const REMOTE_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);

// Compile-time guards against a typo silently turning "bounded retry with
// a sane backoff window" into "retry forever" or an inverted/empty
// backoff window -- both would only surface as a hang against a real
// flaky/unreachable remote, which unit tests never exercise.
const _: () = assert!(REMOTE_RETRY_MAX_TIMES > 0, "retries must not be disabled");
const _: () = assert!(
    REMOTE_RETRY_MAX_TIMES <= 10,
    "retries must stay small and bounded, not unlimited"
);
const _: () = assert!(
    REMOTE_RETRY_MIN_DELAY.as_nanos() <= REMOTE_RETRY_MAX_DELAY.as_nanos(),
    "backoff window must not be inverted"
);

/// Wraps a network [`Operator`] with gat's request deadlines, bounded retries,
/// and the shared request budget, innermost first:
///
/// - Deadlines wrap the transport itself, so they cover neither the wait for
///   the budget's HTTP capacity nor backoff between attempts.
/// - Retries repeat only errors `OpenDAL` classifies as temporary, never
///   permission, missing-object, or configuration failures. Once
///   [`REMOTE_RETRY_MAX_TIMES`] is exhausted, the last error flows through
///   [`classify_opendal_error`] like any other.
/// - The budget is outermost, so its HTTP permits are held through the
///   response body, including multipart and range requests made by `OpenDAL`.
///
/// Operators share the default `OpenDAL` reqwest transport and its connection
/// pool. Each has its own provider configuration.
fn with_gat_defaults(
    op: Operator,
    request_budget: &RemoteRequestBudget,
    options: gat_core::settings::NetworkOptions,
) -> Operator {
    op.layer(deadline::RequestDeadlines {
        operation: options.operation_timeout.duration(),
        io: options.io_timeout.duration(),
    })
    .layer(
        RetryLayer::new()
            .with_jitter()
            .with_min_delay(REMOTE_RETRY_MIN_DELAY)
            .with_max_delay(REMOTE_RETRY_MAX_DELAY)
            .with_max_times(REMOTE_RETRY_MAX_TIMES),
    )
    .layer(request_budget.layer.clone())
}

/// Which file-remote URL rule a [`RemoteError::InvalidFileRemote`] violated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidFileRemoteReason {
    /// The URL is not the three-slash absolute-path form (`file:///path`).
    #[error("not a three-slash absolute path")]
    MissingAbsolutePath,
    /// `dir_sync` appears more than once.
    #[error("repeated dir_sync option")]
    RepeatedDirectorySync,
    /// `dir_sync` has a value other than `required` or `disabled`.
    #[error("invalid dir_sync value")]
    InvalidDirectorySync,
    /// The URL carries a query option other than `root` or `dir_sync`.
    #[error("unsupported option")]
    UnsupportedOption,
    /// The explicit `root` option is not an absolute path.
    #[error("relative root")]
    RelativeRoot,
    /// A drive-letter URL path (`file:///C:/...`) is not a valid file path.
    #[error("invalid drive path")]
    InvalidDrivePath,
}

/// A remote operation reported by [`RemoteError::UnsupportedCapability`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RemoteCapability {
    #[error("stat")]
    Stat,
    #[error("read")]
    Read,
    #[error("write")]
    Write,
    #[error("list")]
    List,
    #[error("delete")]
    Delete,
    /// Multipart writes, for objects above the whole-object size.
    #[error("multipart writes")]
    MultipartWrite,
    /// Multipart writes with a non-empty range of positive chunk sizes.
    #[error("consistent multipart chunk bounds")]
    MultipartChunkBounds,
}

/// Why a remote refused access ([`RemoteError::PermissionDenied`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteAccessDenial {
    /// Request signing found no usable credentials (missing, malformed, or
    /// expired), so the request was never authorized.
    CredentialsUnavailable,
    /// The remote or its credential provider refused the request.
    Refused,
}

/// Why a remote is temporarily unavailable ([`RemoteError::Unavailable`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteUnavailability {
    /// The remote or its credential provider is throttling requests.
    RateLimited,
    /// The remote could not be reached, timed out, or failed transiently.
    Transient,
}

/// Typed remote/operator-construction failures, without URL display strings.
/// The engine supplies original template or remote identity context. The
/// `opendal::Error` itself is retained as a hidden `#[source]` -- never
/// rendered directly (its `Display`/`Debug` text isn't proven not to
/// echo back parts of the input, e.g. a decoded token or normalized query
/// parameter). Only `opendal::ErrorKind` -- a small, structured,
/// allowlisted enum opendal publishes for exactly this purpose -- is ever
/// used for the safe, user-facing summary via `classify_opendal_error`.
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    /// The remote URL failed opendal's own scheme/config validation (bad
    /// host syntax, invalid port, root not specified, an unsupported
    /// query parameter for the resolved backend, ...).
    #[error("invalid remote url")]
    MalformedUrl {
        #[source]
        source: RemoteBackendError,
    },

    /// The URL's scheme selected a backend opendal has no service
    /// registered for -- either genuinely unsupported, or this build's
    /// Cargo features didn't enable it.
    #[error("unsupported remote scheme")]
    UnsupportedScheme {
        #[source]
        source: RemoteBackendError,
    },

    /// A `file://` remote URL is syntactically well-formed but violates a
    /// file-remote rule (see [`InvalidFileRemoteReason`]). Gat's own
    /// validation (not an opendal error), so there is no opendal source
    /// to retain.
    #[error("invalid file remote: {reason}")]
    InvalidFileRemote { reason: InvalidFileRemoteReason },

    /// The directory of a file remote does not exist, typically because its
    /// storage is not mounted. Gat never creates it: that would hide the
    /// problem and store objects on the wrong filesystem.
    #[error("file remote directory does not exist")]
    MissingFileRoot,

    /// A network remote URL carries `dir_sync`, which only file remotes
    /// implement; the backend would otherwise ignore it silently.
    #[error("remote option applies only to file remotes")]
    FileOnlyOption,

    /// The URL has a fragment. No backend reads it, so a `#` meant as part of
    /// a name would silently select another location.
    #[error("remote url has a fragment")]
    UnexpectedFragment,

    /// The URL names no [`RemoteScheme`] -- checked *before* the URL ever
    /// reaches opendal, so enabling an opendal Cargo feature alone can
    /// never implicitly make a scheme a supported gat remote. Gat's own
    /// validation (not an opendal error), so there is no opendal source to
    /// retain.
    #[error("unsupported remote scheme")]
    DisallowedScheme,

    /// The remote's *effective* capability (after any layers/config) lacks
    /// an operation gat requires (see `check_capability_contract`); the
    /// first missing one is named. Gat's own validation against opendal's
    /// structured `Capability` flags -- not an opendal error -- so there is
    /// no opendal source to retain.
    #[error("remote does not support {capability}")]
    UnsupportedCapability { capability: RemoteCapability },

    /// The remote rejected the request for lack of/invalid credentials,
    /// or (opendal's `PermissionDenied` kind does not distinguish the
    /// two) rejected it despite valid credentials due to insufficient
    /// authorization. Both surface through this one variant because
    /// opendal itself only publishes a single `PermissionDenied`
    /// `ErrorKind` for both HTTP 401 and 403-class backend responses --
    /// there is no reliable, backend-agnostic signal (short of parsing
    /// each backend's own error text, which this architecture
    /// deliberately never does) to split them further. A request that could
    /// not be signed because no usable credentials were found is
    /// distinguished by `denial`, from the signer's own typed error kind.
    #[error("remote permission denied")]
    PermissionDenied {
        denial: RemoteAccessDenial,
        #[source]
        source: RemoteBackendError,
    },

    /// The requested object/path does not exist on the remote.
    #[error("remote object not found")]
    NotFound {
        #[source]
        source: RemoteBackendError,
    },

    /// The remote could not be reached, or was reached but is rate-
    /// limiting/temporarily failing; retrying later may succeed (see
    /// `opendal::Error::is_temporary`).
    #[error("remote is unavailable")]
    Unavailable {
        reason: RemoteUnavailability,
        #[source]
        source: RemoteBackendError,
    },

    /// The complete writer-abort deadline elapsed, including request admission
    /// and retries. Provider cleanup may not have completed.
    #[error("remote writer cleanup timed out")]
    CleanupTimedOut,

    /// The complete startup check exceeded its total deadline.
    #[error("remote readiness check timed out")]
    ReadinessTimedOut { budget: std::time::Duration },

    /// A prepared transfer or incoming payload exceeds its bounded envelope.
    /// This is a local resource decision, not a provider failure.
    #[error("remote transfer requires {required_bytes} payload bytes, limit is {limit_bytes}")]
    PayloadLimitExceeded {
        required_bytes: usize,
        limit_bytes: usize,
    },

    /// The source supplied more or fewer bytes than its upload was prepared
    /// for. The object is not published.
    #[error("upload source changed size")]
    SourceSizeChanged,

    /// A backend operation failed for a reason not covered by a more
    /// specific variant above.
    #[error("remote operation failed")]
    OperationFailed {
        #[source]
        source: RemoteBackendError,
    },
}

/// The coarse outcome class of a [`RemoteError`], for callers that report
/// remote failures by what the user can do about them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteErrorClass {
    PermissionDenied,
    NotFound,
    /// Unreachable, throttled, failing transiently, or not ready in time.
    Unavailable,
    /// Invalid configuration, a missing capability, a local limit, or any
    /// other failure.
    Failed,
}

impl RemoteError {
    #[must_use]
    pub const fn class(&self) -> RemoteErrorClass {
        match self {
            Self::PermissionDenied { .. } => RemoteErrorClass::PermissionDenied,
            Self::NotFound { .. } => RemoteErrorClass::NotFound,
            Self::Unavailable { .. } | Self::ReadinessTimedOut { .. } | Self::MissingFileRoot => {
                RemoteErrorClass::Unavailable
            }
            Self::MalformedUrl { .. }
            | Self::UnsupportedScheme { .. }
            | Self::InvalidFileRemote { .. }
            | Self::FileOnlyOption
            | Self::UnexpectedFragment
            | Self::DisallowedScheme
            | Self::UnsupportedCapability { .. }
            | Self::PayloadLimitExceeded { .. }
            | Self::SourceSizeChanged
            | Self::CleanupTimedOut
            | Self::OperationFailed { .. } => RemoteErrorClass::Failed,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OpenRemoteError {
    #[error(transparent)]
    Interpolate(#[from] InterpolateError),
    #[error(transparent)]
    Remote(#[from] RemoteError),
}

/// Classifies an `opendal::Error` into a [`RemoteError`] using only its
/// structured [`opendal::ErrorKind`]/[`opendal::Error::is_temporary`] and,
/// when request signing failed, the signer's typed [`reqsign_core::ErrorKind`]
/// -- never any `Display`/`Debug` text -- so the classification itself can
/// never depend on (or leak) backend-specific message content.
///
/// opendal reports every signing failure as `Unexpected`; the signer's own
/// kind, where it is more specific, takes precedence. Kinds without a
/// remote-level meaning (`Unexpected`, `IsADirectory`, `NotADirectory`,
/// `AlreadyExists`, `IsSameFile`, `ConditionNotMatch`, `RangeNotSatisfied`,
/// and any kind opendal adds later) are transient only while opendal marks
/// them temporary or a [`deadline::TransitFailure`] caused them. [`RetryLayer`]
/// marks every error it finally returns persistent, exhausted temporary and
/// permanent ones alike, so a remote that keeps answering with server errors
/// surfaces as [`RemoteError::OperationFailed`].
pub(crate) fn classify_opendal_error(source: opendal::Error) -> RemoteError {
    use reqsign_core::ErrorKind as SigningKind;
    let transient = source.is_temporary() || cause::<deadline::TransitFailure>(&source).is_some();
    // The first request-signing failure, if signing is what failed.
    let signing = cause::<reqsign_core::Error>(&source).map(reqsign_core::Error::kind);
    let kind = match signing {
        Some(SigningKind::CredentialInvalid) => {
            return RemoteError::PermissionDenied {
                denial: RemoteAccessDenial::CredentialsUnavailable,
                source: RemoteBackendError(source),
            };
        }
        Some(SigningKind::PermissionDenied) => ErrorKind::PermissionDenied,
        Some(SigningKind::ConfigInvalid) => ErrorKind::ConfigInvalid,
        Some(SigningKind::RateLimited) => ErrorKind::RateLimited,
        Some(SigningKind::RequestInvalid | SigningKind::Unexpected) | None => source.kind(),
    };
    let source = RemoteBackendError(source);
    match kind {
        ErrorKind::Unsupported => RemoteError::UnsupportedScheme { source },
        ErrorKind::ConfigInvalid => RemoteError::MalformedUrl { source },
        ErrorKind::NotFound => RemoteError::NotFound { source },
        ErrorKind::PermissionDenied => RemoteError::PermissionDenied {
            denial: RemoteAccessDenial::Refused,
            source,
        },
        ErrorKind::RateLimited => RemoteError::Unavailable {
            reason: RemoteUnavailability::RateLimited,
            source,
        },
        _ if transient => RemoteError::Unavailable {
            reason: RemoteUnavailability::Transient,
            source,
        },
        _ => RemoteError::OperationFailed { source },
    }
}

/// The first cause of `error` that has type `T`.
fn cause<T: std::error::Error + 'static>(error: &opendal::Error) -> Option<&T> {
    std::iter::successors(std::error::Error::source(error), |cause| cause.source())
        .find_map(|cause| cause.downcast_ref())
}

/// Classifies a local file remote I/O failure by its [`std::io::ErrorKind`]
/// alone, retaining it as the hidden source of the backend error.
fn classify_file_io_error(source: std::io::Error, context: &'static str) -> RemoteError {
    let kind = match source.kind() {
        std::io::ErrorKind::NotFound => ErrorKind::NotFound,
        std::io::ErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
        _ => ErrorKind::Unexpected,
    };
    classify_opendal_error(opendal::Error::new(kind, context).set_source(source))
}

/// A directory holding objects, not accessed until a transfer or a check.
struct FileRemote {
    root: Arc<Path>,
    directory_sync: DirectorySync,
}

/// A layered `OpenDAL` operator.
struct NetworkRemote {
    operator: Operator,
    capability: opendal::Capability,
    /// The most parts the provider accepts in one upload, if it has a limit.
    max_parts: Option<std::num::NonZeroU64>,
    io_timeout: Duration,
}

impl NetworkRemote {
    /// Builds an operator through `OpenDAL`'s scheme registry, so gat never
    /// has to know a backend's config fields. Sends no request.
    fn open(
        url: &str,
        scheme: RemoteScheme,
        request_budget: &RemoteRequestBudget,
        options: gat_core::settings::NetworkOptions,
    ) -> Result<Self, RemoteError> {
        // `OpenDAL` would silently ignore gat's own file option. Like
        // `OpenDAL`, match option names case-insensitively.
        if url::Url::parse(url).is_ok_and(|url| {
            url.query_pairs()
                .any(|(key, _)| key.eq_ignore_ascii_case("dir_sync"))
        }) {
            return Err(RemoteError::FileOnlyOption);
        }
        let operator = Operator::from_uri(url).map_err(classify_opendal_error)?;
        Self::new(operator, scheme, request_budget, options)
    }

    fn new(
        operator: Operator,
        scheme: RemoteScheme,
        request_budget: &RemoteRequestBudget,
        options: gat_core::settings::NetworkOptions,
    ) -> Result<Self, RemoteError> {
        let operator = with_gat_defaults(operator, request_budget, options);
        let capability = operator.info().capability();
        check_capability_contract(capability)?;
        Ok(Self {
            operator,
            capability,
            max_parts: tuning::max_upload_parts(scheme),
            io_timeout: options.io_timeout.duration(),
        })
    }
}

/// Every operation gat needs from a network backend, verified against the
/// effective capability of a just-built operator so that an unsuitable
/// configuration fails at construction rather than deep inside a transfer.
fn check_capability_contract(cap: opendal::Capability) -> Result<(), RemoteError> {
    let required = [
        (cap.stat(), RemoteCapability::Stat),
        (cap.read(), RemoteCapability::Read),
        (cap.write(), RemoteCapability::Write),
        (cap.list(), RemoteCapability::List),
        (cap.delete(), RemoteCapability::Delete),
        (cap.write_can_multi(), RemoteCapability::MultipartWrite),
    ];
    match required.into_iter().find(|(supported, _)| !supported) {
        Some((_, capability)) => Err(RemoteError::UnsupportedCapability { capability }),
        None => Ok(()),
    }
}

enum RemoteBackend {
    File(FileRemote),
    Network(NetworkRemote),
}

impl RemoteBackend {
    /// Performs no filesystem or network I/O.
    fn open(
        url: &str,
        request_budget: &RemoteRequestBudget,
        options: gat_core::settings::NetworkOptions,
    ) -> Result<Self, RemoteError> {
        // Gat's own allowlist: an `OpenDAL` Cargo feature alone must never
        // make its scheme a supported gat remote.
        let scheme = RemoteScheme::of_url(url).ok_or(RemoteError::DisallowedScheme)?;
        // An unencoded `#` always starts the fragment.
        if url.contains('#') {
            return Err(RemoteError::UnexpectedFragment);
        }
        match scheme {
            RemoteScheme::File => file_url::parse(url).map(Self::File),
            RemoteScheme::S3 | RemoteScheme::Azblob | RemoteScheme::Gcs | RemoteScheme::Oss => {
                NetworkRemote::open(url, scheme, request_budget, options).map(Self::Network)
            }
        }
    }
}

/// Cloneable remote capability. `OpenDAL` and backend-specific values never
/// cross this boundary.
///
/// The async object operations serve network remotes only. File remotes go
/// through the prepared file capabilities and [`Self::file_gc`], so that
/// their blocking work is always admitted.
#[derive(Clone)]
pub struct RemoteClient {
    backend: Arc<RemoteBackend>,
}

impl std::fmt::Debug for RemoteClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteClient").finish_non_exhaustive()
    }
}

impl RemoteClient {
    #[cfg(test)]
    fn from_network(network: NetworkRemote) -> Self {
        Self {
            backend: Arc::new(RemoteBackend::Network(network)),
        }
    }

    #[cfg(test)]
    fn with_test_layer(mut self, layer: impl FnOnce(Operator) -> Operator) -> Self {
        let backend =
            Arc::get_mut(&mut self.backend).expect("fixture has not shared its client yet");
        let RemoteBackend::Network(network) = backend else {
            panic!("file remotes have no layers");
        };
        network.operator = layer(network.operator.clone());
        network.capability = network.operator.info().capability();
        self
    }

    /// Checks everything [`Self::open`] would reject, without any I/O.
    ///
    /// # Errors
    /// See [`Self::open`].
    pub fn validate(
        template: &str,
        resolver: &crate::TemplateResolver,
    ) -> Result<(), OpenRemoteError> {
        Self::open(
            template,
            &RemoteRequestBudget::new(NonZeroUsize::MIN, NonZeroUsize::MIN),
            resolver,
            gat_core::settings::NetworkOptions::default(),
        )
        .map(|_| ())
    }

    /// Resolves a remote without any I/O. Network requests made through every
    /// client opened with the same budget share its limits.
    ///
    /// # Errors
    /// A template that cannot be expanded, or a URL that is malformed,
    /// unsupported, or names a backend lacking a required capability.
    pub fn open(
        template: &str,
        request_budget: &RemoteRequestBudget,
        resolver: &crate::TemplateResolver,
        options: gat_core::settings::NetworkOptions,
    ) -> Result<Self, OpenRemoteError> {
        let url = resolver.expand(template)?;
        Ok(Self {
            backend: Arc::new(RemoteBackend::open(&url, request_budget, options)?),
        })
    }

    /// Opens `template` with an empty environment and default options.
    #[cfg(any(test, feature = "test-support"))]
    #[allow(
        clippy::missing_panics_doc,
        reason = "An empty environment is always valid"
    )]
    pub fn open_for_test(template: &str) -> Result<Self, OpenRemoteError> {
        Self::open(
            template,
            &RemoteRequestBudget::new(NonZeroUsize::MIN, NonZeroUsize::MIN),
            &crate::InvocationInputs::from_pairs([] as [(&str, &str); 0])
                .expect("an empty environment is valid")
                .templates(),
            gat_core::settings::NetworkOptions::default(),
        )
    }

    fn file(&self) -> Option<&FileRemote> {
        match &*self.backend {
            RemoteBackend::File(file) => Some(file),
            RemoteBackend::Network(_) => None,
        }
    }

    /// # Panics
    /// For a file remote, whose blocking work must be admitted instead.
    fn network(&self) -> &NetworkRemote {
        match &*self.backend {
            RemoteBackend::Network(network) => network,
            RemoteBackend::File(_) => {
                panic!("file remotes are accessed through admitted file capabilities")
            }
        }
    }

    /// Checks this client once before its first use. A file remote is checked
    /// at once. A network remote returns the check that is still to be awaited.
    ///
    /// The root of a file remote must be an existing directory. Otherwise an
    /// unmounted or misconfigured root would surface per object, as missing
    /// or "not a directory".
    ///
    /// # Errors
    /// A file root that is missing or not a directory, or whose metadata
    /// cannot be read.
    pub fn check_ready(
        &self,
        budget: std::time::Duration,
    ) -> Result<Option<impl Future<Output = Result<(), RemoteError>>>, RemoteError> {
        let Some(FileRemote { root, .. }) = self.file() else {
            return Ok(Some(self.check(budget)));
        };
        let context = "file remote root check failed";
        match std::fs::metadata(root) {
            Ok(metadata) if metadata.is_dir() => Ok(None),
            Ok(_) => Err(classify_file_io_error(
                std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    "file remote root is not a directory",
                ),
                context,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(RemoteError::MissingFileRoot)
            }
            Err(error) => Err(classify_file_io_error(error, context)),
        }
    }

    /// Runs `OpenDAL`'s root listing check within one total budget, including
    /// request admission and retries. Cancellation discards the entire lister.
    async fn check(&self, budget: std::time::Duration) -> Result<(), RemoteError> {
        match tokio::time::timeout(budget, self.network().operator.check()).await {
            Ok(result) => result.map_err(classify_opendal_error),
            Err(_) => Err(RemoteError::ReadinessTimedOut { budget }),
        }
    }

    pub async fn contains_object(&self, oid: &gat_core::oid::Oid) -> Result<bool, RemoteError> {
        self.network()
            .operator
            .exists(&crate::cache::object_key_oid(oid))
            .await
            .map_err(classify_opendal_error)
    }

    pub async fn enumerate_objects(&self) -> Result<RemoteObjectLister, RemoteError> {
        let lister = self
            .network()
            .operator
            .lister_options(
                &format!("{}/", crate::cache::OBJECT_HASH_NAMESPACE),
                opendal::options::ListOptions {
                    recursive: true,
                    ..Default::default()
                },
            )
            .await
            .map_err(classify_opendal_error)?;
        Ok(RemoteObjectLister(lister))
    }

    /// Submit up to one native batch of already-validated object IDs.
    /// Returns zero at EOF. A batch is confirmed only after it closes
    /// successfully. On failure, some objects in the batch may be gone.
    pub async fn delete_batch(
        &self,
        oids: &mut impl Iterator<Item = gat_core::oid::Oid>,
    ) -> Result<usize, RemoteError> {
        let batch_size = self
            .network()
            .capability
            .delete_max_size()
            .map_or(1, |limit| usize::try_from(limit).unwrap_or(usize::MAX));
        let mut batch = oids.take(batch_size).peekable();
        if batch.peek().is_none() {
            return Ok(0);
        }
        let mut deleter = self
            .network()
            .operator
            .deleter()
            .await
            .map_err(classify_opendal_error)?;
        let mut submitted = 0;
        deleter
            .delete_iter(batch.map(|oid| {
                submitted += 1;
                crate::cache::object_key_oid(&oid)
            }))
            .await
            .map_err(classify_opendal_error)?;
        deleter.close().await.map_err(classify_opendal_error)?;
        Ok(submitted)
    }

    /// Seeds `key` in a file remote.
    ///
    /// # Panics
    /// For a network remote.
    #[cfg(any(test, feature = "test-support"))]
    pub fn write(&self, key: &str, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
        let path = self.file_path_for_test(key);
        std::fs::create_dir_all(path.parent().expect("key below the root"))?;
        std::fs::write(path, bytes)
    }

    /// Whether `key` exists in a file remote.
    ///
    /// # Panics
    /// For a network remote.
    #[cfg(any(test, feature = "test-support"))]
    pub fn exists(&self, key: &str) -> std::io::Result<bool> {
        self.file_path_for_test(key).try_exists()
    }

    #[cfg(any(test, feature = "test-support"))]
    fn file_path_for_test(&self, key: &str) -> std::path::PathBuf {
        self.file().expect("a file remote").root.join(key)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::{OpenRemoteError, classify_opendal_error};
    use opendal::ErrorKind;

    #[must_use]
    pub fn backend_open_error(message: &'static str) -> OpenRemoteError {
        classify_opendal_error(opendal::Error::new(ErrorKind::ConfigInvalid, message)).into()
    }
}

pub struct RemoteObjectLister(opendal::Lister);

impl RemoteObjectLister {
    pub async fn next(&mut self) -> Option<Result<gat_core::oid::Oid, RemoteError>> {
        loop {
            let entry = self.0.next().await?;
            match entry {
                Ok(entry) => {
                    if let Some(oid) = crate::cache::parse_object_key(entry.path()) {
                        return Some(Ok(oid));
                    }
                }
                Err(source) => {
                    return Some(Err(classify_opendal_error(source)));
                }
            }
        }
    }
}

pub fn initialize_backends() {
    opendal::init_default_registry();
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendal::layers::ConcurrentLimitSemaphore;

    // Unit tests here build network backends only from fixed fixture options,
    // without ambient env/network dependencies. Ambient S3/Azblob construction has
    // backend-specific env/endpoint requirements that only a real (or
    // emulated, e.g. MinIO/Azurite) endpoint can validate meaningfully —
    // cannot be validated by unit tests that mutate process environment and
    // guess at ambient credentials.

    fn build_remote(url: &str) -> Result<RemoteBackend, RemoteError> {
        initialize_backends();
        RemoteBackend::open(
            url,
            &RemoteRequestBudget::new(NonZeroUsize::MIN, NonZeroUsize::MIN),
            gat_core::settings::NetworkOptions::default(),
        )
    }

    fn rejected(url: &str) -> RemoteError {
        match build_remote(url) {
            Ok(_) => panic!("accepted {url}"),
            Err(error) => error,
        }
    }

    #[test]
    fn build_remote_error_never_contains_query_secret() {
        // an invalid scheme still produces an opendal error; the message
        // must not repeat the raw url or any query value.
        let err = rejected("ftp://host/path?token=super-secret-value").to_string();
        assert!(!err.contains("super-secret-value"));
        assert!(!err.contains("token=super-secret-value"));
    }

    /// Collects the `Display` text of every level of an error's `source()`
    /// chain.
    fn full_chain_text(err: &(dyn std::error::Error + 'static)) -> String {
        let mut full = err.to_string();
        let mut cause = err.source();
        while let Some(source) = cause {
            full.push_str(&source.to_string());
            cause = source.source();
        }
        full
    }

    #[test]
    fn build_remote_error_source_chain_never_contains_query_secret() {
        let err = rejected("ftp://host/path?token=super-secret-value");
        let full = full_chain_text(&err);
        assert!(!full.contains("super-secret-value"));
    }

    #[test]
    fn build_remote_error_never_leaks_secret_from_malformed_url() {
        // A malformed URL (bad port breaks `url::Url::parse`) that still
        // carries a credential-shaped query value must not have that value
        // survive into the error, its `Display`, or its full source chain
        // merely because structured parsing failed.
        let malformed = format!("https://host:notaport/path?token={}", "supersecretvalue");
        let err = rejected(&malformed);
        let full = full_chain_text(&err);
        assert!(!full.contains("supersecretvalue"));
    }

    #[test]
    fn build_remote_relative_file_hint_is_static_and_has_no_query_leak() {
        let err = rejected("file://remote?token=hunter2");
        let text = err.to_string();
        assert!(!text.contains("hunter2"));
        assert!(matches!(
            err,
            RemoteError::InvalidFileRemote {
                reason: InvalidFileRemoteReason::MissingAbsolutePath
            }
        ));
    }

    /// Validating or opening a remote whose storage is not mounted must not
    /// create a directory in its place.
    #[test]
    fn validating_and_opening_a_missing_file_root_leave_it_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("unmounted").join("gat");
        let url = test_support_git::file_remote_url(&root);
        let resolver = crate::InvocationInputs::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .templates();
        RemoteClient::validate(&url, &resolver).unwrap();
        let client = RemoteClient::open_for_test(&url).unwrap();
        assert!(matches!(
            client.check_ready(std::time::Duration::ZERO),
            Err(RemoteError::MissingFileRoot)
        ));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn request_occupancy_is_released_before_waking_the_next_waiter() {
        use std::future::Future;
        use std::sync::atomic::Ordering;
        use std::task::{Context, Wake, Waker};

        struct CheckReleased(Arc<RequestOccupancy>);
        impl Wake for CheckReleased {
            fn wake(self: Arc<Self>) {
                assert_eq!(self.0.active.load(Ordering::Acquire), 0);
            }
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let (budget, occupancy) = RemoteRequestBudget::with_test_observer(
                NonZeroUsize::new(1).unwrap(),
                NonZeroUsize::new(1).unwrap(),
            );
            let first = budget.http_semaphore.acquire().await;
            let mut next = std::pin::pin!(budget.http_semaphore.acquire());
            let waker = Waker::from(Arc::new(CheckReleased(Arc::clone(&occupancy))));
            assert!(
                next.as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            drop(first);
            let second = next.await;
            assert_eq!(occupancy.active.load(Ordering::Acquire), 1);
            assert_eq!(occupancy.peak.load(Ordering::Acquire), 1);
            drop(second);
            assert_eq!(occupancy.active.load(Ordering::Acquire), 0);
        });
    }

    #[test]
    fn request_budget_observes_shared_http_occupancy() {
        use std::sync::atomic::Ordering;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let (budget, occupancy) = RemoteRequestBudget::with_test_observer(
                NonZeroUsize::new(4).unwrap(),
                NonZeroUsize::new(2).unwrap(),
            );
            let clone = budget.clone();
            let first = budget.http_semaphore.acquire().await;
            let second = clone.http_semaphore.acquire().await;

            assert_eq!(occupancy.active.load(Ordering::Acquire), 2);
            assert_eq!(occupancy.peak.load(Ordering::Acquire), 2);

            drop(second);
            drop(first);
            assert_eq!(occupancy.active.load(Ordering::Acquire), 0);
        });
    }

    #[test]
    fn build_remote_rejects_missing_scheme() {
        assert!(build_remote("just-a-path").is_err());
    }

    #[test]
    fn capability_contract_names_the_first_missing_operation() {
        let complete = opendal::Capability::new()
            .with_stat(true)
            .with_read(true)
            .with_write(true)
            .with_list(true)
            .with_delete(true)
            .with_write_can_multi(true);
        check_capability_contract(complete).unwrap();
        for (incomplete, expected) in [
            (complete.with_stat(false), RemoteCapability::Stat),
            (
                complete.with_write_can_multi(false),
                RemoteCapability::MultipartWrite,
            ),
        ] {
            assert!(matches!(
                check_capability_contract(incomplete),
                Err(RemoteError::UnsupportedCapability { capability }) if capability == expected
            ));
        }
    }

    #[test]
    fn build_remote_rejects_unsupported_scheme() {
        // The scheme allowlist rejects this before opendal is ever
        // consulted, so gat's own `DisallowedScheme` fires, not opendal's
        // `UnsupportedScheme`.
        let err = rejected("ftp://host/path");
        assert!(matches!(err, RemoteError::DisallowedScheme), "{err}");
    }

    #[test]
    fn build_remote_rejects_dropped_provider_scheme() {
        // The allowlist rejects unsupported provider schemes such as
        // `gdrive`/`onedrive`/`dropbox`/`azdls`/`lakefs`/`aliyun-drive`
        // the same way
        // as any other unknown scheme, without depending on whether the
        // matching opendal Cargo feature happens to be compiled in.
        for scheme in [
            "gdrive",
            "onedrive",
            "dropbox",
            "azdls",
            "lakefs",
            "aliyun-drive",
        ] {
            let url = format!("{scheme}://default/prefix");
            let err = rejected(&url);
            assert!(
                matches!(err, RemoteError::DisallowedScheme),
                "{scheme}: {err}"
            );
        }
    }

    #[test]
    fn network_remotes_reject_the_file_only_option_in_any_spelling() {
        for file_only in [
            "s3://bucket?dir_sync=disabled",
            "s3://bucket?dir%5Fsync=disabled",
            // OpenDAL lowercases option names, so case variants reach it too.
            "s3://bucket?DIR_SYNC=disabled",
        ] {
            assert!(matches!(rejected(file_only), RemoteError::FileOnlyOption));
        }
        assert!(build_remote("s3://bucket/prefix?region=eu-west-1").is_ok());
    }

    /// A `#` in a name must not silently select the location before it.
    #[test]
    fn remotes_reject_a_fragment_without_repeating_it() {
        const SECRET: &str = "SYNTHETIC-FRAGMENT-SECRET";
        for prefix in [
            "s3://bucket/team",
            "file:///srv/gat",
            "file:///?root=/srv/gat",
        ] {
            let error = rejected(&format!("{prefix}#{SECRET}"));
            assert!(
                matches!(error, RemoteError::UnexpectedFragment),
                "{prefix}: {error}"
            );
            assert!(!full_chain_text(&error).contains(SECRET));
        }
        assert!(build_remote("s3://bucket/team%231?region=eu-west-1").is_ok());
    }

    /// A stable label for each remote-level cause, so the classification
    /// tables below read as data.
    fn cause(error: &RemoteError) -> &'static str {
        match error {
            RemoteError::UnsupportedScheme { .. } => "unsupported",
            RemoteError::MalformedUrl { .. } => "configuration",
            RemoteError::NotFound { .. } => "not-found",
            RemoteError::PermissionDenied {
                denial: RemoteAccessDenial::CredentialsUnavailable,
                ..
            } => "credentials",
            RemoteError::PermissionDenied {
                denial: RemoteAccessDenial::Refused,
                ..
            } => "refused",
            RemoteError::Unavailable {
                reason: RemoteUnavailability::RateLimited,
                ..
            } => "rate-limited",
            RemoteError::Unavailable {
                reason: RemoteUnavailability::Transient,
                ..
            } => "transient",
            RemoteError::OperationFailed { .. } => "failed",
            _ => "other",
        }
    }

    /// Every opendal kind, permanent and temporary, has a deliberate cause:
    /// only kinds without a remote-level meaning become transient when
    /// opendal marks them temporary. A persistent error (what `RetryLayer`
    /// returns once it gives up) is indistinguishable from a permanent one.
    #[test]
    fn classify_maps_every_opendal_kind_deliberately() {
        const SECRET: &str = "SYNTHETIC-BACKEND-SECRET";
        for (kind, permanent, temporary) in [
            (ErrorKind::Unexpected, "failed", "transient"),
            (ErrorKind::Unsupported, "unsupported", "unsupported"),
            (ErrorKind::ConfigInvalid, "configuration", "configuration"),
            (ErrorKind::NotFound, "not-found", "not-found"),
            (ErrorKind::PermissionDenied, "refused", "refused"),
            (ErrorKind::IsADirectory, "failed", "transient"),
            (ErrorKind::NotADirectory, "failed", "transient"),
            (ErrorKind::AlreadyExists, "failed", "transient"),
            (ErrorKind::RateLimited, "rate-limited", "rate-limited"),
            (ErrorKind::IsSameFile, "failed", "transient"),
            (ErrorKind::ConditionNotMatch, "failed", "transient"),
            (ErrorKind::RangeNotSatisfied, "failed", "transient"),
        ] {
            for (error, expected) in [
                (opendal::Error::new(kind, SECRET), permanent),
                (opendal::Error::new(kind, SECRET).set_temporary(), temporary),
                (
                    opendal::Error::new(kind, SECRET)
                        .set_temporary()
                        .set_persistent(),
                    permanent,
                ),
            ] {
                let error = classify_opendal_error(error);
                assert_eq!(cause(&error), expected, "{kind:?}");
                assert!(!error.to_string().contains(SECRET));
                assert!(!format!("{error:?}").contains(SECRET));
            }
        }
    }

    /// opendal reports a failed request signature as `Unexpected`; every
    /// signer kind in the cause chain is mapped deliberately, and its
    /// message never reaches the classification or the remote error's text.
    #[test]
    fn classify_maps_every_signing_kind_deliberately() {
        use reqsign_core::ErrorKind as SigningKind;
        const SECRET: &str = "SYNTHETIC-SIGNING-SECRET";
        for (kind, expected) in [
            (SigningKind::CredentialInvalid, "credentials"),
            (SigningKind::PermissionDenied, "refused"),
            (SigningKind::ConfigInvalid, "configuration"),
            (SigningKind::RateLimited, "rate-limited"),
            (SigningKind::RequestInvalid, "failed"),
            (SigningKind::Unexpected, "failed"),
        ] {
            let error = classify_opendal_error(
                opendal::Error::new(ErrorKind::Unexpected, SECRET)
                    .set_source(reqsign_core::Error::new(kind, SECRET)),
            );
            assert_eq!(cause(&error), expected, "{kind:?}");
            assert!(!error.to_string().contains(SECRET));
            assert!(!format!("{error:?}").contains(SECRET));
        }
    }

    /// A transport that counts, and fails, every request opendal sends.
    #[derive(Clone, Default)]
    struct NoNetwork {
        requests: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl opendal::HttpTransport for NoNetwork {
        fn fetch(
            &self,
            _: http::Request<opendal::Buffer>,
        ) -> impl Future<Output = opendal::Result<http::Response<opendal::HttpBody>>> + Send
        {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Err(opendal::Error::new(
                ErrorKind::Unexpected,
                "a request was sent despite missing credentials",
            )))
        }
    }

    /// Missing credentials surface through opendal's own S3 signing path,
    /// gat's layers, and the typed signer error, so this fails if opendal
    /// and gat-io ever resolve different `reqsign-core` copies and the
    /// downcast in `signing_error_kind` silently stops matching. Signing
    /// fails before any request: the transport sees nothing.
    #[tokio::test]
    async fn missing_credentials_from_opendal_signing_classify_as_unavailable_credentials() {
        let transport = NoNetwork::default();
        let operator = Operator::new(
            opendal::services::S3::default()
                .bucket("fixture")
                .region("fixture")
                .credential_provider(reqsign_core::ProvideCredentialChain::new()),
        )
        .unwrap()
        .with_context(
            opendal::OperationContext::new()
                .with_http_transport(opendal::HttpTransporter::new(transport.clone())),
        );
        let operator = with_gat_defaults(
            operator,
            &RemoteRequestBudget::new(NonZeroUsize::MIN, NonZeroUsize::MIN),
            gat_core::settings::NetworkOptions::default(),
        );

        let error = classify_opendal_error(operator.stat("object").await.unwrap_err());

        assert_eq!(cause(&error), "credentials", "{error:?}");
        assert_eq!(
            transport.requests.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn backend_error_exposes_opendal_only_through_its_source() {
        use std::error::Error as _;

        const SECRET: &str = "SYNTHETIC-BACKEND-SECRET";
        let backend = RemoteBackendError(opendal::Error::new(ErrorKind::ConfigInvalid, SECRET));

        assert_eq!(backend.to_string(), "remote backend operation failed");
        assert_eq!(format!("{backend:?}"), "RemoteBackendError");
        assert!(
            backend
                .source()
                .and_then(|source| source.downcast_ref::<opendal::Error>())
                .is_some()
        );
    }

    #[test]
    fn classified_error_retains_the_backend_source_without_rendering_it() {
        use std::error::Error as _;

        const SECRET: &str = "SYNTHETIC-BACKEND-SECRET";
        let remote = classify_opendal_error(opendal::Error::new(ErrorKind::ConfigInvalid, SECRET));
        let backend = remote
            .source()
            .and_then(|source| source.downcast_ref::<RemoteBackendError>())
            .expect("remote error must retain the redacted backend wrapper");

        assert!(
            backend
                .source()
                .and_then(|source| source.downcast_ref::<opendal::Error>())
                .is_some()
        );
        assert!(!remote.to_string().contains(SECRET));
        assert!(!format!("{remote:?}").contains(SECRET));
    }
}

#[cfg(test)]
mod readiness_tests;
