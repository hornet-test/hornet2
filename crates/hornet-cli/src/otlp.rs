//! Sending spans to an OpenTelemetry collector or another tool that takes
//! OTLP over HTTP, set up by the `OTEL_*` variables other tools use too.

use std::time::Duration;

use hornet_core::WorkflowReport;
use hornet_core::otlp::{export_request, spans};
use reqwest::{StatusCode, Url};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout_at};

/// Spans in one request.
const BATCH: usize = 512;
/// How long spans wait for others to go with them.
const FLUSH: Duration = Duration::from_secs(1);

pub struct Exporter {
    endpoint: Url,
    headers: Vec<(String, String)>,
    resource: Vec<(String, String)>,
    timeout: Duration,
}

impl Exporter {
    /// Exports to `endpoint` or, without one, to where the environment says.
    /// `None` when neither names a place.
    pub fn new(
        endpoint: Option<&str>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let env = |name: &str| env(name).filter(|v| !v.trim().is_empty());
        // Variables for traces alone win over those for everything.
        let option = |name: &str| {
            env(&format!("OTEL_EXPORTER_OTLP_TRACES_{name}"))
                .or_else(|| env(&format!("OTEL_EXPORTER_OTLP_{name}")))
        };
        let url = if let Some(base) = endpoint {
            traces_url(base)?
        } else {
            let off = |name: &str, value: &str| {
                env(name).is_some_and(|v| v.trim().eq_ignore_ascii_case(value))
            };
            if off("OTEL_SDK_DISABLED", "true") || off("OTEL_TRACES_EXPORTER", "none") {
                return Ok(None);
            }
            let url = match (
                env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
                env("OTEL_EXPORTER_OTLP_ENDPOINT"),
            ) {
                (Some(url), _) => parse(&url)?,
                (None, Some(base)) => traces_url(&base)?,
                (None, None) => return Ok(None),
            };
            if option("PROTOCOL").is_some_and(|p| p.trim() == "grpc") {
                return Err("spans are sent over HTTP only, not gRPC; \
                            give the HTTP address with --otlp-endpoint"
                    .into());
            }
            url
        };
        let mut resource = pairs(&env("OTEL_RESOURCE_ATTRIBUTES").unwrap_or_default());
        if let Some(name) = env("OTEL_SERVICE_NAME") {
            resource.retain(|(k, _)| k != "service.name");
            resource.push(("service.name".into(), name));
        }
        if !resource.iter().any(|(k, _)| k == "service.name") {
            resource.push(("service.name".into(), "hornet".into()));
        }
        let ms = option("TIMEOUT").and_then(|ms| ms.trim().parse().ok());
        Ok(Some(Exporter {
            endpoint: url,
            headers: pairs(&option("HEADERS").unwrap_or_default()),
            resource,
            timeout: Duration::from_millis(ms.unwrap_or(10_000)),
        }))
    }

    /// Sends the spans of finished runs.
    pub async fn export(&self, reports: &[WorkflowReport]) -> Result<(), String> {
        let spans: Vec<Value> = reports.iter().flat_map(spans).collect();
        self.export_spans(&reqwest::Client::new(), &spans).await
    }

    /// Sends the spans of runs as they come, until the other end is dropped.
    /// Fails when some could not be sent.
    pub async fn stream(self, mut reports: mpsc::Receiver<WorkflowReport>) -> Result<(), String> {
        let client = reqwest::Client::new();
        let mut ticks = tokio::time::interval(FLUSH);
        let (mut waiting, mut result, mut open) = (Vec::new(), Ok(()), true);
        while open {
            let due = tokio::select! {
                report = reports.recv() => match report {
                    Some(r) => {
                        waiting.extend(spans(&r));
                        waiting.len() >= BATCH
                    }
                    None => {
                        open = false;
                        true
                    }
                },
                _ = ticks.tick() => true,
            };
            if due && !waiting.is_empty() {
                let sent = self.export_spans(&client, &waiting).await;
                waiting.clear();
                // Nobody should wait for a receiver that is not there.
                open &= sent.is_ok() || !reports.is_closed();
                result = result.and(sent);
            }
        }
        result
    }

    async fn export_spans(&self, client: &reqwest::Client, spans: &[Value]) -> Result<(), String> {
        for batch in spans.chunks(BATCH) {
            let body = export_request(batch, &self.resource).to_string();
            let until = Instant::now() + self.timeout;
            self.send(client, body, until)
                .await
                .map_err(|e| format!("could not send spans to {}: {e}", self.shown()))?;
        }
        Ok(())
    }

    /// The endpoint without what may be a credential.
    fn shown(&self) -> String {
        let mut url = self.endpoint.clone();
        url.set_query(None);
        let _ = url.set_password(None);
        url.into()
    }

    /// Sends one request, again after failures that may pass.
    async fn send(
        &self,
        client: &reqwest::Client,
        body: String,
        until: Instant,
    ) -> Result<(), String> {
        let mut pause = Duration::from_millis(250);
        loop {
            let mut req = client
                .post(self.endpoint.clone())
                .header("content-type", "application/json")
                .body(body.clone());
            for (name, value) in &self.headers {
                req = req.header(name, value);
            }
            let failed = match timeout_at(until, req.send()).await {
                Err(_) => return Err(format!("no answer within {:?}", self.timeout)),
                Ok(Ok(resp)) if resp.status().is_success() => {
                    let answer = timeout_at(until, resp.text()).await;
                    return rejected(&answer.ok().and_then(Result::ok).unwrap_or_default());
                }
                Ok(Ok(resp)) if !may_pass(resp.status()) => {
                    return Err(format!("status {}", resp.status()));
                }
                Ok(Ok(resp)) => format!("status {}", resp.status()),
                Ok(Err(e)) if e.is_builder() => return Err("invalid header".into()),
                Ok(Err(e)) => hornet_core::run::describe(e),
            };
            if Instant::now() + pause >= until {
                return Err(failed);
            }
            sleep(pause).await;
            pause *= 2;
        }
    }
}

/// Responses after which OTLP asks to try again.
fn may_pass(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

/// A receiver can take a request but not all spans in it.
fn rejected(answer: &str) -> Result<(), String> {
    let answer: Value = serde_json::from_str(answer).unwrap_or_default();
    let partial = &answer["partialSuccess"];
    let n = &partial["rejectedSpans"];
    let n = n.as_u64().or(n.as_str().and_then(|n| n.parse().ok()));
    match n {
        Some(n) if n > 0 => {
            let why = partial["errorMessage"].as_str().unwrap_or_default();
            Err(format!("{n} spans were rejected: {why}"))
        }
        _ => Ok(()),
    }
}

fn parse(url: &str) -> Result<Url, String> {
    let parsed = Url::parse(url.trim()).ok();
    parsed
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or_else(|| "the OTLP endpoint needs to be an http or https URL".into())
}

/// Where traces go under the base address of a receiver.
fn traces_url(base: &str) -> Result<Url, String> {
    let mut url = parse(base)?;
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/v1/traces") {
        let path = format!("{path}/v1/traces");
        url.set_path(&path);
    }
    Ok(url)
}

/// Reads `key=value,key=value`, where values are percent-encoded.
fn pairs(text: &str) -> Vec<(String, String)> {
    let pairs = text.split(',').filter_map(|pair| pair.split_once('='));
    pairs
        .map(|(k, v)| (k.trim().into(), percent_decode(v.trim())))
        .collect()
}

fn percent_decode(text: &str) -> String {
    let mut out = Vec::new();
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let hex = after.get(..2).and_then(|h| std::str::from_utf8(h).ok());
        let byte = hex.and_then(|h| u8::from_str_radix(h, 16).ok());
        match (first, byte) {
            (b'%', Some(byte)) => {
                out.push(byte);
                rest = &after[2..];
            }
            _ => {
                out.push(*first);
                rest = after;
            }
        }
    }
    String::from_utf8_lossy(&out).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exporter(endpoint: Option<&str>, vars: &[(&str, &str)]) -> Result<Option<Exporter>, String> {
        Exporter::new(endpoint, |name| {
            let var = vars.iter().find(|(k, _)| *k == name);
            var.map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn finds_the_endpoint() {
        let all = ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://all:4318/otlp/");
        let traces = ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://traces:1/x");
        let cases = [
            (Some("http://a:4318"), vec![all], "http://a:4318/v1/traces"),
            (Some("http://a/v1/traces"), vec![], "http://a/v1/traces"),
            (None, vec![all], "http://all:4318/otlp/v1/traces"),
            (None, vec![all, traces], "http://traces:1/x"),
        ];
        for (endpoint, vars, url) in cases {
            let found = exporter(endpoint, &vars).unwrap().unwrap();
            assert_eq!(found.endpoint.as_str(), url);
        }
        assert!(exporter(None, &[]).unwrap().is_none());
        for off in [
            ("OTEL_SDK_DISABLED", "true"),
            ("OTEL_TRACES_EXPORTER", "none"),
        ] {
            assert!(exporter(None, &[all, off]).unwrap().is_none());
        }
        let grpc = ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc");
        assert!(exporter(None, &[all, grpc]).is_err());
        assert!(exporter(Some("http://a"), &[grpc]).unwrap().is_some());
        assert!(exporter(Some("localhost:4318"), &[]).is_err());
    }

    #[test]
    fn reads_headers_and_resource() {
        let e = exporter(
            Some("http://a"),
            &[
                ("OTEL_EXPORTER_OTLP_HEADERS", "api-key=a%3Db, x=100%"),
                ("OTEL_RESOURCE_ATTRIBUTES", "service.name=no,team=api"),
                ("OTEL_SERVICE_NAME", "checks"),
            ],
        );
        let e = e.unwrap().unwrap();
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(e.headers, [pair("api-key", "a=b"), pair("x", "100%")]);
        assert_eq!(
            e.resource,
            [pair("team", "api"), pair("service.name", "checks")]
        );
    }
}
