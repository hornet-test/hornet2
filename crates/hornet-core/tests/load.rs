//! Load runs against a mock server.

use std::time::Duration;

use hornet_core::{LoadOptions, LoadReport, Sources, parse_str, run_load};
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
    let doc = parse_str(DOC).unwrap();
    let mut sources = Sources::new();
    sources.insert(
        "api",
        json!({"paths": {
            "/login": {"post": {"operationId": "login"}},
            "/items": {"get": {"operationId": "items"}},
        }}),
    );
    let opts = LoadOptions {
        vus,
        duration: Duration::from_millis(500),
        rate,
        base_url: Some(server.uri()),
        no_proxy: true,
    };
    run_load(doc, sources, "shop", json!({"user": "ann"}), &opts)
        .await
        .unwrap()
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
    let message = "shop/items: criterion failed: $response.body#/count == 1";
    assert_eq!(report.errors[message], report.iterations);
}

#[tokio::test]
async fn rate_limits_iteration_starts() {
    let server = server(1).await;
    let report = load(&server, 5, Some(20.0)).await;
    assert_eq!(report.iterations + report.dropped_iterations, 10);
    assert!(report.iterations >= 5, "{report:?}");
}
