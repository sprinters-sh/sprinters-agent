//! The little XML that S3 and Azure's clients use: elements without attributes that matter, found by their name.

/// The contents of all elements with this name, in order. They must not be nested in each other.
pub fn elements<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else { break };
        found.push(&rest[..end]);
        rest = &rest[end + close.len()..];
    }
    found
}

pub fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    elements(xml, name).first().copied()
}

/// Decodes the names of objects in lists requested with `encoding-type=url`, in which spaces are `+`.
pub fn decode_url(text: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'+' => b' ',
            b'%' => {
                let digit = |b: Option<u8>| char::from(b?).to_digit(16);
                u8::try_from(digit(bytes.next())? * 16 + digit(bytes.next())?).ok()?
            }
            _ => byte,
        });
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_elements() {
        let xml = "<L><C><K>a</K><S>1</S></C><C><K>b</K></C><K></K></L>";
        assert_eq!(elements(xml, "C"), ["<K>a</K><S>1</S>", "<K>b</K>"]);
        assert_eq!(elements(xml, "K"), ["a", "b", ""]);
        assert_eq!(element(xml, "S"), Some("1"));
        assert_eq!(element(xml, "X"), None);
        assert_eq!(element("<K>a", "K"), None);
    }

    #[test]
    fn decodes_names() {
        assert_eq!(decode_url("a%7Cb%252F+c%2B").as_deref(), Some("a|b%2F c+"));
        assert_eq!(decode_url("%C3%BC").as_deref(), Some("ü"));
        assert_eq!(decode_url("%C3"), None);
        assert_eq!(decode_url("%2"), None);
        assert_eq!(decode_url("%zz"), None);
    }
}
