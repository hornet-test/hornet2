//! `hornet record`: a reverse proxy that notes the traffic it passes on.
//!
//! Clients talk to the proxy instead of the API. Messages are passed on as
//! they are, apart from what ties them to one address: `Host`, `Origin` and
//! `Referer` on the way in, `Location` and cookie attributes on the way out.
//! The notes hold the target's side, as if the client had called it directly.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use reqwest::Url;
use tokio::net::TcpListener;

use crate::har::{Exchange, ResponseData};

/// Larger bodies are passed on but left out of the notes.
const MAX_BODY: usize = 10 * 1024 * 1024;
/// How long requests in flight may take to finish after a stop.
const GRACE: Duration = Duration::from_secs(3);

type Notes = Arc<Mutex<Vec<Exchange>>>;
type AnyBody = BoxBody<Bytes, reqwest::Error>;

/// Checks a `--target`: an origin, because paths are passed on unchanged.
pub fn parse_target(s: &str) -> Result<Url, String> {
    let url = Url::parse(s).map_err(|e| e.to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("expected an http or https URL".into());
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err("expected scheme, host and port only; paths are passed on unchanged".into());
    }
    Ok(url)
}

/// Passes requests on to `target` until `stop` completes, then returns them
/// in the order they arrived.
pub async fn record(
    listener: TcpListener,
    target: Url,
    stop: impl Future<Output = ()>,
) -> Result<Vec<Exchange>, String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let notes = Notes::default();
    let proxy = Arc::new(Proxy {
        client,
        target,
        notes: notes.clone(),
    });
    let connections = GracefulShutdown::new();
    let mut stop = std::pin::pin!(stop);
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                // Such as too many open files: the next one may work.
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            () = &mut stop => break,
        };
        let proxy = proxy.clone();
        let service = service_fn(move |req| {
            let proxy = proxy.clone();
            async move { Ok::<_, Infallible>(proxy.pass_on(req).await) }
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .serve_connection(TokioIo::new(stream), service);
        let connection = connections.watch(connection);
        // A connection that breaks off concerns its client only.
        tokio::spawn(async move { drop(connection.await) });
    }
    drop(listener);
    let _ = tokio::time::timeout(GRACE, connections.shutdown()).await;
    Ok(std::mem::take(&mut *lock(&notes)))
}

fn lock(notes: &Notes) -> MutexGuard<'_, Vec<Exchange>> {
    notes.lock().unwrap_or_else(|p| p.into_inner())
}

struct Proxy {
    client: reqwest::Client,
    target: Url,
    notes: Notes,
}

impl Proxy {
    async fn pass_on(&self, req: Request<Incoming>) -> Response<AnyBody> {
        let (started, clock) = (SystemTime::now(), Instant::now());
        let (parts, body) = req.into_parts();
        if parts.method == hyper::Method::CONNECT || parts.headers.contains_key(header::UPGRADE) {
            let text = "hornet record does not pass on WebSocket or CONNECT requests\n";
            return plain(StatusCode::NOT_IMPLEMENTED, text.into());
        }
        let own_origin = parts
            .headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .map(|host| format!("http://{host}"))
            .unwrap_or_default();
        let mut url = self.target.clone();
        url.set_path(parts.uri.path());
        url.set_query(parts.uri.query());
        let headers = self.request_headers(&parts.headers, &own_origin);
        // Reserve the place now: responses may finish in another order.
        let index = {
            let mut notes = lock(&self.notes);
            notes.push(Exchange {
                started,
                elapsed: Duration::ZERO,
                method: parts.method.to_string(),
                url: url.clone(),
                request_headers: pairs(&headers),
                request_body: Vec::new(),
                response: None,
                timings: None,
                secrets: Vec::new(),
                comment: None,
            });
            notes.len() - 1
        };
        let note = |change: &dyn Fn(&mut Exchange)| {
            if let Some(e) = lock(&self.notes).get_mut(index) {
                e.elapsed = clock.elapsed();
                change(e);
            }
        };
        let body = match body.collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => {
                note(&|n| n.comment = Some(format!("reading the request: {e}")));
                return plain(StatusCode::BAD_REQUEST, format!("{e}\n"));
            }
        };
        if body.len() <= MAX_BODY {
            note(&|n| n.request_body = body.to_vec());
        } else {
            note(&|n| n.comment = Some("request body too large to record".into()));
        }
        let has_body = !body.is_empty() || parts.headers.contains_key(header::CONTENT_LENGTH);
        let mut upstream = self.client.request(parts.method, url).headers(headers);
        if has_body {
            upstream = upstream.body(body);
        }
        let received = match upstream.send().await {
            Ok(r) => r,
            Err(e) => {
                let why = reasons(&e.without_url());
                let text = format!("hornet record: no response from {}: {why}\n", self.target);
                note(&|n| n.comment = Some(why.clone()));
                return plain(StatusCode::BAD_GATEWAY, text);
            }
        };
        note(&|n| {
            n.response = Some(ResponseData {
                status: received.status().as_u16(),
                http_version: format!("{:?}", received.version()),
                headers: pairs(received.headers()),
                body: Vec::new(),
            });
        });
        let mut response = Response::new(());
        *response.status_mut() = received.status();
        *response.headers_mut() = self.response_headers(received.headers(), &own_origin);
        let body = Noted {
            inner: received.into(),
            notes: self.notes.clone(),
            index,
            clock,
        };
        response.map(|()| BodyExt::boxed(body))
    }

    fn origin(&self) -> String {
        self.target.origin().ascii_serialization()
    }

    fn request_headers(&self, from: &HeaderMap, own_origin: &str) -> HeaderMap {
        let mut out = end_to_end(from);
        for name in [
            header::HOST,
            header::CONTENT_LENGTH,
            // Ask for full, readable bodies.
            header::ACCEPT_ENCODING,
            header::IF_NONE_MATCH,
            header::IF_MODIFIED_SINCE,
        ] {
            // `If-None-Match` on a write is a condition the API must see.
            if name != header::IF_NONE_MATCH || !from.contains_key(header::CONTENT_LENGTH) {
                out.remove(name);
            }
        }
        out.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        for name in [header::ORIGIN, header::REFERER] {
            move_origin(&mut out, name, own_origin, &self.origin());
        }
        out
    }

    fn response_headers(&self, from: &HeaderMap, own_origin: &str) -> HeaderMap {
        let mut out = end_to_end(from);
        for name in [header::LOCATION, header::ACCESS_CONTROL_ALLOW_ORIGIN] {
            move_origin(&mut out, name, &self.origin(), own_origin);
        }
        out.remove(header::SET_COOKIE);
        for cookie in from.get_all(header::SET_COOKIE) {
            let local = cookie.to_str().ok().map(local_cookie);
            let local = local.and_then(|c| HeaderValue::from_str(&c).ok());
            out.append(header::SET_COOKIE, local.unwrap_or_else(|| cookie.clone()));
        }
        out
    }
}

/// Lets a browser keep a cookie that was set for the target's host over TLS.
/// Prefixed names are only valid with `Secure`, which browsers accept from
/// `localhost`.
fn local_cookie(cookie: &str) -> String {
    let prefixed = cookie.starts_with("__Host-") || cookie.starts_with("__Secure-");
    let keep = |part: &&str| {
        let part = part.trim().to_ascii_lowercase();
        !part.starts_with("domain=")
            && (prefixed || !matches!(part.as_str(), "secure" | "samesite=none" | "partitioned"))
    };
    let mut parts = cookie.split(';');
    let first = parts.next().unwrap_or_default();
    std::iter::once(first)
        .chain(parts.filter(keep))
        .collect::<Vec<_>>()
        .join(";")
}

/// Replaces the origin a header value starts with.
fn move_origin(headers: &mut HeaderMap, name: HeaderName, from: &str, to: &str) {
    let moved = headers
        .get(&name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix(from))
        .filter(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
        .and_then(|rest| HeaderValue::from_str(&format!("{to}{rest}")).ok());
    if let Some(value) = moved {
        headers.insert(name, value);
    }
}

/// The headers that are not about one connection (RFC 9110, section 7.6.1).
fn end_to_end(from: &HeaderMap) -> HeaderMap {
    let mut out = from.clone();
    let listed: Vec<HeaderName> = from
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    let fixed = [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
    ];
    for name in listed.into_iter().chain(fixed) {
        out.remove(name);
    }
    out
}

/// An error with its causes; the outermost message alone says little.
fn reasons(e: &dyn std::error::Error) -> String {
    let causes = std::iter::successors(Some(e), |e| e.source());
    causes
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

fn pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into()))
        .collect()
}

fn plain(status: StatusCode, text: String) -> Response<AnyBody> {
    let body = Full::new(Bytes::from(text)).map_err(|never| match never {});
    let mut response = Response::new(BodyExt::boxed(body));
    *response.status_mut() = status;
    response
}

/// A response body that is noted while it streams to the client.
struct Noted {
    inner: reqwest::Body,
    notes: Notes,
    index: usize,
    clock: Instant,
}

impl Body for Noted {
    type Data = Bytes;
    type Error = reqwest::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, reqwest::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled
            && let Some(data) = frame.data_ref()
            && let Some(e) = lock(&self.notes).get_mut(self.index)
        {
            e.elapsed = self.clock.elapsed();
            if let Some(r) = e.response.as_mut().filter(|_| e.comment.is_none()) {
                if r.body.len() + data.len() <= MAX_BODY {
                    r.body.extend_from_slice(data);
                } else {
                    r.body.clear();
                    e.comment = Some("response body too large to record".into());
                }
            }
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_origins() {
        assert!(parse_target("https://api.test:8443").is_ok());
        for bad in [
            "api.test",
            "ftp://api.test",
            "https://api.test/v1",
            "http://a.test?x=1",
        ] {
            assert!(parse_target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn cookies_lose_what_ties_them_to_the_target() {
        let c = "sid=1; Domain=api.test; Path=/; Secure; HttpOnly; SameSite=None";
        assert_eq!(local_cookie(c), "sid=1; Path=/; HttpOnly");
        let c = "__Host-sid=1; Path=/; Secure; SameSite=None";
        assert_eq!(local_cookie(c), c);
    }

    #[test]
    fn only_whole_origins_are_replaced() {
        let mut h = HeaderMap::new();
        for (value, want) in [
            ("http://a.test/x?y", "http://b.test/x?y"),
            ("http://a.test", "http://b.test"),
            ("http://a.test.evil/x", "http://a.test.evil/x"),
            ("/x", "/x"),
        ] {
            h.insert(header::LOCATION, HeaderValue::from_static(value));
            move_origin(&mut h, header::LOCATION, "http://a.test", "http://b.test");
            assert_eq!(h[header::LOCATION], want);
        }
    }
}
