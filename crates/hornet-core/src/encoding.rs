//! Shared URL and form encoding helpers.
//!
//! The importer, the runner and the generated workflows all have to agree on
//! how a value is serialised, so the primitives live in one place.

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Encodes one `application/x-www-form-urlencoded` component: spaces become
/// `+` and every other byte outside the unreserved set is percent-encoded.
pub(crate) fn encode_form_component(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Percent-encodes a path parameter value for one path segment. Spaces stay
/// `%20` (not `+`) and `~` is left alone.
pub(crate) fn encode_path_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Percent-decodes a URL or form component; `plus` decodes `+` as space.
/// A cookie value as page scripts read it: `decodeURIComponent`, or the raw
/// value when that would fail (as in Angular and axios).
pub(crate) fn decode_cookie(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |i: usize| b.get(i).is_some_and(u8::is_ascii_hexdigit);
    let malformed = (0..b.len()).any(|i| b[i] == b'%' && !(hex(i + 1) && hex(i + 2)));
    let decoded = percent_decode(s, false);
    if malformed || decoded.contains('\u{FFFD}') {
        s.to_string()
    } else {
        decoded
    }
}

pub(crate) fn percent_decode(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
        } else if b[i] == b'+' && plus {
            out.push(b' ');
            i += 1;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_cookies_like_page_scripts() {
        assert_eq!(decode_cookie("a%3D%2B1+2"), "a=+1+2");
        for raw in ["50%", "a%zz%41", "%ff"] {
            assert_eq!(decode_cookie(raw), raw);
        }
    }

    #[test]
    fn encodes_form_and_path_components() {
        assert_eq!(encode_form_component("a b&c"), "a+b%26c");
        assert_eq!(encode_form_component("a/b"), "a%2Fb");
        assert_eq!(encode_path_segment("a b/ç~"), "a%20b%2F%C3%A7~");
    }

    #[test]
    fn decodes_percent_and_plus() {
        assert_eq!(percent_decode("a+b%20c", true), "a b c");
        assert_eq!(percent_decode("a+b%20c", false), "a+b c");
        assert_eq!(percent_decode("%FF", false), "\u{fffd}");
    }
}
