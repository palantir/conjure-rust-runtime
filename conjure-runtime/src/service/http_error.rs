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
use crate::service::{Layer, Service};
use crate::{builder, Builder, ServerQos, ServiceError};
use bytes::{BufMut, BytesMut};
use conjure_error::{Error, ErrorType, Internal, SerializableError};
use conjure_http::client::{ConjureRuntime, JsonEncoding};
use futures::StreamExt;
use http::header::RETRY_AFTER;
use http::{HeaderMap, Request, Response, StatusCode};
use http_body::Body;
use http_body_util::BodyExt;
use serde::Deserialize;
use std::error;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use witchcraft_log::{debug, info};

pub(super) fn is_retry_other<B>(response: &Response<B>) -> bool {
    response.status() == StatusCode::PERMANENT_REDIRECT
        && response.headers().contains_key(http::header::LOCATION)
}

pub(super) fn is_custom_qos<B>(response: &Response<B>) -> bool {
    // A custom QoS response can be specific to a user or resource on an otherwise healthy node.
    (matches!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) || is_retry_other(response))
        && response
            .headers()
            .get("qos-due-to")
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"custom"))
}

/// A layer which maps raw HTTP responses into Conjure `Error`s.
///
/// If `server_qos` is `ServerQos::Propagate429And503ToCaller`, 429 and 503 responses will be turned into Conjure
/// "throttle" and "service unavailable" errors respectively. Otherwise, they run into service errors. In both cases,
/// the error's cause will be the `ThrottledError` and `UnavailableError` types respectvely. If a `Retry-After` header
/// is present on a 429 response it will be included in the error.
///
/// If `service_error` is `ServiceError::PropagateToCaller`, Conjure errors returned by the server will be propagated,
/// with the new `Error` inheriting the incoming error's code, name, instance ID, and parameters. Otherwise it will be
/// treated as a generic internal error. In both cases, the cause will be a `RemoteError`.
pub struct HttpErrorLayer {
    server_qos: ServerQos,
    service_error: ServiceError,
    conjure_runtime: Arc<ConjureRuntime>,
}

impl HttpErrorLayer {
    pub fn new(builder: &Builder<builder::Complete>) -> HttpErrorLayer {
        HttpErrorLayer {
            server_qos: builder.get_server_qos(),
            service_error: builder.get_service_error(),
            conjure_runtime: builder.get_conjure_runtime().clone(),
        }
    }
}

impl<S> Layer<S> for HttpErrorLayer {
    type Service = HttpErrorService<S>;

    fn layer(self, inner: S) -> Self::Service {
        HttpErrorService {
            inner,
            server_qos: self.server_qos,
            service_error: self.service_error,
            conjure_runtime: self.conjure_runtime,
        }
    }
}

pub struct HttpErrorService<S> {
    inner: S,
    server_qos: ServerQos,
    service_error: ServiceError,
    conjure_runtime: Arc<ConjureRuntime>,
}

impl<S, B1, B2> Service<Request<B1>> for HttpErrorService<S>
where
    S: Service<Request<B1>, Response = Response<B2>, Error = Error>,
    B2: Body,
    B2::Error: Into<Box<dyn error::Error + Sync + Send>>,
{
    type Response = Response<B2>;
    type Error = Error;

    async fn call(&self, req: Request<B1>) -> Result<Self::Response, Self::Error> {
        let response = self.inner.call(req).await?;

        if response.status().is_success() {
            return Ok(response);
        }

        // Classify RetryOther from its headers so the next attempt need not wait for the body.
        if is_retry_other(&response) && qos_retry_allowed(response.headers()) {
            return Err(Error::internal_safe(RemoteError {
                status: response.status(),
                kind: RemoteErrorKind::RetryOther,
            }));
        }

        match response.status() {
            StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse().ok())
                    .map(Duration::from_secs);
                let error = ThrottledError {
                    retry_after,
                    retryable: qos_retry_allowed(response.headers()),
                };

                let e = match self.server_qos {
                    ServerQos::AutomaticRetry => Error::internal_safe(error),
                    ServerQos::Propagate429And503ToCaller => match retry_after {
                        Some(retry_after) => Error::throttle_for_safe(error, retry_after),
                        None => Error::throttle_safe(error),
                    },
                };

                Err(e)
            }
            StatusCode::SERVICE_UNAVAILABLE => {
                let error = UnavailableError {
                    retryable: qos_retry_allowed(response.headers()),
                };

                let e = match self.server_qos {
                    ServerQos::AutomaticRetry => Error::internal_safe(error),
                    ServerQos::Propagate429And503ToCaller => Error::unavailable_safe(error),
                };

                Err(e)
            }
            _ => {
                let (parts, body) = response.into_parts();
                let mut stream = pin!(body.into_data_stream());

                let mut body = BytesMut::new();
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(chunk) => {
                            body.put(chunk);
                            if body.len() > 500 * 1024 {
                                break;
                            }
                        }
                        Err(e) => {
                            info!("error reading response body", error: Error::internal(e));
                            break;
                        }
                    }
                }

                let error_encoding = self
                    .conjure_runtime
                    .response_body_encoding(&parts.headers)
                    .unwrap_or_else(|e| {
                        // Conjure servers always use JSON for errors, so we can run into this case if e.g. someone
                        // configures a Smile-only runtime.
                        debug!("falling back to json deserializer for error body", error: e);
                        &JsonEncoding
                    });

                let error = match SerializableError::deserialize(
                    error_encoding.deserializer(&body).deserializer(),
                ) {
                    Ok(error) => Some(error),
                    Err(e) => {
                        debug!("failed to deserialize response body as a Conjure error", error: Error::internal(e));
                        None
                    }
                };

                let error = RemoteError {
                    status: parts.status,
                    kind: RemoteErrorKind::Response(error),
                };
                let log_body = error.error().is_none();

                let mut error = match (error.error(), self.service_error) {
                    (Some(e), ServiceError::PropagateToCaller) => {
                        let e = e.clone();
                        Error::propagated_service_safe(error, e)
                    }
                    (Some(e), ServiceError::WrapInNewError) => {
                        let instance_id = e.error_instance_id();
                        Error::service_safe(error, Internal::new().with_instance_id(instance_id))
                    }
                    (None, _) => Error::internal_safe(error),
                };

                if log_body {
                    error = error.with_unsafe_param("body", String::from_utf8_lossy(&body));
                }

                Err(error)
            }
        }
    }
}

fn qos_retry_allowed(headers: &HeaderMap) -> bool {
    !headers
        .get("qos-retry-hint")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"do-not-retry"))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::service;
    use bytes::Bytes;
    use conjure_error::{ErrorCode, ErrorKind, SerializableError};
    use conjure_object::Uuid;
    use conjure_serde::{json, smile};
    use http::header::CONTENT_TYPE;
    use http_body_util::{Empty, Full};

    #[tokio::test]
    async fn retry_other_returns_a_typed_error() {
        let service =
            HttpErrorLayer::new(&Builder::for_test()).layer(service::service_fn(|_| async {
                Ok(Response::builder()
                    .status(StatusCode::PERMANENT_REDIRECT)
                    .header(http::header::LOCATION, "/other")
                    .body(Empty::<Bytes>::new())
                    .unwrap())
            }));

        let error = service.call(Request::new(())).await.unwrap_err();
        let remote = error.cause().downcast_ref::<RemoteError>().unwrap();
        assert!(matches!(remote.kind, RemoteErrorKind::RetryOther));
    }

    #[tokio::test]
    async fn success_is_ok() {
        let service =
            HttpErrorLayer::new(&Builder::for_test()).layer(service::service_fn(|_| async move {
                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(Empty::<Bytes>::new())
                    .unwrap())
            }));

        let request = Request::new(());
        let out = service.call(request).await.unwrap();
        assert_eq!(out.status(), StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn qos_retry_hint_controls_automatic_retries() {
        use crate::service::retry::RetryLayer;
        use conjure_http::client::{AsyncRequestBody, Endpoint};
        use std::sync::atomic::{AtomicUsize, Ordering};

        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            for (hint, expected_attempts) in [
                (None, 2),
                (Some("future-hint"), 2),
                (Some("do-not-retry"), 1),
                (Some("DO-NOT-RETRY"), 1),
            ] {
                let attempts = AtomicUsize::new(0);
                let builder = Builder::for_test().max_num_retries(1);
                let service = RetryLayer::new(&builder).layer(HttpErrorLayer::new(&builder).layer(
                    service::service_fn(|_| {
                        attempts.fetch_add(1, Ordering::Relaxed);
                        let mut response =
                            Response::builder().status(status).header(RETRY_AFTER, "60");
                        if let Some(hint) = hint {
                            response = response.header("Qos-Retry-Hint", hint);
                        }
                        async move { Ok(response.body(Empty::<Bytes>::new()).unwrap()) }
                    }),
                ));
                let request = Request::post("/")
                    .extension(Endpoint::new("service", None, "endpoint", "/"))
                    .body(AsyncRequestBody::Empty)
                    .unwrap();

                let error = service.call(request).await.unwrap_err();
                assert_eq!(attempts.load(Ordering::Relaxed), expected_attempts);
                assert!(matches!(error.kind(), ErrorKind::Service(_)));
                if status == StatusCode::TOO_MANY_REQUESTS {
                    let cause = error.cause().downcast_ref::<ThrottledError>().unwrap();
                    assert_eq!(cause.retry_after, Some(Duration::from_secs(60)));
                } else {
                    assert!(error.cause().is::<UnavailableError>());
                }
            }
        }
    }

    #[tokio::test]
    async fn default_throttle_handling() {
        let service =
            HttpErrorLayer::new(&Builder::for_test()).layer(service::service_fn(|_| async move {
                Ok(Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header(RETRY_AFTER, "100")
                    .body(Empty::<Bytes>::new())
                    .unwrap())
            }));

        let request = Request::new(());
        let error = service.call(request).await.err().unwrap();
        match error.kind() {
            ErrorKind::Service(_) => {}
            _ => panic!("expected a service error"),
        }
        let cause = error.cause().downcast_ref::<ThrottledError>().unwrap();
        assert_eq!(cause.retry_after, Some(Duration::from_secs(100)));
    }

    #[tokio::test]
    async fn propagated_throttle_handling() {
        let service = HttpErrorLayer::new(
            &Builder::for_test().server_qos(ServerQos::Propagate429And503ToCaller),
        )
        .layer(service::service_fn(|_| async move {
            Ok(Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(RETRY_AFTER, "100")
                .body(Empty::<Bytes>::new())
                .unwrap())
        }));

        let request = Request::new(());
        let error = service.call(request).await.err().unwrap();
        let throttle = match error.kind() {
            ErrorKind::Throttle(throttle) => throttle,
            _ => panic!("expected a service error"),
        };
        assert_eq!(throttle.duration(), Some(Duration::from_secs(100)));
    }

    #[tokio::test]
    async fn default_unavailable_handling() {
        let service =
            HttpErrorLayer::new(&Builder::for_test()).layer(service::service_fn(|_| async move {
                Ok(Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .body(Empty::<Bytes>::new())
                    .unwrap())
            }));

        let request = Request::new(());
        let error = service.call(request).await.err().unwrap();
        match error.kind() {
            ErrorKind::Service(_) => {}
            _ => panic!("expected a service error"),
        }
        error.cause().downcast_ref::<UnavailableError>().unwrap();
    }

    #[tokio::test]
    async fn propagated_unavailable_handling() {
        let service = HttpErrorLayer::new(
            &Builder::for_test().server_qos(ServerQos::Propagate429And503ToCaller),
        )
        .layer(service::service_fn(|_| async move {
            Ok(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(Empty::<Bytes>::new())
                .unwrap())
        }));

        let request = Request::new(());
        let error = service.call(request).await.err().unwrap();
        match error.kind() {
            ErrorKind::Unavailable(_) => {}
            _ => panic!("expected a service error"),
        }
    }

    #[tokio::test]
    async fn default_service_handling() {
        let service_error = SerializableError::builder()
            .error_code(ErrorCode::Conflict)
            .error_name("Default:Conflict")
            .error_instance_id(Uuid::nil())
            .build();

        let service = HttpErrorLayer::new(&Builder::for_test()).layer({
            let service_error = service_error.clone();
            service::service_fn(move |_| {
                let json = json::to_vec(&service_error).unwrap();
                async move {
                    Ok(Response::builder()
                        .status(StatusCode::CONFLICT)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Full::new(Bytes::from(json)))
                        .unwrap())
                }
            })
        });

        let request = Request::new(());
        let error = service.call(request).await.err().unwrap();
        let service = match error.kind() {
            ErrorKind::Service(service) => service,
            _ => panic!("expected a service error"),
        };
        assert_eq!(*service.error_code(), ErrorCode::Internal);
        assert_eq!(
            service.error_instance_id(),
            service_error.error_instance_id()
        );

        let remote_error = error.cause().downcast_ref::<RemoteError>().unwrap();
        assert_eq!(remote_error.error(), Some(&service_error));
    }

    #[tokio::test]
    async fn propagated_service_handling() {
        let service_error = SerializableError::builder()
            .error_code(ErrorCode::Conflict)
            .error_name("Default:Conflict")
            .error_instance_id(Uuid::nil())
            .build();

        let service = HttpErrorLayer::new(
            &Builder::for_test().service_error(ServiceError::PropagateToCaller),
        )
        .layer({
            let service_error = service_error.clone();
            service::service_fn(move |_| {
                let json = json::to_vec(&service_error).unwrap();
                async move {
                    Ok(Response::builder()
                        .status(StatusCode::CONFLICT)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Full::new(Bytes::from(json)))
                        .unwrap())
                }
            })
        });

        let request = Request::new(());
        let error = service.call(request).await.err().unwrap();
        let service = match error.kind() {
            ErrorKind::Service(service) => service,
            _ => panic!("expected a service error"),
        };
        assert_eq!(service_error, *service);

        let remote_error = error.cause().downcast_ref::<RemoteError>().unwrap();
        assert_eq!(remote_error.error(), Some(&service_error));
    }

    #[tokio::test]
    async fn smile_service_handling() {
        let service_error = SerializableError::builder()
            .error_code(ErrorCode::Conflict)
            .error_name("Default:Conflict")
            .error_instance_id(Uuid::nil())
            .build();

        let service = HttpErrorLayer::new(&Builder::for_test()).layer({
            let service_error = service_error.clone();
            service::service_fn(move |_| {
                let smile = smile::to_vec(&service_error).unwrap();
                async move {
                    Ok(Response::builder()
                        .status(StatusCode::CONFLICT)
                        .header(CONTENT_TYPE, "application/x-jackson-smile")
                        .body(Full::new(Bytes::from(smile)))
                        .unwrap())
                }
            })
        });

        let request = Request::new(());
        let error = service.call(request).await.err().unwrap();
        let service = match error.kind() {
            ErrorKind::Service(service) => service,
            _ => panic!("expected a service error"),
        };
        assert_eq!(*service.error_code(), ErrorCode::Internal);
        assert_eq!(
            service.error_instance_id(),
            service_error.error_instance_id()
        );

        let remote_error = error.cause().downcast_ref::<RemoteError>().unwrap();
        assert_eq!(remote_error.error(), Some(&service_error));
    }
}
