//! Turning HAR entries into request/response steps: filtering noise,
//! folding redirects and parsing bodies.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use reqwest::Url;
use serde_json::Value;

use crate::encoding::percent_decode;

use super::ImportOptions;
use super::har::{Har, HarContent, HarPostData};

const STATIC_MIME: &str = "text/css text/javascript application/javascript application/x-javascript text/ecmascript application/ecmascript text/html application/xhtml+xml application/font-woff application/font-woff2 application/x-font-ttf application/x-font-opentype application/vnd.ms-fontobject";
const STATIC_EXT: &str = "png jpg jpeg gif webp svg ico bmp avif tif tiff woff woff2 ttf otf eot css js mjs map html htm xhtml mp4 webm mp3 wav ogg m4a flac avi mov mkv wasm";
const BINARY_MIME: &str = "application/octet-stream application/pdf application/zip application/gzip application/x-gzip application/x-tar application/x-7z-compressed application/wasm application/x-protobuf application/protobuf application/msgpack application/x-msgpack application/cbor";
const DROP_HEADERS: &str = "host connection keep-alive proxy-authenticate proxy-authorization proxy-connection te trailer transfer-encoding upgrade content-length content-encoding accept-encoding accept-language user-agent referer origin dnt upgrade-insecure-requests cache-control pragma priority expect http2-settings cookie content-type";

#[derive(Clone)]
pub(crate) struct Entry {
    pub index: usize,
    pub ts: i64,
    pub method: String,
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub post: Option<HarPostData>,
    pub status: u16,
    pub resp_headers: Vec<(String, String)>,
    pub resp_content: Option<HarContent>,
    pub redirect: Option<String>,
}

#[derive(Clone)]
pub(crate) struct RawStep {
    pub method: String,
    pub origin: String,
    pub raw_segments: Vec<String>,
    pub decoded_segments: Vec<String>,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub cookies: Vec<(String, String)>,
    pub content_type: Option<String>,
    pub body: BodyKind,
    pub status: u16,
    pub resp_headers: Vec<(String, String)>,
    pub set_cookies: Vec<String>,
    pub resp_content_type: Option<String>,
    pub resp_body: RespBody,
    pub unmatched_redirect: bool,
}

#[derive(Clone)]
pub(crate) enum BodyKind {
    None,
    Json(Value),
    Form(Vec<(String, String)>),
    Text(String),
    Omitted(String),
}

#[derive(Clone)]
pub(crate) enum RespBody {
    None,
    Json(Value),
    Text(String),
    Binary,
}

pub(crate) fn bump(s: &mut IndexMap<String, usize>, r: &str) {
    *s.entry(r.into()).or_insert(0) += 1;
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn base_mime(s: &str) -> String {
    s.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

pub(crate) fn in_words(list: &str, word: &str) -> bool {
    list.split_ascii_whitespace().any(|item| item == word)
}

fn static_mime(mime: &str) -> bool {
    mime.starts_with("image/")
        || mime.starts_with("font/")
        || mime.starts_with("audio/")
        || mime.starts_with("video/")
        || in_words(STATIC_MIME, mime)
}

fn static_ext(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .and_then(|s| s.rsplit_once('.'))
        .is_some_and(|(_, ext)| in_words(STATIC_EXT, &ext.to_ascii_lowercase()))
}

fn binary_mime(mime: &str) -> bool {
    mime.starts_with("image/")
        || mime.starts_with("audio/")
        || mime.starts_with("video/")
        || mime.starts_with("font/")
        || in_words(BINARY_MIME, mime)
}

fn textual_mime(mime: &str) -> bool {
    mime.is_empty()
        || mime.starts_with("text/")
        || mime.contains("json")
        || mime == "application/xml"
        || mime.ends_with("+xml")
        || mime.contains("javascript")
        || mime == "application/x-www-form-urlencoded"
        || mime == "application/graphql"
}

/// Request headers that are transport noise or would replay a conditional
/// request. `If-Match` is meaningful to the application and is kept.
fn drop_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with(':')
        || n.starts_with("sec-")
        || (n.starts_with("if-") && n != "if-match")
        || in_words(DROP_HEADERS, &n)
}

fn parse_form(text: &str) -> Vec<(String, String)> {
    text.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((key, value)) => (percent_decode(key, true), percent_decode(value, true)),
            None => (percent_decode(part, true), String::new()),
        })
        .collect()
}

pub(crate) fn split_path(path: &str) -> Vec<String> {
    path.strip_prefix('/')
        .unwrap_or(path)
        .split('/')
        .map(str::to_string)
        .collect()
}

pub(crate) fn parse_entry(
    entry: &super::har::HarEntry,
    index: usize,
) -> Result<Entry, &'static str> {
    let (Some(req), Some(resp)) = (&entry.request, &entry.response) else {
        return Err("invalid");
    };
    if req.method.trim().is_empty() || req.url.trim().is_empty() {
        return Err("invalid");
    }
    let Ok(url) = Url::parse(req.url.trim()) else {
        return Err("invalid");
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Err(if matches!(url.scheme(), "ws" | "wss") {
            "websocket"
        } else {
            "invalid"
        });
    }
    if resp.status <= 0 {
        return Err("no-response");
    }
    let status = resp.status.min(u16::MAX as i64) as u16;
    let headers: Vec<_> = req
        .headers
        .iter()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect();
    let resp_headers: Vec<_> = resp
        .headers
        .iter()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect();
    if status == 101
        || header(&headers, "upgrade").is_some_and(|v| v.to_ascii_lowercase().contains("websocket"))
    {
        return Err("websocket");
    }
    if req.method.eq_ignore_ascii_case("OPTIONS")
        && header(&headers, "access-control-request-method").is_some()
    {
        return Err("cors-preflight");
    }
    let redirect = header(&resp_headers, "location")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            resp.redirect_url
                .as_deref()
                .filter(|v| !v.trim().is_empty())
        })
        .map(|v| v.trim().to_string());
    // Entries without a usable start time sort last, keeping their order
    // relative to each other because the sort is stable.
    let ts = entry
        .started_date_time
        .as_deref()
        .and_then(super::har::timestamp_ms)
        .unwrap_or(i64::MAX);
    Ok(Entry {
        index,
        ts,
        method: req.method.trim().to_ascii_uppercase(),
        url,
        headers,
        post: req.post_data.clone(),
        status,
        resp_headers,
        resp_content: resp.content.clone(),
        redirect,
    })
}

fn parse_request_body(
    post: Option<&HarPostData>,
    header_ct: Option<&str>,
) -> (BodyKind, Option<String>) {
    let Some(post) = post else {
        return (BodyKind::None, None);
    };
    let raw_mime = {
        let declared = post.mime_type.trim();
        if declared.is_empty() {
            header_ct.unwrap_or("").trim().to_string()
        } else {
            declared.to_string()
        }
    };
    let mime = base_mime(&raw_mime);
    if mime.starts_with("multipart/") {
        return (
            BodyKind::Omitted("multipart request body omitted".into()),
            None,
        );
    }
    if binary_mime(&mime) {
        return (
            BodyKind::Omitted("binary request body omitted".into()),
            None,
        );
    }
    let text = match (
        &post.text,
        post.encoding
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case("base64")),
    ) {
        (Some(t), false) if !t.is_empty() => Some(t.clone()),
        (Some(t), true) if !t.is_empty() => {
            match super::har::base64_decode(t).and_then(|b| String::from_utf8(b).ok()) {
                Some(s) => Some(s),
                None => {
                    return (
                        BodyKind::Omitted("binary request body omitted".into()),
                        None,
                    );
                }
            }
        }
        _ => None,
    };
    if text.is_none() && mime == "application/x-www-form-urlencoded" && !post.params.is_empty() {
        let pairs = post
            .params
            .iter()
            .map(|p| (p.name.clone(), p.value.clone()))
            .collect();
        return (BodyKind::Form(pairs), Some(mime));
    }
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return (BodyKind::None, None);
    };
    if mime == "application/x-www-form-urlencoded" {
        return (BodyKind::Form(parse_form(&text)), Some(mime));
    }
    let json_like = mime.contains("json") || mime.ends_with("+json");
    if json_like || (mime.is_empty() && text.trim_start().starts_with(['{', '['])) {
        return match serde_json::from_str(&text) {
            Ok(value) => (
                BodyKind::Json(value),
                Some(if json_like {
                    raw_mime
                } else {
                    "application/json".into()
                }),
            ),
            Err(_) => (
                BodyKind::Omitted("JSON request body could not be parsed; omitted".into()),
                None,
            ),
        };
    }
    if !textual_mime(&mime) {
        return (
            BodyKind::Omitted(format!(
                "unsupported request body content type `{raw_mime}`; omitted"
            )),
            None,
        );
    }
    // A text body that is really a JSON object or array is treated as JSON,
    // keeping its captured content type (the runner serialises objects for
    // non-form content types).
    if let Ok(value) = serde_json::from_str::<Value>(&text)
        && matches!(value, Value::Object(_) | Value::Array(_))
    {
        return (
            BodyKind::Json(value),
            Some(if mime.is_empty() {
                "application/json".into()
            } else {
                raw_mime
            }),
        );
    }
    (
        BodyKind::Text(text),
        Some(if mime.is_empty() {
            "text/plain".into()
        } else {
            raw_mime
        }),
    )
}

fn parse_response_body(
    content: Option<&HarContent>,
    headers: &[(String, String)],
) -> (RespBody, Option<String>, Vec<String>) {
    let mut set_cookies = Vec::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("set-cookie")
            && let Some(value) = v
                .split(';')
                .next()
                .and_then(|p| p.split_once('='))
                .map(|(_, v)| v.trim())
            && !value.is_empty()
        {
            set_cookies.push(value.to_string());
        }
    }
    let mime = {
        let m = content.map(|c| base_mime(&c.mime_type)).unwrap_or_default();
        if m.is_empty() {
            base_mime(header(headers, "content-type").unwrap_or(""))
        } else {
            m
        }
    };
    let text = content.and_then(HarContent::text).unwrap_or_default();
    if text.is_empty() {
        return (
            RespBody::None,
            (!mime.is_empty()).then_some(mime),
            set_cookies,
        );
    }
    if binary_mime(&mime) {
        return (RespBody::Binary, Some(mime), set_cookies);
    }
    let json_like = mime.contains("json") || mime.ends_with("+json");
    if (json_like
        || ((mime.is_empty() || mime.starts_with("text/plain"))
            && text.trim_start().starts_with(['{', '['])))
        && let Ok(value) = serde_json::from_str::<Value>(&text)
    {
        return (
            RespBody::Json(value),
            Some(if mime.is_empty() {
                "application/json".into()
            } else {
                mime
            }),
            set_cookies,
        );
    }
    if !textual_mime(&mime) {
        return (RespBody::Binary, Some(mime), set_cookies);
    }
    (
        RespBody::Text(text),
        Some(if mime.is_empty() {
            "text/plain".into()
        } else {
            mime
        }),
        set_cookies,
    )
}

fn same_url(a: &Url, b: &Url) -> bool {
    let (mut a, mut b) = (a.clone(), b.clone());
    a.set_fragment(None);
    b.set_fragment(None);
    a == b
}

/// The method a browser uses when it follows a redirect with `status`.
fn redirect_method(status: u16, method: &str) -> String {
    let method = method.to_ascii_uppercase();
    match status {
        303 => {
            if method == "HEAD" {
                "HEAD".into()
            } else {
                "GET".into()
            }
        }
        301 | 302 if method == "POST" => "GET".into(),
        _ => method,
    }
}

pub(crate) fn build_raw_steps(
    har: &Har,
    opts: &ImportOptions,
    skipped: &mut IndexMap<String, usize>,
) -> Vec<RawStep> {
    for _ in 0..har.invalid {
        bump(skipped, "invalid");
    }
    let mut entries: Vec<Entry> = har
        .entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match parse_entry(e, i) {
            Ok(en) => Some(en),
            Err(r) => {
                bump(skipped, r);
                None
            }
        })
        .collect();
    // Start-time order; entries without a usable time are moved to the end
    // while keeping their order relative to their neighbours.
    entries.sort_by_key(|e| (e.ts, e.index));
    let allowed: HashSet<String> = opts
        .origins
        .iter()
        .map(|o| {
            Url::parse(o)
                .map(|u| u.origin().ascii_serialization())
                .unwrap_or_else(|_| o.trim_end_matches('/').to_string())
        })
        .collect();
    let mut used = vec![false; entries.len()];
    let mut out = Vec::new();
    for i in 0..entries.len() {
        if used[i] {
            continue;
        }
        let start = &entries[i];
        let (mut cur, mut redirects, mut unmatched) = (i, 0, false);
        while matches!(entries[cur].status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = entries[cur].redirect.clone() else {
                break;
            };
            let Ok(target) = entries[cur].url.join(&loc) else {
                break;
            };
            let implied = redirect_method(entries[cur].status, &entries[cur].method);
            // Only the immediately following entry can be the direct
            // continuation of this redirect; an unrelated later visit to the
            // same URL stays its own step.
            let next = cur + 1;
            if next < entries.len()
                && !used[next]
                && same_url(&entries[next].url, &target)
                && entries[next].method.eq_ignore_ascii_case(&implied)
            {
                used[next] = true;
                redirects += 1;
                cur = next;
            } else {
                unmatched = true;
                break;
            }
        }
        for _ in 0..redirects {
            bump(skipped, "redirect");
        }
        let fin = &entries[cur];
        let origin = start.url.origin().ascii_serialization();
        if !allowed.is_empty() && !allowed.contains(&origin) {
            bump(skipped, "origin");
            continue;
        }
        let resp_mime = {
            let m = fin
                .resp_content
                .as_ref()
                .map(|c| base_mime(&c.mime_type))
                .unwrap_or_default();
            if m.is_empty() {
                base_mime(header(&fin.resp_headers, "content-type").unwrap_or(""))
            } else {
                m
            }
        };
        // HTML and static resources are only skipped for GET/HEAD; a form
        // login that lands on an HTML page is still part of the flow. The
        // file-extension rule only applies when the response has no MIME
        // type to judge by.
        let navigation = matches!(start.method.as_str(), "GET" | "HEAD");
        if navigation
            && (static_mime(&resp_mime) || (resp_mime.is_empty() && static_ext(fin.url.path())))
        {
            bump(skipped, "static");
            continue;
        }
        let raw_segments = split_path(start.url.path());
        let decoded_segments = raw_segments
            .iter()
            .map(|s| percent_decode(s, false))
            .collect();
        let query = start
            .url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let (mut headers, mut cookies) = (Vec::new(), Vec::new());
        for (name, value) in &start.headers {
            if name.eq_ignore_ascii_case("cookie") {
                for part in value.split(';') {
                    if let Some((k, v)) = part.trim().split_once('=')
                        && !k.trim().is_empty()
                        && !cookies.iter().any(|(c, _)| c == k.trim())
                    {
                        cookies
                            .push((k.trim().to_string(), v.trim().trim_matches('"').to_string()));
                    }
                }
                continue;
            }
            if drop_header(name) || (name.eq_ignore_ascii_case("accept") && value.trim() == "*/*") {
                continue;
            }
            if let Some((_, v)) = headers
                .iter_mut()
                .find(|(k, _): &&mut (String, String)| k.eq_ignore_ascii_case(name))
            {
                if !v.is_empty() {
                    v.push_str(", ");
                }
                v.push_str(value);
            } else {
                headers.push((name.clone(), value.clone()));
            }
        }
        let (body, content_type) =
            parse_request_body(start.post.as_ref(), header(&start.headers, "content-type"));
        let (mut resp_body, mut resp_content_type, set_cookies) =
            parse_response_body(fin.resp_content.as_ref(), &fin.resp_headers);
        let status = if fin.status == 304 {
            // Replaying the request now is unconditional; expect a normal
            // response and do not guess at its body.
            resp_body = RespBody::None;
            resp_content_type = None;
            200
        } else {
            fin.status
        };
        out.push(RawStep {
            method: start.method.clone(),
            origin,
            raw_segments,
            decoded_segments,
            query,
            headers,
            cookies,
            content_type,
            body,
            status,
            resp_headers: fin.resp_headers.clone(),
            set_cookies,
            resp_content_type,
            resp_body,
            unmatched_redirect: unmatched,
        });
    }
    out
}

/// Counts repeated query names and keeps their first-appearance order.
pub(crate) fn query_names(step: &RawStep) -> Vec<(String, bool)> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for (name, _) in &step.query {
        *counts.entry(name.as_str()).or_default() += 1;
    }
    let mut seen = HashSet::new();
    step.query
        .iter()
        .filter(|(name, _)| seen.insert(name.as_str()))
        .map(|(name, _)| (name.clone(), counts[name.as_str()] > 1))
        .collect()
}
