//! The token GitHub gives each job for its artifacts and caches, which clients send with each request. The console learns
//! from it what the job may access.

use crate::error::{Context, Error, Result};
use crate::{http, proof};
use aws_lc_rs::rand;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hyper::Request;
use hyper::header::HeaderValue;
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// Where GitHub publishes its keys. They must come from there: with a manipulated one, a proof could reveal the signature.
pub const KEYS_URL: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";

#[derive(Deserialize)]
struct Header {
    kid: String,
}

#[derive(Deserialize)]
struct Keys {
    keys: Vec<Key>,
}

/// Other kinds of keys lack some of these, and must not prevent the use of the right one.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Key {
    kid: String,
    n: String,
}

/// What the console gets of the token of this `Authorization` header: its content, which is no secret, and the proof that
/// GitHub signed it, but not the signature. `None` if it isn't a token signed by GitHub.
pub async fn prove(
    client: &http::Client,
    keys_url: &str,
    authorization: &HeaderValue,
    purpose: &str,
) -> Result<Option<String>> {
    let (content, signature, key_id) = match parse(authorization) {
        Ok(token) => token,
        Err(e) => return Ok(refused(&e)),
    };

    let request = Request::get(keys_url).body(http::full("")).context(|| "address of GitHub's keys".into())?;
    let response = client.send(request).await?;
    if !response.status().is_success() {
        return Err(Error::new(format!("GitHub's keys: status {}", response.status())));
    }
    let keys: Keys =
        serde_json::from_str(&http::text(response.into_body()).await?).context(|| "GitHub's keys".into())?;
    let Some(key) = keys.keys.iter().find(|key| key.kid == key_id) else { return Ok(refused(&unexpected("key"))) };

    let proof = proof::prove(&decode(&key.n)?, content.as_bytes(), &signature, purpose.as_bytes(), |bytes| {
        rand::fill(bytes).map_err(|_| Error::new("no random numbers"))
    });
    match proof {
        Ok(proof) => {
            Ok(Some(serde_json::json!({"job_token": content, "proof": URL_SAFE_NO_PAD.encode(proof)}).to_string()))
        }
        Err(e) => Ok(refused(&e)),
    }
}

fn refused(reason: &Error) -> Option<String> {
    crate::log!("Passing a request on to GitHub: {reason}");
    None
}

/// The content and the signature of the token, and the id of the key it is signed with.
fn parse(authorization: &HeaderValue) -> Result<(&str, Vec<u8>, String)> {
    let token = authorization.to_str().ok().and_then(|value| value.strip_prefix("Bearer "));
    let (content, signature) = token.and_then(|token| token.rsplit_once('.')).ok_or_else(|| unexpected("format"))?;
    let header: Header = json(content.split('.').next().unwrap_or_default())?;
    Ok((content, decode(signature)?, header.kid))
}

fn json<T: DeserializeOwned>(part: &str) -> Result<T> {
    serde_json::from_slice(&decode(part)?).map_err(|_| unexpected("header"))
}

fn decode(part: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(part).map_err(|_| unexpected("encoding"))
}

/// Never says more, as logs are public in public repositories.
fn unexpected(what: &str) -> Error {
    Error::new(format!("the token of the job has an unexpected {what}"))
}
