//! JSON Pointer (RFC 6901).

use std::fmt;

use serde_json::Value;

/// A parsed JSON Pointer. The empty pointer refers to the whole document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JsonPointer {
    tokens: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PointerError {
    #[error("JSON Pointer must be empty or start with '/'")]
    MissingLeadingSlash,
    #[error("invalid escape in JSON Pointer: '~' must be followed by '0' or '1'")]
    InvalidEscape,
}

impl JsonPointer {
    pub fn parse(s: &str) -> Result<Self, PointerError> {
        if s.is_empty() {
            return Ok(Self::default());
        }
        let rest = s
            .strip_prefix('/')
            .ok_or(PointerError::MissingLeadingSlash)?;
        let tokens = rest
            .split('/')
            .map(unescape)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { tokens })
    }

    pub fn tokens(&self) -> &[String] {
        &self.tokens
    }

    pub fn is_root(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Resolves the pointer against a JSON value.
    pub fn resolve<'a>(&self, value: &'a Value) -> Option<&'a Value> {
        self.tokens
            .iter()
            .try_fold(value, |current, token| match current {
                Value::Object(map) => map.get(token),
                Value::Array(items) => array_index(token).and_then(|i| items.get(i)),
                _ => None,
            })
    }
}

fn array_index(token: &str) -> Option<usize> {
    // RFC 6901: no leading zeros except "0" itself.
    if token.is_empty() || (token.len() > 1 && token.starts_with('0')) {
        return None;
    }
    if !token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

fn unescape(token: &str) -> Result<String, PointerError> {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars();
    while let Some(c) = chars.next() {
        if c == '~' {
            match chars.next() {
                Some('0') => out.push('~'),
                Some('1') => out.push('/'),
                _ => return Err(PointerError::InvalidEscape),
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

impl fmt::Display for JsonPointer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for token in &self.tokens {
            write!(f, "/{}", token.replace('~', "~0").replace('/', "~1"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_resolves_rfc6901_examples() {
        let doc = json!({
            "foo": ["bar", "baz"],
            "": 0,
            "a/b": 1,
            "m~n": 8
        });
        let cases = [
            ("", json!(doc.clone())),
            ("/foo", json!(["bar", "baz"])),
            ("/foo/0", json!("bar")),
            ("/", json!(0)),
            ("/a~1b", json!(1)),
            ("/m~0n", json!(8)),
        ];
        for (ptr, expected) in cases {
            let p = JsonPointer::parse(ptr).unwrap();
            assert_eq!(p.resolve(&doc), Some(&expected), "pointer {ptr:?}");
            assert_eq!(p.to_string(), ptr);
        }
    }

    #[test]
    fn rejects_bad_pointers() {
        assert_eq!(
            JsonPointer::parse("foo"),
            Err(PointerError::MissingLeadingSlash)
        );
        assert_eq!(JsonPointer::parse("/a~2"), Err(PointerError::InvalidEscape));
    }

    #[test]
    fn array_index_rules() {
        let doc = json!([1, 2]);
        assert!(JsonPointer::parse("/01").unwrap().resolve(&doc).is_none());
        assert!(JsonPointer::parse("/-").unwrap().resolve(&doc).is_none());
        assert_eq!(
            JsonPointer::parse("/1").unwrap().resolve(&doc),
            Some(&json!(2))
        );
    }
}
