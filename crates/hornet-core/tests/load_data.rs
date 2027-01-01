//! Input data of load runs: which iteration gets which inputs.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hornet_core::{
    Assign, LoadOptions, LoadReport, LoadWorkflow, Profile, SchemaCheck, Sources, Target,
    parse_str, run_load,
};
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

const DOC: &str = "
arazzo: 1.0.1
info: {title: t, version: '1'}
sourceDescriptions: [{name: api, url: openapi.yaml, type: openapi}]
workflows:
  - workflowId: join
    steps:
      - stepId: post
        operationId: join
        requestBody: {payload: {user: $inputs.user, mail: $inputs.mail}}
";

fn options(server: &MockServer, vus: usize, target: Target, assign: Assign) -> LoadOptions {
    LoadOptions {
        vus,
        profile: Profile::constant(target, Duration::from_millis(400)).unwrap(),
        timeout: Duration::from_secs(60),
        grace: Duration::from_secs(30),
        thresholds: Vec::new(),
        assign,
        unique: vec![("mail".into(), "u-{}@example.com".into())],
        once: Vec::new(),
        think: Vec::new(),
        interval: None,
        on_interval: None,
        base_url: Some(server.uri()),
        no_proxy: true,
        schema_check: SchemaCheck::Off,
        trace: None,
    }
}

async fn load(inputs: Vec<Value>, opts: &LoadOptions) -> Result<LoadReport, String> {
    let mut sources = Sources::new();
    let api = json!({"paths": {"/": {"post": {"operationId": "join"}}}});
    sources.insert("api", api);
    let join = LoadWorkflow {
        id: "join".into(),
        weight: 1.0,
        inputs,
    };
    let doc = parse_str(DOC).unwrap();
    run_load(doc, sources, vec![join], opts, std::future::pending()).await
}

fn users(n: usize) -> Vec<Value> {
    (0..n).map(|i| json!({"user": i})).collect()
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    let ok = ResponseTemplate::new(200).set_delay(Duration::from_millis(10));
    Mock::given(any()).respond_with(ok).mount(&server).await;
    server
}

/// The bodies the server got, by user.
async fn received(server: &MockServer) -> BTreeMap<u64, Vec<Value>> {
    let mut by_user = BTreeMap::new();
    for request in server.received_requests().await.unwrap() {
        let body: Value = request.body_json().unwrap();
        let user = body["user"].as_u64().unwrap();
        by_user.entry(user).or_insert_with(Vec::new).push(body);
    }
    by_user
}

#[tokio::test]
async fn iterations_take_turns_with_the_rows() {
    let server = server().await;
    let opts = options(&server, 2, Target::Vus(2), Assign::Iteration);
    let report = load(users(3), &opts).await.unwrap();
    assert!(report.passed && !report.data_used_up, "{report:?}");
    let sent = received(&server).await;
    let counts: Vec<usize> = sent.values().map(Vec::len).collect();
    assert_eq!(counts.len(), 3);
    assert!(counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1);

    // Unique values differ between iterations and between runs.
    load(users(3), &opts).await.unwrap();
    let sent = received(&server).await;
    let all: Vec<&Value> = sent.values().flatten().collect();
    let mails: BTreeSet<&str> = all.iter().map(|b| b["mail"].as_str().unwrap()).collect();
    assert_eq!(mails.len(), all.len());
    assert!(
        mails
            .iter()
            .all(|m| m.starts_with("u-") && m.ends_with("@example.com"))
    );
}

#[tokio::test]
async fn a_vu_keeps_its_row() {
    let server = server().await;
    let opts = options(&server, 2, Target::Vus(2), Assign::Vu);
    load(users(3), &opts).await.unwrap();
    let sent = received(&server).await;
    assert_eq!(sent.keys().copied().collect::<Vec<_>>(), [0, 1]);
    assert!(sent.values().all(|bodies| bodies.len() > 2), "{sent:?}");
}

#[tokio::test]
async fn rows_used_once_end_the_run() {
    for target in [Target::Vus(3), Target::Rate(50.0)] {
        let server = server().await;
        let mut opts = options(&server, 3, target, Assign::Once);
        opts.profile = Profile::constant(target, Duration::from_secs(600)).unwrap();
        let report = load(users(8), &opts).await.unwrap();
        assert!(report.data_used_up && !report.stopped, "{report:?}");
        assert_eq!(report.iterations, 8);
        // What was due after the last row was not dropped.
        assert!(report.dropped_iterations < 8, "{report:?}");
        let sent = received(&server).await;
        assert!(sent.len() == 8 && sent.values().all(|b| b.len() == 1));
    }
}

#[tokio::test]
async fn a_run_needs_inputs() {
    let server = server().await;
    let opts = options(&server, 1, Target::Vus(1), Assign::Iteration);
    let e = load(Vec::new(), &opts).await.unwrap_err();
    assert!(e.contains("at least one"), "{e}");
}
