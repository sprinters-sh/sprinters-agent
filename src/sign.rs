//! Signatures of requests to S3 ([AWS Signature Version 4](https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html)).

use crate::time;
use aws_lc_rs::{digest, hmac};
use std::fmt::Write as _;

/// The hash of the content isn't signed: TLS already protects it, and hashing would only cost time.
const PAYLOAD: &str = "UNSIGNED-PAYLOAD";

#[derive(Clone)]
pub struct Keys {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

pub struct Request<'a> {
    pub method: &'a str,
    pub host: &'a str,
    /// Without the leading slash, not encoded.
    pub object: &'a str,
    /// Not encoded.
    pub query: &'a [(&'a str, String)],
    /// With lowercase names.
    pub headers: &'a [(&'a str, String)],
}

impl Request<'_> {
    pub fn path_and_query(&self) -> String {
        let query = canonical_query(self.query);
        let separator = if query.is_empty() { "" } else { "?" };
        format!("/{}{separator}{query}", encode(self.object, true))
    }

    /// All headers to send, including the signature, but not the host.
    pub fn signed_headers(&self, keys: &Keys, region: &str, unix_time: u64) -> Vec<(String, String)> {
        let now = time::format_compact(unix_time);
        let mut headers: Vec<(String, String)> =
            self.headers.iter().map(|(name, value)| ((*name).to_owned(), value.clone())).collect();
        headers.push(("x-amz-content-sha256".to_owned(), PAYLOAD.to_owned()));
        headers.push(("x-amz-date".to_owned(), now.clone()));
        if let Some(token) = &keys.session_token {
            headers.push(("x-amz-security-token".to_owned(), token.clone()));
        }

        let mut signed = headers.clone();
        signed.push(("host".to_owned(), self.host.to_owned()));
        signed.sort();
        let names = signed.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(";");
        let mut canonical =
            format!("{}\n/{}\n{}\n", self.method, encode(self.object, true), canonical_query(self.query));
        for (name, value) in &signed {
            _ = writeln!(canonical, "{name}:{}", value.trim());
        }
        _ = write!(canonical, "\n{names}\n{PAYLOAD}");

        let date = &now[..8];
        let scope = format!("{date}/{region}/s3/aws4_request");
        let hash = hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref());
        let to_sign = format!("AWS4-HMAC-SHA256\n{now}\n{scope}\n{hash}");
        let mut key = format!("AWS4{}", keys.secret_access_key).into_bytes();
        for part in [date, region, "s3", "aws4_request", &to_sign] {
            key = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &key), part.as_bytes()).as_ref().to_vec();
        }
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={}",
            keys.access_key_id,
            hex(&key)
        );
        headers.push(("authorization".to_owned(), authorization));
        headers
    }
}

fn canonical_query(query: &[(&str, String)]) -> String {
    let mut parameters: Vec<String> =
        query.iter().map(|(name, value)| format!("{}={}", encode(name, false), encode(value, false))).collect();
    parameters.sort();
    parameters.join("&")
}

pub fn encode(text: &str, keep_slashes: bool) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) || (keep_slashes && byte == b'/') {
            encoded.push(char::from(byte));
        } else {
            _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        _ = write!(hex, "{byte:02x}");
        hex
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(session_token: Option<&str>) -> Keys {
        Keys {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: "secret".to_owned(),
            session_token: session_token.map(str::to_owned),
        }
    }

    #[test]
    fn addresses_are_encoded() {
        let query = [("uploads", String::new()), ("prefix", "a b/ü+".to_owned())];
        let request = Request { method: "GET", host: "h", object: "cache/a|b%2F", query: &query, headers: &[] };
        assert_eq!(request.path_and_query(), "/cache/a%7Cb%252F?prefix=a%20b%2F%C3%BC%2B&uploads=");
    }

    #[test]
    fn everything_sent_is_signed() {
        let headers = [("x-amz-metadata-directive", "REPLACE".to_owned())];
        let request = Request { method: "PUT", host: "bucket", object: "key", query: &[], headers: &headers };
        let signed = request.signed_headers(&keys(Some("token")), "eu-central-1", 1_798_585_908);
        let (_, authorization) = signed.iter().find(|(name, _)| name == "authorization").unwrap();
        assert!(authorization.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261229/eu-central-1/s3/aws4_request,\
             SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-metadata-directive;x-amz-security-token,Signature="
        ));
    }
}
