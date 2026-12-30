//! The names of cache entries in the bucket: `<scope>/<version>/<key>/<time saved>`.
//!
//! The scope comes from the console. The time is part of the name, as S3's own changes when an entry's life is extended.

use std::fmt::Write as _;

/// The longest name S3 supports, in bytes.
const MAX_LENGTH: usize = 1024;
/// Milliseconds, with leading zeros until 2286 or later, so always of the same length.
const TIME_LENGTH: usize = 13;

/// Encodes each byte by itself, so that the start of a key stays the start of its encoded form. Only what is needed to
/// tell the parts of a name apart, or what S3 advises against, as every encoded byte takes up three.
fn encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_graphic() && !b"%/\\^`<>{}[]#|~\"&?".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// `None` if the name would be too long for S3.
pub fn object(scope: &str, version: &str, key: &str, now_millis: u64) -> Option<String> {
    let name = format!("{}/{now_millis:013}", exact(scope, version, key));
    (name.len() <= MAX_LENGTH).then_some(name)
}

/// The start of the names of all entries whose keys start with this one.
pub fn prefix(scope: &str, version: &str, key: &str) -> String {
    exact(scope, version, key)
}

fn exact(scope: &str, version: &str, key: &str) -> String {
    format!("{scope}{}/{}", encode(version), encode(key))
}

/// The best of the entries found with [`prefix`]: the newest with exactly this key, otherwise the newest of all.
pub fn best<'a, T>(entries: &'a [T], name: impl Fn(&T) -> &str, prefix: &str) -> Option<&'a T> {
    entries
        .iter()
        .filter_map(|entry| {
            let (key, time) = name(entry).strip_prefix(prefix)?.rsplit_once('/')?;
            let time = (time.len() >= TIME_LENGTH).then(|| time.parse::<u64>().ok()).flatten()?;
            Some(((key.is_empty(), time), entry))
        })
        .max_by_key(|(order, _)| *order)
        .map(|(_, entry)| entry)
}

/// The key in the name of an entry.
pub fn key(object: &str) -> Option<String> {
    let (rest, _) = object.rsplit_once('/')?;
    let (_, key) = rest.rsplit_once('/')?;
    crate::xml::decode_url(&key.replace('+', "%2B"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCOPE: &str = "cache/1/refs%2Fheads%2Fmain/";
    const KEYS: [&str; 5] =
        ["gradle-home-v2|Linux-ARM64|build[abc]-1", "a/b c", "buildkit-blob-1-sha256:0fbb", "ü+%2F", "index-1#1"];

    #[test]
    fn keys_survive() {
        for k in KEYS {
            let object = object(SCOPE, "v", k, 1_798_585_908_000).unwrap();
            assert_eq!(object.matches('/').count(), 5, "{object}");
            assert_eq!(key(&object).as_deref(), Some(k));
        }
    }

    #[test]
    fn the_start_of_a_key_finds_it() {
        for k in KEYS {
            for (i, _) in k.char_indices() {
                assert!(object(SCOPE, "v", k, 0).unwrap().starts_with(&prefix(SCOPE, "v", &k[..i])), "{k} {i}");
            }
        }
    }

    #[test]
    fn too_long() {
        assert!(object(SCOPE, "v", &"k".repeat(512), 0).is_some());
        assert!(object(SCOPE, "v", &"ü".repeat(512), 0).is_none());
    }

    #[test]
    fn best_entry() {
        let entry = |key: &str, time| object(SCOPE, "v", key, time).unwrap();
        let find = |entries: &[String], key| best(entries, |e| e, &prefix(SCOPE, "v", key)).cloned();

        let entries = [entry("npm-a", 3), entry("npm", 1), entry("npm", 2), entry("npm-b", 4)];
        assert_eq!(find(&entries, "npm"), Some(entry("npm", 2)), "the newest exact match first");
        assert_eq!(find(&entries, "npm-"), Some(entry("npm-b", 4)), "otherwise the newest");
        assert_eq!(find(&entries, "yarn"), None);
        assert_eq!(find(&[format!("{SCOPE}v/npm/other")], "npm"), None, "not one of ours");
    }
}
