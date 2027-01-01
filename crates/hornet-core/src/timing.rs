//! Where the time of a request went: looking up the host, opening the
//! connection, the TLS handshake, waiting for the response and reading it.
//!
//! reqwest does not tell, but lets its parts be replaced. A layer around its
//! connector sees when a connection is begun and ready, the resolver how long
//! the lookup took, and the store of TLS sessions when a handshake begins,
//! because that is when it is asked for an earlier session.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use rustls::client::danger::ServerCertVerifier;
use rustls::client::{
    ClientSessionMemoryCache, ClientSessionStore, Resumption, Tls12ClientSessionValue,
    Tls13ClientSessionValue,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, NamedGroup};
use serde::{Serialize, Serializer};
use tower::{Layer, Service};

use crate::load::{Latency, latency};
use crate::run::lock;

/// The phases of a request, one after the other. The first three are there
/// only if it opened a connection, and add up over redirects. A request right
/// after another sometimes opens one although that of the other gets free in
/// the meantime and is used: they are there then, too.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Timings {
    /// Looking up the address of the host.
    #[serde(serialize_with = "ms", skip_serializing_if = "Option::is_none")]
    pub dns: Option<Duration>,
    /// Opening the TCP connection, also through a proxy.
    #[serde(serialize_with = "ms", skip_serializing_if = "Option::is_none")]
    pub tcp: Option<Duration>,
    /// The TLS handshake.
    #[serde(serialize_with = "ms", skip_serializing_if = "Option::is_none")]
    pub tls: Option<Duration>,
    /// Sending the request and waiting for the headers of the response.
    #[serde(serialize_with = "ms", skip_serializing_if = "Option::is_none")]
    pub wait: Option<Duration>,
    /// Reading the body of the response.
    #[serde(serialize_with = "ms", skip_serializing_if = "Option::is_none")]
    pub receive: Option<Duration>,
}

fn ms<S: Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
    // Microseconds are as exact as this gets.
    let us = d.unwrap_or_default().as_micros();
    s.serialize_f64(us as f64 / 1000.0)
}

impl Timings {
    /// What the phases are called in results, in order.
    pub const NAMES: [&str; 5] = [
        "DNS lookup",
        "TCP connect",
        "TLS handshake",
        "Waiting",
        "Receiving",
    ];

    /// The phases in the order of [`Self::NAMES`].
    pub fn phases(&self) -> [Option<Duration>; 5] {
        [self.dns, self.tcp, self.tls, self.wait, self.receive]
    }

    pub(crate) fn map(&self, f: impl Fn(Duration) -> Duration) -> Timings {
        let [dns, tcp, tls, wait, receive] = self.phases().map(|phase| phase.map(&f));
        Timings {
            dns,
            tcp,
            tls,
            wait,
            receive,
        }
    }

    /// Adds the phases of another request.
    pub(crate) fn add(&mut self, other: &Timings) {
        for (sum, took) in [
            (&mut self.dns, other.dns),
            (&mut self.tcp, other.tcp),
            (&mut self.tls, other.tls),
            (&mut self.wait, other.wait),
            (&mut self.receive, other.receive),
        ] {
            if let Some(took) = took {
                *sum = Some(sum.unwrap_or_default() + took);
            }
        }
    }
}

/// How long the phases of many requests took, each over the requests that had
/// it: the `count` of `tcp` is how many opened a connection.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Phases {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dns: Option<Latency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp: Option<Latency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<Latency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<Latency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receive: Option<Latency>,
}

impl Phases {
    /// The phases in the order of [`Timings::NAMES`].
    pub fn all(&self) -> [Option<&Latency>; 5] {
        [&self.dns, &self.tcp, &self.tls, &self.wait, &self.receive].map(Option::as_ref)
    }
}

/// Microseconds with 2 significant digits, growing as needed. That keeps it
/// small, because there are many.
pub(crate) fn small_histogram() -> Histogram<u64> {
    let mut h = Histogram::new_with_bounds(1, 1_000_000, 2).expect("valid bounds");
    h.auto(true);
    h
}

/// Collects [`Phases`]; there is no histogram for a phase no request had.
#[derive(Default)]
pub(crate) struct PhaseTimes([Option<Histogram<u64>>; 5]);

impl PhaseTimes {
    pub(crate) fn record(&mut self, t: &Timings) {
        for (times, took) in self.0.iter_mut().zip(t.phases()) {
            if let Some(took) = took {
                let us = (took.as_micros() as u64).max(1);
                let times = times.get_or_insert_with(small_histogram);
                times.record(us).expect("a histogram that grows");
            }
        }
    }

    pub(crate) fn add(&mut self, other: &PhaseTimes) {
        for (times, more) in self.0.iter_mut().zip(&other.0) {
            if let Some(more) = more {
                *times.get_or_insert_with(small_histogram) += more;
            }
        }
    }

    pub(crate) fn stats(&self) -> Phases {
        let [dns, tcp, tls, wait, receive] = self.0.each_ref().map(|h| h.as_ref().map(latency));
        Phases {
            dns,
            tcp,
            tls,
            wait,
            receive,
        }
    }
}

tokio::task_local! {
    /// The phases of the request a task is sending.
    static REQUEST: Arc<Mutex<Timings>>;
    /// The connection a task is opening.
    static CONNECTION: Arc<Mutex<Connecting>>;
}

/// Runs `send`, which sends a request and ends when the headers of the
/// response are there, and says how long its phases took. Connections are seen
/// only with a client from [`client_builder`].
pub(crate) async fn timed<T>(send: impl Future<Output = T>) -> (T, Timings) {
    let phases = Arc::new(Mutex::new(Timings::default()));
    let started = Instant::now();
    let result = REQUEST.scope(phases.clone(), send).await;
    let elapsed = started.elapsed();
    let mut phases = *lock(&phases);
    let connecting = phases.phases().into_iter().flatten().sum();
    phases.wait = Some(elapsed.saturating_sub(connecting));
    (result, phases)
}

struct Connecting {
    started: Instant,
    dns: Option<Duration>,
    tls: Option<Instant>,
}

/// Adds a connection to the phases of its request when it is ready or given
/// up, for example because the time for the request is over.
struct Connected {
    request: Option<Arc<Mutex<Timings>>>,
    connection: Arc<Mutex<Connecting>>,
}

impl Drop for Connected {
    fn drop(&mut self) {
        let Some(request) = &self.request else {
            return;
        };
        let now = Instant::now();
        let c = lock(&self.connection);
        let tcp = c.tls.unwrap_or(now) - c.started;
        let tcp = tcp.saturating_sub(c.dns.unwrap_or_default());
        let tls = c.tls.map(|started| now - started);
        lock(request).add(&Timings {
            dns: c.dns,
            tcp: Some(tcp),
            tls,
            ..Timings::default()
        });
    }
}

/// Wraps the connector of a client.
#[derive(Clone)]
struct Timed<S>(S);

#[derive(Clone)]
struct TimedLayer;

impl<S> Layer<S> for TimedLayer {
    type Service = Timed<S>;

    fn layer(&self, inner: S) -> Timed<S> {
        Timed(inner)
    }
}

impl<S: Service<R>, R> Service<R> for Timed<S>
where
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, to: R) -> Self::Future {
        let connection = Arc::new(Mutex::new(Connecting {
            started: Instant::now(),
            dns: None,
            tls: None,
        }));
        let connected = Connected {
            request: REQUEST.try_with(Arc::clone).ok(),
            connection: connection.clone(),
        };
        let connect = self.0.call(to);
        Box::pin(CONNECTION.scope(connection, async move {
            let _connected = connected;
            connect.await
        }))
    }
}

/// Resolves names as reqwest does by default, with the system's resolver.
struct TimedResolver;

impl Resolve for TimedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let connection = CONNECTION.try_with(Arc::clone).ok();
        Box::pin(async move {
            let started = Instant::now();
            let found = tokio::net::lookup_host((name.as_str(), 0)).await;
            if let Some(c) = connection {
                lock(&c).dns = Some(started.elapsed());
            }
            let found: Vec<_> = found?.collect();
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// The usual store of TLS sessions, which notes when a handshake begins.
#[derive(Debug)]
struct TimedSessions(ClientSessionMemoryCache);

impl ClientSessionStore for TimedSessions {
    fn kx_hint(&self, server: &ServerName<'_>) -> Option<NamedGroup> {
        let _ = CONNECTION.try_with(|c| lock(c).tls = Some(Instant::now()));
        self.0.kx_hint(server)
    }

    fn set_kx_hint(&self, server: ServerName<'static>, group: NamedGroup) {
        self.0.set_kx_hint(server, group);
    }

    fn set_tls12_session(&self, server: ServerName<'static>, value: Tls12ClientSessionValue) {
        self.0.set_tls12_session(server, value);
    }

    fn tls12_session(&self, server: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        self.0.tls12_session(server)
    }

    fn remove_tls12_session(&self, server: &ServerName<'static>) {
        self.0.remove_tls12_session(server);
    }

    fn insert_tls13_ticket(&self, server: ServerName<'static>, value: Tls13ClientSessionValue) {
        self.0.insert_tls13_ticket(server, value);
    }

    fn take_tls13_ticket(&self, server: &ServerName<'static>) -> Option<Tls13ClientSessionValue> {
        self.0.take_tls13_ticket(server)
    }
}

/// Like `reqwest::Client::builder`, for a client whose connections
/// [`Timings`] can tell apart.
pub fn client_builder() -> Result<reqwest::ClientBuilder, String> {
    Ok(reqwest::Client::builder()
        .connector_layer(TimedLayer)
        .dns_resolver(TimedResolver)
        .tls_backend_preconfigured(tls_config()?))
}

/// What reqwest sets up by default, with the system's root certificates.
fn tls_config() -> Result<ClientConfig, String> {
    static VERIFIER: OnceLock<Result<Arc<dyn ServerCertVerifier>, String>> = OnceLock::new();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    // Reading the certificates takes a while, and they can be shared.
    let verifier = VERIFIER.get_or_init(|| {
        // The first random number takes some 20 ms, which would count as part
        // of the first connection.
        let _ = provider.secure_random.fill(&mut [0]);
        rustls_platform_verifier::Verifier::new(provider.clone())
            .map(|v| Arc::new(v) as Arc<dyn ServerCertVerifier>)
            .map_err(|e| format!("cannot read the root certificates: {e}"))
    });
    config_with(provider, verifier.clone()?)
}

fn config_with(
    provider: Arc<CryptoProvider>,
    verifier: Arc<dyn ServerCertVerifier>,
) -> Result<ClientConfig, String> {
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = vec!["h2".into(), "http/1.1".into()];
    // Every client has sessions of its own, as separate users would.
    let sessions = TimedSessions(ClientSessionMemoryCache::new(256));
    config.resumption = Resumption::store(Arc::new(sessions));
    Ok(config)
}

#[cfg(test)]
mod tests {
    use rustls::client::WebPkiServerVerifier;
    use rustls::pki_types::PrivateKeyDer;
    use rustls::{RootCertStore, ServerConfig, SupportedProtocolVersion};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    const DELAY: Duration = Duration::from_millis(200);

    /// Answers every request on a connection, slowly, in two parts.
    async fn slow_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0; 1024];
                    while stream.read(&mut request).await.is_ok_and(|n| n > 0) {
                        // To a TLS client this is no answer, which fails the handshake.
                        tokio::time::sleep(DELAY).await;
                        let head = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n";
                        stream.write_all(head).await.unwrap();
                        tokio::time::sleep(DELAY).await;
                        stream.write_all(b"ok").await.unwrap();
                    }
                });
            }
        });
        format!("localhost:{port}")
    }

    fn client() -> reqwest::Client {
        client_builder().unwrap().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn sees_connections_only_when_they_are_opened() {
        let url = format!("http://{}", slow_server().await);
        let client = client();
        let (first, t) = timed(client.get(&url).send()).await;
        assert!(
            t.dns.is_some() && t.tcp.is_some() && t.tls.is_none(),
            "{t:?}"
        );
        assert!((DELAY..DELAY * 2).contains(&t.wait.unwrap()), "{t:?}");
        first.unwrap().text().await.unwrap();
        // The client takes the connection back in the background.
        tokio::time::sleep(DELAY / 4).await;
        let (second, t) = timed(client.get(&url).send()).await;
        second.unwrap();
        assert_eq!((t.dns, t.tcp), (None, None));
    }

    #[tokio::test]
    async fn tells_the_handshake_from_the_connection() {
        let url = format!("https://{}", slow_server().await);
        let (result, t) = timed(client().get(&url).send()).await;
        assert!(result.is_err());
        assert!(t.tls.unwrap() >= DELAY, "{t:?}");
        assert!(t.tcp.unwrap() < DELAY && t.wait.unwrap() < DELAY, "{t:?}");
    }

    /// Waits before each handshake and each answer.
    async fn slow_tls(version: &'static SupportedProtocolVersion) -> (String, reqwest::Client) {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let made = rcgen::generate_simple_self_signed(["localhost".into()]).unwrap();
        let cert = made.cert.der().clone();
        let key = PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap();
        let config = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[version])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::time::sleep(DELAY).await;
                let mut stream = acceptor.accept(stream).await.unwrap();
                let read = stream.read(&mut [0; 1024]).await;
                assert!(read.unwrap() > 0);
                tokio::time::sleep(DELAY).await;
                let answer = b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 2\r\n\r\nok";
                stream.write_all(answer).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let mut roots = RootCertStore::empty();
        roots.add(cert).unwrap();
        let verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .connector_layer(TimedLayer)
            .dns_resolver(TimedResolver)
            .tls_backend_preconfigured(config_with(provider, verifier).unwrap())
            .build()
            .unwrap();
        (format!("https://localhost:{port}"), client)
    }

    #[tokio::test]
    async fn sees_every_phase_of_a_secure_request() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let (url, client) = slow_tls(version).await;
            // The second one resumes the session of the first.
            for _ in 0..2 {
                let (response, t) = timed(client.get(&url).send()).await;
                assert_eq!(response.unwrap().text().await.unwrap(), "ok");
                assert!(t.dns.is_some() && t.tcp.unwrap() < DELAY, "{t:?}");
                assert!((DELAY..DELAY * 2).contains(&t.tls.unwrap()), "{t:?}");
                assert!((DELAY..DELAY * 2).contains(&t.wait.unwrap()), "{t:?}");
            }
        }
    }

    #[tokio::test]
    async fn sees_a_phase_that_runs_out_of_time() {
        let url = format!("https://{}", slow_server().await);
        let request = client().get(&url).timeout(DELAY / 2);
        let (result, t) = timed(request.send()).await;
        assert!(result.unwrap_err().is_timeout());
        assert!(t.tls.unwrap() >= DELAY / 4, "{t:?}");
    }
}
