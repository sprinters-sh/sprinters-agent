//! The messages of GitHub's cache service, as JSON (GitHub's and Docker's clients) or Protocol Buffers (e.g. sccache).

use crate::error::{Context, Error, Result};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Protobuf,
}

impl Format {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Protobuf => "application/protobuf",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Create,
    Finalize,
    Find,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub key: String,
    pub version: String,
    pub restore_keys: Vec<String>,
    pub size: Option<u64>,
}

/// What all answers have in common: whether it worked, followed by up to two values.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Created { url: String },
    Finalized { id: u64 },
    Found { url: String, key: String },
    NotFound,
    Refused { message: String },
}

impl Request {
    pub fn parse(method: Method, format: Format, content: &[u8]) -> Result<Self> {
        let request = match format {
            Format::Json => Self::from_json(content),
            Format::Protobuf => Self::from_protobuf(method, content),
        }?;
        if request.key.is_empty() { Err(Error::new("the key is missing")) } else { Ok(request) }
    }

    fn from_json(content: &[u8]) -> Result<Self> {
        let json: Map<String, Value> = serde_json::from_slice(content).context(|| "invalid JSON".into())?;
        // Protocol Buffers allow both spellings in JSON
        let get = |name: &str, camel: &str| json.get(name).or_else(|| json.get(camel));
        let text = |name: &str| json.get(name).and_then(Value::as_str).unwrap_or_default().to_owned();
        let restore_keys = get("restore_keys", "restoreKeys").and_then(Value::as_array);
        // 64-bit numbers are text in the JSON of Protocol Buffers, but Docker's client sends a number
        let size = get("size_bytes", "sizeBytes");
        Ok(Self {
            key: text("key"),
            version: text("version"),
            restore_keys: restore_keys.into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
            size: size.and_then(|size| size.as_u64().or_else(|| size.as_str()?.parse().ok())),
        })
    }

    fn from_protobuf(method: Method, content: &[u8]) -> Result<Self> {
        let mut request = Self::default();
        let mut reader = Reader(content);
        while let Some((number, field)) = reader.next()? {
            match (method, number, field) {
                (_, 2, Field::Bytes(key)) => request.key = text(key)?,
                (Method::Create, 3, Field::Bytes(version))
                | (Method::Finalize | Method::Find, 4, Field::Bytes(version)) => request.version = text(version)?,
                (Method::Finalize, 3, Field::Number(size)) => request.size = Some(size),
                (Method::Find, 3, Field::Bytes(key)) => request.restore_keys.push(text(key)?),
                _ => {}
            }
        }
        Ok(request)
    }
}

impl Answer {
    pub fn write(&self, format: Format) -> Vec<u8> {
        match format {
            Format::Json => self.to_json().to_string().into_bytes(),
            Format::Protobuf => self.to_protobuf(),
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Created { url } => json!({"ok": true, "signed_upload_url": url}),
            Self::Finalized { id } => json!({"ok": true, "entry_id": id.to_string()}),
            Self::Found { url, key } => json!({"ok": true, "signed_download_url": url, "matched_key": key}),
            Self::NotFound => json!({"ok": false}),
            Self::Refused { message } => json!({"ok": false, "message": message}),
        }
    }

    fn to_protobuf(&self) -> Vec<u8> {
        let mut content = Vec::new();
        // Default values, such as false, are left out
        if matches!(self, Self::Created { .. } | Self::Finalized { .. } | Self::Found { .. }) {
            content.extend([1 << 3, 1]);
        }
        match self {
            Self::Created { url } => write_text(&mut content, 2, url),
            Self::Finalized { id } => {
                content.push(2 << 3);
                write_number(&mut content, *id);
            }
            Self::Found { url, key } => {
                write_text(&mut content, 2, url);
                write_text(&mut content, 3, key);
            }
            Self::NotFound => {}
            Self::Refused { message } => write_text(&mut content, 3, message),
        }
        content
    }
}

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Other,
}

/// See the [encoding of Protocol Buffers](https://protobuf.dev/programming-guides/encoding/).
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn next(&mut self) -> Result<Option<(u64, Field<'a>)>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let tag = self.number()?;
        let field = match tag & 7 {
            0 => Field::Number(self.number()?),
            1 => self.bytes(8).map(|_| Field::Other)?,
            2 => {
                let length = usize::try_from(self.number()?).map_err(|_| invalid())?;
                Field::Bytes(self.bytes(length)?)
            }
            5 => self.bytes(4).map(|_| Field::Other)?,
            _ => return Err(invalid()),
        };
        Ok(Some((tag >> 3, field)))
    }

    fn number(&mut self) -> Result<u64> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.bytes(1)?[0];
            number |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(number);
            }
        }
        Err(invalid())
    }

    fn bytes(&mut self, length: usize) -> Result<&'a [u8]> {
        let (bytes, rest) = self.0.split_at_checked(length).ok_or_else(invalid)?;
        self.0 = rest;
        Ok(bytes)
    }
}

fn invalid() -> Error {
    Error::new("invalid message")
}

fn text(bytes: &[u8]) -> Result<String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| invalid())
}

fn write_text(content: &mut Vec<u8>, field: u8, text: &str) {
    content.push(field << 3 | 2);
    write_number(content, text.len() as u64);
    content.extend(text.as_bytes());
}

fn write_number(content: &mut Vec<u8>, mut number: u64) {
    loop {
        let byte = number.to_le_bytes()[0] & 0x7f;
        number >>= 7;
        if number == 0 {
            return content.push(byte);
        }
        content.push(byte | 0x80);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(key: &str, version: &str, restore_keys: &[&str], size: Option<u64>) -> Request {
        let restore_keys = restore_keys.iter().map(|key| (*key).to_owned()).collect();
        Request { key: key.to_owned(), version: version.to_owned(), restore_keys, size }
    }

    #[test]
    fn json_requests() {
        let parse = |json: &str| Request::parse(Method::Find, Format::Json, json.as_bytes());
        assert_eq!(
            parse(r#"{"key":"k","restore_keys":["a","b"],"version":"v"}"#).unwrap(),
            request("k", "v", &["a", "b"], None)
        );
        assert_eq!(parse(r#"{"key":"k","restoreKeys":["a"],"version":"v"}"#).unwrap(), request("k", "v", &["a"], None));
        assert_eq!(parse(r#"{"key":"k","version":"v","size_bytes":"5"}"#).unwrap(), request("k", "v", &[], Some(5)));
        assert_eq!(parse(r#"{"key":"k","version":"v","size_bytes":5}"#).unwrap(), request("k", "v", &[], Some(5)));
        for invalid in ["", "[]", "{}", r#"{"key":""}"#] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn protobuf_requests() {
        let parse = |method, content: &[u8]| Request::parse(method, Format::Protobuf, content);
        // Metadata comes first, and is ignored
        let find = b"\x0a\x02\x08\x01\x12\x01k\x1a\x01a\x1a\x01b\x22\x01v";
        assert_eq!(parse(Method::Find, find).unwrap(), request("k", "v", &["a", "b"], None));
        assert_eq!(parse(Method::Create, b"\x12\x01k\x1a\x01v").unwrap(), request("k", "v", &[], None));
        let finalize = b"\x12\x01k\x18\xac\x02\x22\x01v";
        assert_eq!(parse(Method::Finalize, finalize).unwrap(), request("k", "v", &[], Some(300)));
        for invalid in [&b""[..], b"\x12", b"\x12\x05k", b"\x12\x01\xff", b"\x13\x01k", &[0xff; 20]] {
            assert!(parse(Method::Find, invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn answers() {
        let found = Answer::Found { url: "u".to_owned(), key: "k".to_owned() };
        assert_eq!(found.write(Format::Protobuf), b"\x08\x01\x12\x01u\x1a\x01k");
        assert_eq!(found.write(Format::Json), br#"{"matched_key":"k","ok":true,"signed_download_url":"u"}"#);
        assert_eq!(Answer::NotFound.write(Format::Protobuf), b"");
        assert_eq!(Answer::Finalized { id: 300 }.write(Format::Protobuf), b"\x08\x01\x10\xac\x02");
        assert_eq!(Answer::Finalized { id: 300 }.write(Format::Json), br#"{"entry_id":"300","ok":true}"#);
        assert_eq!(Answer::Refused { message: "m".to_owned() }.write(Format::Protobuf), b"\x1a\x01m");
    }
}
