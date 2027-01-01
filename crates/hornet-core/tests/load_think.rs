//! Waiting between steps.

use std::time::Duration;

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
  - workflowId: shop
    steps:
      - {stepId: list, operationId: get}
      - {stepId: show, operationId: get}
  - workflowId: nested
    steps:
      - {stepId: call, workflowId: with-output}
      - {stepId: after, operationId: get}
  - workflowId: with-output
    steps:
      - {stepId: one, operationId: get}
      - {stepId: two, operationId: get, outputs: {code: $statusCode}}
    outputs: {code: $steps.two.outputs.code}
";

async fn load(
    workflow: &str,
    vus: usize,
    target: Target,
    ms: u64,
    think: &[&str],
) -> Result<LoadReport, String> {
    load_until(workflow, vus, target, ms, think, Duration::from_secs(600)).await
}

async fn load_until(
    workflow: &str,
    vus: usize,
    target: Target,
    ms: u64,
    think: &[&str],
    stop: Duration,
) -> Result<LoadReport, String> {
    let server = MockServer::start().await;
    let ok = ResponseTemplate::new(200);
    Mock::given(any()).respond_with(ok).mount(&server).await;
    let mut sources = Sources::new();
    sources.insert(
        "api",
        json!({"paths": {"/": {"get": {"operationId": "get"}}}}),
    );
    let workflow = LoadWorkflow {
        id: workflow.into(),
        weight: 1.0,
        inputs: vec![json!({})],
    };
    let opts = LoadOptions {
        vus,
        profile: Profile::constant(target, Duration::from_millis(ms)).unwrap(),
        timeout: Duration::from_secs(60),
        grace: Duration::from_secs(30),
        thresholds: vec!["dropped<=100%".parse().unwrap()],
        assign: Assign::Iteration,
        unique: Vec::new(),
        once: Vec::new(),
        think: think.iter().map(|t| t.parse().unwrap()).collect(),
        interval: None,
        on_interval: None,
        base_url: Some(server.uri()),
        no_proxy: true,
        schema_check: SchemaCheck::Off,
        trace: None,
    };
    let doc = parse_str(DOC).unwrap();
    run_load(
        doc,
        sources,
        vec![workflow],
        &opts,
        tokio::time::sleep(stop),
    )
    .await
}

#[tokio::test]
async fn vus_wait_between_steps_and_iterations() {
    let report = load("shop", 2, Target::Vus(2), 1000, &["100ms"]).await;
    let report = report.unwrap();
    // At most one request in 100 ms for each of two VUs.
    assert!((8..=20).contains(&report.requests), "{report:?}");
    assert!(report.passed && report.failed_iterations == 0);
    // Waiting is not part of the latency.
    assert!(report.latency.p50 < 90.0, "{report:?}");
}

#[tokio::test]
async fn a_step_can_have_its_own_time() {
    let think = ["show:300ms", "0s"];
    let report = load("shop", 1, Target::Vus(1), 1000, &think).await.unwrap();
    // Without a wait after `list`, both steps run every 300 ms.
    assert!((2..=4).contains(&report.iterations), "{report:?}");
    assert_eq!(report.requests, report.iterations * 2);
}

#[tokio::test]
async fn a_rate_does_not_wait_after_the_last_step() {
    let think = ["show:20s"];
    let report = load("shop", 1, Target::Rate(10.0), 500, &think).await;
    let report = report.unwrap();
    assert!(report.iterations >= 3, "{report:?}");
}

#[tokio::test]
async fn iterations_waiting_at_the_end_are_left() {
    // The wait falls between two steps, or within a called workflow.
    for (workflow, step) in [("shop", "shop/list"), ("nested", "with-output/one")] {
        let report = load(workflow, 3, Target::Vus(3), 300, &["20s"]).await;
        let report = report.unwrap();
        assert_eq!(report.interrupted_iterations, 3, "{report:?}");
        assert_eq!(report.workflows[workflow].interrupted, 3);
        assert_eq!((report.iterations, report.failed_iterations), (0, 0));
        assert!(report.errors.is_empty() && report.seconds < 10.0);
        // What they sent still counts.
        assert_eq!(report.steps[step].latency.count, 3);
        assert!(!report.passed);
    }
    let e = load("shop", 1, Target::Vus(1), 300, &["nope:1s"]).await;
    assert!(e.unwrap_err().contains("no step `nope`"));
}

#[tokio::test]
async fn a_vu_starts_nothing_after_it_left() {
    // Some waits are short enough for another iteration, others are not.
    let think = ["1ms-600ms"];
    let report = load("shop", 50, Target::Vus(50), 500, &think)
        .await
        .unwrap();
    assert!(report.interrupted_iterations <= 50, "{report:?}");
}

#[tokio::test]
async fn a_stopped_run_reports_the_steps_so_far() {
    let stop = Duration::from_millis(300);
    let report = load_until("shop", 5, Target::Vus(5), 60_000, &["20s"], stop).await;
    let report = report.unwrap();
    assert!(report.stopped && report.seconds < 10.0, "{report:?}");
    assert_eq!(report.interrupted_iterations, 5);
    assert_eq!(report.requests, 5);
}
