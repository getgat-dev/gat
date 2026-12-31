//! Deadlines for physical requests.
//!
//! `OpenDAL`'s own `TimeoutLayer` wraps whole service calls, so time spent
//! waiting for shared request capacity, or for sibling parts of a multipart
//! upload, would count as backend I/O. These deadlines wrap the transport
//! instead: they start once a request is admitted.

use futures::StreamExt;
use opendal::raw::{Layer, Operation, Servicer};
use opendal::{Buffer, HttpBody, HttpTransport, HttpTransporter, OperationContext};
use std::time::Duration;

/// Must be the innermost layer, so that layers limiting request concurrency
/// admit a request before its deadline starts and retries get a fresh one.
#[derive(Clone, Copy, Debug)]
pub(super) struct RequestDeadlines {
    /// Bounds a metadata lookup until its response arrives.
    pub operation: Duration,
    /// Bounds any other request until its response arrives, and each read of
    /// a response body.
    pub io: Duration,
}

impl Layer for RequestDeadlines {
    fn apply_context(&self, _: Servicer, inner: OperationContext) -> OperationContext {
        let transport = HttpTransporter::new(DeadlineTransport {
            inner: inner.http_transport().clone(),
            deadlines: *self,
        });
        inner.with_http_transport(transport)
    }
}

struct DeadlineTransport {
    inner: HttpTransporter,
    deadlines: RequestDeadlines,
}

impl HttpTransport for DeadlineTransport {
    async fn fetch(
        &self,
        request: http::Request<Buffer>,
    ) -> opendal::Result<http::Response<HttpBody>> {
        let deadline = match request.extensions().get::<Operation>() {
            Some(Operation::Stat) => self.deadlines.operation,
            _ => self.deadlines.io,
        };
        let response = tokio::time::timeout(deadline, self.inner.fetch(request))
            .await
            .map_err(|_| timed_out())??;
        let io = self.deadlines.io;
        Ok(response.map(|body| {
            body.map_inner(|stream| {
                // A timed-out body ends the stream: its connection is unusable.
                Box::new(Box::pin(futures::stream::unfold(
                    Some(stream),
                    move |stream| async move {
                        let mut stream = stream?;
                        match tokio::time::timeout(io, stream.next()).await {
                            Ok(chunk) => Some((chunk?, Some(stream))),
                            Err(_) => Some((Err(timed_out()), None)),
                        }
                    },
                )))
            })
        }))
    }
}

/// Temporary, so the retry layer repeats the request.
fn timed_out() -> opendal::Error {
    opendal::Error::new(opendal::ErrorKind::Unexpected, "request deadline reached").set_temporary()
}
