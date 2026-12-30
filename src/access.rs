//! Where this job's cache is, and the credentials for it. Both come from the console, which limits them to the caches the
//! job may read and write. It learns these from the token GitHub gave the job (see `token.rs`).

use crate::error::{Context, Error, Result};
use crate::sign::Keys;
use crate::{http, log, time, token};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request, StatusCode};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, timeout};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_WAIT: Duration = Duration::from_millis(500);
/// How long the first use of the cache tries to reach the console.
const FIRST_DEADLINE: Duration = Duration::from_secs(20);
/// Credentials are renewed this long before they expire, so that a started transfer can still finish.
const RENEW_BEFORE_MILLIS: u64 = 10 * 60 * 1000;

#[derive(Clone)]
pub struct Bucket {
    pub name: String,
    pub region: String,
    /// The start of the names of all entries this job may read, in the order in which they are searched.
    pub read: Vec<String>,
    /// The start of the names of all entries this job may write. Pull requests from forks may not write at all.
    pub write: Option<String>,
    pub keys: Keys,
    pub ipv6: bool,
    expires_at_millis: u64,
}

#[derive(Clone)]
pub enum Access {
    S3(Arc<Bucket>),
    /// The job uses GitHub's own cache, as there is no usable bucket.
    GitHub,
}

/// What the console answers.
#[derive(Deserialize)]
#[serde(tag = "cache", rename_all = "lowercase")]
enum Answer {
    S3 {
        bucket: String,
        region: String,
        read: Vec<String>,
        write: Option<String>,
        access_key_id: String,
        secret_access_key: String,
        session_token: Option<String>,
        /// Unix time in seconds.
        expires_at: u64,
    },
    GitHub {
        reason: String,
    },
}

enum Attempt {
    Done(Access),
    /// The console hasn't recorded this VM yet.
    NotYet,
    /// E.g. as the token is that of another job.
    Refused,
}

struct Known {
    access: Access,
    /// The header with the token for which the console gave access.
    authorization: HeaderValue,
}

impl Known {
    fn is_for(&self, authorization: &HeaderValue) -> bool {
        verify_slices_are_equal(self.authorization.as_bytes(), authorization.as_bytes()).is_ok()
    }
}

pub struct Provider {
    client: http::Client,
    url: String,
    keys_url: String,
    current: Mutex<Option<Known>>,
}

impl Provider {
    /// `keys_url` is where GitHub publishes the keys with which it signs the tokens of jobs.
    pub fn new(client: http::Client, url: String, keys_url: String) -> Self {
        Self { client, url, keys_url, current: Mutex::new(None) }
    }

    /// Whether S3 or GitHub's cache is used is decided once, by the first request with a token GitHub signed, so that a job
    /// never mixes both.
    ///
    /// `authorization` is the header with the token of the job. Only those who have it may use the caches, as with GitHub's:
    /// other programs on the VM, e.g. in a container, can reach the agent too.
    pub async fn get(&self, authorization: Option<&HeaderValue>) -> Result<Access> {
        let authorization = authorization.ok_or_else(|| Error::new("the token of the job is missing"))?;
        let deadline = {
            let current = self.current.lock().await;
            if let Some(access) = Self::known(current.as_ref(), authorization) {
                return Ok(access);
            }
            // Credentials being renewed still work, so there is no need to wait
            if current.is_none() { FIRST_DEADLINE } else { Duration::ZERO }
        };

        let start = Instant::now();
        // Not while holding the lock, or others could stop the job from using the cache by sending invalid tokens
        let proof = loop {
            match self.prove(authorization).await {
                Ok(Some(proof)) => break Ok(proof),
                // Decides nothing for the job: GitHub checks the token itself
                Ok(None) => return Ok(Access::GitHub),
                Err(e) if start.elapsed() >= deadline => break Err(e),
                Err(_) => sleep(RETRY_WAIT).await,
            }
        };

        // Held while asking the console, so that parallel requests ask only once
        let mut current = self.current.lock().await;
        if let Some(access) = Self::known(current.as_ref(), authorization) {
            return Ok(access);
        }
        let Some(Known { access: Access::S3(bucket), .. }) = current.as_ref() else {
            let proof = match proof {
                Ok(proof) => proof,
                // Not remembered, as the token may be made up
                Err(e) => {
                    log!("Passing a request on to GitHub: {e}");
                    return Ok(Access::GitHub);
                }
            };
            // Not remembered either, as only the token of this job may decide for it
            let Some(access) = self.first(&proof, start).await else { return Ok(Access::GitHub) };
            *current = Some(Known { access: access.clone(), authorization: authorization.clone() });
            return Ok(access);
        };
        let answer = match proof {
            Ok(proof) => self.ask(&proof).await,
            Err(e) => Err(e),
        };
        match answer {
            Ok(Attempt::Done(access @ Access::S3(_))) => {
                *current = Some(Known { access: access.clone(), authorization: authorization.clone() });
                Ok(access)
            }
            _ if current.as_ref().is_some_and(|known| known.is_for(authorization))
                && time::now_millis() < bucket.expires_at_millis =>
            {
                Ok(Access::S3(bucket.clone()))
            }
            Ok(_) => Err(Error::new("the bucket can't be used anymore")),
            Err(e) => Err(e),
        }
    }

    /// What was already decided, unless it is for another token, or the credentials have to be renewed.
    fn known(current: Option<&Known>, authorization: &HeaderValue) -> Option<Access> {
        let known = current?;
        let usable = match &known.access {
            Access::GitHub => true,
            Access::S3(bucket) => {
                known.is_for(authorization) && time::now_millis() + RENEW_BEFORE_MILLIS <= bucket.expires_at_millis
            }
        };
        usable.then(|| known.access.clone())
    }

    /// `None` if the console refuses this token.
    async fn first(&self, proof: &str, start: Instant) -> Option<Access> {
        loop {
            let problem = match self.ask(proof).await {
                Ok(Attempt::Done(access)) => {
                    if let Access::S3(bucket) = &access {
                        log!("Using bucket {} in {}", bucket.name, bucket.region);
                    }
                    return Some(access);
                }
                Ok(Attempt::Refused) => {
                    log!("Passing a request on to GitHub: Sprinters refuses its token");
                    return None;
                }
                Ok(Attempt::NotYet) => "Sprinters doesn't know this VM yet".to_owned(),
                Err(e) => e.to_string(),
            };
            if start.elapsed() > FIRST_DEADLINE {
                log!("Using GitHub's cache: {problem}");
                return Some(Access::GitHub);
            }
            sleep(RETRY_WAIT).await;
        }
    }

    /// `None` if GitHub didn't sign this token. Only for this runner: the end of the address is its secret.
    async fn prove(&self, authorization: &HeaderValue) -> Result<Option<String>> {
        let secret = self.url.rsplit('/').next().unwrap_or_default();
        let proof = token::prove(&self.client, &self.keys_url, authorization, secret);
        timeout(REQUEST_TIMEOUT, proof).await.map_err(|_| Error::new("no answer from GitHub"))?
    }

    async fn ask(&self, proof: &str) -> Result<Attempt> {
        let request = Request::builder()
            .method(Method::POST)
            .uri(&self.url)
            .header(CONTENT_TYPE, "application/json")
            .body(http::full(proof.to_owned()))
            .context(|| "address of the console".into())?;
        let answer = async {
            let response = self.client.send(request).await?;
            let (status, ipv6) = (response.status(), http::reached_with_ipv6(&response));
            Ok::<_, Error>((status, ipv6, http::text(response.into_body()).await?))
        };
        let (status, ipv6, answer) =
            timeout(REQUEST_TIMEOUT, answer).await.map_err(|_| Error::new("no answer from Sprinters"))??;
        match status {
            StatusCode::OK => parse(&answer, ipv6).map(Attempt::Done),
            StatusCode::TOO_EARLY => Ok(Attempt::NotYet),
            StatusCode::FORBIDDEN => Ok(Attempt::Refused),
            _ => Err(Error::new(format!("Sprinters answered with status {status}"))),
        }
    }
}

fn parse(answer: &str, ipv6: bool) -> Result<Access> {
    Ok(match serde_json::from_str(answer).context(|| "answer of Sprinters".into())? {
        Answer::S3 { bucket, region, read, write, access_key_id, secret_access_key, session_token, expires_at } => {
            Access::S3(Arc::new(Bucket {
                name: bucket,
                region,
                read,
                write,
                keys: Keys { access_key_id, secret_access_key, session_token },
                ipv6,
                expires_at_millis: expires_at * 1000,
            }))
        }
        Answer::GitHub { reason } => {
            log!("Using GitHub's cache: {reason}");
            Access::GitHub
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        let s3 = r#"{"cache":"s3","bucket":"b","region":"eu-central-1","read":["cache/1/a/"],"write":null,
            "access_key_id":"i","secret_access_key":"s","session_token":"t","expires_at":1798585908}"#;
        let Access::S3(bucket) = parse(s3, true).unwrap() else { panic!() };
        assert_eq!((bucket.name.as_str(), bucket.region.as_str(), bucket.ipv6), ("b", "eu-central-1", true));
        assert_eq!((bucket.read.as_slice(), bucket.write.as_ref()), (["cache/1/a/".to_owned()].as_slice(), None));
        assert_eq!(bucket.expires_at_millis, 1_798_585_908_000);

        assert!(matches!(parse(r#"{"cache":"github","reason":"no bucket"}"#, false), Ok(Access::GitHub)));
        for invalid in ["", "{}", r#"{"cache":"s3"}"#, r#"{"cache":"gcs"}"#] {
            assert!(parse(invalid, false).is_err(), "{invalid}");
        }
    }
}
