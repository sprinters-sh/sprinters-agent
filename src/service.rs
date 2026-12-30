//! Answers like GitHub's cache service, but keeps the entries in S3. All other requests, such as those for artifacts, are
//! passed on to GitHub.
//!
//! The cache only saves time, so a problem with it must never fail a job. GitHub's client only warns about failures, but
//! others, such as Docker's, fail their build. They are told that everything worked.

use crate::access::{Access, Bucket, Provider};
use crate::download::{Downloads, parse_range};
use crate::error::{Context, Error, Result};
use crate::http::{self, Body, Client};
use crate::messages::{Answer, Format, Method, Request as Message};
use crate::s3::{Object, S3};
use crate::upload::{Buffers, Upload};
use crate::{log, names, time, xml};
use aws_lc_rs::rand;
use futures_util::future::try_join_all;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HOST, RANGE, USER_AGENT};
use hyper::{Request, Response, StatusCode, Uri};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const SERVICE: &str = "/twirp/github.actions.results.api.v1.CacheService/";
/// Where clients send and get the content of entries.
const CONTENT: &str = "/sprinters-cache/";
/// How much uploads may keep in memory: 16 parts of 8 to 16 MiB.
const UPLOAD_BUFFERS: usize = 16;
const MAX_MESSAGE: usize = 8 * 1024 * 1024;
/// An entry still in use is renewed at most this often, in seconds.
const RENEW_AFTER: u64 = 24 * 60 * 60;

/// GitHub's client recognizes these answers by how they start, and then warns that nothing was saved.
const DENIED: &str = "cache write denied:";

pub struct Service {
    access: Provider,
    client: Client,
    s3: S3,
    downloads: Downloads,
    buffers: Arc<Buffers>,
    /// The address of this service.
    url: String,
    /// The address of GitHub's.
    github: String,
    /// By version and key, as finishing an upload doesn't say which one is meant.
    uploads: Mutex<HashMap<(String, String), u128>>,
    /// By random ids: clients send and get the content without a token, so nobody else may guess its address.
    contents: Mutex<HashMap<u128, Content>>,
}

#[derive(Clone)]
enum Content {
    Upload(Arc<Upload>),
    /// Accepted from clients that would otherwise fail, but not kept.
    Discarded,
    Download(Arc<Bucket>, Arc<Object>),
}

impl Service {
    pub fn new(access: Provider, client: Client, s3: S3, url: String, github: String) -> Self {
        Self {
            access,
            client,
            downloads: Downloads::new(s3.clone()),
            s3,
            buffers: Arc::new(Buffers::new(UPLOAD_BUFFERS)),
            url,
            github,
            uploads: Mutex::default(),
            contents: Mutex::default(),
        }
    }

    pub async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Response<Body> {
        let what = format!("{} {}", request.method(), request.uri().path());
        let result = if let Some(id) = request.uri().path().strip_prefix(CONTENT) {
            match u128::from_str_radix(id, 16) {
                Ok(id) => self.content(id, request).await,
                Err(_) => Ok(status(StatusCode::NOT_FOUND)),
            }
        } else {
            match (method(&request), format(&request)) {
                (Some(method), Some(format)) => self.message(method, format, request).await,
                _ => self.pass_on(request.map(incoming)).await,
            }
        };
        result.unwrap_or_else(|e| {
            log!("{what} failed: {e}");
            status(StatusCode::BAD_GATEWAY)
        })
    }

    async fn message(
        self: &Arc<Self>,
        method: Method,
        format: Format,
        request: Request<Incoming>,
    ) -> Result<Response<Body>> {
        let bucket = match self.access.get(request.headers().get(AUTHORIZATION)).await {
            Ok(Access::GitHub) => return self.pass_on(request.map(incoming)).await,
            Ok(Access::S3(bucket)) => Ok(bucket),
            Err(e) => Err(e),
        };
        let tolerant =
            request.headers().get(USER_AGENT).is_some_and(|agent| agent.as_bytes().starts_with(b"@actions/"));
        let content = Limited::new(request.into_body(), MAX_MESSAGE).collect().await;
        let content = content.map_err(|e| Error::new(e.to_string()))?.to_bytes();
        let message = match Message::parse(method, format, &content) {
            Ok(message) => message,
            Err(e) => return Ok(failure(StatusCode::BAD_REQUEST, "malformed", &e.to_string())),
        };

        let answer = match method {
            Method::Find => match self.find(bucket, &message).await {
                Ok(answer) => answer,
                Err(e) => {
                    log!("Looking for {} failed: {e}", message.key);
                    Answer::NotFound
                }
            },
            Method::Create => match self.create(bucket, &message).await {
                Ok(Some(answer)) => answer,
                Ok(None) => {
                    return Ok(failure(StatusCode::CONFLICT, "already_exists", "cache entry already exists"));
                }
                Err(e) => {
                    log!("Not saving {}: {e}", message.key);
                    if tolerant {
                        Answer::Refused { message: format!("{DENIED} {e}") }
                    } else {
                        // Without reserving the key, as this may not even be a client of the job
                        Answer::Created { url: self.content_url(self.add(Content::Discarded)?) }
                    }
                }
            },
            Method::Finalize => match self.finalize(bucket, &message).await {
                Ok(answer) => answer,
                Err(e) => {
                    log!("Saving {} failed: {e}", message.key);
                    if tolerant { Answer::Refused { message: e.to_string() } } else { Answer::Finalized { id: 0 } }
                }
            },
        };
        let response = Response::builder().header(CONTENT_TYPE, format.content_type());
        response.body(http::full(answer.write(format))).context(|| "creating the answer".into())
    }

    /// Looks in the branch of the job first, then in the others it may read, for the key first, then the others.
    async fn find(self: &Arc<Self>, bucket: Result<Arc<Bucket>>, message: &Message) -> Result<Answer> {
        let bucket = bucket?;
        let mut keys = vec![&message.key];
        keys.extend(message.restore_keys.iter().filter(|key| **key != message.key));
        let prefixes: Vec<String> = bucket
            .read
            .iter()
            .flat_map(|scope| keys.iter().map(|key| names::prefix(scope, &message.version, key)))
            .collect();
        let lists = try_join_all(prefixes.iter().map(|prefix| self.s3.list(&bucket, prefix))).await?;
        let found = lists.iter().zip(&prefixes).find_map(|(list, prefix)| names::best(list, |o| &o.name, prefix));
        let Some((object, key)) = found.and_then(|object| Some((object, names::key(&object.name)?))) else {
            return Ok(Answer::NotFound);
        };

        self.renew(&bucket, object);
        let id = self.add(Content::Download(bucket.clone(), Arc::new(object.clone())))?;
        log!("Found {key}, {} bytes", object.size);
        Ok(Answer::Found { url: self.content_url(id), key })
    }

    /// In the background, as the job doesn't depend on it. If the VM ends before, the next job does it.
    fn renew(self: &Arc<Self>, bucket: &Arc<Bucket>, object: &Object) {
        let may_write = bucket.write.as_ref().is_some_and(|scope| object.name.starts_with(scope));
        if may_write && object.modified + RENEW_AFTER < time::now_millis() / 1000 {
            let (service, bucket, object) = (self.clone(), bucket.clone(), object.clone());
            tokio::spawn(async move {
                if let Err(e) = service.s3.renew(&bucket, &object).await {
                    log!("Extending the life of an entry failed: {e}");
                }
            });
        }
    }

    /// `None` if there already is an entry with this key: like GitHub's, they never change.
    async fn create(&self, bucket: Result<Arc<Bucket>>, message: &Message) -> Result<Option<Answer>> {
        let bucket = bucket?;
        let scope = bucket.write.as_ref().ok_or_else(|| Error::new("this job may only read caches"))?;
        let prefix = format!("{}/", names::prefix(scope, &message.version, &message.key));
        if !self.s3.list(&bucket, &prefix).await?.is_empty() {
            return Ok(None);
        }
        let object = names::object(scope, &message.version, &message.key, time::now_millis());
        let object = object.ok_or_else(|| Error::new("the key is too long for S3"))?;
        let upload = Upload::new(self.s3.clone(), bucket.clone(), self.buffers.clone(), object);
        self.start(message, Content::Upload(Arc::new(upload)))
    }

    /// `None` if this key is already being saved.
    fn start(&self, message: &Message, content: Content) -> Result<Option<Answer>> {
        let mut uploads = lock(&self.uploads);
        let name = (message.version.clone(), message.key.clone());
        if uploads.contains_key(&name) {
            return Ok(None);
        }
        let id = self.add(content)?;
        uploads.insert(name, id);
        Ok(Some(Answer::Created { url: self.content_url(id) }))
    }

    async fn finalize(&self, bucket: Result<Arc<Bucket>>, message: &Message) -> Result<Answer> {
        // Only for those who may use the caches, although the upload has a bucket of its own
        bucket?;
        let id = lock(&self.uploads).remove(&(message.version.clone(), message.key.clone()));
        let id = id.ok_or_else(|| Error::new("the upload was never started"))?;
        let content = lock(&self.contents).remove(&id);
        if let Some(Content::Upload(upload)) = content {
            let size = upload.finish(message.size).await?;
            log!("Saved {}, {size} bytes", message.key);
        }
        // Clients only print it
        Ok(Answer::Finalized { id: 1 })
    }

    async fn content(&self, id: u128, request: Request<Incoming>) -> Result<Response<Body>> {
        let content = lock(&self.contents).get(&id).cloned();
        match (request.method().as_str(), content) {
            ("GET" | "HEAD", Some(Content::Download(bucket, object))) => self.download(bucket, object, &request),
            ("PUT", Some(Content::Upload(upload))) => {
                // Reported when the upload is finished: here, clients would try again for minutes, or fail
                if let Err(e) = receive(&upload, request).await {
                    log!("Saving {} failed: {e}", upload.object);
                    upload.fail().await;
                }
                Ok(received())
            }
            ("PUT", Some(Content::Discarded)) => {
                let mut body = request.into_body();
                while let Some(frame) = body.frame().await {
                    frame.context(|| "receiving a block".into())?;
                }
                Ok(received())
            }
            _ => Ok(status(StatusCode::NOT_FOUND)),
        }
    }

    fn download(
        &self,
        bucket: Arc<Bucket>,
        object: Arc<Object>,
        request: &Request<Incoming>,
    ) -> Result<Response<Body>> {
        let size = object.size;
        let header = request.headers().get("x-ms-range").or_else(|| request.headers().get(RANGE));
        let mut response = Response::builder()
            .header("accept-ranges", "bytes")
            .header("etag", &object.etag)
            .header(CONTENT_TYPE, "application/octet-stream");
        let range = match header.map(|value| parse_range(value.to_str().unwrap_or_default(), size)) {
            None => 0..size,
            Some(Some(range)) => {
                let content_range = format!("bytes {}-{}/{size}", range.start, range.end - 1);
                response = response.status(StatusCode::PARTIAL_CONTENT).header(CONTENT_RANGE, content_range);
                range
            }
            Some(None) => return Ok(status(StatusCode::RANGE_NOT_SATISFIABLE)),
        };
        response = response.header(CONTENT_LENGTH, range.end - range.start);
        let body = if request.method() == hyper::Method::HEAD {
            http::full("")
        } else {
            self.downloads.stream(bucket, object, range)
        };
        response.body(body).context(|| "creating the answer".into())
    }

    async fn pass_on(&self, mut request: Request<Body>) -> Result<Response<Body>> {
        let path = request.uri().path_and_query().map_or("/", |path| path.as_str());
        *request.uri_mut() = format!("{}{path}", self.github).parse::<Uri>().context(|| "address".into())?;
        // Set for the new address by the client
        request.headers_mut().remove(HOST);
        request.headers_mut().remove(CONNECTION);
        *request.version_mut() = hyper::Version::HTTP_11;
        let mut response = self.client.send(request).await?;
        response.headers_mut().remove(CONNECTION);
        Ok(response.map(incoming))
    }

    fn add(&self, content: Content) -> Result<u128> {
        let mut bytes = [0; 16];
        rand::fill(&mut bytes).map_err(|_| Error::new("no random numbers"))?;
        let id = u128::from_ne_bytes(bytes);
        lock(&self.contents).insert(id, content);
        Ok(id)
    }

    fn content_url(&self, id: u128) -> String {
        // sccache refuses addresses without the signature that GitHub's always have
        format!("{}{CONTENT}{id:032x}?sig=none", self.url)
    }
}

/// See [Put Blob](https://learn.microsoft.com/en-us/rest/api/storageservices/put-blob),
/// [Put Block](https://learn.microsoft.com/en-us/rest/api/storageservices/put-block) and
/// [Put Block List](https://learn.microsoft.com/en-us/rest/api/storageservices/put-block-list).
async fn receive(upload: &Upload, request: Request<Incoming>) -> Result<()> {
    let query = request.uri().query().unwrap_or_default().to_owned();
    let parameter = |name: &str| {
        let value = query.split('&').find_map(|p| p.split_once('=').filter(|(n, _)| *n == name))?.1;
        // Ids are Base64, whose + may arrive as it is
        xml::decode_url(&value.replace('+', "%2B"))
    };
    if parameter("comp").as_deref() == Some("blocklist") {
        let content = Limited::new(request.into_body(), MAX_MESSAGE).collect().await;
        let content = content.map_err(|e| Error::new(e.to_string()))?.to_bytes();
        let list = std::str::from_utf8(&content).context(|| "list of blocks".into())?;
        return upload.block_list(&xml::elements(list, "Latest")).await;
    }
    let size = request.headers().get(CONTENT_LENGTH).and_then(|value| value.to_str().ok()?.parse().ok());
    let size = size.ok_or_else(|| Error::new("the size of the block is missing"))?;
    match parameter("comp").as_deref() {
        Some("block") => {
            let id = parameter("blockid").ok_or_else(|| Error::new("the id of the block is missing"))?;
            upload.block(&id, request.into_body(), size).await
        }
        None => upload.whole(request.into_body(), size).await,
        Some(other) => Err(Error::new(format!("unknown operation {other}"))),
    }
}

fn received() -> Response<Body> {
    let mut response = status(StatusCode::CREATED);
    // Azure's clients read these without checking whether they exist
    for (name, value) in
        [("x-ms-request-id", "1"), ("etag", "\"1\""), ("last-modified", "Thu, 01 Jan 1970 00:00:00 GMT")]
    {
        response.headers_mut().insert(name, value.parse().expect("a valid header"));
    }
    response
}

fn method<B>(request: &Request<B>) -> Option<Method> {
    match request.uri().path().strip_prefix(SERVICE)? {
        "CreateCacheEntry" => Some(Method::Create),
        "FinalizeCacheEntryUpload" => Some(Method::Finalize),
        "GetCacheEntryDownloadURL" => Some(Method::Find),
        _ => None,
    }
}

fn format<B>(request: &Request<B>) -> Option<Format> {
    let content_type = request.headers().get(CONTENT_TYPE)?.to_str().ok()?;
    match content_type.split(';').next()?.trim() {
        "application/json" => Some(Format::Json),
        "application/protobuf" => Some(Format::Protobuf),
        _ => None,
    }
}

/// In the format of GitHub's service.
fn failure(status: StatusCode, code: &str, message: &str) -> Response<Body> {
    let body = serde_json::json!({"code": code, "msg": message}).to_string();
    let mut response = Response::new(http::full(body));
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, "application/json".parse().expect("a valid header"));
    response
}

fn status(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(http::full(""));
    *response.status_mut() = status;
    response
}

fn incoming(body: Incoming) -> Body {
    body.map_err(|e| Error::new(e.to_string())).boxed_unsync()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
