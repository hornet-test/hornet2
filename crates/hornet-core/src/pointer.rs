//! JSON Pointer (RFC 6901).

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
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

    /// Resolves the pointer against JSON text, building only the value it
    /// points to. The rest of the text is still checked to be JSON.
    pub(crate) fn read(&self, json: &str) -> serde_json::Result<Option<Value>> {
        let mut de = serde_json::Deserializer::from_str(json);
        let found = Seek(&self.tokens).deserialize(&mut de)?;
        de.end()?;
        Ok(found)
    }
}

/// Reads the value at the end of a path of tokens and skips everything else.
struct Seek<'t>(&'t [String]);

impl<'de> DeserializeSeed<'de> for Seek<'_> {
    type Value = Option<Value>;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        match self.0 {
            [] => serde::Deserialize::deserialize(de).map(Some),
            [token, rest @ ..] => de.deserialize_any(SeekIn { token, rest }),
        }
    }
}

struct SeekIn<'t> {
    token: &'t str,
    rest: &'t [String],
}

impl<'de> Visitor<'de> for SeekIn<'_> {
    type Value = Option<Value>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(key) = map.next_key::<String>()? {
            if key == self.token {
                // As in a parsed object, the last of repeated keys counts.
                found = map.next_value_seed(Seek(self.rest))?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(found)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if let Some(index) = array_index(self.token) {
            for _ in 0..index {
                if seq.next_element::<IgnoredAny>()?.is_none() {
                    return Ok(None);
                }
            }
            let found = seq.next_element_seed(Seek(self.rest))?.flatten();
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            return Ok(found);
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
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

    #[test]
    fn reads_text_as_it_resolves_values() {
        let texts = [
            r#"{"a": {"b": [1, {"c": null}, "x"]}, "n": -1.5, "t": true, "s": "é\n"}"#,
            r#"{"a": {"b": [1]}, "a": {"c": 2}}"#,
            r#"[[], {"a": 1}, 18446744073709551615]"#,
            r#""text""#,
            "null",
            " 7 ",
        ];
        let pointers = [
            "",
            "/a",
            "/a/b",
            "/a/b/0",
            "/a/b/1/c",
            "/a/b/1/c/d",
            "/a/b/9",
            "/a/b/01",
            "/a/b/-",
            "/a/c",
            "/n",
            "/n/x",
            "/t",
            "/t/x",
            "/s",
            "/s/0",
            "/0",
            "/0/0",
            "/1/a",
            "/2",
            "/2/0",
        ];
        for text in texts {
            let value: Value = serde_json::from_str(text).unwrap();
            for p in pointers {
                let pointer = JsonPointer::parse(p).unwrap();
                assert_eq!(
                    pointer.read(text).unwrap().as_ref(),
                    pointer.resolve(&value),
                    "{p} in {text}"
                );
            }
        }
    }

    #[test]
    fn rejects_text_that_is_not_json_after_the_value() {
        let pointer = JsonPointer::parse("/a").unwrap();
        for text in [
            r#"{"a": 1"#,
            r#"{"a": 1} x"#,
            r#"{"a": 1, "b": }"#,
            "<p>",
            "",
        ] {
            assert!(pointer.read(text).is_err(), "{text}");
        }
    }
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
