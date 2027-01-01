//! Load runs against a mock server.

use std::time::Duration;

use hornet_core::{
    Assign, LoadOptions, LoadReport, LoadWorkflow, Profile, SchemaCheck, Sources, Target,
    parse_str, run_load,
};
use serde_json::json;
use wiremock::matchers::{body_json, header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DOC: &str = "
arazzo: 1.0.1
info: {title: t, version: '1'}
sourceDescriptions: [{name: api, url: openapi.yaml, type: openapi}]
workflows:
  - workflowId: shop
    x-cookie-jar: true
    steps:
      - stepId: login
        operationId: login
        requestBody: {payload: {user: $inputs.user}}
        successCriteria: [{condition: $statusCode == 200}]
      - stepId: items
        operationId: items
        successCriteria: [{condition: $response.body#/count == 1}]
";

async fn load(server: &MockServer, vus: usize, rate: Option<f64>) -> LoadReport {
    load_with(server, vus, rate, &[]).await.unwrap()
}

async fn load_with(
    server: &MockServer,
    vus: usize,
    rate: Option<f64>,
    thresholds: &[&str],
) -> Result<LoadReport, String> {
    load_checked(server, vus, rate, thresholds, SchemaCheck::Off).await
}

async fn load_checked(
    server: &MockServer,
    vus: usize,
    rate: Option<f64>,
    thresholds: &[&str],
    schema_check: SchemaCheck,
) -> Result<LoadReport, String> {
    let doc = parse_str(DOC).unwrap();
    let mut sources = Sources::new();
    sources.insert(
        "api",
        json!({"paths": {
            "/login": {"post": {"operationId": "login"}},
            "/items": {"get": {"operationId": "items", "responses": {"200": {
                "description": "ok",
                "content": {"application/json": {"schema": {
                    "properties": {"count": {"type": "integer"}, "next": {"type": "string"}},
                    "required": ["next"],
                }}},
            }}}},
        }}),
    );
    let shop = LoadWorkflow {
        id: "shop".into(),
        weight: 1.0,
        inputs: vec![json!({"user": "ann"})],
    };
    let opts = LoadOptions {
        vus,
        profile: Profile::constant(
            rate.map_or(Target::Vus(vus), Target::Rate),
            Duration::from_millis(500),
        )
        .unwrap(),
        thresholds: thresholds.iter().map(|t| t.parse().unwrap()).collect(),
        assign: Assign::Iteration,
        unique: Vec::new(),
        once: Vec::new(),
        think: Vec::new(),
        interval: None,
        on_interval: None,
        base_url: Some(server.uri()),
        no_proxy: true,
        timeout: Duration::from_secs(60),
        grace: Duration::from_secs(30),
        schema_check,
        trace: None,
    };
    run_load(doc, sources, vec![shop], &opts, std::future::pending()).await
}

async fn server(count: u64) -> MockServer {
    let server = MockServer::start().await;
    // A cookie left over from an earlier iteration would reach /login.
    Mock::given(path("/login"))
        .and(header_exists("cookie"))
        .respond_with(ResponseTemplate::new(400))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/login"))
        .and(body_json(json!({"user": "ann"})))
        .respond_with(ResponseTemplate::new(200).insert_header("set-cookie", "sid=1; Path=/"))
        .with_priority(2)
        .mount(&server)
        .await;
    Mock::given(path("/items"))
        .and(header("cookie", "sid=1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": count})))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn iterations_share_connections_but_not_cookies() {
    let server = server(1).await;
    let report = load(&server, 3, None).await;
    assert!(report.iterations > 3, "{report:?}");
    assert_eq!(report.failed_iterations, 0, "{report:?}");
    assert_eq!(report.requests, report.iterations * 2);
    assert_eq!(report.steps["shop/items"].latency.count, report.iterations);
    assert!(report.latency.p50 <= report.latency.p99 && report.latency.p99 <= report.latency.max);
    let received = server.received_requests().await.unwrap().len() as u64;
    assert_eq!(received, report.requests);
}

#[tokio::test]
async fn failed_criteria_are_counted() {
    let server = server(2).await;
    let report = load(&server, 2, None).await;
    assert_eq!(report.failed_iterations, report.iterations);
    assert_eq!(report.steps["shop/items"].failed, report.iterations);
    assert_eq!(report.steps["shop/login"].failed, 0);
    let message = "shop/items: criterion failed: $response.body#/count == 1 (status 200)";
    assert_eq!(report.errors[message], report.iterations);
}

#[tokio::test]
async fn schemas_are_checked_on_request() {
    let server = server(1).await;
    let report = load(&server, 1, None).await;
    assert_eq!(report.failed_iterations, 0, "{report:?}");
    let report = load_checked(&server, 2, None, &[], SchemaCheck::On)
        .await
        .unwrap();
    assert_eq!(report.steps["shop/items"].failed, report.iterations);
    let message = "shop/items: criterion failed: response body matches the schema (status 200) \
                   (\"next\" is a required property)";
    assert_eq!(report.errors[message], report.iterations, "{report:?}");
}

#[tokio::test]
async fn rate_limits_iteration_starts() {
    let server = server(1).await;
    let report = load(&server, 5, Some(20.0)).await;
    assert_eq!(report.iterations + report.dropped_iterations, 10);
    assert!(report.iterations >= 5, "{report:?}");
}

#[tokio::test]
async fn thresholds_decide_whether_a_run_passes() {
    let good = server(1).await;
    let limits = [
        "p95<30s",
        "items:max<30s",
        "errors<=0%",
        "rps>0",
        "dropped<1%",
    ];
    let report = load_with(&good, 1, None, &limits).await.unwrap();
    assert!(report.passed, "{report:?}");
    let report = load_with(&good, 1, None, &["p95<30s", "p50<0ms"])
        .await
        .unwrap();
    let met: Vec<bool> = report.thresholds.iter().map(|t| t.passed).collect();
    assert_eq!((report.passed, met), (false, vec![true, false]));
    let e = load_with(&good, 1, None, &["nope:p95<1s"])
        .await
        .unwrap_err();
    assert!(e.contains("no step `nope`"), "{e}");

    // A failing step: allowed only when a threshold on errors says so.
    let bad = server(2).await;
    for (limits, passed) in [
        (vec!["p95<30s"], false),
        (vec!["login:errors<1%"], false),
        (vec!["errors<=100%"], true),
        (vec!["errors<=100%", "items:errors<1%"], false),
    ] {
        let report = load_with(&bad, 1, None, &limits).await.unwrap();
        assert_eq!(report.passed, passed, "{limits:?}");
    }
}
