//! The whole agent, with stand-ins for S3, the console and GitHub.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sprinters_agent::access::Provider;
use sprinters_agent::error::Error;
use sprinters_agent::http::{self, Body, Client};
use sprinters_agent::s3::S3;
use sprinters_agent::service::Service;
use sprinters_agent::xml;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const MIB: usize = 1024 * 1024;
const OWN: &str = "cache/1/refs%2Fpull%2F5/";
const MAIN: &str = "cache/1/refs%2Fheads%2Fmain/";
const LONG_AGO: &str = "2026-01-01T00:00:00.000Z";
const FUTURE: &str = "2999-01-01T00:00:00.000Z";
const GITHUB_CLIENT: &str = "@actions/cache-5.0.0";
/// A token of GitHub, signed with a key made only for this file, and that key.
const JOB_TOKEN: &str = include_str!("clients/job-token.json");
const DOCKER_CLIENT: &str = "Go-http-client/1.1";

/// Everything the agent talks to.
#[derive(Default)]
struct World {
    objects: BTreeMap<String, (Bytes, &'static str)>,
    uploads: HashMap<String, BTreeMap<u32, Bytes>>,
    /// How many of the next requests S3 refuses.
    refused: usize,
    /// Requests to S3, without those that were refused.
    requests: Vec<String>,
    /// The answers of the console. The last one is repeated.
    answers: Vec<(u16, String)>,
    asked: usize,
    /// Whether GitHub's keys can't be reached.
    keys_down: bool,
}

struct Agent {
    client: Client,
    url: String,
    world: Arc<Mutex<World>>,
}

struct Answer {
    status: u16,
    headers: hyper::HeaderMap,
    body: Bytes,
}

impl Agent {
    async fn start(answers: Vec<(u16, String)>) -> Self {
        let world = Arc::new(Mutex::new(World { answers, ..World::default() }));
        let backend = start_backend(world.clone()).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = Client::new();
        let access =
            Provider::new(client.clone(), format!("http://{backend}/console"), format!("http://{backend}/keys"));
        let s3 = S3::new(client.clone(), Some(backend.clone()));
        let github = format!("http://{backend}/github");
        let service = Service::new(access, client.clone(), s3, url.clone(), github);
        tokio::spawn(sprinters_agent::serve(listener, Arc::new(service)));
        Self { client, url, world }
    }

    async fn with_bucket() -> Self {
        Self::start(vec![s3_answer(Some(OWN), 3600)]).await
    }

    fn world<T>(&self, action: impl FnOnce(&mut World) -> T) -> T {
        action(&mut self.world.lock().unwrap())
    }

    async fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: impl Into<Bytes>) -> Answer {
        let body = body.into();
        let mut request = Request::builder().method(method).uri(url).header("content-length", body.len());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let (parts, body) = self.client.send(request.body(http::full(body)).unwrap()).await.unwrap().into_parts();
        Answer { status: parts.status.as_u16(), headers: parts.headers, body: body.collect().await.unwrap().to_bytes() }
    }

    async fn call(&self, agent: &str, method: &str, message: Value) -> (u16, Value) {
        let url = format!("{}/twirp/github.actions.results.api.v1.CacheService/{method}", self.url);
        let headers =
            [("content-type", "application/json"), ("user-agent", agent), ("authorization", &authorization())];
        let answer = self.send("POST", &url, &headers, message.to_string()).await;
        (answer.status, serde_json::from_slice(&answer.body).unwrap())
    }

    async fn create(&self, agent: &str, key: &str) -> String {
        let (status, answer) = self.call(agent, "CreateCacheEntry", json!({"key": key, "version": "v"})).await;
        assert_eq!((status, &answer["ok"]), (200, &Value::Bool(true)), "{answer}");
        answer["signed_upload_url"].as_str().unwrap().to_owned()
    }

    async fn finalize(&self, agent: &str, key: &str, size: usize) -> Value {
        let message = json!({"key": key, "version": "v", "size_bytes": size.to_string()});
        self.call(agent, "FinalizeCacheEntryUpload", message).await.1
    }

    async fn find(&self, key: &str, restore_keys: &[&str]) -> Option<(String, String)> {
        let message = json!({"key": key, "restore_keys": restore_keys, "version": "v"});
        let (status, answer) = self.call(GITHUB_CLIENT, "GetCacheEntryDownloadURL", message).await;
        assert_eq!(status, 200);
        let text = |name: &str| answer[name].as_str().unwrap().to_owned();
        answer["ok"].as_bool().unwrap().then(|| (text("matched_key"), text("signed_download_url")))
    }

    async fn put_blocks(&self, url: &str, blocks: &[(String, Bytes)], order: &[usize]) {
        for i in order {
            let (id, block) = &blocks[*i];
            let url = format!("{url}&comp=block&blockid={}", id.replace('+', "%2B").replace('=', "%3D"));
            assert_eq!(self.send("PUT", &url, &[], block.clone()).await.status, 201);
        }
        let ids: Vec<&str> = blocks.iter().map(|(id, _)| id.as_str()).collect();
        let list = format!("<BlockList><Latest>{}</Latest></BlockList>", ids.join("</Latest><Latest>"));
        assert_eq!(self.send("PUT", &format!("{url}&comp=blocklist"), &[], list).await.status, 201);
    }

    async fn save_blocks(&self, key: &str, blocks: &[(String, Bytes)], order: &[usize]) {
        let url = self.create(GITHUB_CLIENT, key).await;
        self.put_blocks(&url, blocks, order).await;
        let size = blocks.iter().map(|(_, block)| block.len()).sum();
        assert_eq!(self.finalize(GITHUB_CLIENT, key, size).await["ok"], true);
        let (_, url) = self.find(key, &[]).await.unwrap();
        let answer = self.send("GET", &url, &[], "").await;
        let expected: Vec<u8> = blocks.iter().flat_map(|(_, block)| block.iter().copied()).collect();
        assert!(answer.body == expected, "{key}: other content, {} bytes", answer.body.len());
    }

    fn add(&self, name: &str, content: impl Into<Bytes>, modified: &'static str) {
        self.world(|w| w.objects.insert(name.to_owned(), (content.into(), modified)));
    }

    fn requests(&self, method: &str) -> usize {
        self.world(|w| w.requests.iter().filter(|r| r.starts_with(method)).count())
    }
}

fn s3_answer(write: Option<&str>, seconds: u64) -> (u16, String) {
    let answer = json!({
        "cache": "s3", "bucket": "b", "region": "eu-central-1", "read": [OWN, MAIN], "write": write,
        "access_key_id": "i", "secret_access_key": "s", "session_token": "t",
        "expires_at": sprinters_agent::time::now_millis() / 1000 + seconds
    });
    (200, answer.to_string())
}

fn job_token() -> String {
    serde_json::from_str::<Value>(JOB_TOKEN).unwrap()["token"].as_str().unwrap().to_owned()
}

fn authorization() -> String {
    format!("Bearer {}", job_token())
}

/// The console must never get the signature of the token.
fn assert_proven(request: &Request<Bytes>) {
    let token = job_token();
    let (content, signature) = token.rsplit_once('.').unwrap();
    let message: Value = serde_json::from_slice(request.body()).unwrap();
    assert_eq!(message["job_token"], content);
    assert_eq!(URL_SAFE_NO_PAD.decode(message["proof"].as_str().unwrap()).unwrap().len(), 32 + 16 * 256);
    let everything = format!("{:?} {message}", request.headers());
    assert!(!everything.contains(signature));
}

async fn start_backend(world: Arc<Mutex<World>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let world = world.clone();
            tokio::spawn(async move {
                let handler = service_fn(|request: Request<Incoming>| {
                    let world = world.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body.collect().await.unwrap().to_bytes();
                        Ok::<_, Error>(answer(&world, &Request::from_parts(parts, body)))
                    }
                });
                _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), handler).await;
            });
        }
    });
    address
}

fn answer(world: &Mutex<World>, request: &Request<Bytes>) -> Response<Body> {
    let mut world = world.lock().unwrap();
    let path = request.uri().path_and_query().unwrap().as_str();
    let (status, body) = if path == "/console" {
        assert_proven(request);
        let answer = world.answers[world.asked.min(world.answers.len() - 1)].clone();
        world.asked += 1;
        (answer.0, answer.1.into())
    } else if path == "/keys" && world.keys_down {
        (503, Bytes::new())
    } else if path == "/keys" {
        let mut keys: Value = serde_json::from_str(JOB_TOKEN).unwrap();
        // Of another kind
        keys["keys"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"kty": "EC", "kid": "ec", "crv": "P-256", "x": "AA", "y": "AA"}));
        (200, keys.to_string().into())
    } else if let Some(path) = path.strip_prefix("/github") {
        let host = request.headers()["host"].to_str().unwrap();
        assert!(host.starts_with("127.0.0.1:"));
        let answer = format!("{} {path} {}", request.method(), String::from_utf8_lossy(request.body()));
        (200, answer.into())
    } else if world.refused > 0 {
        world.refused -= 1;
        (503, "<Error><Code>SlowDown</Code></Error>".into())
    } else {
        world.requests.push(format!("{} {path}", request.method()));
        s3(&mut world, request)
            .unwrap_or_else(|(status, code)| (status, format!("<Error><Code>{code}</Code></Error>").into()))
    };
    Response::builder().status(status).header("etag", "\"e\"").body(http::full(body)).unwrap()
}

/// Like the real one as far as the agent depends on it.
fn s3(world: &mut World, request: &Request<Bytes>) -> Result<(u16, Bytes), (u16, &'static str)> {
    let name = xml::decode_url(&request.uri().path()[1..]).unwrap();
    let query: HashMap<String, String> = request
        .uri()
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(name, value)| (name.to_owned(), xml::decode_url(value).unwrap()))
        .collect();
    let header = |name| request.headers().get(name).map(|v: &hyper::header::HeaderValue| v.to_str().unwrap());
    let upload = query.get("uploadId");
    match request.method().as_str() {
        "GET" if name.is_empty() => {
            // Small pages, so that all of them have to be read
            let after = query.get("continuation-token").cloned().unwrap_or_default();
            let found: Vec<_> =
                world.objects.iter().filter(|(n, _)| n.starts_with(&query["prefix"]) && **n > after).collect();
            let mut xml = String::new();
            for (name, (content, modified)) in found.iter().take(2) {
                let (name, size) = (sprinters_agent::sign::encode(name, true), content.len());
                _ = write!(
                    xml,
                    "<Contents><Key>{name}</Key><LastModified>{modified}</LastModified>\
                     <ETag>&quot;e&quot;</ETag><Size>{size}</Size></Contents>"
                );
            }
            if found.len() > 2 {
                _ = write!(xml, "<NextContinuationToken>{}</NextContinuationToken>", found[1].0);
            }
            Ok((200, xml.into()))
        }
        "GET" => {
            let (content, _) = world.objects.get(&name).ok_or((404, "NoSuchKey"))?;
            let (start, end) = header("range").unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
            Ok((206, content.slice(start.parse::<usize>().unwrap()..=end.parse::<usize>().unwrap())))
        }
        "PUT" if header("x-amz-copy-source").is_some() => {
            assert_eq!(header("x-amz-metadata-directive"), Some("REPLACE"));
            world.objects.get_mut(&name).ok_or((404, "NoSuchKey"))?.1 = FUTURE;
            Ok((200, "<CopyObjectResult></CopyObjectResult>".into()))
        }
        "PUT" => {
            if let Some(id) = upload {
                let parts = world.uploads.get_mut(id).ok_or((404, "NoSuchUpload"))?;
                parts.insert(query["partNumber"].parse().unwrap(), request.body().clone());
            } else {
                world.objects.insert(name, (request.body().clone(), FUTURE));
            }
            Ok((200, Bytes::new()))
        }
        "POST" if query.contains_key("uploads") => {
            let id = format!("upload+{}", world.uploads.len());
            world.uploads.insert(id.clone(), BTreeMap::new());
            Ok((200, format!("<UploadId>{id}</UploadId>").into()))
        }
        "POST" => {
            let parts = world.uploads.remove(upload.unwrap()).ok_or((404, "NoSuchUpload"))?;
            let listed = xml::elements(std::str::from_utf8(request.body()).unwrap(), "PartNumber").len();
            let too_small = parts.values().rev().skip(1).any(|part| part.len() < 5 * MIB);
            if listed != parts.len() || too_small {
                // Like the real S3, which has already started its answer by then
                return Ok((200, "<?xml version=\"1.0\"?><Error><Code>EntityTooSmall</Code></Error>".into()));
            }
            let content: Vec<u8> = parts.into_values().flatten().collect();
            world.objects.insert(name, (content.into(), FUTURE));
            Ok((200, Bytes::new()))
        }
        "DELETE" => {
            world.uploads.remove(upload.unwrap());
            Ok((204, Bytes::new()))
        }
        _ => Err((405, "MethodNotAllowed")),
    }
}

/// Content that differs everywhere, so that mixed up parts are noticed.
fn content(seed: usize, size: usize) -> Bytes {
    (0..size.div_ceil(8)).flat_map(|i| (seed * 1_000_003 + i * 2_654_435_761).to_le_bytes()).take(size).collect()
}

fn github_block(position: usize, size: usize) -> (String, Bytes) {
    (STANDARD.encode(format!("{}{position:012}", "a".repeat(36))), content(position, size))
}

fn docker_block(position: usize, size: usize) -> (String, Bytes) {
    let mut id = [7; 64];
    id[16..20].copy_from_slice(&u32::try_from(position).unwrap().to_be_bytes());
    (STANDARD.encode(id), content(position, size))
}

#[tokio::test(flavor = "multi_thread")]
async fn small_file_in_one_request() {
    let agent = Agent::with_bucket().await;
    let url = agent.create(GITHUB_CLIENT, "npm|1").await;
    assert_eq!(agent.send("PUT", &url, &[], "hello").await.status, 201);
    assert_eq!(agent.find("npm|1", &[]).await, None, "not before it is finished");
    assert_eq!(agent.finalize(GITHUB_CLIENT, "npm|1", 5).await["ok"], true);

    let (key, url) = agent.find("npm|1", &[]).await.unwrap();
    assert_eq!(key, "npm|1");
    let answer = agent.send("GET", &url, &[], "").await;
    assert_eq!((answer.status, &answer.body[..]), (200, &b"hello"[..]));
    let name = agent.world(|w| w.objects.keys().next().unwrap().clone());
    assert!(name.starts_with(&format!("{OWN}v/npm%7C1/")), "{name}");
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_file() {
    let agent = Agent::with_bucket().await;
    let url = agent.create(DOCKER_CLIENT, "empty").await;
    assert_eq!(agent.send("PUT", &url, &[], "").await.status, 201);
    assert_eq!(agent.finalize(DOCKER_CLIENT, "empty", 0).await["ok"], true);
    let (_, url) = agent.find("empty", &[]).await.unwrap();
    assert_eq!(agent.send("GET", &url, &[], "").await.body.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn blocks_of_all_clients() {
    let agent = Agent::with_bucket().await;
    let github: Vec<_> = [(0, 64 * MIB), (1, 64 * MIB), (2, 3)].map(|(i, size)| github_block(i, size)).into();
    agent.save_blocks("github", &github, &[2, 1, 0]).await;

    let docker: Vec<_> = (0..20).map(|i| docker_block(i, if i == 19 { 100 } else { MIB })).collect();
    let mixed = [3, 0, 1, 2, 9, 8, 7, 6, 5, 4, 19, 10, 12, 11, 13, 15, 14, 16, 18, 17];
    agent.save_blocks("docker", &docker, &mixed).await;

    let one: Vec<_> = vec![docker_block(0, 100)];
    agent.save_blocks("one", &one, &[0]).await;

    let other: Vec<_> = (0..3).map(|i| (format!("other{i}"), content(i, 6 * MIB))).collect();
    agent.save_blocks("other", &other, &[0, 1, 2]).await;
    assert_eq!(agent.world(|w| w.uploads.len()), 0, "none is left behind");
}

#[tokio::test(flavor = "multi_thread")]
async fn whole_large_file_and_ranges() {
    let agent = Agent::with_bucket().await;
    let file = content(1, 30 * MIB + 5);
    let url = agent.create(DOCKER_CLIENT, "large").await;
    assert_eq!(agent.send("PUT", &url, &[], file.clone()).await.status, 201);
    assert_eq!(agent.finalize(DOCKER_CLIENT, "large", file.len()).await["ok"], true);

    let (_, url) = agent.find("large", &[]).await.unwrap();
    assert!(agent.send("GET", &url, &[], "").await.body == file);
    let start = 9 * MIB + 1;
    for (name, range, expected) in [
        ("range", format!("bytes={start}-"), file.slice(start..)),
        ("x-ms-range", "bytes=10-19".to_owned(), file.slice(10..20)),
    ] {
        let answer = agent.send("GET", &url, &[(name, &range)], "").await;
        assert_eq!(answer.status, 206);
        assert!(answer.body == expected, "{range}");
    }
    let answer = agent.send("HEAD", &url, &[], "").await;
    assert_eq!(answer.headers["content-length"], file.len().to_string());
    assert_eq!(agent.send("GET", &url, &[("range", "bytes=99999999-")], "").await.status, 416);
}

#[tokio::test(flavor = "multi_thread")]
async fn own_branch_first_then_newest() {
    let agent = Agent::with_bucket().await;
    let entry = |scope: &str, key: &str, time: u32| format!("{scope}v/{key}/17985859{time:05}");
    for name in [entry(MAIN, "npm-a", 9), entry(MAIN, "npm-b", 8), entry(MAIN, "npm-c", 7), entry(OWN, "npm-old", 1)] {
        agent.add(&name, "x", FUTURE);
    }
    let find = async |key, restore_keys: &[&str]| agent.find(key, restore_keys).await.map(|(key, _)| key);
    assert_eq!(find("npm-b", &[]).await.as_deref(), Some("npm-b"), "another branch the job may read");
    assert_eq!(find("npm-x", &["npm-"]).await.as_deref(), Some("npm-old"), "its own branch first");
    assert_eq!(find("npm-x", &["yarn", "npm-a"]).await.as_deref(), Some("npm-a"));
    assert_eq!(find("npm-x", &[]).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn entries_are_never_overwritten() {
    let agent = Agent::with_bucket().await;
    agent.add(&format!("{OWN}v/a/1798585900000"), "x", FUTURE);
    agent.add(&format!("{MAIN}v/b/1798585900000"), "x", FUTURE);
    let create = async |key| agent.call(DOCKER_CLIENT, "CreateCacheEntry", json!({"key": key, "version": "v"})).await;
    let (status, answer) = create("a").await;
    assert_eq!((status, &answer["code"]), (409, &json!("already_exists")));
    assert_eq!(create("b").await.0, 200, "it is in another branch");
    assert_eq!(create("b").await.0, 409, "it is being saved");
    assert_eq!(create("a-").await.0, 200, "another key");
}

#[tokio::test(flavor = "multi_thread")]
async fn renewed_once_a_day_if_the_job_may_write_it() {
    let agent = Agent::with_bucket().await;
    let names = [("old", OWN), ("new", OWN), ("main", MAIN)].map(|(k, s)| format!("{s}v/{k}/1798585900000"));
    for (name, modified) in names.iter().zip([LONG_AGO, FUTURE, LONG_AGO]) {
        agent.add(name, "x", modified);
    }
    for key in ["old", "new", "main"] {
        assert!(agent.find(key, &[]).await.is_some());
    }
    for _ in 0..100 {
        if agent.requests("PUT") > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(agent.requests("PUT"), 1);
    assert_eq!(agent.world(|w| w.objects[&names[0]].1), FUTURE);
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_requests_are_repeated() {
    let agent = Agent::with_bucket().await;
    agent.world(|w| w.refused = 3);
    let blocks: Vec<_> = vec![github_block(0, 20 * MIB)];
    agent.save_blocks("key", &blocks, &[0]).await;
    assert_eq!(agent.world(|w| w.refused), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn problems_never_fail_a_build() {
    let agent = Agent::with_bucket().await;
    agent.world(|w| w.refused = usize::MAX);
    assert_eq!(agent.find("key", &[]).await, None);

    let (_, answer) = agent.call(GITHUB_CLIENT, "CreateCacheEntry", json!({"key": "a", "version": "v"})).await;
    assert_eq!(answer["ok"], false);
    assert!(answer["message"].as_str().unwrap().starts_with("cache write denied:"), "{answer}");

    let url = agent.create(DOCKER_CLIENT, "b").await;
    assert_eq!(agent.send("PUT", &url, &[], content(1, 9 * MIB)).await.status, 201);
    assert_eq!(agent.finalize(DOCKER_CLIENT, "b", 9 * MIB).await["ok"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn problems_during_an_upload_never_fail_a_build() {
    let agent = Agent::with_bucket().await;
    let url = agent.create(DOCKER_CLIENT, "key").await;
    agent.world(|w| w.refused = usize::MAX);
    let blocks: Vec<_> = (0..10).map(|i| docker_block(i, MIB)).collect();
    agent.put_blocks(&url, &blocks, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]).await;
    assert_eq!(agent.finalize(DOCKER_CLIENT, "key", 10 * MIB).await["ok"], true);
    agent.world(|w| w.refused = 0);
    assert_eq!(agent.find("key", &[]).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn incomplete_uploads_are_not_kept() {
    let agent = Agent::with_bucket().await;
    let url = agent.create(GITHUB_CLIENT, "key").await;
    let (id, block) = github_block(1, 10 * MIB);
    assert_eq!(agent.send("PUT", &format!("{url}&comp=block&blockid={id}"), &[], block).await.status, 201);
    assert_eq!(agent.finalize(GITHUB_CLIENT, "key", 74 * MIB).await["ok"], false);
    assert_eq!(agent.world(|w| (w.objects.len(), w.uploads.len())), (0, 0));

    let url = agent.create(GITHUB_CLIENT, "key").await;
    assert_eq!(agent.send("PUT", &url, &[], "abc").await.status, 201);
    assert_eq!(agent.finalize(GITHUB_CLIENT, "key", 4).await["ok"], false, "another size");
    assert_eq!(agent.world(|w| w.objects.len()), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_that_may_only_read() {
    let agent = Agent::start(vec![s3_answer(None, 3600)]).await;
    agent.add(&format!("{MAIN}v/a/1798585900000"), "x", LONG_AGO);
    assert!(agent.find("a", &[]).await.is_some());
    let (_, answer) = agent.call(GITHUB_CLIENT, "CreateCacheEntry", json!({"key": "b", "version": "v"})).await;
    assert_eq!(answer["message"], "cache write denied: this job may only read caches");
    let url = agent.create(DOCKER_CLIENT, "b").await;
    assert_eq!(agent.send("PUT", &url, &[], "x").await.status, 201);
    assert_eq!(agent.finalize(DOCKER_CLIENT, "b", 1).await["ok"], true);
    assert_eq!((agent.requests("PUT"), agent.requests("POST")), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_bucket_everything_goes_to_github() {
    let agent =
        Agent::start(vec![(425, String::new()), (200, r#"{"cache":"github","reason":"none"}"#.to_owned())]).await;
    let path = "/twirp/github.actions.results.api.v1.CacheService/CreateCacheEntry";
    let authorization = authorization();
    let headers = [("content-type", "application/json"), ("authorization", authorization.as_str())];
    for _ in 0..2 {
        let answer = agent.send("POST", &format!("{}{path}", agent.url), &headers, r#"{"key":"k"}"#).await;
        assert_eq!(answer.body, format!(r#"POST {path} {{"key":"k"}}"#));
    }
    assert_eq!(agent.world(|w| w.asked), 2, "asked again until the console knew the VM, then never again");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_token_nothing_is_decided() {
    let agent = Agent::with_bucket().await;
    let url = format!("{}/twirp/github.actions.results.api.v1.CacheService/GetCacheEntryDownloadURL", agent.url);
    let answer =
        agent.send("POST", &url, &[("content-type", "application/json")], r#"{"key":"a","version":"v"}"#).await;
    assert_eq!(answer.status, 200);
    assert_eq!(serde_json::from_slice::<Value>(&answer.body).unwrap()["ok"], false);
    assert_eq!(agent.world(|w| w.asked), 0);
    agent.add(&format!("{OWN}v/a/1798585900000"), "x", FUTURE);
    assert!(agent.find("a", &[]).await.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_github_did_not_sign_is_never_sent() {
    let agent = Agent::with_bucket().await;
    let url = format!("{}/twirp/github.actions.results.api.v1.CacheService/GetCacheEntryDownloadURL", agent.url);
    let forged = format!("{}AAAA", &authorization()[..authorization().len() - 4]);
    let headers = [("content-type", "application/json"), ("authorization", forged.as_str())];
    let request = agent.send("POST", &url, &headers, r#"{"key":"a","version":"v"}"#);
    _ = tokio::time::timeout(std::time::Duration::from_secs(2), request).await;
    assert_eq!(agent.world(|w| w.asked), 0);
}

/// E.g. a container of the job, which has no token but can reach the agent.
#[tokio::test(flavor = "multi_thread")]
async fn others_on_the_vm_get_no_access() {
    let agent = Agent::with_bucket().await;
    agent.add(&format!("{OWN}v/a/1798585900000"), "x", FUTURE);
    let upload = agent.create(GITHUB_CLIENT, "new").await;
    assert_eq!(agent.send("PUT", &upload, &[("x-ms-blob-type", "BlockBlob")], "good").await.status, 201);

    let service = format!("{}/twirp/github.actions.results.api.v1.CacheService", agent.url);
    let forged = format!("{}AAAA", &authorization()[..authorization().len() - 4]);
    for token in [None, Some("Bearer x"), Some(forged.as_str())] {
        for client in [GITHUB_CLIENT, DOCKER_CLIENT] {
            let mut headers = vec![("content-type", "application/json"), ("user-agent", client)];
            headers.extend(token.map(|token| ("authorization", token)));
            for (method, message) in [
                ("GetCacheEntryDownloadURL", r#"{"key":"a","version":"v"}"#),
                ("CreateCacheEntry", r#"{"key":"b","version":"v"}"#),
                ("FinalizeCacheEntryUpload", r#"{"key":"new","version":"v","size_bytes":"4"}"#),
            ] {
                let answer = agent.send("POST", &format!("{service}/{method}"), &headers, message).await;
                if token.is_some() {
                    let expected = format!("POST /twirp/github.actions.results.api.v1.CacheService/{method} {message}");
                    assert_eq!(answer.body, expected, "GitHub refuses it");
                } else if client == GITHUB_CLIENT {
                    assert_eq!(serde_json::from_slice::<Value>(&answer.body).unwrap()["ok"], false, "{method}");
                }
            }
        }
    }
    for id in ["1", "0", "x", "", &"0".repeat(32)] {
        assert_eq!(agent.send("GET", &format!("{}/sprinters-cache/{id}", agent.url), &[], "").await.status, 404);
    }
    assert_eq!(agent.world(|w| w.asked), 1);
    // The job itself isn't affected
    assert_eq!(agent.finalize(GITHUB_CLIENT, "new", 4).await["ok"], true);
    agent.create(DOCKER_CLIENT, "b").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn others_on_the_vm_decide_nothing_for_the_job() {
    let agent = Agent::with_bucket().await;
    agent.add(&format!("{OWN}v/a/1798585900000"), "x", FUTURE);
    let url = format!("{}/twirp/github.actions.results.api.v1.CacheService/GetCacheEntryDownloadURL", agent.url);
    let headers = [("content-type", "application/json"), ("authorization", "Bearer x")];
    agent.send("POST", &url, &headers, r#"{"key":"a","version":"v"}"#).await;
    assert!(agent.find("a", &[]).await.is_some(), "the job uses S3");
}

#[tokio::test(flavor = "multi_thread")]
async fn artifacts_go_to_github() {
    let agent = Agent::with_bucket().await;
    let path = "/twirp/github.actions.results.api.v1.ArtifactService/CreateArtifact?a=b%20c";
    let answer =
        agent.send("POST", &format!("{}{path}", agent.url), &[("content-type", "application/json")], "x").await;
    assert_eq!(answer.body, format!("POST {path} x"));
    assert_eq!(agent.world(|w| w.asked), 0);
}

/// E.g. that of another job, which is signed by GitHub, too.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_the_console_refuses_decides_nothing() {
    let agent = Agent::start(vec![(403, String::new()), s3_answer(Some(OWN), 3600)]).await;
    agent.add(&format!("{OWN}v/a/1798585900000"), "x", FUTURE);
    let path = "/twirp/github.actions.results.api.v1.CacheService/GetCacheEntryDownloadURL";
    let authorization = authorization();
    let headers = [("content-type", "application/json"), ("authorization", authorization.as_str())];
    let message = r#"{"key":"a","version":"v"}"#;
    let answer = agent.send("POST", &format!("{}{path}", agent.url), &headers, message).await;
    assert_eq!(answer.body, format!("POST {path} {message}"));
    assert_eq!(agent.world(|w| w.asked), 1, "asking again wouldn't help");
    assert!(agent.find("a", &[]).await.is_some(), "the job uses S3");
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_still_valid_are_used_without_waiting() {
    let agent = Agent::start(vec![s3_answer(Some(OWN), 60)]).await;
    agent.add(&format!("{OWN}v/a/1798585900000"), "x", FUTURE);
    assert!(agent.find("a", &[]).await.is_some());
    agent.world(|w| w.keys_down = true);
    let found = tokio::time::timeout(std::time::Duration::from_secs(5), agent.find("a", &[])).await;
    assert!(found.expect("doesn't wait for GitHub's keys").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_are_renewed_in_time() {
    let agent = Agent::start(vec![s3_answer(Some(OWN), 60), (500, String::new()), s3_answer(Some(OWN), 3600)]).await;
    for asked in [1, 2, 3, 3] {
        agent.find("key", &[]).await;
        assert_eq!(agent.world(|w| w.asked), asked);
    }
}
