use super::*;
use opendal::layers::ConcurrentLimitSemaphore as _;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone)]
struct Responses {
    calls: Arc<AtomicUsize>,
    mode: Mode,
}

#[derive(Clone, Copy)]
enum Mode {
    Pending,
    PendingBody,
    SlowAfterReady,
    Denied,
    Empty,
    Retry,
}

impl opendal::HttpTransport for Responses {
    async fn fetch(
        &self,
        request: http::Request<opendal::Buffer>,
    ) -> opendal::Result<http::Response<opendal::HttpBody>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            assert!(request.uri().query().unwrap().contains("max-keys=1"));
        }
        if matches!(self.mode, Mode::SlowAfterReady) && call > 0 {
            // sleep-ok: a listing slower than the readiness deadline, on the paused clock
            tokio::time::sleep(Duration::from_secs(11)).await;
        }
        match self.mode {
            Mode::Pending => std::future::pending().await,
            Mode::Denied => Err(opendal::Error::new(
                ErrorKind::PermissionDenied,
                "SYNTHETIC-SECRET",
            )),
            Mode::Retry => {
                Err(opendal::Error::new(ErrorKind::Unexpected, "SYNTHETIC-SECRET").set_temporary())
            }
            Mode::PendingBody => Ok(http::Response::new(opendal::HttpBody::new(
                futures::stream::pending(),
                None,
            ))),
            Mode::Empty | Mode::SlowAfterReady => Ok(http::Response::new(opendal::HttpBody::new(
                futures::stream::iter([Ok(opendal::Buffer::from(
                    "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                ))]),
                None,
            ))),
        }
    }
}

fn client(mode: Mode) -> (RemoteClient, Arc<AtomicUsize>, RemoteRequestBudget) {
    let calls = Arc::new(AtomicUsize::new(0));
    let budget =
        RemoteRequestBudget::new(NonZeroUsize::new(1).unwrap(), NonZeroUsize::new(1).unwrap());
    let operator = Operator::new(
        opendal::services::S3::default()
            .bucket("fixture")
            .region("fixture")
            .skip_signature(),
    )
    .unwrap()
    .with_context(opendal::OperationContext::new().with_http_transport(
        opendal::HttpTransporter::new(Responses {
            calls: calls.clone(),
            mode,
        }),
    ));
    let network = NetworkRemote::new(
        operator,
        RemoteScheme::S3,
        &budget,
        gat_core::settings::NetworkOptions::default(),
    )
    .unwrap();
    (RemoteClient::from_network(network), calls, budget)
}

#[tokio::test(start_paused = true)]
async fn readiness_deadline_cancels_request_and_releases_permits() {
    let (client, calls, requests) = client(Mode::Pending);
    let budget = Duration::from_secs(2);
    let started = tokio::time::Instant::now();
    assert!(
        matches!(client.check(budget).await, Err(RemoteError::ReadinessTimedOut { budget: actual }) if actual == budget)
    );
    assert_eq!(started.elapsed(), budget);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(requests.http_semaphore.semaphore.available_permits(), 1);
    // A second check reaches the transport only if the operation permit was released too.
    assert!(matches!(
        client.check(budget).await,
        Err(RemoteError::ReadinessTimedOut { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn readiness_deadline_includes_request_admission() {
    let (client, calls, requests) = client(Mode::Empty);
    let _permit = requests.http_semaphore.semaphore.acquire(1).await;
    assert!(matches!(
        client.check(Duration::from_secs(2)).await,
        Err(RemoteError::ReadinessTimedOut { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn readiness_permission_denied_is_immediate_and_opaque() {
    let (client, calls, _) = client(Mode::Denied);
    let started = tokio::time::Instant::now();
    let error = client.check(Duration::from_secs(10)).await.unwrap_err();
    assert!(matches!(error, RemoteError::PermissionDenied { .. }));
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!format!("{error:?}").contains("SYNTHETIC-SECRET"));
}

#[tokio::test(start_paused = true)]
async fn readiness_accepts_empty_listing_on_the_transfer_operator() {
    let (client, calls, _) = client(Mode::Empty);
    let operator = client.backend.clone();
    client.check(Duration::from_secs(10)).await.unwrap();
    assert!(Arc::ptr_eq(&operator, &client.backend));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn retries_do_not_restart_readiness_deadline() {
    let (client, calls, _) = client(Mode::Retry);
    let budget = Duration::from_millis(1);
    let started = tokio::time::Instant::now();
    assert!(matches!(
        client.check(budget).await,
        Err(RemoteError::ReadinessTimedOut { .. })
    ));
    assert_eq!(started.elapsed(), budget);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// An unreachable remote stays distinguishable from one that rejects requests
/// after the last retry.
#[tokio::test(start_paused = true)]
async fn an_unreachable_remote_is_unavailable_once_retries_are_exhausted() {
    let (client, calls, _) = client(Mode::Retry);
    let error = client.check(Duration::from_secs(60)).await.unwrap_err();
    assert!(matches!(
        error,
        RemoteError::Unavailable {
            reason: RemoteUnavailability::Transient,
            ..
        }
    ));
    assert!(!format!("{error:?} {error}").contains("SYNTHETIC-SECRET"));
    assert_eq!(calls.load(Ordering::SeqCst), 1 + REMOTE_RETRY_MAX_TIMES);
}

#[tokio::test(start_paused = true)]
async fn cancelling_internal_lister_releases_http_body_permit() {
    let (client, calls, requests) = client(Mode::PendingBody);
    assert!(matches!(
        client.check(Duration::from_secs(2)).await,
        Err(RemoteError::ReadinessTimedOut { .. })
    ));
    assert_eq!(requests.http_semaphore.semaphore.available_permits(), 1);
    assert!(matches!(
        client.check(Duration::from_secs(2)).await,
        Err(RemoteError::ReadinessTimedOut { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn readiness_budget_does_not_apply_to_subsequent_io() {
    let (client, calls, _) = client(Mode::SlowAfterReady);
    client.check(Duration::from_secs(10)).await.unwrap();
    let started = tokio::time::Instant::now();
    let mut objects = client.enumerate_objects().await.unwrap();
    assert!(objects.next().await.is_none());
    assert_eq!(started.elapsed(), Duration::from_secs(11));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// Waiting for shared request capacity is not I/O: only a request that has
/// started may exceed its deadline.
#[tokio::test(start_paused = true)]
async fn queued_requests_do_not_spend_their_io_deadline() {
    let (client, calls, budget) = client(Mode::Empty);
    let options = gat_core::settings::NetworkOptions::default();
    let permit = budget.http_semaphore.acquire().await;
    let queued = client.check(100 * options.io_timeout.duration());
    tokio::pin!(queued);
    assert!(
        tokio::time::timeout(10 * options.io_timeout.duration(), &mut queued)
            .await
            .is_err()
    );
    drop(permit);
    queued.await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// A request that hangs before or during its response is abandoned at its own
/// deadline and repeated a bounded number of times. The remote then counts as
/// unreachable.
#[tokio::test(start_paused = true)]
async fn started_requests_time_out_and_retry_with_a_fresh_deadline() {
    let io_timeout = gat_core::settings::NetworkOptions::default()
        .io_timeout
        .duration();
    let attempts = 1 + REMOTE_RETRY_MAX_TIMES;
    for mode in [Mode::Pending, Mode::PendingBody] {
        let (client, calls, budget) = client(mode);
        let started = tokio::time::Instant::now();
        let error = client.check(100 * io_timeout).await.unwrap_err();
        assert!(matches!(
            error,
            RemoteError::Unavailable {
                reason: RemoteUnavailability::Transient,
                ..
            }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), attempts);
        assert!(started.elapsed() >= io_timeout * u32::try_from(attempts).unwrap());
        assert_eq!(budget.http_semaphore.semaphore.available_permits(), 1);
    }
}
