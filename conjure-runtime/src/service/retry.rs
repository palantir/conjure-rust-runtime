// Copyright 2020 Palantir Technologies, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
use crate::errors::{RemoteError, RemoteErrorKind, ThrottledError, UnavailableError};
use crate::rt::time;
use crate::service::map_error::RawClientError;
use crate::service::raw::{RawRequestBody, RequestBodyError};
use crate::service::{Layer, Service};
use crate::util::spans::{self, HttpSpanFuture};
use crate::{builder, BodyWriter, Builder, Idempotency};
use conjure_error::{Error, ErrorKind};
use conjure_http::client::Endpoint;
#[cfg(not(target_arch = "wasm32"))]
use conjure_http::client::{AsyncRequestBody, AsyncWriteBody, BoxAsyncWriteBody};
#[cfg(target_arch = "wasm32")]
use conjure_http::client::{
    BoxLocalAsyncWriteBody as BoxAsyncWriteBody, LocalAsyncRequestBody as AsyncRequestBody,
    LocalAsyncWriteBody as AsyncWriteBody,
};
use futures::future;
use http::request::Parts;
use http::{Request, Response, StatusCode};
use rand::RngExt;
use std::borrow::Borrow;
use std::error;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use witchcraft_log::info;

/// A layer which retries failed requests in certain cases.
///
/// Requests that fail with a retryable cause of `ThrottledError` or `UnavailableError` will be retried. Requests failing with
/// a cause of `RawClientError` or `RemoteError` and a status code of `INTERNAL_SERVER_ERROR` will be retried if the
/// request is considered idempotent. This is configured by the `Idempotency` enum.
///
/// The layer retries up to a specified maximum number of times, applying exponential backoff with full jitter in
/// between each attempt. A RetryOther response requests an immediate retry for any method.
///
/// Due to https://github.com/rust-lang/rust/issues/71462, this layer also converts the Conjure `Body` into an
/// `http_body::Body`, but this should be factored out to a separate layer when the compiler bug has been fixed.
pub struct RetryLayer {
    idempotency: Idempotency,
    max_num_retries: u32,
    backoff_slot_size: Duration,
}

impl RetryLayer {
    pub fn new(builder: &Builder<builder::Complete>) -> RetryLayer {
        RetryLayer {
            idempotency: builder.get_idempotency(),
            max_num_retries: builder.get_max_num_retries(),
            backoff_slot_size: builder.get_backoff_slot_size(),
        }
    }
}

impl<S> Layer<S> for RetryLayer {
    type Service = RetryService<S>;

    fn layer(self, inner: S) -> Self::Service {
        RetryService {
            inner,
            idempotency: self.idempotency,
            max_num_retries: self.max_num_retries,
            backoff_slot_size: self.backoff_slot_size,
        }
    }
}

pub struct RetryService<S> {
    inner: S,
    idempotency: Idempotency,
    max_num_retries: u32,
    backoff_slot_size: Duration,
}

impl<'a, S, B> Service<Request<AsyncRequestBody<'a, BodyWriter>>> for RetryService<S>
where
    S: Service<Request<RawRequestBody>, Response = Response<B>, Error = Error> + 'a,
    B: 'static,
{
    type Response = S::Response;
    type Error = S::Error;

    fn call(
        &self,
        req: Request<AsyncRequestBody<'a, BodyWriter>>,
    ) -> impl Future<Output = Result<Self::Response, Self::Error>> {
        let idempotent = match self.idempotency {
            Idempotency::Always => true,
            Idempotency::ByMethod => req.method().is_idempotent(),
            Idempotency::Never => false,
        };

        let state = State {
            service: self,
            idempotent,
            attempt: 0,
        };

        state.call(req)
    }
}

struct State<'a, S> {
    service: &'a RetryService<S>,
    idempotent: bool,
    attempt: u32,
}

impl<S, B> State<'_, S>
where
    S: Service<Request<RawRequestBody>, Response = Response<B>, Error = Error>,
{
    async fn call(
        mut self,
        req: Request<AsyncRequestBody<'_, BodyWriter>>,
    ) -> Result<S::Response, Error> {
        let (parts, mut body) = req.into_parts();

        loop {
            let mut tracked = None;
            let body: AsyncRequestBody<'_, BodyWriter> = match &mut body {
                AsyncRequestBody::Empty => AsyncRequestBody::Empty,
                AsyncRequestBody::Fixed(bytes) => AsyncRequestBody::Fixed(bytes.clone()),
                AsyncRequestBody::Streaming(writer) => {
                    let body =
                        BoxAsyncWriteBody::new(tracked.insert(ResetTracker::new(writer)).writer());
                    AsyncRequestBody::Streaming(body)
                }
            };

            let attempt_req = self.clone_request(&parts, body);
            let (error, retry_after) = match self.send_attempt(attempt_req).await? {
                AttemptOutcome::Ok(response) => return Ok(response),
                AttemptOutcome::Retry { error, retry_after } => (error, retry_after),
            };

            self.prepare_for_retry(tracked.as_mut(), error, retry_after)
                .await?;
        }
    }

    // Request.extensions isn't clone, so we need to handle this manually
    fn clone_request<'a>(
        &self,
        parts: &Parts,
        body: AsyncRequestBody<'a, BodyWriter>,
    ) -> Request<AsyncRequestBody<'a, BodyWriter>> {
        let mut new_req = Request::new(());

        *new_req.method_mut() = parts.method.clone();
        *new_req.uri_mut() = parts.uri.clone();
        *new_req.headers_mut() = parts.headers.clone();

        if let Some(endpoint) = parts.extensions.get::<Endpoint>() {
            new_req.extensions_mut().insert(endpoint.clone());
        }

        let parts = new_req.into_parts().0;
        Request::from_parts(parts, body)
    }

    async fn send_attempt(
        &mut self,
        req: Request<AsyncRequestBody<'_, BodyWriter>>,
    ) -> Result<AttemptOutcome<S::Response>, Error> {
        let mut span = zipkin::next_span()
            .with_name("conjure-runtime: attempt")
            .with_tag("failures", &self.attempt.to_string())
            .detach();
        spans::add_request_tags(&mut span, &req);

        match HttpSpanFuture::new(self.send_raw(req), span).await {
            Ok(response) => Ok(AttemptOutcome::Ok(response)),
            Err(AttemptError::Body(error)) => Err(error),
            Err(AttemptError::Service(error)) => {
                // we don't want to retry after propagated QoS errors
                match error.kind() {
                    ErrorKind::Service(_) => {}
                    _ => return Err(error),
                }

                #[allow(clippy::if_same_then_else)] // conditionals get too crazy if combined
                if let Some(throttled) = error
                    .cause()
                    .downcast_ref::<ThrottledError>()
                    .filter(|e| e.retryable)
                {
                    Ok(AttemptOutcome::Retry {
                        retry_after: throttled.retry_after,
                        error,
                    })
                } else if error
                    .cause()
                    .downcast_ref::<UnavailableError>()
                    .is_some_and(|e| e.retryable)
                {
                    Ok(AttemptOutcome::Retry {
                        error,
                        retry_after: None,
                    })
                } else if self.idempotent && error.cause().is::<RawClientError>() {
                    Ok(AttemptOutcome::Retry {
                        error,
                        retry_after: None,
                    })
                } else if let Some(remote) = error.cause().downcast_ref::<RemoteError>() {
                    let retry_after = match remote.kind {
                        RemoteErrorKind::RetryOther => Some(Duration::ZERO),
                        _ if self.idempotent
                            && *remote.status() == StatusCode::INTERNAL_SERVER_ERROR =>
                        {
                            None
                        }
                        _ => return Err(error),
                    };
                    Ok(AttemptOutcome::Retry { error, retry_after })
                } else {
                    Err(error)
                }
            }
        }
    }

    // As noted above, this should be a separate layer!
    async fn send_raw(
        &mut self,
        req: Request<AsyncRequestBody<'_, BodyWriter>>,
    ) -> Result<S::Response, AttemptError> {
        let (parts, body) = req.into_parts();
        let (body, writer) = RawRequestBody::new(body);
        let req = Request::from_parts(parts, body);

        let (body_result, response_result) =
            future::join(writer.write(), self.service.inner.call(req)).await;

        match (body_result, response_result) {
            (Ok(()), Ok(response)) => Ok(response),
            (Ok(()), Err(e)) => Err(AttemptError::Service(e)),
            (Err(e), Ok(response)) => {
                info!(
                    "body write reported an error on a successful request",
                    error: e,
                );
                Ok(response)
            }
            (Err(body), Err(hyper)) => Err(self.deconflict_errors(body, hyper)),
        }
    }

    // An error in the body write will cause an error on the hyper side, and vice versa. To pick the right one, we see
    // if the hyper error was due to the body write aborting or not.
    fn deconflict_errors(&self, body_error: Error, hyper_error: Error) -> AttemptError {
        let mut cause: &(dyn error::Error + 'static) = hyper_error.cause();
        loop {
            if cause.is::<RequestBodyError>() {
                return AttemptError::Body(body_error);
            }
            cause = match cause.source() {
                Some(cause) => cause,
                None => return AttemptError::Service(hyper_error),
            };
        }
    }

    async fn prepare_for_retry(
        &mut self,
        body: Option<&mut ResetTracker<'_, '_>>,
        error: Error,
        retry_after: Option<Duration>,
    ) -> Result<(), Error> {
        self.attempt += 1;
        if self.attempt > self.service.max_num_retries {
            info!("exceeded retry limits");
            return Err(error);
        }

        if let Some(body) = body {
            let needs_reset = body.needs_reset;
            if needs_reset && !Pin::new(&mut *body.body_writer).reset().await {
                info!("unable to reset body when retrying request");
                return Err(error);
            }
        }

        let backoff = match retry_after {
            Some(backoff) => backoff,
            None => {
                let scale = 1 << (self.attempt - 1);
                let max = self.service.backoff_slot_size * scale;
                // gen_range panics when min == max
                if max == Duration::from_secs(0) {
                    Duration::from_secs(0)
                } else {
                    rand::rng().random_range(Duration::from_secs(0)..max)
                }
            }
        };

        let _span = zipkin::next_span()
            .with_name("conjure-runtime: backoff-with-jitter")
            .detach();

        if !backoff.is_zero() {
            time::sleep(backoff).await;
        }

        Ok(())
    }
}

struct ResetTracker<'a, 'b> {
    needs_reset: bool,
    body_writer: &'a mut BoxAsyncWriteBody<'b, BodyWriter>,
}

impl<'a, 'b> ResetTracker<'a, 'b> {
    fn new(body_writer: &'a mut BoxAsyncWriteBody<'b, BodyWriter>) -> Self {
        ResetTracker {
            needs_reset: false,
            body_writer,
        }
    }

    fn writer<'c>(&'c mut self) -> ResetTrackingBodyWriter<'c, 'a, 'b> {
        ResetTrackingBodyWriter { tracker: self }
    }
}

struct ResetTrackingBodyWriter<'a, 'b, 'c> {
    tracker: &'a mut ResetTracker<'b, 'c>,
}

impl AsyncWriteBody<BodyWriter> for ResetTrackingBodyWriter<'_, '_, '_> {
    async fn write_body(mut self: Pin<&mut Self>, w: Pin<&mut BodyWriter>) -> Result<(), Error> {
        self.tracker.needs_reset = true;
        Pin::new(&mut *self.tracker.body_writer).write_body(w).await
    }

    async fn reset(mut self: Pin<&mut Self>) -> bool {
        let ok = Pin::new(&mut *self.tracker.body_writer).reset().await;
        if ok {
            self.tracker.needs_reset = false;
        }
        ok
    }
}

enum AttemptError {
    Body(Error),
    Service(Error),
}

impl Borrow<Error> for AttemptError {
    fn borrow(&self) -> &Error {
        match self {
            Self::Body(error) | Self::Service(error) => error,
        }
    }
}

enum AttemptOutcome<R> {
    Ok(R),
    Retry {
        error: Error,
        retry_after: Option<Duration>,
    },
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::service;
    use crate::service::http_error::HttpErrorLayer;
    use crate::service::raw::RawRequestBodyInner;
    use crate::BodyWriter;
    use bytes::Bytes;
    use http::Method;
    use http_body_util::BodyExt;
    use std::pin::pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;

    fn endpoint() -> Endpoint {
        Endpoint::new("service", None, "name", "path")
    }

    #[tokio::test(start_paused = true)]
    async fn retry_other_replays_post_on_a_configured_node() {
        use crate::service::node::{NodeSelectorLayer, NodeUriLayer};
        use crate::service::ServiceBuilder;
        use crate::NodeSelectionStrategy::{
            Balanced, PinUntilError, PinUntilErrorWithoutReshuffle,
        };
        use crate::ServerQos;
        use http::header::LOCATION;
        use http_body::Frame;
        use http_body_util::{Empty, StreamBody};
        use std::convert::Infallible;
        use std::sync::Mutex;

        for (strategy, due_to, retry_hint) in [
            (PinUntilError, None, None),
            (PinUntilErrorWithoutReshuffle, None, None),
            (Balanced, None, None),
            (PinUntilError, Some("custom"), None),
            (PinUntilErrorWithoutReshuffle, Some("custom"), None),
            (PinUntilError, Some("custom"), Some("do-not-retry")),
        ] {
            let builder = Builder::for_test()
                .uri("https://a.example/api".parse().unwrap())
                .uri("https://b.example/api".parse().unwrap())
                .node_selection_strategy(strategy)
                .server_qos(ServerQos::Propagate429And503ToCaller)
                .max_num_retries(1);
            let hosts = Mutex::new(Vec::new());
            let service = ServiceBuilder::new()
                .layer(RetryLayer::new(&builder))
                .layer(HttpErrorLayer::new(&builder))
                .layer(NodeSelectorLayer::new(&builder))
                .layer(NodeUriLayer)
                .service(service::service_fn(|req: Request<RawRequestBody>| async {
                    assert_eq!(req.method(), Method::POST);
                    assert_eq!(req.uri().path_and_query().unwrap(), "/api/foo?q=1");
                    let host = req.uri().host().unwrap().to_owned();
                    assert!(matches!(host.as_str(), "a.example" | "b.example"));
                    assert_eq!(
                        req.into_body().collect().await.unwrap().to_bytes(),
                        "hello world"
                    );

                    let mut hosts = hosts.lock().unwrap();
                    hosts.push(host);
                    if hosts.len() == 1 {
                        let mut redirect = Response::builder()
                            .status(StatusCode::PERMANENT_REDIRECT)
                            .header(LOCATION, "https://unconfigured.example/different");
                        if let Some(reason) = due_to {
                            redirect = redirect.header("Qos-Due-To", reason);
                        }
                        if let Some(hint) = retry_hint {
                            return Ok(redirect
                                .header("Qos-Retry-Hint", hint)
                                .body(Empty::<Bytes>::new().boxed())
                                .unwrap());
                        }
                        let body = StreamBody::new(futures::stream::pending::<
                            Result<Frame<Bytes>, Infallible>,
                        >());
                        Ok(redirect.body(body.boxed()).unwrap())
                    } else {
                        Ok(Response::new(Empty::<Bytes>::new().boxed()))
                    }
                }));
            let request = Request::post("/foo?q=1")
                .extension(endpoint())
                .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                    RetryingBody::new(1),
                )))
                .unwrap();
            let start = time::Instant::now();
            let result = tokio::time::timeout(Duration::from_secs(1), service.call(request))
                .await
                .unwrap();
            assert_eq!(start.elapsed(), Duration::ZERO);
            let hosts = hosts.into_inner().unwrap();
            if retry_hint == Some("do-not-retry") {
                let error = result.unwrap_err();
                let remote = error.cause().downcast_ref::<RemoteError>().unwrap();
                assert_eq!(*remote.status(), StatusCode::PERMANENT_REDIRECT);
                assert_eq!(hosts.len(), 1);
                continue;
            }
            assert_eq!(result.unwrap().status(), StatusCode::OK);
            assert_eq!(hosts.len(), 2);
            if due_to == Some("custom") {
                assert_eq!(hosts[0], hosts[1]);
            } else {
                assert_ne!(hosts[0], hosts[1]);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_other_stops_at_the_budget_or_when_replay_is_disallowed() {
        use http::header::LOCATION;
        use http_body_util::Empty;

        for (location, veto, replayable, expected_attempts) in [
            (true, false, true, 3),
            (false, false, true, 1),
            (true, true, true, 1),
            (true, false, false, 1),
        ] {
            let attempts = AtomicUsize::new(0);
            let builder = Builder::for_test().max_num_retries(2);
            let service = RetryLayer::new(&builder).layer(HttpErrorLayer::new(&builder).layer(
                service::service_fn(|req: Request<RawRequestBody>| async {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    req.into_body().collect().await.unwrap();
                    let mut response = Response::builder().status(StatusCode::PERMANENT_REDIRECT);
                    if location {
                        response = response.header(LOCATION, "/other");
                    }
                    if veto {
                        response = response.header("Qos-Retry-Hint", "do-not-retry");
                    }
                    Ok(response.body(Empty::<Bytes>::new()).unwrap())
                }),
            ));
            let body = if replayable {
                AsyncRequestBody::Empty
            } else {
                AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(StreamedBody))
            };
            let request = Request::post("/").extension(endpoint()).body(body).unwrap();
            let error = service.call(request).await.unwrap_err();
            assert_eq!(
                *error
                    .cause()
                    .downcast_ref::<RemoteError>()
                    .unwrap()
                    .status(),
                StatusCode::PERMANENT_REDIRECT
            );
            assert_eq!(attempts.load(Ordering::Relaxed), expected_attempts);
        }
    }

    #[tokio::test]
    async fn retry_other_from_a_nested_request_does_not_replay_the_outer_post() {
        use http::header::LOCATION;
        use http_body_util::Empty;

        struct NestedRequest;

        impl AsyncWriteBody<BodyWriter> for NestedRequest {
            async fn write_body(
                self: Pin<&mut Self>,
                _: Pin<&mut BodyWriter>,
            ) -> Result<(), Error> {
                let builder = Builder::for_test().max_num_retries(0);
                let service = RetryLayer::new(&builder).layer(HttpErrorLayer::new(&builder).layer(
                    service::service_fn(|_| async {
                        Ok(Response::builder()
                            .status(StatusCode::PERMANENT_REDIRECT)
                            .header(LOCATION, "/other")
                            .body(Empty::<Bytes>::new())
                            .unwrap())
                    }),
                ));
                let request = Request::builder()
                    .extension(endpoint())
                    .body(AsyncRequestBody::Empty)
                    .unwrap();
                service.call(request).await.map(|_| ())
            }

            async fn reset(self: Pin<&mut Self>) -> bool {
                panic!("the outer POST must not be replayed")
            }
        }

        let service = RetryLayer::new(&Builder::for_test()).layer(service::service_fn(
            |req: Request<RawRequestBody>| async {
                req.into_body()
                    .collect()
                    .await
                    .map_err(Error::internal_safe)?;
                Ok(Response::new(()))
            },
        ));
        let request = Request::post("/")
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                NestedRequest,
            )))
            .unwrap();
        let error = service.call(request).await.unwrap_err();
        assert_eq!(
            *error
                .cause()
                .downcast_ref::<RemoteError>()
                .unwrap()
                .status(),
            StatusCode::PERMANENT_REDIRECT
        );
    }

    #[tokio::test]
    async fn no_body() {
        let service = RetryLayer::new(&Builder::for_test()).layer(service::service_fn(
            |req: Request<RawRequestBody>| async move {
                match req.body().inner {
                    RawRequestBodyInner::Empty => {}
                    _ => panic!("expected empty body"),
                }

                Ok(Response::new(()))
            },
        ));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Empty)
            .unwrap();
        service.call(request).await.unwrap();
    }

    #[tokio::test]
    async fn fixed_size_body() {
        let body = "hello world";

        let service = RetryLayer::new(&Builder::for_test()).layer(service::service_fn(
            |req: Request<RawRequestBody>| async move {
                match &req.body().inner {
                    RawRequestBodyInner::Single(chunk) => {
                        assert_eq!(chunk.data_ref().unwrap(), body)
                    }
                    _ => panic!("expected single chunk body"),
                }

                Ok(Response::new(()))
            },
        ));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Fixed(Bytes::from(body)))
            .unwrap();
        service.call(request).await.unwrap();
    }

    struct StreamedBody;

    impl AsyncWriteBody<BodyWriter> for StreamedBody {
        async fn write_body(
            self: Pin<&mut Self>,
            mut w: Pin<&mut BodyWriter>,
        ) -> Result<(), Error> {
            w.write_all(b"hello ").await.unwrap();
            w.flush().await.unwrap();
            w.write_all(b"world").await.unwrap();
            Ok(())
        }

        async fn reset(self: Pin<&mut Self>) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn streamed_body() {
        let service = RetryLayer::new(&Builder::for_test()).layer(service::service_fn(
            |req: Request<RawRequestBody>| async move {
                match req.body().inner {
                    RawRequestBodyInner::Stream { .. } => {}
                    _ => panic!("expected streaming body"),
                }
                let body = req.into_body().collect().await.unwrap();
                assert_eq!(body.to_bytes(), "hello world");

                Ok(Response::new(()))
            },
        ));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                StreamedBody,
            )))
            .unwrap();
        service.call(request).await.unwrap();
    }

    struct StreamedInfiniteBody;

    impl AsyncWriteBody<BodyWriter> for StreamedInfiniteBody {
        async fn write_body(
            self: Pin<&mut Self>,
            mut w: Pin<&mut BodyWriter>,
        ) -> Result<(), Error> {
            loop {
                w.write_all(b"hello").await.map_err(Error::internal_safe)?;
                w.flush().await.map_err(Error::internal_safe)?;
            }
        }

        async fn reset(self: Pin<&mut Self>) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn streamed_body_hangup() {
        let service = RetryLayer::new(&Builder::for_test()).layer(service::service_fn(
            |req: Request<RawRequestBody>| async move {
                let mut body = pin!(req.into_body());
                body.frame().await.unwrap().unwrap();

                Err::<Response<()>, _>(Error::internal_safe("blammo"))
            },
        ));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                StreamedInfiniteBody,
            )))
            .unwrap();
        let err = service.call(request).await.err().unwrap();

        assert_eq!(err.cause().to_string(), "blammo");
    }

    struct StreamedErrorBody;

    impl AsyncWriteBody<BodyWriter> for StreamedErrorBody {
        async fn write_body(
            self: Pin<&mut Self>,
            mut w: Pin<&mut BodyWriter>,
        ) -> Result<(), Error> {
            w.write_all(b"hello ").await.unwrap();
            w.flush().await.unwrap();
            let service =
                HttpErrorLayer::new(&Builder::for_test()).layer(service::service_fn(|_| async {
                    Ok(Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .body(String::new())
                        .unwrap())
                }));
            service.call(Request::new(())).await.map(|_| ())
        }

        async fn reset(self: Pin<&mut Self>) -> bool {
            panic!("an error from the streaming writer must not replay the request")
        }
    }

    #[tokio::test]
    async fn streamed_body_qos_error_is_returned_to_the_caller() {
        let service = RetryLayer::new(&Builder::for_test()).layer(service::service_fn(
            |req: Request<RawRequestBody>| async move {
                req.into_body()
                    .collect()
                    .await
                    .map_err(Error::internal_safe)?;

                Ok(Response::new(()))
            },
        ));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                StreamedErrorBody,
            )))
            .unwrap();
        let err = service.call(request).await.err().unwrap();

        assert!(err.cause().is::<UnavailableError>());
    }

    struct RetryingBody {
        retries: u32,
        needs_reset: bool,
    }

    impl RetryingBody {
        fn new(retries: u32) -> RetryingBody {
            RetryingBody {
                retries,
                needs_reset: false,
            }
        }
    }

    impl AsyncWriteBody<BodyWriter> for RetryingBody {
        async fn write_body(
            mut self: Pin<&mut Self>,
            mut w: Pin<&mut BodyWriter>,
        ) -> Result<(), Error> {
            assert!(!self.needs_reset);
            self.needs_reset = true;

            w.write_all(b"hello ").await.unwrap();
            w.flush().await.unwrap();
            w.write_all(b"world").await.unwrap();

            Ok(())
        }

        async fn reset(mut self: Pin<&mut Self>) -> bool {
            assert!(self.needs_reset);
            assert!(self.retries > 0);
            self.needs_reset = false;
            self.retries -= 1;

            true
        }
    }

    #[tokio::test]
    async fn retry_after_raw_client_error() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(2)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |req: Request<RawRequestBody>| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    let body = req.into_body().collect().await.unwrap();
                    assert_eq!(body.to_bytes(), "hello world");

                    match attempt {
                        0 => Err(Error::internal_safe(RawClientError("blammo".into()))),
                        1 => Ok(Response::new(())),
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                RetryingBody::new(1),
            )))
            .unwrap();
        service.call(request).await.unwrap();
    }

    #[tokio::test]
    async fn retry_after_unavailable() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(2)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |req: Request<RawRequestBody>| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    let body = req.into_body().collect().await.unwrap();
                    assert_eq!(body.to_bytes(), "hello world");

                    match attempt {
                        0 => Err(Error::internal_safe(UnavailableError { retryable: true })),
                        1 => Ok(Response::new(())),
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                RetryingBody::new(1),
            )))
            .unwrap();
        service.call(request).await.unwrap();
    }

    #[tokio::test]
    async fn retry_after_throttled() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(2)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |req: Request<RawRequestBody>| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    let body = req.into_body().collect().await.unwrap();
                    assert_eq!(body.to_bytes(), "hello world");

                    match attempt {
                        0 => Err(Error::internal_safe(ThrottledError {
                            retry_after: None,
                            retryable: true,
                        })),
                        1 => Ok(Response::new(())),
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                RetryingBody::new(1),
            )))
            .unwrap();
        service.call(request).await.unwrap();
    }

    #[tokio::test]
    async fn no_retry_after_propagated_unavailable() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(2)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |req: Request<RawRequestBody>| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    let body = req.into_body().collect().await.unwrap();
                    assert_eq!(body.to_bytes(), "hello world");

                    match attempt {
                        0 => Err(Error::throttle_safe(UnavailableError { retryable: true })),
                        1 => Ok(Response::new(())),
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                RetryingBody::new(0),
            )))
            .unwrap();
        service.call(request).await.err().unwrap();
    }

    #[tokio::test]
    async fn no_retry_after_propagated_throttled() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(2)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |req: Request<RawRequestBody>| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    let body = req.into_body().collect().await.unwrap();
                    assert_eq!(body.to_bytes(), "hello world");

                    match attempt {
                        0 => Err(Error::throttle_safe(ThrottledError {
                            retry_after: None,
                            retryable: true,
                        })),
                        1 => Ok(Response::new(())),
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                RetryingBody::new(0),
            )))
            .unwrap();
        service.call(request).await.err().unwrap();
    }

    #[tokio::test]
    async fn no_retry_non_idempotent() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(2)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |_| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    match attempt {
                        0 => Err(Error::internal_safe("blammo")),
                        1 => Ok(Response::new(())),
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .method(Method::POST)
            .extension(endpoint())
            .body(AsyncRequestBody::Empty)
            .unwrap();
        let err = service.call(request).await.err().unwrap();
        assert_eq!(err.cause().to_string(), "blammo");
    }

    #[tokio::test]
    async fn retry_non_idempotent_for_qos_errors() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(2)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |_| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    match attempt {
                        0 => Err(Error::internal_safe(UnavailableError { retryable: true })),
                        1 => Ok(Response::new(())),
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .method(Method::POST)
            .extension(endpoint())
            .body(AsyncRequestBody::Empty)
            .unwrap();
        service.call(request).await.unwrap();
    }

    #[tokio::test]
    async fn no_reset_unread_body() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(2)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |req: Request<RawRequestBody>| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    match attempt {
                        0 => Err(Error::internal_safe(UnavailableError { retryable: true })),
                        1 => {
                            let body = req.into_body().collect().await.unwrap();
                            assert_eq!(body.to_bytes(), "hello world");

                            Ok(Response::new(()))
                        }
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                RetryingBody::new(0),
            )))
            .unwrap();
        service.call(request).await.unwrap();
    }

    #[tokio::test]
    async fn give_up_after_limit() {
        let service = RetryLayer::new(
            &Builder::for_test()
                .max_num_retries(1)
                .backoff_slot_size(Duration::from_secs(0)),
        )
        .layer(service::service_fn({
            let attempt = AtomicUsize::new(0);
            move |req: Request<RawRequestBody>| {
                let attempt = attempt.fetch_add(1, Ordering::SeqCst);
                async move {
                    let body = req.into_body().collect().await.unwrap();
                    assert_eq!(body.to_bytes(), "hello world");

                    match attempt {
                        0 | 1 => Err::<Response<()>, _>(Error::internal_safe(UnavailableError {
                            retryable: true,
                        })),
                        _ => panic!(),
                    }
                }
            }
        }));

        let request = Request::builder()
            .extension(endpoint())
            .body(AsyncRequestBody::Streaming(BoxAsyncWriteBody::new(
                RetryingBody::new(1),
            )))
            .unwrap();
        service.call(request).await.err().unwrap();
    }
}
