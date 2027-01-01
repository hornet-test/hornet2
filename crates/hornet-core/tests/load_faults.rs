//! Load runs against servers that are slow, failing or gone: the results must
//! not look better than what happened, and the run must end.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use hornet_core::{
    Assign, LoadOptions, LoadReport, LoadWorkflow, Profile, SchemaCheck, Sources, Target,
    parse_str, run_load,
};
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

const DOC: &str = "
arazzo: 1.0.1
info: {title: t, version: '1'}
sourceDescriptions: [{name: api, url: openapi.yaml, type: openapi}]
workflows:
  - workflowId: read
    steps: [{stepId: get, operationId: read, successCriteria: [{condition: $statusCode == 200}]}]
  - workflowId: write
    steps: [{stepId: post, operationId: write, successCriteria: [{condition: $statusCode == 200}]}]
";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn options(uri: String, vus: usize, target: Target, duration: Duration) -> LoadOptions {
    LoadOptions {
        vus,
        profile: Profile::constant(target, duration).unwrap(),
        timeout: Duration::from_secs(60),
        grace: Duration::from_secs(30),
        thresholds: Vec::new(),
        assign: Assign::Iteration,
        unique: Vec::new(),
        once: Vec::new(),
        think: Vec::new(),
        interval: None,
        on_interval: None,
        base_url: Some(uri),
        no_proxy: true,
        schema_check: SchemaCheck::Off,
        trace: None,
    }
}

async fn load(workflow: &str, opts: &LoadOptions, stop: impl Future<Output = ()>) -> LoadReport {
    let mut sources = Sources::new();
    let api = json!({"paths": {"/": {
        "get": {"operationId": "read"}, "post": {"operationId": "write"},
    }}});
    sources.insert("api", api);
    let workflow = LoadWorkflow {
        id: workflow.into(),
        weight: 1.0,
        inputs: vec![json!({})],
    };
    let doc = parse_str(DOC).unwrap();
    run_load(doc, sources, vec![workflow], opts, stop)
        .await
        .unwrap()
}

async fn server(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn times_over_a_second_are_kept() {
    let server = server(ResponseTemplate::new(200).set_delay(ms(1500))).await;
    let mut opts = options(server.uri(), 2, Target::Vus(2), ms(100));
    opts.thresholds = vec!["p95<1100ms".parse().unwrap()];
    let report = load("read", &opts, std::future::pending()).await;
    assert!(report.latency.p50 >= 1490.0, "{report:?}");
    assert!(report.steps["read/get"].latency.max >= 1490.0, "{report:?}");
    assert!(!report.passed && !report.thresholds[0].passed, "{report:?}");
}

#[tokio::test]
async fn a_server_that_never_answers_does_not_hold_up_the_run() {
    let server = server(ResponseTemplate::new(200).set_delay(ms(60_000))).await;
    let mut opts = options(server.uri(), 3, Target::Vus(3), ms(200));
    opts.grace = ms(200);
    let started = Instant::now();
    let report = load("read", &opts, std::future::pending()).await;
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!((report.iterations, report.failed_iterations), (3, 3));
    assert_eq!(report.errors["read: not finished 200ms after the end"], 3);
    assert!(!report.passed && !report.stopped);

    opts.timeout = ms(100);
    opts.grace = Duration::from_secs(30);
    let report = load("read", &opts, std::future::pending()).await;
    assert!(report.failed_iterations >= 3, "{report:?}");
    let (message, _) = report.errors.first_key_value().unwrap();
    assert!(message.contains("timed out"), "{message}");
}

#[tokio::test]
async fn a_stopped_run_reports_what_it_has() {
    let server = server(ResponseTemplate::new(200).set_delay(ms(50))).await;
    let opts = options(server.uri(), 20, Target::Rate(20.0), ms(600_000));
    let report = load("read", &opts, tokio::time::sleep(ms(1000))).await;
    assert!(report.stopped && !report.passed, "{report:?}");
    assert!((5..=20).contains(&report.iterations), "{report:?}");
    // Iterations due after the stop were not dropped.
    assert!(report.dropped_iterations < 15, "{report:?}");
    assert_eq!(report.failed_iterations, 0);
}

#[tokio::test]
async fn a_rate_that_is_not_reached_fails_unless_allowed() {
    let server = server(ResponseTemplate::new(200).set_delay(ms(50))).await;
    let mut opts = options(server.uri(), 1, Target::Rate(200.0), ms(500));
    let report = load("read", &opts, std::future::pending()).await;
    assert!(report.dropped_iterations > 50, "{report:?}");
    assert_eq!(report.iterations + report.dropped_iterations, 100);
    assert!(!report.passed && report.thresholds[0].threshold == "dropped<1%");
    opts.thresholds = vec!["dropped<=100%".parse().unwrap()];
    let report = load("read", &opts, std::future::pending()).await;
    assert!(
        report.passed && report.thresholds.len() == 1,
        "{:?}",
        report.thresholds
    );
}

#[tokio::test]
async fn quick_failures_do_not_hide_slow_successes() {
    let server = server(ResponseTemplate::new(503)).await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_delay(ms(300)))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    let opts = options(server.uri(), 2, Target::Vus(2), ms(500));
    let report = load("read", &opts, std::future::pending()).await;
    let step = &report.steps["read/get"];
    assert_eq!(step.status_codes[&200], 2);
    assert_eq!(step.status_codes[&503], step.failed);
    let passed = step.passed_latency.as_ref().unwrap();
    assert!(passed.count == 2 && passed.p50 >= 290.0, "{report:?}");
    assert!(report.latency.p50 < 290.0, "{report:?}");
    let message = "read/get: criterion failed: $statusCode == 200 (status 503)";
    assert_eq!(report.errors[message], step.failed);
}

/// Answers the first request of each connection and closes it on the second.
fn closes_used_connections() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            std::thread::spawn(move || {
                let mut buffer = [0; 4096];
                if stream.read(&mut buffer).unwrap_or(0) > 0 {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
                    let _ = stream.read(&mut buffer);
                }
            });
        }
    });
    uri
}

#[tokio::test]
async fn reads_are_sent_again_when_a_used_connection_closes() {
    let opts = options(closes_used_connections(), 1, Target::Rate(20.0), ms(500));
    let report = load("read", &opts, std::future::pending()).await;
    assert_eq!(report.failed_iterations, 0, "{report:?}");
    assert!(report.resent_requests > 0, "{report:?}");
    // Sending a write again could repeat its effect.
    let report = load("write", &opts, std::future::pending()).await;
    assert!(report.failed_iterations > 0, "{report:?}");
    assert_eq!(report.resent_requests, 0);
}

#[tokio::test]
async fn errors_name_their_cause() {
    let opts = options("http://127.0.0.1:1".into(), 1, Target::Rate(10.0), ms(200));
    let report = load("read", &opts, std::future::pending()).await;
    let (message, _) = report.errors.first_key_value().unwrap();
    assert!(
        message.to_lowercase().contains("connection refused"),
        "{message}"
    );
}
