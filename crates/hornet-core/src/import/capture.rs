//! Turning HAR entries into request/response steps: filtering noise,
//! folding redirects and parsing bodies.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use reqwest::Url;
use serde_json::Value;

use crate::encoding::percent_decode;
use crate::multipart;

use super::ImportOptions;
use super::har::{Har, HarContent, HarPostData};

const STATIC_MIME: &str = "text/css text/javascript application/javascript application/x-javascript text/ecmascript application/ecmascript text/html application/xhtml+xml application/font-woff application/font-woff2 application/x-font-ttf application/x-font-opentype application/vnd.ms-fontobject";
const STATIC_EXT: &str = "png jpg jpeg gif webp svg ico bmp avif tif tiff woff woff2 ttf otf eot css js mjs map html htm xhtml mp4 webm mp3 wav ogg m4a flac avi mov mkv wasm";
const BINARY_MIME: &str = "application/octet-stream application/pdf application/zip application/gzip application/x-gzip application/x-tar application/x-7z-compressed application/wasm application/x-protobuf application/protobuf application/msgpack application/x-msgpack application/cbor";
const EVENT_STREAM: &str = "text/event-stream";
/// Headers that tracing tools add to every request.
const TRACE_HEADERS: &str = "traceparent tracestate baggage sentry-trace uber-trace-id x-amzn-trace-id x-cloud-trace-context b3 x-b3-traceid x-b3-spanid x-b3-parentspanid x-b3-sampled x-b3-flags x-datadog-trace-id x-datadog-parent-id x-datadog-origin x-datadog-sampling-priority";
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
    pub host: String,
    pub raw_segments: Vec<String>,
    pub decoded_segments: Vec<String>,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub cookies: Vec<(String, String)>,
    pub content_type: Option<String>,
    pub body: BodyKind,
    pub status: u16,
    pub resp_headers: Vec<(String, String)>,
    /// Every cookie set by the response or by a redirect that led to it.
    pub set_cookies: Vec<SetCookie>,
    /// Fields of an HTML response that later requests may send back.
    pub page_fields: Vec<PageField>,
    pub resp_content_type: Option<String>,
    pub resp_body: RespBody,
    pub unmatched_redirect: bool,
}

/// A hidden form field or `<meta>` value, and the XPath that reads it.
#[derive(Clone)]
pub(crate) struct PageField {
    pub name: String,
    pub value: String,
    pub xpath: String,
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

pub(crate) fn binary_mime(mime: &str) -> bool {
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
        || in_words(TRACE_HEADERS, &n)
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

/// The fields of a form without files, or why they cannot be had.
fn multipart_fields(
    post: &HarPostData,
    content_type: &str,
) -> Result<Vec<(String, String)>, &'static str> {
    const FILE: &str = "has a file";
    if !multipart::is_multipart(content_type) {
        return Err("is not a form");
    }
    let base64 = (post.encoding.as_deref()).is_some_and(|e| e.eq_ignore_ascii_case("base64"));
    let body = match post.text.as_deref().filter(|t| !t.is_empty()) {
        Some(t) if base64 => super::har::base64_decode(t).unwrap_or_default(),
        Some(t) => t.as_bytes().to_vec(),
        None if post.params.iter().any(|p| p.file_name.is_some()) => return Err(FILE),
        None if !post.params.is_empty() => {
            let fields = post.params.iter();
            return Ok(fields.map(|p| (p.name.clone(), p.value.clone())).collect());
        }
        None => return Err("is missing from the capture"),
    };
    let parts = multipart::parse(&body, content_type).ok_or("could not be read")?;
    if parts.iter().any(|p| p.is_file) {
        return Err(FILE);
    }
    let fields = parts.into_iter().map(|p| {
        let value = String::from_utf8(body[p.value].to_vec());
        Ok((p.name, value.map_err(|_| "is not text")?))
    });
    fields.collect()
}

fn parse_request_body(
    post: Option<&HarPostData>,
    header_ct: Option<&str>,
    had_body: bool,
) -> (BodyKind, Option<String>) {
    let Some(post) = post else {
        // Browsers leave out bodies they no longer hold, uploads above all.
        let body = match header_ct.map(str::trim) {
            Some(ct) if had_body || ct.starts_with("multipart/") => BodyKind::Omitted(format!(
                "request body (`{}`) is missing from the capture",
                base_mime(ct)
            )),
            _ => BodyKind::None,
        };
        return (body, None);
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
        return match multipart_fields(post, &raw_mime) {
            Ok(fields) => (BodyKind::Form(fields), Some(mime)),
            Err(why) => (
                BodyKind::Omitted(format!("multipart request body {why}; omitted")),
                None,
            ),
        };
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
) -> (RespBody, Option<String>) {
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
        return (RespBody::None, (!mime.is_empty()).then_some(mime));
    }
    if binary_mime(&mime) {
        return (RespBody::Binary, Some(mime));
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
        );
    }
    if !textual_mime(&mime) {
        return (RespBody::Binary, Some(mime));
    }
    (
        RespBody::Text(text),
        Some(if mime.is_empty() {
            "text/plain".into()
        } else {
            mime
        }),
    )
}

/// A `Set-Cookie` header: which hosts receive the cookie, or no longer do.
#[derive(Clone)]
pub(crate) struct SetCookie {
    name: String,
    host: String,
    domain: Option<String>,
    cleared: bool,
}

/// Cookies set by one response. HAR writers may join several `Set-Cookie`
/// headers with newlines.
fn set_cookies(url: &Url, headers: &[(String, String)]) -> Vec<SetCookie> {
    let parse = |line: &str| {
        let mut parts = line.split(';').map(str::trim);
        let (name, value) = parts.next()?.split_once('=')?;
        let mut cookie = SetCookie {
            name: name.trim().into(),
            host: url.host_str().unwrap_or_default().into(),
            domain: None,
            cleared: value.trim().is_empty(),
        };
        for (key, value) in parts.filter_map(|p| p.split_once('=')) {
            match key.trim().to_ascii_lowercase().as_str() {
                "domain" => {
                    cookie.domain = Some(value.trim_start_matches('.').to_ascii_lowercase());
                }
                "max-age" => cookie.cleared |= value.parse::<i64>().is_ok_and(|age| age <= 0),
                "expires" => cookie.cleared |= value.contains("1970"),
                _ => {}
            }
        }
        Some(cookie)
    };
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .flat_map(|(_, v)| v.lines())
        .filter_map(parse)
        .collect()
}

/// Which cookie names the replayed session holds, and the step that first set
/// each of them. A later response may change the value; the jar follows it.
#[derive(Default)]
pub(crate) struct JarNames(Vec<(SetCookie, usize)>);

impl JarNames {
    pub(crate) fn apply(&mut self, step: usize, cookies: &[SetCookie]) {
        for c in cookies {
            let same = |(o, _): &(SetCookie, usize)| {
                o.name == c.name && o.domain == c.domain && (c.domain.is_some() || o.host == c.host)
            };
            if c.cleared {
                self.0.retain(|o| !same(o));
            } else if !self.0.iter().any(same) {
                self.0.push((c.clone(), step));
            }
        }
    }

    pub(crate) fn provider(&self, name: &str, host: &str) -> Option<usize> {
        let reaches = |c: &SetCookie| match &c.domain {
            Some(d) => host == d || host.strip_suffix(d).is_some_and(|h| h.ends_with('.')),
            None => host == c.host,
        };
        self.0
            .iter()
            .find(|(c, _)| c.name == name && reaches(c))
            .map(|(_, step)| *step)
    }
}

fn page_fields(html: &str) -> Vec<PageField> {
    let (mut out, mut seen) = (Vec::new(), HashMap::new());
    for tag in crate::html::tags(html) {
        let attr = match tag.name.as_str() {
            "input" => "value",
            "meta" => "content",
            _ => continue,
        };
        let (Some(name), Some(value)) = (tag.attr("name"), tag.attr(attr)) else {
            continue;
        };
        let nth = seen.entry((attr, name.to_string())).or_insert(0);
        *nth += 1;
        let hidden = attr == "content"
            || tag
                .attr("type")
                .is_some_and(|t| t.eq_ignore_ascii_case("hidden"));
        if hidden && !value.is_empty() && !name.contains(['\'', '{', '}']) {
            out.push(PageField {
                name: name.into(),
                value: value.into(),
                xpath: format!("(//{}[@name='{name}']/@{attr})[{nth}]", tag.name),
            });
        }
    }
    out
}

/// Every string a request sends that an earlier page may have provided.
fn sent_values(step: &RawStep) -> Vec<String> {
    let mut out: Vec<String> = step.decoded_segments.clone();
    out.extend(
        step.query
            .iter()
            .chain(&step.headers)
            .map(|(_, v)| v.clone()),
    );
    match &step.body {
        BodyKind::Form(pairs) => out.extend(pairs.iter().map(|(_, v)| v.clone())),
        BodyKind::Json(v) => {
            let mut leaves = Vec::new();
            super::infer::collect_leaves(v, "body", &mut leaves);
            out.extend(leaves.into_iter().map(|l| l.value));
        }
        _ => {}
    }
    out
}

pub(crate) fn lacks_cookies(step: &RawStep) -> bool {
    step.cookies.is_empty() && step.set_cookies.is_empty()
}

/// Pages are noise unless the flow depends on them: keeps a page only when it
/// is the first to provide a cookie or a hidden field that a kept later
/// request sends.
fn drop_unused_pages(
    steps: Vec<(RawStep, bool)>,
    skipped: &mut IndexMap<String, usize>,
) -> Vec<RawStep> {
    let (mut jar, mut field_from) = (JarNames::default(), HashMap::new());
    let mut cookie_from: Vec<Vec<usize>> = Vec::new();
    let no_cookies = steps.iter().all(|(s, _)| lacks_cookies(s));
    let first_page: HashMap<String, usize> = steps
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, (_, page))| *page)
        .map(|(i, (s, _))| (s.origin.clone(), i))
        .collect();
    for (i, (step, _)) in steps.iter().enumerate() {
        let providers = step.cookies.iter();
        cookie_from.push(
            providers
                .filter_map(|(name, _)| jar.provider(name, &step.host))
                .collect(),
        );
        jar.apply(i, &step.set_cookies);
        for f in &step.page_fields {
            if super::infer::links_without_name(&f.value) {
                field_from.entry(f.value.clone()).or_insert(i);
            }
        }
    }
    let mut needed: HashSet<usize> = HashSet::new();
    let mut out = Vec::new();
    for (i, (step, page)) in steps.into_iter().enumerate().rev() {
        if page && !needed.contains(&i) {
            bump(skipped, "static");
            continue;
        }
        needed.extend(&cookie_from[i]);
        needed.extend(sent_values(&step).iter().filter_map(|v| field_from.get(v)));
        // Without cookies in the capture, the session's first page is the best
        // guess for where the CSRF cookie comes from.
        if no_cookies
            && step
                .headers
                .iter()
                .any(|(n, _)| super::infer::usual_cookie(n).is_some())
        {
            needed.extend(first_page.get(&step.origin));
        }
        out.push(step);
    }
    out.reverse();
    out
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
        let mut cookies_set = set_cookies(&start.url, &start.resp_headers);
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
                cookies_set.extend(set_cookies(&entries[cur].url, &entries[cur].resp_headers));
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
        // An event stream lasts until the page closes, so a step would wait
        // for its end forever. Answers to a POST may be streams that do end.
        let asked_for = || base_mime(header(&start.headers, "accept").unwrap_or(""));
        if start.method == "GET"
            && (resp_mime == EVENT_STREAM || resp_mime.is_empty() && asked_for() == EVENT_STREAM)
        {
            bump(skipped, "event-stream");
            continue;
        }
        // HTML and static resources are only skipped for GET/HEAD; a form
        // login that lands on an HTML page is still part of the flow. The
        // file-extension rule only applies when the response has no MIME
        // type to judge by.
        // Pages are decided on at the end.
        let navigation = matches!(start.method.as_str(), "GET" | "HEAD");
        let html = matches!(resp_mime.as_str(), "text/html" | "application/xhtml+xml");
        let page = start.method == "GET" && html;
        if navigation
            && !page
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
        let (body, content_type) = parse_request_body(
            start.post.as_ref(),
            header(&start.headers, "content-type"),
            header(&start.headers, "content-length").is_some_and(|n| n.trim() != "0"),
        );
        let (mut resp_body, mut resp_content_type) =
            parse_response_body(fin.resp_content.as_ref(), &fin.resp_headers);
        let page_fields = match &resp_body {
            RespBody::Text(text) if html => page_fields(text),
            _ => Vec::new(),
        };
        let status = if fin.status == 304 {
            // Replaying the request now is unconditional; expect a normal
            // response and do not guess at its body.
            resp_body = RespBody::None;
            resp_content_type = None;
            200
        } else {
            fin.status
        };
        let step = RawStep {
            method: start.method.clone(),
            origin,
            host: start.url.host_str().unwrap_or_default().into(),
            raw_segments,
            decoded_segments,
            query,
            headers,
            cookies,
            content_type,
            body,
            status,
            resp_headers: fin.resp_headers.clone(),
            set_cookies: cookies_set,
            page_fields,
            resp_content_type,
            resp_body,
            unmatched_redirect: unmatched,
        };
        out.push((step, page));
    }
    if opts.keep_pages {
        return out.into_iter().map(|(step, _)| step).collect();
    }
    drop_unused_pages(out, skipped)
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
