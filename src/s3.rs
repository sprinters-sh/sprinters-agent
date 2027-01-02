//! The few operations of S3 the cache needs. All of them can safely be repeated, so refused and failed ones are.

use crate::access::Bucket;
use crate::error::{Context, Error, Result};
use crate::sign::Request as Signed;
use crate::{http, log, time, xml};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::time::{sleep, timeout};

/// S3's minimum, except for the last part of an upload.
pub const MIN_PART_SIZE: usize = 5 * 1024 * 1024;
/// Larger objects can only be copied in parts.
const MAX_COPY_SIZE: u64 = 5 * 1024 * 1024 * 1024;

const ATTEMPTS: u32 = 6;
/// After this many requests in a row that failed despite several attempts, each only gets one, so that a job isn't slowed
/// down much while S3 can't be reached.
const MAX_FAILURES: u32 = 3;
const FIRST_WAIT: Duration = Duration::from_millis(100);
/// For a part of 8 to 16 MiB. Slow connections are rare within a region, and it is better to try again on another one.
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub name: String,
    pub size: u64,
    pub etag: String,
    /// Unix time in seconds.
    pub modified: u64,
}

#[derive(Clone)]
pub struct S3 {
    client: http::Client,
    /// Instead of the real S3, in tests.
    endpoint: Option<String>,
    failures: Arc<AtomicU32>,
}

struct Operation<'a> {
    method: &'a str,
    object: &'a str,
    query: Vec<(&'a str, String)>,
    headers: Vec<(&'a str, String)>,
    body: Bytes,
}

impl<'a> Operation<'a> {
    fn new(method: &'a str, object: &'a str) -> Self {
        Self { method, object, query: Vec::new(), headers: Vec::new(), body: Bytes::new() }
    }

    fn query(mut self, name: &'a str, value: impl Into<String>) -> Self {
        self.query.push((name, value.into()));
        self
    }

    fn header(mut self, name: &'a str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }
}

struct Answer {
    etag: Option<String>,
    body: Bytes,
    /// Instead of the body, if this is part of an object.
    content: Vec<Bytes>,
}

impl Answer {
    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap_or_default()
    }
}

/// Whether trying again may help.
enum Failure {
    Temporary(Error),
    Final(Error),
}

impl S3 {
    pub fn new(client: http::Client, endpoint: Option<String>) -> Self {
        Self { client, endpoint, failures: Arc::default() }
    }

    pub async fn list(&self, bucket: &Bucket, prefix: &str) -> Result<Vec<Object>> {
        let mut objects = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let mut operation =
                Operation::new("GET", "").query("list-type", "2").query("encoding-type", "url").query("prefix", prefix);
            if let Some(token) = &next {
                operation = operation.query("continuation-token", token.as_str());
            }
            let answer = self.call(bucket, &operation).await?;
            objects.extend(parse_objects(answer.text())?);
            next = xml::element(answer.text(), "NextContinuationToken").map(unescape);
            if next.is_none() {
                return Ok(objects);
            }
        }
    }

    /// Part of an object, which must not have changed since it was listed. In the pieces in which it arrived, as joining them
    /// takes a large part of the time of a download on small instances.
    pub async fn get(&self, bucket: &Bucket, object: &Object, start: u64, length: u64) -> Result<Vec<Bytes>> {
        if length == 0 {
            return Ok(Vec::new());
        }
        let operation = Operation::new("GET", &object.name)
            .header("range", format!("bytes={start}-{}", start + length - 1))
            .header("if-match", object.etag.as_str());
        let answer = self.call(bucket, &operation).await?;
        let received: usize = answer.content.iter().map(Bytes::len).sum();
        if received as u64 == length { Ok(answer.content) } else { Err(Error::new("S3 sent too little")) }
    }

    pub async fn put(&self, bucket: &Bucket, name: &str, content: Bytes) -> Result<()> {
        self.call(bucket, &Operation::new("PUT", name).body(content)).await.map(drop)
    }

    pub async fn create_upload(&self, bucket: &Bucket, name: &str) -> Result<String> {
        let answer = self.call(bucket, &Operation::new("POST", name).query("uploads", "")).await?;
        let id = xml::element(answer.text(), "UploadId").ok_or_else(|| Error::new("S3 sent no id for the upload"))?;
        Ok(unescape(id))
    }

    /// Returns the part's ETag.
    pub async fn put_part(&self, b: &Bucket, name: &str, id: &str, number: u32, content: Bytes) -> Result<String> {
        let operation =
            Operation::new("PUT", name).query("partNumber", number.to_string()).query("uploadId", id).body(content);
        self.call(b, &operation).await?.etag.ok_or_else(|| Error::new("S3 sent no ETag"))
    }

    pub async fn complete_upload(&self, b: &Bucket, name: &str, id: &str, parts: &BTreeMap<u32, String>) -> Result<()> {
        let mut body = "<CompleteMultipartUpload>".to_owned();
        for (number, etag) in parts {
            _ = write!(body, "<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>");
        }
        body += "</CompleteMultipartUpload>";
        self.call(b, &Operation::new("POST", name).query("uploadId", id).body(body)).await.map(drop)
    }

    pub async fn abort_upload(&self, bucket: &Bucket, name: &str, id: &str) -> Result<()> {
        self.call(bucket, &Operation::new("DELETE", name).query("uploadId", id)).await.map(drop)
    }

    /// Copies an object onto itself, which makes S3 count the time until its deletion from the start again.
    pub async fn renew(&self, bucket: &Bucket, object: &Object) -> Result<()> {
        let source = format!("{}/{}", bucket.name, crate::sign::encode(&object.name, true));
        let copy = || {
            Operation::new("PUT", &object.name)
                .header("x-amz-copy-source", source.as_str())
                .header("x-amz-copy-source-if-match", object.etag.as_str())
        };
        if object.size <= MAX_COPY_SIZE {
            // S3 refuses to copy an object onto itself unless something changes, for which replacing nothing is enough
            let operation = copy().header("x-amz-metadata-directive", "REPLACE");
            return self.call(bucket, &operation).await.map(drop);
        }
        let id = self.create_upload(bucket, &object.name).await?;
        let mut parts = BTreeMap::new();
        for (number, start) in (1..).zip((0..object.size).step_by(usize::try_from(MAX_COPY_SIZE).unwrap_or(usize::MAX)))
        {
            let end = object.size.min(start + MAX_COPY_SIZE) - 1;
            let operation = copy()
                .header("x-amz-copy-source-range", format!("bytes={start}-{end}"))
                .query("partNumber", number.to_string())
                .query("uploadId", id.as_str());
            let answer = self.call(bucket, &operation).await?;
            let etag = xml::element(answer.text(), "ETag").ok_or_else(|| Error::new("S3 sent no ETag"))?;
            parts.insert(number, unescape(etag));
        }
        self.complete_upload(bucket, &object.name, &id, &parts).await
    }

    async fn call(&self, bucket: &Bucket, operation: &Operation<'_>) -> Result<Answer> {
        let attempts = if self.failures.load(Ordering::Relaxed) < MAX_FAILURES { ATTEMPTS } else { 1 };
        let mut wait = FIRST_WAIT;
        for attempt in 1.. {
            let result = timeout(TIMEOUT, self.attempt(bucket, operation))
                .await
                .unwrap_or_else(|_| Err(Failure::Temporary(Error::new(format!("no answer within {TIMEOUT:?}")))));
            match result {
                Ok(answer) => {
                    self.failures.store(0, Ordering::Relaxed);
                    return Ok(answer);
                }
                Err(Failure::Temporary(e)) if attempt < attempts => {
                    log!("S3 {} failed, trying again in {wait:?}: {e}", operation.method);
                }
                Err(Failure::Temporary(e) | Failure::Final(e)) => {
                    self.failures.fetch_add(1, Ordering::Relaxed);
                    return Err(e).context(|| format!("S3 {} {}", operation.method, operation.object));
                }
            }
            sleep(wait).await;
            wait *= 2;
        }
        unreachable!()
    }

    async fn attempt(&self, bucket: &Bucket, operation: &Operation<'_>) -> std::result::Result<Answer, Failure> {
        let final_error = |e: Error| Failure::Final(e);
        let host = self.endpoint.as_ref().map_or_else(|| host(bucket), Clone::clone);
        let signed = Signed {
            method: operation.method,
            host: &host,
            object: operation.object,
            query: &operation.query,
            headers: &operation.headers,
        };
        let scheme = if self.endpoint.is_some() { "http" } else { "https" };
        let mut request = Request::builder()
            .method(operation.method)
            .uri(format!("{scheme}://{host}{}", signed.path_and_query()))
            .header("content-length", operation.body.len());
        for (name, value) in signed.signed_headers(&bucket.keys, &bucket.region, time::now_millis() / 1000) {
            request = request.header(name, value);
        }
        let request = request
            .body(http::full(operation.body.clone()))
            .context(|| "creating the request".into())
            .map_err(final_error)?;

        let response = self.client.send(request).await.map_err(Failure::Temporary)?;
        read(response).await
    }
}

async fn read(response: Response<Incoming>) -> std::result::Result<Answer, Failure> {
    let status = response.status();
    let etag = response.headers().get("etag").and_then(|value| value.to_str().ok()).map(str::to_owned);
    let mut body = response.into_body();
    if status == StatusCode::PARTIAL_CONTENT {
        let mut content = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.context(|| "reading from S3".into()).map_err(Failure::Temporary)?;
            content.extend(frame.into_data());
        }
        return Ok(Answer { etag, body: Bytes::new(), content });
    }
    let body = body.collect().await.context(|| "reading from S3".into()).map_err(Failure::Temporary)?.to_bytes();
    let answer = Answer { etag, body, content: Vec::new() };

    // Completing and copying may still fail after S3 has started to answer with status 200
    let error = answer.text().get(..200).unwrap_or(answer.text()).contains("<Error>");
    if status.is_success() && !error {
        return Ok(answer);
    }
    let detail = |name| xml::element(answer.text(), name).unwrap_or_default();
    let (code, message) = (detail("Code"), detail("Message"));
    let problem = Error::new(format!("status {status} {code} {message}"));
    let temporary = status.is_success()
        || status.is_server_error()
        || status == StatusCode::TOO_MANY_REQUESTS
        || matches!(code, "RequestTimeout" | "SlowDown");
    Err(if temporary { Failure::Temporary(problem) } else { Failure::Final(problem) })
}

/// S3 has separate names for IPv6. Credentials only work from the address the console has seen, so S3 has to be reached
/// with the same version of IP as the console.
fn host(bucket: &Bucket) -> String {
    let dual_stack = if bucket.ipv6 { "dualstack." } else { "" };
    format!("{}.s3.{dual_stack}{}.amazonaws.com", bucket.name, bucket.region)
}

fn parse_objects(xml: &str) -> Result<Vec<Object>> {
    let parse = |content| {
        Some(Object {
            name: xml::decode_url(xml::element(content, "Key")?)?,
            size: xml::element(content, "Size")?.parse().ok()?,
            etag: unescape(xml::element(content, "ETag")?),
            modified: time::parse(xml::element(content, "LastModified")?)?,
        })
    };
    let objects = xml::elements(xml, "Contents").into_iter().map(parse).collect::<Option<_>>();
    objects.ok_or_else(|| Error::new("S3 sent an invalid list"))
}

fn unescape(text: &str) -> String {
    text.replace("&quot;", "\"").replace("&#34;", "\"").replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>b</Name><Prefix>cache/</Prefix><KeyCount>1</KeyCount>
<EncodingType>url</EncodingType><IsTruncated>false</IsTruncated><Contents><Key>cache/1/refs%252Fheads%252Fmain/v/a+b/1798585908000</Key>
<LastModified>2026-12-29T23:11:48.000Z</LastModified><ETag>&quot;b1946ac9&quot;</ETag><Size>6</Size><StorageClass>STANDARD</StorageClass></Contents></ListBucketResult>"#;
        let expected = Object {
            name: "cache/1/refs%2Fheads%2Fmain/v/a b/1798585908000".to_owned(),
            size: 6,
            etag: "\"b1946ac9\"".to_owned(),
            modified: 1_798_585_908,
        };
        assert_eq!(parse_objects(xml).unwrap(), [expected]);
        assert_eq!(parse_objects("<ListBucketResult></ListBucketResult>").unwrap(), []);
        assert!(parse_objects("<Contents><Key>a</Key></Contents>").is_err());
    }
}
