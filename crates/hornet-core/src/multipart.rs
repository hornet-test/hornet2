//! `multipart/form-data` bodies (RFC 7578): writing fields and finding them
//! in captured bodies.

use std::ops::Range;

use serde_json::Value;

/// A part of a body and where its value is.
#[derive(Debug, PartialEq)]
pub(crate) struct Part {
    pub name: String,
    pub is_file: bool,
    pub value: Range<usize>,
}

pub(crate) fn is_multipart(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    mime.eq_ignore_ascii_case("multipart/form-data")
}

/// A `; name=value` parameter of a header value, without its quotes. Names
/// compare case-insensitively; browsers write `"` within a value as `%22`.
fn parameter<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = header.split_once(';')?.1;
    loop {
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"')?,
            None => after.split_at(after.find(';').unwrap_or(after.len())),
        };
        if key
            .trim_matches([' ', ';', '\t'])
            .eq_ignore_ascii_case(name)
        {
            return Some(value.trim());
        }
        rest = next;
    }
}

fn find(haystack: &[u8], needle: &str, from: usize) -> Option<usize> {
    let mut windows = haystack.get(from..)?.windows(needle.len());
    Some(from + windows.position(|w| w == needle.as_bytes())?)
}

/// The parts of a body; `None` if it is not well-formed.
pub(crate) fn parse(body: &[u8], content_type: &str) -> Option<Vec<Part>> {
    let boundary = parameter(content_type, "boundary").filter(|b| !b.is_empty())?;
    let first = format!("--{boundary}");
    let between = format!("\r\n--{boundary}");
    let mut at = find(body, &first, 0)? + first.len();
    let mut parts = Vec::new();
    while !body.get(at..)?.starts_with(b"--") {
        let head = find(body, "\r\n", at)? + 2;
        let value = find(body, "\r\n\r\n", head)? + 4;
        let end = find(body, &between, value)?;
        let headers = std::str::from_utf8(&body[head..value]).ok()?;
        let mut headers = headers.lines().filter_map(|l| l.split_once(':'));
        let (_, disposition) =
            headers.find(|(name, _)| name.trim().eq_ignore_ascii_case("content-disposition"))?;
        let name = parameter(disposition, "name")?;
        parts.push(Part {
            name: name.replace("%22", "\"").replace("%0D%0A", "\r\n"),
            is_file: parameter(disposition, "filename").is_some()
                || parameter(disposition, "filename*").is_some(),
            value: value..end,
        });
        at = end + between.len();
    }
    Some(parts)
}

/// Writes an object as fields, and the content type with their boundary.
/// Arrays repeat their field; objects are sent as JSON.
pub(crate) fn encode(fields: &serde_json::Map<String, Value>) -> (String, String) {
    fn push(parts: &mut Vec<String>, name: &str, value: &Value) {
        let (kind, text) = match value {
            Value::Array(items) => return items.iter().for_each(|i| push(parts, name, i)),
            Value::Object(_) => ("\r\nContent-Type: application/json", value.to_string()),
            Value::String(s) => ("", s.clone()),
            Value::Null => ("", String::new()),
            other => ("", other.to_string()),
        };
        parts.push(format!(
            "Content-Disposition: form-data; name=\"{name}\"{kind}\r\n\r\n{text}\r\n"
        ));
    }
    let mut parts = Vec::new();
    for (name, value) in fields {
        let name = name.replace('"', "%22");
        let name = name.replace('\r', "%0D").replace('\n', "%0A");
        push(&mut parts, &name, value);
    }
    let mut boundary = "hornet-form-boundary".to_string();
    while parts.iter().any(|p| p.contains(&boundary)) {
        boundary.push('-');
        boundary.push_str(&parts.len().to_string());
    }
    let mut body = String::new();
    for part in parts {
        body += &format!("--{boundary}\r\n{part}");
    }
    body += &format!("--{boundary}--\r\n");
    (body, format!("multipart/form-data; boundary={boundary}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_what_it_writes() {
        let fields = json!({
            "a \"b\"": "x\r\n\r\ny", "tags": ["1", 2], "o": {"k": true}, "none": null,
            "trap": "--hornet-form-boundary--",
        });
        let (body, content_type) = encode(fields.as_object().unwrap());
        assert!(is_multipart(&content_type) && !is_multipart("multipart/mixed"));
        let parts = parse(body.as_bytes(), &content_type).unwrap();
        let read: Vec<(&str, &str)> = parts
            .iter()
            .map(|p| (p.name.as_str(), &body[p.value.clone()]))
            .collect();
        let expected = [
            ("a \"b\"", "x\r\n\r\ny"),
            ("tags", "1"),
            ("tags", "2"),
            ("o", "{\"k\":true}"),
            ("none", ""),
            ("trap", "--hornet-form-boundary--"),
        ];
        assert_eq!(read, expected);
        assert!(parts.iter().all(|p| !p.is_file));
    }

    #[test]
    fn tells_files_apart_and_rejects_broken_bodies() {
        let body = b"--b\r\ncontent-disposition: form-data; filename=\"a;b.png\"; name=up\r\nContent-Type: image/png\r\n\r\n\xff\xd8\r\n--b--\r\n";
        let parts = parse(body, "Multipart/Form-Data; charset=x; boundary=\"b\"").unwrap();
        assert_eq!((parts[0].name.as_str(), parts[0].is_file), ("up", true));
        assert_eq!(&body[parts[0].value.clone()], b"\xff\xd8");
        assert_eq!(parse(&body[..60], "multipart/form-data; boundary=b"), None);
        assert_eq!(parse(body, "multipart/form-data"), None);
        assert_eq!(parse(b"", "multipart/form-data; boundary=b"), None);
    }
}
