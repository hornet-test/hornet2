//! Writing exchanged HTTP messages as a HAR 1.2 document.
//!
//! Credentials never reach the document: every value that looks like one is
//! replaced by a stand-in (`masked-0001`). Equal values get the same
//! stand-in, so the file still shows which request sent which token, and
//! `import har` can still link them.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Url;
use serde_json::{Value, json};

use crate::encoding::{decode_cookie, encode_path_segment, percent_decode};
use crate::import::{binary_mime, mentions_secret_key, secret_name};
use crate::multipart;
use crate::timing::Timings;

/// One request and, unless it failed, its response.
#[derive(Debug, Clone)]
pub struct Exchange {
    pub started: SystemTime,
    pub elapsed: Duration,
    pub method: String,
    pub url: Url,
    pub request_headers: Vec<(String, String)>,
    pub request_body: Vec<u8>,
    pub response: Option<ResponseData>,
    /// The phases of `elapsed`, if they are known.
    pub timings: Option<Timings>,
    /// Values known to be credentials whatever their names are.
    pub secrets: Vec<String>,
    /// Shown by HAR viewers: the step that sent the request, or an error.
    pub comment: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResponseData {
    pub status: u16,
    pub http_version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// The HAR document of `exchanges`, in order, with credentials masked.
pub fn to_har(exchanges: &[Exchange]) -> Value {
    document(exchanges, Some(&mut Masker::new(exchanges).0))
}

/// The HAR document with credentials as they were sent. Only for handing to
/// `import_har` in memory, which needs to see them to leave them out.
pub fn to_unmasked_har(exchanges: &[Exchange]) -> Value {
    document(exchanges, None)
}

/// Masks credentials like [`to_har`] does, for reports that show parts of it.
pub struct Masker(Mask);

impl Masker {
    /// Knows the credentials in `exchanges`.
    pub fn new<'e>(exchanges: impl IntoIterator<Item = &'e Exchange>) -> Self {
        let mut mask = Mask::default();
        for e in exchanges {
            mask.learn(e);
        }
        Masker(mask)
    }

    /// The HAR entry of an exchange.
    pub fn entry(&mut self, e: &Exchange) -> Value {
        entry(e, Some(&mut self.0))
    }

    pub fn url(&mut self, url: &Url) -> String {
        let mut url = url.clone();
        self.0.url(&mut url);
        url.into()
    }

    /// A value, such as a step output, masked whole if its name says that it
    /// is a credential.
    pub fn value(&mut self, name: &str, value: &Value) -> Value {
        let mut value = value.clone();
        self.0.json(&mut value, is_secret(name));
        value
    }

    /// A value to show in a message: masked and, if it is long, cut.
    pub(crate) fn shown(&mut self, value: &Value) -> Value {
        let value = self.value("", value);
        let text = match &value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        match text.char_indices().nth(MAX_SHOWN) {
            Some((end, _)) => format!("{}…", &text[..end]).into(),
            None => value,
        }
    }

    /// Text without the credentials known so far.
    pub fn text(&self, text: &str) -> String {
        self.0.search(text)
    }
}

/// Longer values say little more in a message.
const MAX_SHOWN: usize = 200;

/// Whether names in a runtime expression say that it reads a credential.
pub(crate) fn reads_secret(expression: &str) -> bool {
    // Names of steps and workflows say nothing about their outputs.
    let path = [".outputs.", ".inputs."]
        .iter()
        .find_map(|field| expression.split_once(field))
        .map_or(expression, |(_, path)| path);
    path.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
        .any(|n| is_secret(n) || n.to_ascii_lowercase().contains("cookie"))
}

fn document(exchanges: &[Exchange], mut mask: Option<&mut Mask>) -> Value {
    let entries: Vec<Value> = exchanges
        .iter()
        .map(|e| entry(e, mask.as_deref_mut()))
        .collect();
    json!({"log": {
        "version": "1.2",
        "creator": {"name": "hornet", "version": env!("CARGO_PKG_VERSION")},
        "entries": entries,
    }})
}

fn content_type(headers: &[(String, String)]) -> &str {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map_or("", |(_, v)| v)
}

fn entry(e: &Exchange, mut mask: Option<&mut Mask>) -> Value {
    let headers = |headers: &[(String, String)], mask: &mut Option<&mut Mask>| {
        let one = |(name, value): &(String, String)| {
            let value = match mask {
                Some(m) => m.header(name, value),
                None => value.clone(),
            };
            json!({"name": name, "value": value})
        };
        headers.iter().map(one).collect::<Vec<Value>>()
    };
    let mut url = e.url.clone();
    if let Some(m) = &mut mask {
        m.url(&mut url);
    }
    let query: Vec<Value> = url
        .query_pairs()
        .map(|(k, v)| json!({"name": k, "value": v}))
        .collect();
    let version = e
        .response
        .as_ref()
        .map_or("HTTP/1.1", |r| r.http_version.as_str());
    let mut request = json!({
        "method": e.method,
        "url": url.as_str(),
        "httpVersion": version,
        "cookies": [],
        "headers": headers(&e.request_headers, &mut mask),
        "queryString": query,
        "headersSize": -1,
        "bodySize": e.request_body.len(),
    });
    if !e.request_body.is_empty() {
        let mime = content_type(&e.request_headers);
        request["postData"] = body(&e.request_body, mime, &mut mask);
    }
    let empty = ResponseData {
        status: 0,
        http_version: String::new(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    let r = e.response.as_ref().unwrap_or(&empty);
    let mut content = body(&r.body, content_type(&r.headers), &mut mask);
    content["size"] = r.body.len().into();
    let received = headers(&r.headers, &mut mask);
    let location = received
        .iter()
        .find(|h| h["name"].as_str().unwrap().eq_ignore_ascii_case("location"))
        .map_or(json!(""), |h| h["value"].clone());
    let status = reqwest::StatusCode::from_u16(r.status).ok();
    let ms = e.elapsed.as_secs_f64() * 1000.0;
    let mut out = json!({
        "startedDateTime": timestamp(e.started),
        "time": ms,
        "request": request,
        "response": {
            "status": r.status,
            "statusText": status.and_then(|s| s.canonical_reason()).unwrap_or(""),
            "httpVersion": r.http_version,
            "cookies": [],
            "headers": received,
            "content": content,
            "redirectURL": location,
            "headersSize": -1,
            "bodySize": r.body.len(),
        },
        "cache": {},
        "timings": timings(e),
    });
    if let Some(c) = &e.comment {
        out["comment"] = mask.map_or(c.clone(), |m| m.search(c)).into();
    }
    out
}

/// HAR counts the TLS handshake as part of `connect`, and -1 stands for what
/// did not happen. The time to send a request is part of `wait`.
fn timings(e: &Exchange) -> Value {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let Some(t) = e.timings else {
        return json!({"send": 0, "wait": ms(e.elapsed), "receive": 0});
    };
    let or_none = |d: Option<Duration>| d.map_or(-1.0, ms);
    json!({
        "blocked": -1,
        "dns": or_none(t.dns),
        "connect": or_none(t.tcp.map(|tcp| tcp + t.tls.unwrap_or_default())),
        "ssl": or_none(t.tls),
        "send": 0,
        "wait": ms(t.wait.unwrap_or_default()),
        "receive": ms(t.receive.unwrap_or_default()),
    })
}

/// `mimeType` and `text`, with bodies that are not text as base64.
fn body(bytes: &[u8], mime: &str, mask: &mut Option<&mut Mask>) -> Value {
    if bytes.is_empty() {
        return json!({"mimeType": mime});
    }
    if let Some(m) = mask
        && let Some(parts) = multipart::parse(bytes, mime)
    {
        let masked = m.parts(bytes, parts);
        return body(&masked, mime, &mut None);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) if !is_binary(mime) => {
            let text = match mask {
                Some(m) => m.text(text, mime),
                None => text.to_string(),
            };
            json!({"mimeType": mime, "text": text})
        }
        _ => json!({"mimeType": mime, "text": base64(bytes), "encoding": "base64"}),
    }
}

/// Whether a body of this content type is kept as bytes.
pub(crate) fn is_binary(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    binary_mime(&mime.to_ascii_lowercase())
}

/// Credentials seen so far and the stand-in of each.
#[derive(Default)]
struct Mask(HashMap<String, String>);

/// Shorter credentials are masked where their name gives them away, but not
/// searched for elsewhere: they would match unrelated text.
const MIN_SEARCHED: usize = 6;

/// `token_type` and `tokenExpiresAt` describe a credential, they are none.
fn is_secret(name: &str) -> bool {
    let name_lower = name.to_ascii_lowercase();
    secret_name(name)
        && !["type", "expires", "expiry", "_at", "_in", "count"]
            .iter()
            .any(|end| name_lower.ends_with(end))
        && !name.ends_with("At")
        && !name.ends_with("In")
}

impl Mask {
    fn stand_in(&mut self, secret: &str) -> String {
        if secret.is_empty() {
            return String::new();
        }
        let next = self.0.len() + 1;
        self.0
            .entry(secret.to_string())
            .or_insert_with(|| format!("masked-{next:04}"))
            .clone()
    }

    /// Collects the credentials of an exchange, so that places without a
    /// telling name (an echo, a path) are masked too.
    fn learn(&mut self, e: &Exchange) {
        for s in &e.secrets {
            self.stand_in(s);
        }
        self.url(&mut e.url.clone());
        let received = e.response.as_ref();
        let sent = (&e.request_headers, &e.request_body);
        for (headers, body) in [Some(sent), received.map(|r| (&r.headers, &r.body))]
            .into_iter()
            .flatten()
        {
            for (name, value) in headers {
                self.header(name, value);
            }
            let mime = content_type(headers);
            if let Some(parts) = multipart::parse(body, mime) {
                self.parts(body, parts);
            } else if let (false, Ok(text)) = (is_binary(mime), std::str::from_utf8(body)) {
                self.text(text, mime);
            }
        }
    }

    fn header(&mut self, name: &str, value: &str) -> String {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "cookie" => value
                .split(';')
                .map(|pair| self.cookie(pair.trim()))
                .collect::<Vec<_>>()
                .join("; "),
            "set-cookie" => {
                let (pair, attributes) = value.split_at(value.find(';').unwrap_or(value.len()));
                self.cookie(pair) + attributes
            }
            "authorization" | "proxy-authorization" => match value.trim().split_once(' ') {
                Some((scheme, rest)) => format!("{scheme} {}", self.stand_in(rest.trim())),
                None => self.stand_in(value),
            },
            _ if is_secret(name) => self.stand_in(value),
            _ => self.search(value),
        }
    }

    /// Pages copy cookies into headers URL-decoded, so the decoded value is
    /// what stands for the credential.
    fn cookie(&mut self, pair: &str) -> String {
        match pair.split_once('=') {
            Some((name, value)) if !value.is_empty() => {
                format!("{name}={}", self.stand_in(&decode_cookie(value)))
            }
            _ => pair.to_string(),
        }
    }

    fn pairs(&mut self, pairs: Vec<(String, String)>) -> Vec<(String, String)> {
        pairs
            .into_iter()
            .map(|(k, v)| {
                let v = if is_secret(&k) {
                    self.stand_in(&v)
                } else {
                    self.search(&v)
                };
                (k, v)
            })
            .collect()
    }

    /// Masks the fields of a multipart form, but not its files.
    fn parts(&mut self, body: &[u8], parts: Vec<multipart::Part>) -> Vec<u8> {
        let (mut out, mut done) = (Vec::new(), 0);
        for p in parts.into_iter().filter(|p| !p.is_file) {
            let Ok(value) = std::str::from_utf8(&body[p.value.clone()]) else {
                continue;
            };
            let masked = self.pairs(vec![(p.name, value.to_string())]);
            out.extend_from_slice(&body[done..p.value.start]);
            out.extend_from_slice(masked[0].1.as_bytes());
            done = p.value.end;
        }
        out.extend_from_slice(&body[done..]);
        out
    }

    fn url(&mut self, url: &mut Url) {
        if url.query().is_some() {
            let pairs = url.query_pairs().into_owned().collect();
            let pairs = self.pairs(pairs);
            url.query_pairs_mut().clear().extend_pairs(pairs);
        }
        let segments = url.path().split('/');
        let path: Vec<String> = segments
            .map(|s| {
                let plain = percent_decode(s, false);
                let shown = self.search(&plain);
                if shown == plain {
                    s.to_string()
                } else {
                    encode_path_segment(&shown)
                }
            })
            .collect();
        url.set_path(&path.join("/"));
        if url.password().is_some() {
            let _ = url.set_password(Some("masked"));
        }
    }

    fn text(&mut self, text: &str, mime: &str) -> String {
        if let Ok(mut v) = serde_json::from_str::<Value>(text)
            && matches!(v, Value::Object(_) | Value::Array(_))
        {
            // Untouched bodies keep their formatting.
            return if self.json(&mut v, false) {
                v.to_string()
            } else {
                text.to_string()
            };
        }
        if mime.starts_with("application/x-www-form-urlencoded") {
            let pairs = reqwest::Url::parse(&format!("form:?{text}"))
                .map(|u| u.query_pairs().into_owned().collect())
                .unwrap_or_default();
            let mut form = Url::parse("form:?").expect("constant URL");
            form.query_pairs_mut().extend_pairs(self.pairs(pairs));
            return form.query().unwrap_or("").to_string();
        }
        if mime.starts_with("text/html") || mime.starts_with("application/xhtml") {
            for tag in crate::html::tags(text) {
                let value = tag.attr("value").or(tag.attr("content"));
                if let (Some(name), Some(value)) = (tag.attr("name"), value)
                    && is_secret(name)
                    && value.len() >= MIN_SEARCHED
                {
                    self.stand_in(value);
                }
            }
        } else if mentions_secret_key(text) {
            // No way to tell which part is the credential.
            return self.stand_in(text);
        }
        self.search(text)
    }

    /// Masks the values of a JSON body and says whether any changed.
    fn json(&mut self, v: &mut Value, secret: bool) -> bool {
        match v {
            Value::Object(m) => m.iter_mut().fold(false, |changed, (k, v)| {
                self.json(v, secret || is_secret(k)) | changed
            }),
            Value::Array(a) => a
                .iter_mut()
                .fold(false, |changed, v| self.json(v, secret) | changed),
            Value::String(s) if !s.is_empty() => {
                let masked = if secret || mentions_secret_key(s) {
                    self.stand_in(s)
                } else {
                    self.search(s)
                };
                let changed = masked != *s;
                *s = masked;
                changed
            }
            Value::Number(n) if secret => {
                let masked = self.stand_in(&n.to_string());
                *v = masked.into();
                true
            }
            _ => false,
        }
    }

    /// Replaces known credentials wherever they appear in `text`.
    fn search(&self, text: &str) -> String {
        let mut found: Vec<(&String, &String)> = self
            .0
            .iter()
            .filter(|(s, _)| s.len() >= MIN_SEARCHED && text.contains(s.as_str()))
            .collect();
        found.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        found.iter().fold(text.to_string(), |text, (secret, with)| {
            text.replace(secret.as_str(), with)
        })
    }
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, &b| n << 8 | u32::from(b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                DIGITS[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// ISO 8601 in UTC with milliseconds.
pub fn timestamp(t: SystemTime) -> String {
    let ms = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let (days, s) = (ms / 86_400_000, ms / 1000 % 86_400);
    // Days since 0000-03-01, in years that start in March.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, (mp + 2) % 12 + 1);
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        s / 3600,
        s / 60 % 60,
        s % 60,
        ms % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(url: &str, sent: &[(&str, &str)], body: &str, response: ResponseData) -> Exchange {
        Exchange {
            started: UNIX_EPOCH + Duration::from_millis(1_709_210_096_007),
            elapsed: Duration::from_millis(5),
            method: "POST".into(),
            url: Url::parse(url).unwrap(),
            request_headers: pairs(sent),
            request_body: body.into(),
            response: Some(response),
            timings: None,
            secrets: vec!["given-secret".into()],
            comment: None,
        }
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn response(headers: &[(&str, &str)], body: &[u8]) -> ResponseData {
        ResponseData {
            status: 200,
            http_version: "HTTP/1.1".into(),
            headers: pairs(headers),
            body: body.into(),
        }
    }

    #[test]
    fn masks_credentials_but_keeps_equal_ones_equal() {
        let form = ("Content-Type", "application/x-www-form-urlencoded");
        let json = ("content-type", "application/json");
        let login = exchange(
            "https://a.test/login?api_key=query-secret&page=2",
            &[form, ("Cookie", "sid=cookie%3Dsecret; b=")],
            "user=al&password=form+secret",
            response(
                &[json, ("Set-Cookie", "sid=fresh-secret; Path=/; HttpOnly")],
                br#"{"access_token": "json-secret", "token_type": "bearer", "session": {"pin": 123456}}"#,
            ),
        );
        let next = exchange(
            "https://a.test/t/json-secret/x%2Fy",
            &[
                ("Authorization", "Bearer json-secret"),
                ("X-CSRF-Token", "cookie=secret"),
                ("X-Note", "about given-secret"),
            ],
            "",
            response(
                &[("content-type", "text/html")],
                b"<input name='_csrf' value='page-secret'><p>page-secret</p>",
            ),
        );
        let har = to_har(&[login, next]);
        let text = har.to_string();
        for s in ["secret", "123456"] {
            assert!(!text.replace("a.test", "").contains(s), "{s} in {text}");
        }
        let entries = &har["log"]["entries"];
        let token: Value =
            serde_json::from_str(entries[0]["response"]["content"]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(token["token_type"], "bearer");
        let token = token["access_token"].as_str().unwrap();
        let sent = &entries[1]["request"];
        assert_eq!(sent["headers"][0]["value"], format!("Bearer {token}"));
        assert_eq!(sent["url"], format!("https://a.test/t/{token}/x%2Fy"));
        let cookie = entries[0]["request"]["headers"][1]["value"]
            .as_str()
            .unwrap();
        let csrf = sent["headers"][1]["value"].as_str().unwrap();
        assert_eq!(cookie, format!("sid={csrf}; b="));
        assert_eq!(entries[0]["startedDateTime"], "2024-02-29T12:34:56.007Z");
    }

    #[test]
    fn keeps_binary_bodies_as_base64_and_failed_requests() {
        let png = response(&[("content-type", "image/png")], b"\x89PN\xff");
        let mut e = exchange("https://a.test/x", &[], "", png);
        let har = to_har(std::slice::from_ref(&e));
        let content = &har["log"]["entries"][0]["response"]["content"];
        assert_eq!(
            (&content["text"], &content["size"]),
            (&json!("iVBO/w=="), &json!(4))
        );
        e.response = None;
        e.comment = Some("connection refused".into());
        let har = to_har(&[e]);
        let entry = &har["log"]["entries"][0];
        assert_eq!(entry["response"]["status"], 0);
        assert_eq!(entry["comment"], "connection refused");
    }

    #[test]
    fn masks_the_fields_of_multipart_forms() {
        let form = [("Content-Type", "multipart/form-data; boundary=b")];
        let field = |name: &str, value: &str| {
            format!("--b\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
        };
        let fields = field("user", "alice") + &field("password", "hunter2-long");
        let text = exchange(
            "http://a.test/x",
            &form,
            &(fields.clone() + "--b--\r\n"),
            response(&[], b""),
        );
        let file = "--b\r\nContent-Disposition: form-data; name=\"up\"; filename=\"a\"\r\n\r\n";
        let mut with_file = exchange("http://a.test/x", &form, "", response(&[], b""));
        with_file.request_body =
            [fields.as_bytes(), file.as_bytes(), b"\xff\r\n--b--\r\n"].concat();
        let har = to_har(&[text, with_file]);
        let post = |i: usize| har["log"]["entries"][i]["request"]["postData"].clone();
        let sent = post(0)["text"].as_str().unwrap().to_string();
        assert!(
            sent.contains("alice") && !sent.contains("hunter2"),
            "{sent}"
        );
        assert_eq!(post(1)["encoding"], "base64");
        let masked = fields.replace("hunter2-long", "masked-0002");
        let expected = [masked.as_bytes(), file.as_bytes(), b"\xff\r\n--b--\r\n"].concat();
        assert_eq!(post(1)["text"], base64(&expected));
    }
}
