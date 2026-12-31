//! Admission and deadlines of physical requests, and the mark of those that
//! failed in transit.
//!
//! `OpenDAL`'s own `TimeoutLayer` wraps whole service calls, so time spent
//! waiting for shared request capacity, or for sibling parts of a multipart
//! upload, would count as backend I/O. These limits wrap the transport
//! instead: a deadline starts once its request is admitted.
//!
//! The transport takes a request body whole, so its progress is invisible
//! here. Uploads share the uplink, so a fixed deadline would abandon and
//! repeat every one of them on a slow link; a body extends its own deadline
//! instead.

use futures::StreamExt;
use opendal::raw::{Layer, Operation, Servicer};
use opendal::{Buffer, HttpBody, HttpTransport, HttpTransporter, OperationContext};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Bounds the physical requests that every network remote opened with a clone
/// of it has in flight at once, including the parts and ranges `OpenDAL` sends
/// for one object.
#[derive(Clone, Debug)]
pub struct RemoteRequestBudget(pub(super) Arc<Semaphore>);

impl RemoteRequestBudget {
    #[must_use]
    pub fn new(limit: NonZeroUsize) -> Self {
        Self(Arc::new(Semaphore::new(limit.get())))
    }
}

/// The rate at which one request body must at least be sent on average.
const MIN_UPLOAD_BYTES_PER_SECOND: u64 = 16 * 1024;

/// The time a request body adds to its request's deadline.
const fn upload_allowance(body_bytes: usize) -> Duration {
    Duration::from_secs((body_bytes as u64).div_ceil(MIN_UPLOAD_BYTES_PER_SECOND))
}

/// Admits every request to the shared budget, which it occupies until its
/// response body ends or is dropped, and bounds its time from admission on.
/// Must be inside the retry layer, so that each attempt is admitted anew.
#[derive(Clone, Debug)]
pub(super) struct RequestLimits {
    pub budget: RemoteRequestBudget,
    /// Bounds a metadata lookup until its response arrives.
    pub operation: Duration,
    /// Bounds any other request until its response arrives, extended by the
    /// [`upload_allowance`] of its body, and each read of a response body.
    pub io: Duration,
}

impl Layer for RequestLimits {
    fn apply_context(&self, _: Servicer, inner: OperationContext) -> OperationContext {
        let transport = HttpTransporter::new(LimitedTransport {
            inner: inner.http_transport().clone(),
            limits: self.clone(),
        });
        inner.with_http_transport(transport)
    }
}

struct LimitedTransport {
    inner: HttpTransporter,
    limits: RequestLimits,
}

impl HttpTransport for LimitedTransport {
    async fn fetch(
        &self,
        request: http::Request<Buffer>,
    ) -> opendal::Result<http::Response<HttpBody>> {
        let permit = Arc::clone(&self.limits.budget.0)
            .acquire_owned()
            .await
            .expect("the request budget stays open");
        let deadline = match request.extensions().get::<Operation>() {
            Some(Operation::Stat) => self.limits.operation,
            _ => self.limits.io + upload_allowance(request.body().len()),
        };
        let response = tokio::time::timeout(deadline, self.inner.fetch(request))
            .await
            .unwrap_or_else(|_| Err(timed_out()))
            .map_err(mark_transient)?;
        let io = self.limits.io;
        Ok(response.map(|body| {
            body.map_inner(|stream| {
                // The state is dropped as soon as the body ends or fails, which
                // closes the connection before it releases the permit.
                Box::new(Box::pin(futures::stream::unfold(
                    Some((stream, permit)),
                    move |body| async move {
                        let mut body = body?;
                        let chunk = tokio::time::timeout(io, body.0.next())
                            .await
                            .unwrap_or_else(|_| Some(Err(timed_out())))?;
                        match chunk {
                            Ok(chunk) => Some((Ok(chunk), Some(body))),
                            Err(error) => Some((Err(mark_transient(error)), None)),
                        }
                    },
                )))
            })
        }))
    }
}

/// The cause of every error for a request that got no complete response:
/// refused, dropped, unresolvable, or past its deadline. The retry layer
/// reports an exhausted temporary error as persistent, so only this cause
/// still tells an unreachable remote from one that rejected the request.
#[derive(Debug, thiserror::Error)]
#[error("request failed in transit")]
pub(super) struct TransitFailure(#[source] opendal::Error);

/// Permanent transport errors, such as an invalid request, stay unmarked.
fn mark_transient(error: opendal::Error) -> opendal::Error {
    if !error.is_temporary() {
        return error;
    }
    opendal::Error::new(error.kind(), "request failed in transit")
        .set_source(TransitFailure(error))
        .set_temporary()
}

/// Temporary, so the retry layer repeats the request.
fn timed_out() -> opendal::Error {
    opendal::Error::new(opendal::ErrorKind::Unexpected, "request deadline reached").set_temporary()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers every request after a fixed delay.
    struct Delayed(Duration);

    impl HttpTransport for Delayed {
        async fn fetch(
            &self,
            _: http::Request<Buffer>,
        ) -> opendal::Result<http::Response<HttpBody>> {
            // sleep-ok: a slow link, on the paused clock
            tokio::time::sleep(self.0).await;
            Ok(http::Response::new(HttpBody::new(
                futures::stream::empty(),
                Some(0),
            )))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_body_extends_its_deadline_by_the_minimum_upload_rate() {
        const MIB: usize = 1024 * 1024;
        let io = Duration::from_secs(60);
        for (body, response, completes) in [
            (0, 59, true),
            (0, 61, false),
            (MIB, 60 + 63, true),
            (MIB, 60 + 65, false),
        ] {
            let transport = LimitedTransport {
                inner: HttpTransporter::new(Delayed(Duration::from_secs(response))),
                limits: RequestLimits {
                    budget: RemoteRequestBudget::new(NonZeroUsize::MIN),
                    operation: io,
                    io,
                },
            };
            let request = http::Request::new(Buffer::from(vec![0; body]));
            let result = transport.fetch(request).await;
            assert_eq!(result.is_ok(), completes, "{body} bytes in {response} s");
        }
    }
}
