//! Requests to S3, the console and GitHub.

use crate::error::{Context, Error, Result};
use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::client::legacy::connect::{HttpConnector, HttpInfo};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use rustls::crypto::aws_lc_rs;
use std::time::Duration;

pub type Body = UnsyncBoxBody<Bytes, Error>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// S3 closes connections after 20 seconds without a request.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Far more than any answer that isn't the content of a cache: lists of S3 have at most 1000 entries.
const MAX_TEXT: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Client(HyperClient<HttpsConnector<HttpConnector>, Body>);

impl Client {
    pub fn new() -> Self {
        let mut connector = HttpConnector::new();
        connector.enforce_http(false);
        connector.set_nodelay(true);
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(aws_lc_rs::default_provider())
            .expect("supports TLS")
            .https_or_http()
            .enable_http1()
            .wrap_connector(connector);
        let client = HyperClient::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(IDLE_TIMEOUT)
            .build(connector);
        Self(client)
    }

    pub async fn send(&self, request: Request<Body>) -> Result<Response<Incoming>> {
        let what = format!("{} {}", request.method(), request.uri().host().unwrap_or_default());
        self.0.request(request).await.map_err(|e| {
            // The error itself only says that connecting failed, its source why
            let cause = std::error::Error::source(&e).map_or_default(|source| format!(": {source}"));
            Error::new(format!("{what}: {e}{cause}"))
        })
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

pub fn reached_with_ipv6<B>(response: &Response<B>) -> bool {
    response.extensions().get::<HttpInfo>().is_some_and(|info| info.remote_addr().is_ipv6())
}

pub fn full(content: impl Into<Bytes>) -> Body {
    Full::new(content.into()).map_err(|never| match never {}).boxed_unsync()
}

pub async fn text(body: Incoming) -> Result<String> {
    let content = Limited::new(body, MAX_TEXT).collect().await.context(|| "reading the response".into())?.to_bytes();
    String::from_utf8(content.to_vec()).context(|| "reading the response".into())
}
