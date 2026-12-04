// Copyright 2026 Palantir Technologies, Inc.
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
use crate::service::{Layer, Service};
use http::header::Entry;
use http::{HeaderName, HeaderValue, Request};
use std::future::Future;

/// The request header that tells reverse proxies the client retries failed requests itself.
pub const CLIENT_CAN_RETRY: HeaderName = HeaderName::from_static("client-can-retry");

/// A layer which injects a `Client-Can-Retry: true` header into requests that do not already contain the header.
///
/// The JavaScript transport omits the header, since a cross-origin browser request with it would need a CORS preflight
/// that allows it.
pub struct RetryAdvertisementLayer;

impl<S> Layer<S> for RetryAdvertisementLayer {
    type Service = RetryAdvertisementService<S>;

    fn layer(self, inner: S) -> Self::Service {
        RetryAdvertisementService { inner }
    }
}

pub struct RetryAdvertisementService<S> {
    inner: S,
}

impl<S, B> Service<Request<B>> for RetryAdvertisementService<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;

    fn call(
        &self,
        mut req: Request<B>,
    ) -> impl Future<Output = Result<Self::Response, Self::Error>> {
        if cfg!(not(target_arch = "wasm32")) {
            if let Entry::Vacant(e) = req.headers_mut().entry(CLIENT_CAN_RETRY) {
                e.insert(HeaderValue::from_static("true"));
            }
        }

        self.inner.call(req)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::service;

    #[tokio::test]
    async fn adds_header() {
        let service =
            RetryAdvertisementLayer.layer(service::service_fn(|req| async { Ok::<_, ()>(req) }));

        let out = service
            .call(Request::builder().body(()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            out.headers()
                .get_all(&CLIENT_CAN_RETRY)
                .iter()
                .collect::<Vec<_>>(),
            ["true"],
        );
    }

    #[tokio::test]
    async fn request_header_takes_precedence() {
        let service =
            RetryAdvertisementLayer.layer(service::service_fn(|req| async { Ok::<_, ()>(req) }));

        let request = Request::builder()
            .header(&CLIENT_CAN_RETRY, "false")
            .body(())
            .unwrap();
        let out = service.call(request).await.unwrap();
        assert_eq!(
            out.headers()
                .get_all(&CLIENT_CAN_RETRY)
                .iter()
                .collect::<Vec<_>>(),
            ["false"],
        );
    }
}
