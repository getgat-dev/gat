//! `OpenDAL` operator construction for remote URLs.
//!
//! After template expansion, `Operator::from_uri` selects the backend by
//! scheme and parses its options. `OpenDAL` owns provider-specific settings
//! and credential lookup.
//!
//! `remotes.<name>.url` retains the configured `${VAR}` template. Callers
//! expand it before validation or use; read-only display does not resolve
//! environment variables. [`build_remote`] receives the expanded URL.

use crate::directory_sync::DirectorySync;
use futures::StreamExt;
use mea::semaphore::{OwnedSemaphorePermit, Semaphore};
use opendal::layers::{ConcurrentLimitLayer, RetryLayer, TimeoutLayer};
use opendal::{ErrorKind, Operator};
use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

mod file;
mod file_gc;
pub use file_gc::{FileDeleteBatch, FileDeleteOutcome, FileGc, FileObjectScan};
mod interpolate;
mod transfer;
mod tuning;
pub use transfer::{
    AsyncRemoteWriter, DOWNLOAD_BUFFER_BYTES, PreparedObjectRead, PreparedObjectWrite,
    PreparedRemoteRead, PreparedRemoteWrite, RemoteRead, TRANSFER_CHUNK_SIZE,
};

pub use file::{
    FileObjectWriter, FileReceiveError, FileUploadError, FileWriteError, FileWritePhase,
    PreparedFilePresence, PreparedFileRead, PreparedFileWrite,
};
pub use interpolate::InterpolateError;
pub(crate) use interpolate::interpolate_with;
#[cfg(test)]
pub(crate) use tuning::STREAM_BUFFER_SIZE;
pub(crate) use tuning::upload_buffer_bytes;
pub(crate) use tuning::with_stream_buffer;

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
/// limiting, a dropped connection, or a [`TimeoutLayer`] timeout) before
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

/// Wraps every remote [`Operator`] this module builds with the same resilience
/// layers and, for operation-scoped clients, a shared physical-request layer.
/// The resilience layers are applied in the one order opendal's own docs require
/// (see [`TimeoutLayer`]'s and [`RetryLayer`]'s "Cancellation Safety"/
/// "Stateful operation bodies" notes): [`TimeoutLayer`] first (innermost,
/// closest to the backend) so each individual retry attempt gets its own
/// fresh deadline, then [`RetryLayer`] (outermost) so only opendal's own
/// `is_temporary` errors -- never permission/not-found/malformed-config
/// failures -- are ever retried. Applying `TimeoutLayer` on the outside
/// instead would let a timeout abort an attempt mid-retry and corrupt the
/// retried body's internal state.
///
/// `RetryLayer` itself is only added for network schemes -- `file://`
/// local I/O errors are never the transient, retry-worthy kind this
/// policy targets, so it's left with only the timeout layer. Retries are
/// otherwise transparent: opendal's own default (`log::warn!`-based)
/// notification fires on each attempt, and once
/// [`REMOTE_RETRY_MAX_TIMES`] is exhausted the final `opendal::Error`
/// simply flows through gat's ordinary `classify_opendal_error`
/// mapping, unchanged -- there is no gat-side reclassification of "this
/// was a retried error" versus any other temporary failure.
///
/// The optional physical-request layer is applied outermost so its shared
/// HTTP semaphore is held through the response body lifetime, including
/// multipart/range requests created by `OpenDAL`.
///
/// Operators built here share the default `OpenDAL` reqwest transport and
/// its connection pool. Each operator still has its own provider configuration
/// and uses the invocation's operation and I/O timeouts.
fn with_gat_defaults(
    op: Operator,
    scheme: &str,
    request_budget: Option<&RemoteRequestBudget>,
    options: gat_core::settings::NetworkOptions,
) -> Operator {
    let op = op.layer(
        TimeoutLayer::new()
            .with_timeout(options.operation_timeout.duration())
            .with_io_timeout(options.io_timeout.duration()),
    );
    if scheme == "file" {
        return op;
    }
    let op = op.layer(
        RetryLayer::new()
            .with_jitter()
            .with_min_delay(REMOTE_RETRY_MIN_DELAY)
            .with_max_delay(REMOTE_RETRY_MAX_DELAY)
            .with_max_times(REMOTE_RETRY_MAX_TIMES),
    );
    if let Some(budget) = request_budget {
        op.layer(budget.layer.clone())
    } else {
        op
    }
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
    /// Multipart writes, required by network remotes.
    #[error("multipart writes")]
    MultipartWrite,
    /// Multipart writes with a non-empty range of positive chunk sizes.
    #[error("consistent multipart chunk bounds")]
    MultipartChunkBounds,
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

    /// A network remote URL carries `dir_sync`, which only file remotes
    /// implement; the backend would otherwise ignore it silently.
    #[error("remote option applies only to file remotes")]
    FileOnlyOption,

    /// The URL's scheme is not one of gat's explicitly supported remote
    /// schemes (`file`, `s3`, `azblob`, `gcs`, `oss`) -- checked *before*
    /// the URL ever reaches opendal, so enabling an opendal Cargo feature
    /// alone can never implicitly make a scheme a supported gat remote.
    /// Gat's own validation (not an opendal error), so there is no opendal
    /// source to retain.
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
    /// deliberately never does) to split them further.
    #[error("remote permission denied")]
    PermissionDenied {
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

    /// A backend operation failed for a reason not covered by a more
    /// specific variant above.
    #[error("remote operation failed")]
    OperationFailed {
        #[source]
        source: RemoteBackendError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum OpenRemoteError {
    #[error(transparent)]
    Interpolate(#[from] InterpolateError),
    #[error(transparent)]
    Remote(#[from] RemoteError),
}

/// Classifies an `opendal::Error` into a [`RemoteError`] using only its
/// structured [`opendal::ErrorKind`]/[`opendal::Error::is_temporary`] --
/// never its `Display`/`Debug` text -- so the classification itself can
/// never depend on (or leak) backend-specific message content.
pub(crate) fn classify_opendal_error(source: opendal::Error) -> RemoteError {
    let kind = source.kind();
    let temporary = source.is_temporary();
    let source = RemoteBackendError(source);
    match kind {
        ErrorKind::Unsupported => RemoteError::UnsupportedScheme { source },
        ErrorKind::ConfigInvalid => RemoteError::MalformedUrl { source },
        ErrorKind::NotFound => RemoteError::NotFound { source },
        ErrorKind::PermissionDenied => RemoteError::PermissionDenied { source },
        ErrorKind::RateLimited => RemoteError::Unavailable { source },
        _ if temporary => RemoteError::Unavailable { source },
        _ => RemoteError::OperationFailed { source },
    }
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

/// The exactly five remote schemes gat itself supports -- checked before
/// opendal's own scheme registry, so enabling an opendal Cargo feature
/// (`services-s3`, ...) never implicitly makes a scheme a supported gat
/// remote; removing/adding a supported provider is a change to this list
/// (and the matching `Cargo.toml` features), not just to opendal's build.
const SUPPORTED_SCHEMES: &[&str] = &["file", "s3", "azblob", "gcs", "oss"];

/// Extracts the scheme (the part before the first `:`) from a remote URL,
/// without fully parsing it -- used only for the allowlist check below, so
/// a URL that's too malformed to even have a scheme separator is left to
/// opendal's own parser to reject with a more specific [`RemoteError`].
fn scheme_of(url: &str) -> Option<&str> {
    url.split_once(':').map(|(scheme, _)| scheme)
}

/// Validate file remote URLs and separate gat's own remote options from the
/// URI handed to `OpenDAL`.
///
/// `dir_sync` is rejected on network remotes, whose backends would otherwise
/// ignore it silently; like `OpenDAL`, option names match case-insensitively
/// there. File remotes accept only `root` and `dir_sync`. A drive-letter path
/// (`file:///C:/...`) becomes a `root` query because `OpenDAL` prefixes the URL
/// path with `/`. Malformed URLs pass through for `OpenDAL` to reject.
fn operator_uri(url: &str) -> Result<(Cow<'_, str>, DirectorySync), RemoteError> {
    // `file://path` (two slashes) parses as host `path` with an empty root,
    // which opendal rejects with an opaque "root is not specified" — the
    // three-slash form (`file:///abs/path`) is what's actually needed, so
    // steer people there instead of making them decode opendal's message.
    // The suggestion is a static example rather than `file:///{rest}`,
    // since `rest` (taken from the untrusted input) could itself carry a
    // query string or other unsanitized text.
    if let Some(rest) = url.strip_prefix("file:")
        && !rest.starts_with("///")
    {
        return Err(RemoteError::InvalidFileRemote {
            reason: InvalidFileRemoteReason::MissingAbsolutePath,
        });
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok((url.into(), DirectorySync::Required));
    };
    if parsed.scheme() != "file" {
        if parsed
            .query_pairs()
            .any(|(key, _)| key.eq_ignore_ascii_case("dir_sync"))
        {
            return Err(RemoteError::FileOnlyOption);
        }
        return Ok((url.into(), DirectorySync::Required));
    }
    let mut directory_sync = None;
    let mut root = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "dir_sync" if directory_sync.is_some() => {
                return Err(RemoteError::InvalidFileRemote {
                    reason: InvalidFileRemoteReason::RepeatedDirectorySync,
                });
            }
            "dir_sync" => {
                directory_sync = Some(match value.as_ref() {
                    "required" => DirectorySync::Required,
                    "disabled" => DirectorySync::Disabled,
                    _ => {
                        return Err(RemoteError::InvalidFileRemote {
                            reason: InvalidFileRemoteReason::InvalidDirectorySync,
                        });
                    }
                });
            }
            // Like `OpenDAL`, give the last explicit root precedence over the path.
            "root" => root = Some(value),
            _ => {
                return Err(RemoteError::InvalidFileRemote {
                    reason: InvalidFileRemoteReason::UnsupportedOption,
                });
            }
        }
    }
    let directory_sync = directory_sync.unwrap_or(DirectorySync::Required);
    let drive_path = url.strip_prefix("file:///").is_some_and(
        |path| matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()),
    );
    let root: Cow<'_, str> = match root {
        Some(root) if !Path::new(root.as_ref()).is_absolute() => {
            return Err(RemoteError::InvalidFileRemote {
                reason: InvalidFileRemoteReason::RelativeRoot,
            });
        }
        Some(root) => root,
        None if drive_path => {
            // URL path decoding preserves literal '+' and excludes fragments.
            let path = parsed
                .to_file_path()
                .map_err(|()| RemoteError::InvalidFileRemote {
                    reason: InvalidFileRemoteReason::InvalidDrivePath,
                })?;
            path.to_string_lossy()
                .trim_start_matches('/')
                .replace('\\', "/")
                .into()
        }
        // Any remaining query holds only gat's own option.
        None => {
            let base = url.split_once('?').map_or(url, |(base, _)| base);
            return Ok((base.into(), directory_sync));
        }
    };
    const PREFIX: &str = "file:///?";
    let mut uri = String::from(PREFIX);
    url::form_urlencoded::Serializer::for_suffix(&mut uri, PREFIX.len()).append_pair("root", &root);
    Ok((uri.into(), directory_sync))
}

/// Resolve a remote URL into an opendal `Operator` via opendal's own scheme
/// registry (only services whose Cargo feature is enabled get registered),
/// so gat never has to know a given backend's config fields.
fn build_remote(url: &str) -> std::result::Result<Operator, RemoteError> {
    build_remote_with_request_budget(url, None, gat_core::settings::NetworkOptions::default())
        .map(|(op, _)| op)
}

fn build_remote_with_request_budget(
    url: &str,
    request_budget: Option<&RemoteRequestBudget>,
    options: gat_core::settings::NetworkOptions,
) -> std::result::Result<(Operator, DirectorySync), RemoteError> {
    // Gat's own allowlist, checked before the url ever reaches opendal:
    // an opendal Cargo feature being enabled (e.g. for a service another
    // opendal consumer needs) must never silently make that scheme a
    // supported gat remote.
    let scheme = scheme_of(url);
    if scheme.is_some_and(|scheme| !SUPPORTED_SCHEMES.contains(&scheme)) {
        return Err(RemoteError::DisallowedScheme);
    }
    let scheme = scheme.unwrap_or_default();
    let (operator_url, directory_sync) = operator_uri(url)?;
    Operator::from_uri(operator_url.as_ref())
        .map(|op| with_gat_defaults(op, scheme, request_budget, options))
        .map_err(classify_opendal_error)
        .and_then(|op| check_capability_contract(op, scheme))
        .map(|op| (op, directory_sync))
}

/// Gat's minimum remote capability contract, verified against the
/// effective (already layer-adjusted) capability of a just-built
/// `Operator` -- catching a backend/config combination that can't satisfy
/// what every gat remote operation needs at construction time, rather
/// than failing confusingly deep inside a later `push`/`fetch`/`sync`.
/// Every supported remote must be able to `stat`, `read`, `write`,
/// `list`, and `delete`; network remotes (anything but `file://`)
/// additionally must support multipart/multi writes (`write_can_multi`),
/// since gat's size-aware upload path (see `tuning`) relies on
/// it for large objects -- `file://` is exempt since local writes are
/// never chunked.
fn check_capability_contract(
    op: Operator,
    scheme: &str,
) -> std::result::Result<Operator, RemoteError> {
    let cap = op.info().capability();
    let required = [
        (cap.stat, RemoteCapability::Stat),
        (cap.read, RemoteCapability::Read),
        (cap.write, RemoteCapability::Write),
        (cap.list, RemoteCapability::List),
        (cap.delete, RemoteCapability::Delete),
        (
            scheme == "file" || cap.write_can_multi,
            RemoteCapability::MultipartWrite,
        ),
    ];
    match required.into_iter().find(|(supported, _)| !supported) {
        Some((_, capability)) => Err(RemoteError::UnsupportedCapability { capability }),
        None => Ok(op),
    }
}

/// Shared by client clones. File paths always use the root resolved by the
/// final, layered operator, including any query override.
struct RemoteBackend {
    operator: Operator,
    capability: opendal::Capability,
    file_root: Option<Arc<Path>>,
    directory_sync: DirectorySync,
}

impl RemoteBackend {
    fn new(operator: Operator, directory_sync: DirectorySync) -> Self {
        let info = operator.info();
        let file_root = (info.scheme() == "fs").then(|| Path::new(&info.root()).into());
        Self {
            operator,
            capability: info.capability(),
            file_root,
            directory_sync,
        }
    }
}

/// Cloneable remote capability. `OpenDAL` and backend-specific values never
/// cross this boundary.
#[derive(Clone)]
pub struct RemoteClient {
    io_timeout: std::time::Duration,
    backend: Arc<RemoteBackend>,
    #[cfg(any(test, feature = "test-support"))]
    runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for RemoteClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteClient").finish_non_exhaustive()
    }
}

impl RemoteClient {
    #[cfg(test)]
    fn with_test_layer(mut self, layer: impl FnOnce(Operator) -> Operator) -> Self {
        let backend =
            Arc::get_mut(&mut self.backend).expect("fixture has not shared its client yet");
        backend.operator = layer(backend.operator.clone());
        backend.capability = backend.operator.info().capability();
        self
    }

    pub fn validate(
        template: &str,
        resolver: &crate::TemplateResolver,
    ) -> Result<(), OpenRemoteError> {
        let url = resolver.expand(template)?;
        build_remote(&url)?;
        Ok(())
    }

    pub fn open(
        template: &str,
        resolver: &crate::TemplateResolver,
        options: gat_core::settings::NetworkOptions,
    ) -> Result<Self, OpenRemoteError> {
        Self::open_with_request_budget(template, None, resolver, options)
    }

    pub fn open_with_request_budget(
        template: &str,
        request_budget: Option<&RemoteRequestBudget>,
        resolver: &crate::TemplateResolver,
        options: gat_core::settings::NetworkOptions,
    ) -> Result<Self, OpenRemoteError> {
        let url = resolver.expand(template)?;
        let (operator, directory_sync) =
            build_remote_with_request_budget(&url, request_budget, options)?;
        #[cfg(any(test, feature = "test-support"))]
        let runtime = tokio::runtime::Handle::current();
        Ok(Self {
            io_timeout: options.io_timeout.duration(),
            backend: Arc::new(RemoteBackend::new(operator, directory_sync)),
            #[cfg(any(test, feature = "test-support"))]
            runtime,
        })
    }

    /// Whether this client needs network readiness before use.
    #[must_use]
    pub fn requires_readiness(&self) -> bool {
        self.backend.file_root.is_none()
    }

    /// A file remote's root must be a directory, or not exist yet because
    /// publication creates it. Checking it once when the remote opens keeps
    /// a misconfigured root from surfacing per object, where Unix reports
    /// "not a directory" beneath it and Windows reports every object missing.
    ///
    /// # Errors
    /// A root that is not a directory, or whose metadata cannot be read.
    pub fn check_file_root(&self) -> Result<(), RemoteError> {
        let Some(root) = &self.backend.file_root else {
            return Ok(());
        };
        let context = "file remote root check failed";
        match std::fs::metadata(root) {
            Ok(metadata) if metadata.is_dir() => Ok(()),
            Ok(_) => Err(classify_file_io_error(
                std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    "file remote root is not a directory",
                ),
                context,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(classify_file_io_error(error, context)),
        }
    }

    /// Runs `OpenDAL`'s root listing check within one total budget, including
    /// request admission and retries. Cancellation discards the entire lister.
    pub async fn check(&self, budget: std::time::Duration) -> Result<(), RemoteError> {
        match tokio::time::timeout(budget, self.backend.operator.check()).await {
            Ok(result) => result.map_err(classify_opendal_error),
            Err(_) => Err(RemoteError::ReadinessTimedOut { budget }),
        }
    }

    pub async fn contains_object(&self, oid: &gat_core::oid::Oid) -> Result<bool, RemoteError> {
        self.backend
            .operator
            .exists(&crate::cache::object_key_oid(oid))
            .await
            .map_err(classify_opendal_error)
    }

    pub async fn enumerate_objects(&self) -> Result<RemoteObjectLister, RemoteError> {
        let lister = self
            .backend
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
        Ok(RemoteObjectLister { lister })
    }

    /// Submit up to one native batch of already-validated object IDs.
    /// Returns zero at EOF. A batch is confirmed only after it closes
    /// successfully. On failure, some objects in the batch may be gone.
    pub async fn delete_batch(
        &self,
        oids: &mut impl Iterator<Item = gat_core::oid::Oid>,
    ) -> Result<usize, RemoteError> {
        let batch_size = self.backend.capability.delete_max_size.unwrap_or(1).max(1);
        let mut batch = oids.take(batch_size).peekable();
        if batch.peek().is_none() {
            return Ok(0);
        }
        let mut deleter = self
            .backend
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn write(&self, key: &str, bytes: Vec<u8>) -> Result<(), RemoteError> {
        self.runtime
            .block_on(self.backend.operator.write(key, bytes))
            .map(|_| ())
            .map_err(classify_opendal_error)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn exists(&self, key: &str) -> Result<bool, RemoteError> {
        self.runtime
            .block_on(self.backend.operator.exists(key))
            .map_err(classify_opendal_error)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteObject {
    oid: gat_core::oid::Oid,
}

impl RemoteObject {
    #[must_use]
    pub const fn oid(self) -> gat_core::oid::Oid {
        self.oid
    }
}

pub struct RemoteObjectLister {
    lister: opendal::Lister,
}

impl RemoteObjectLister {
    pub async fn next(&mut self) -> Option<Result<RemoteObject, RemoteError>> {
        loop {
            let entry = self.lister.next().await?;
            match entry {
                Ok(entry) => {
                    if let Some(oid) = crate::cache::parse_object_key(entry.path()) {
                        return Some(Ok(RemoteObject { oid }));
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

/// Build a three-slash `file://` URL for `path`, leaving Windows drive-letter
/// handling to `build_remote`.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn file_url(path: &Path) -> String {
    let path = path.display().to_string().replace('\\', "/");
    format!("file:///{}", path.strip_prefix('/').unwrap_or(&path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendal::layers::ConcurrentLimitSemaphore;

    // Unit tests here only exercise the `file` scheme (real, hermetic, no
    // ambient env/network dependency). S3/Azblob construction has
    // backend-specific env/endpoint requirements that only a real (or
    // emulated, e.g. MinIO/Azurite) endpoint can validate meaningfully —
    // cannot be validated by unit tests that mutate process environment and
    // guess at ambient credentials.

    #[test]
    fn build_remote_error_never_contains_query_secret() {
        // an invalid scheme still produces an opendal error; the message
        // must not repeat the raw url or any query value.
        let err = build_remote("ftp://host/path?token=super-secret-value")
            .unwrap_err()
            .to_string();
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
        let err = build_remote("ftp://host/path?token=super-secret-value").unwrap_err();
        let full = full_chain_text(&err);
        assert!(!full.contains("super-secret-value"));
    }

    #[test]
    fn build_remote_error_never_leaks_secret_from_malformed_url() {
        // A malformed URL (bad port breaks `url::Url::parse`) that still
        // carries a credential-shaped query value must not have that value
        // survive into the error, its `Display`, or its full source chain
        // merely because structured parsing failed.
        // hygiene-ok: intentionally malformed URL used only to exercise redaction on a parse failure; never dialed.
        let malformed = format!("https://host:notaport/path?token={}", "supersecretvalue");
        let err = build_remote(&malformed).unwrap_err();
        let full = full_chain_text(&err);
        assert!(!full.contains("supersecretvalue"));
    }

    #[test]
    fn build_remote_relative_file_hint_is_static_and_has_no_query_leak() {
        let err = build_remote("file://remote?token=hunter2").unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("hunter2"));
        assert!(matches!(
            err,
            RemoteError::InvalidFileRemote {
                reason: InvalidFileRemoteReason::MissingAbsolutePath
            }
        ));
    }

    #[test]
    fn build_remote_file_scheme() {
        let tmp = tempfile::tempdir().unwrap();
        let url = file_url(tmp.path());
        assert!(build_remote(&url).is_ok());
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
    fn build_remote_file_scheme_round_trips_through_the_resilience_layers() {
        // The resilience layers wrapping every `build_remote` operator
        // must be invisible to a healthy backend.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        opendal::init_default_registry();
        let tmp = tempfile::tempdir().unwrap();
        let url = file_url(tmp.path());
        let op = build_remote(&url).unwrap();
        rt.block_on(async {
            op.write("resilience-roundtrip.txt", b"ok".to_vec())
                .await
                .unwrap();
            assert_eq!(
                op.read("resilience-roundtrip.txt").await.unwrap().to_vec(),
                b"ok"
            );
            assert!(op.stat("resilience-roundtrip.txt").await.is_ok());
        });
    }

    #[test]
    fn build_remote_rejects_missing_scheme() {
        assert!(build_remote("just-a-path").is_err());
    }

    #[test]
    fn build_remote_rejects_relative_file_path_with_typed_reason() {
        // `file://remote` (two slashes) parses `remote` as a host with an
        // empty root -- opendal's own error ("root is not specified") gives
        // no clue that three slashes are needed, so gat reports a typed
        // reason the presentation layer can explain.
        let err = build_remote("file://remote").unwrap_err();
        assert!(matches!(
            err,
            RemoteError::InvalidFileRemote {
                reason: InvalidFileRemoteReason::MissingAbsolutePath
            }
        ));
    }

    #[test]
    fn capability_contract_rejects_missing_required_capability() {
        let dir = tempfile::tempdir().unwrap();
        let base =
            Operator::new(opendal::services::Fs::default().root(dir.path().to_str().unwrap()))
                .unwrap();
        let op = base.layer(opendal::layers::CapabilityOverrideLayer::new(|mut cap| {
            cap.stat = false;
            cap
        }));
        assert!(matches!(
            check_capability_contract(op, "file"),
            Err(RemoteError::UnsupportedCapability {
                capability: RemoteCapability::Stat
            })
        ));
    }

    #[test]
    fn capability_contract_exempts_file_scheme_from_write_can_multi() {
        let dir = tempfile::tempdir().unwrap();
        let base =
            Operator::new(opendal::services::Fs::default().root(dir.path().to_str().unwrap()))
                .unwrap();
        let op = base.layer(opendal::layers::CapabilityOverrideLayer::new(|mut cap| {
            cap.write_can_multi = false;
            cap
        }));
        assert!(
            check_capability_contract(op, "file").is_ok(),
            "file:// must not require write_can_multi"
        );
    }

    #[test]
    fn capability_contract_requires_write_can_multi_for_network_schemes() {
        let dir = tempfile::tempdir().unwrap();
        let base =
            Operator::new(opendal::services::Fs::default().root(dir.path().to_str().unwrap()))
                .unwrap();
        let op = base.layer(opendal::layers::CapabilityOverrideLayer::new(|mut cap| {
            cap.write_can_multi = false;
            cap
        }));
        assert!(matches!(
            check_capability_contract(op, "s3"),
            Err(RemoteError::UnsupportedCapability {
                capability: RemoteCapability::MultipartWrite
            })
        ));
    }

    #[test]
    fn build_remote_rejects_unsupported_scheme() {
        // The scheme allowlist rejects this before opendal is ever
        // consulted, so gat's own `DisallowedScheme` fires, not opendal's
        // `UnsupportedScheme`.
        let err = build_remote("ftp://host/path").unwrap_err();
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
            let err = build_remote(&url).unwrap_err();
            assert!(
                matches!(err, RemoteError::DisallowedScheme),
                "{scheme}: {err}"
            );
        }
    }

    #[test]
    fn build_remote_accepts_windows_drive_letter_file_url() {
        // This is pure string handling on every host; real filesystem
        // operator construction is covered by the TempDir-backed tests above.
        // hygiene-ok: pure Windows file-URL rewrite input; never opened or written.
        let url = "file:///C:/Users/example/cache";
        assert_eq!(
            operator_uri(url).unwrap().0.as_ref(),
            "file:///?root=C%3A%2FUsers%2Fexample%2Fcache"
        );
    }

    #[test]
    fn drive_remote_preserves_percent_encoded_names_and_ignores_fragment() {
        // hygiene-ok: parser-only fixture; no Windows path is opened.
        let (uri, mode) =
            operator_uri("file:///C:/models/a%20b+c%23d?dir_sync=disabled#fragment").unwrap();
        assert_eq!(mode, DirectorySync::Disabled);
        let parsed = url::Url::parse(&uri).unwrap();
        assert_eq!(parsed.query_pairs().next().unwrap().1, "C:/models/a b+c#d");
    }

    #[test]
    fn operator_uri_strips_gat_options_and_rejects_them_on_network_remotes() {
        // hygiene-ok: parser-only fixtures; no path is opened and no URL is dialed.
        let network = "s3://bucket/prefix?region=eu-west-1";
        let (uri, mode) = operator_uri(network).unwrap();
        assert_eq!(uri, network);
        assert_eq!(mode, DirectorySync::Required);
        for file_only in [
            "s3://bucket?dir_sync=disabled",
            "s3://bucket?dir%5Fsync=disabled",
            // OpenDAL lowercases option names, so case variants reach it too.
            "s3://bucket?DIR_SYNC=disabled",
        ] {
            assert!(matches!(
                operator_uri(file_only),
                Err(RemoteError::FileOnlyOption)
            ));
        }
        for (invalid, expected) in [
            (
                "file:///srv/gat?dir_sync=disabled&dir_sync=disabled",
                InvalidFileRemoteReason::RepeatedDirectorySync,
            ),
            (
                "file:///srv/gat?dir_sync=maybe",
                InvalidFileRemoteReason::InvalidDirectorySync,
            ),
            (
                "file:///srv/gat?dir_sync=best-effort",
                InvalidFileRemoteReason::InvalidDirectorySync,
            ),
            (
                "file:///srv/gat?dir_sync=Disabled",
                InvalidFileRemoteReason::InvalidDirectorySync,
            ),
            (
                "file:///srv/gat?token=x",
                InvalidFileRemoteReason::UnsupportedOption,
            ),
        ] {
            assert!(matches!(
                operator_uri(invalid),
                Err(RemoteError::InvalidFileRemote { reason }) if reason == expected
            ));
        }
        for (url, expected) in [
            ("file:///srv/gat", DirectorySync::Required),
            ("file:///srv/gat?dir_sync=required", DirectorySync::Required),
            ("file:///srv/gat?dir_sync=disabled", DirectorySync::Disabled),
        ] {
            let (uri, mode) = operator_uri(url).unwrap();
            assert_eq!(uri, "file:///srv/gat");
            assert_eq!(mode, expected);
        }
    }

    #[test]
    fn explicit_file_root_replaces_the_url_path() {
        // hygiene-ok: parser-only fixture; no path is opened.
        let root = if cfg!(windows) {
            "C:/srv/gat"
        } else {
            "/srv/gat"
        };
        let mut url = url::Url::parse("file:///ignored").unwrap();
        url.query_pairs_mut()
            .append_pair("root", "/first")
            .append_pair("root", root)
            .append_pair("dir_sync", "disabled");
        let (uri, mode) = operator_uri(url.as_str()).unwrap();
        let parsed = url::Url::parse(&uri).unwrap();
        assert_eq!(parsed.path(), "/");
        assert_eq!(
            parsed.query_pairs().collect::<Vec<_>>(),
            [("root".into(), root.into())]
        );
        assert_eq!(mode, DirectorySync::Disabled);
    }

    #[test]
    fn relative_file_root_is_rejected_before_backend_construction() {
        assert!(matches!(
            operator_uri("file:///?root=relative&dir_sync=disabled"),
            Err(RemoteError::InvalidFileRemote {
                reason: InvalidFileRemoteReason::RelativeRoot
            })
        ));
    }

    // `classify_opendal_error` tests: exercise every major `ErrorKind`
    // mapping deterministically by constructing synthetic `opendal::Error`
    // values directly (no real backend/network dependency needed).

    #[test]
    fn classify_maps_unsupported_to_unsupported_scheme() {
        let err = opendal::Error::new(ErrorKind::Unsupported, "boom");
        assert!(matches!(
            classify_opendal_error(err),
            RemoteError::UnsupportedScheme { .. }
        ));
    }

    #[test]
    fn classify_maps_config_invalid_to_malformed_url() {
        let err = opendal::Error::new(ErrorKind::ConfigInvalid, "boom");
        assert!(matches!(
            classify_opendal_error(err),
            RemoteError::MalformedUrl { .. }
        ));
    }

    #[test]
    fn classify_maps_not_found_to_not_found() {
        let err = opendal::Error::new(ErrorKind::NotFound, "boom");
        assert!(matches!(
            classify_opendal_error(err),
            RemoteError::NotFound { .. }
        ));
    }

    #[test]
    fn classify_maps_permission_denied_to_permission_denied() {
        let err = opendal::Error::new(ErrorKind::PermissionDenied, "boom");
        assert!(matches!(
            classify_opendal_error(err),
            RemoteError::PermissionDenied { .. }
        ));
    }

    #[test]
    fn classify_maps_rate_limited_to_unavailable() {
        let err = opendal::Error::new(ErrorKind::RateLimited, "boom");
        assert!(matches!(
            classify_opendal_error(err),
            RemoteError::Unavailable { .. }
        ));
    }

    #[test]
    fn classify_maps_an_unclassified_kind_to_operation_failed() {
        let err = opendal::Error::new(ErrorKind::AlreadyExists, "boom");
        assert!(matches!(
            classify_opendal_error(err),
            RemoteError::OperationFailed { .. }
        ));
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

#[cfg(test)]
impl RemoteClient {
    fn open_for_test(template: &str) -> Result<Self, OpenRemoteError> {
        Self::open(
            template,
            &crate::InvocationInputs::from_pairs([] as [(&str, &str); 0])
                .unwrap()
                .templates(),
            gat_core::settings::NetworkOptions::default(),
        )
    }
}
