//! Reading HAR 1.2 captures leniently.

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct Har {
    pub entries: Vec<HarEntry>,
    pub invalid: usize,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarEntry {
    #[serde(default)]
    pub started_date_time: Option<String>,
    #[serde(default)]
    pub request: Option<HarRequest>,
    #[serde(default)]
    pub response: Option<HarResponse>,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarRequest {
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: Vec<HarNameValue>,
    #[serde(default)]
    pub post_data: Option<HarPostData>,
}
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HarNameValue {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
    /// Only for an uploaded file in `postData.params`.
    #[serde(default, rename = "fileName")]
    pub file_name: Option<String>,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarPostData {
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub params: Vec<HarNameValue>,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarResponse {
    #[serde(default)]
    pub status: i64,
    #[serde(default)]
    pub headers: Vec<HarNameValue>,
    #[serde(default)]
    pub content: Option<HarContent>,
    #[serde(default, rename = "redirectURL")]
    pub redirect_url: Option<String>,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarContent {
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub encoding: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HarError {
    #[error("invalid HAR JSON: {0}")]
    Json(String),
    #[error("not a HAR file: expected an object with `log.entries`")]
    NotHar,
}

pub fn parse_har(src: &str) -> Result<Har, HarError> {
    let value: Value = serde_json::from_str(src).map_err(|e| HarError::Json(e.to_string()))?;
    let entries = value
        .get("log")
        .and_then(|l| l.get("entries"))
        .and_then(Value::as_array)
        .ok_or(HarError::NotHar)?;
    let mut har = Har::default();
    for entry in entries {
        match serde_json::from_value::<HarEntry>(entry.clone()) {
            Ok(e) => har.entries.push(e),
            Err(_) => har.invalid += 1,
        }
    }
    Ok(har)
}

impl HarContent {
    /// The content text, with base64 content decoded.
    pub fn text(&self) -> Option<String> {
        let text = self.text.as_deref()?;
        if !self
            .encoding
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case("base64"))
        {
            return Some(text.to_string());
        }
        base64_decode(text).map(|b| String::from_utf8_lossy(&b).into_owned())
    }
}

/// Decodes standard base64, ignoring ASCII whitespace.
pub(crate) fn base64_decode(src: &str) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
    for c in src.bytes() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            break;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        acc = acc << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Parses an ISO 8601 timestamp to milliseconds since the epoch, for sorting.
pub(crate) fn timestamp_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, m, d, hh, mm, ss) = (
        num(0, 4)?,
        num(5, 7)?,
        num(8, 10)?,
        num(11, 13)?,
        num(14, 16)?,
        num(17, 19)?,
    );
    let (mut rest, mut ms) = (&s[19..], 0i64);
    if let Some(r) = rest.strip_prefix('.') {
        let digits: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return None;
        }
        let len = digits.len();
        ms = (digits + "000")
            .chars()
            .take(3)
            .collect::<String>()
            .parse()
            .ok()?;
        rest = &r[len..];
    }
    let offset_min = match rest {
        "" | "Z" | "z" => 0,
        r if (r.len() == 6 || r.len() == 5) && (r.starts_with('+') || r.starts_with('-')) => {
            let oh: i64 = r[1..3].parse().ok()?;
            let om: i64 = if r.len() == 6 {
                r[4..6].parse().ok()?
            } else {
                r[3..5].parse().ok()?
            };
            (if r.starts_with('-') { -1 } else { 1 }) * (oh * 60 + om)
        }
        _ => return None,
    };
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let secs = (era * 146097 + doe - 719468) * 86400 + hh * 3600 + mm * 60 + ss - offset_min * 60;
    Some(secs * 1000 + ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decodes_base64_and_timestamps() {
        assert_eq!(
            base64_decode("eyJpZCI6MX0=").as_deref(),
            Some(&b"{\"id\":1}"[..])
        );
        assert_eq!(base64_decode("YWJj").as_deref(), Some(&b"abc"[..]));
        assert!(base64_decode("!!").is_none());
        assert_eq!(timestamp_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(timestamp_ms("1970-01-02T00:00:00.5Z"), Some(86_400_500));
        assert_eq!(timestamp_ms("1970-01-01T01:00:00+01:00"), Some(0));
        assert!(timestamp_ms("yesterday").is_none());
    }
    #[test]
    fn rejects_non_har_json() {
        assert!(matches!(parse_har("{}"), Err(HarError::NotHar)));
        assert!(matches!(parse_har("{"), Err(HarError::Json(_))));
        let har = parse_har(r#"{"log":{"entries":[{"request":{}}, 5]}}"#).unwrap();
        assert_eq!((har.entries.len(), har.invalid), (1, 1));
    }
}
