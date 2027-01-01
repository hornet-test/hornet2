//! Results over time.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hornet_core::{
    Assign, LoadOptions, LoadReport, LoadWorkflow, Profile, SchemaCheck, Sources, Stage, parse_str,
    run_load,
};
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

const DOC: &str = "
arazzo: 1.0.1
info: {title: t, version: '1'}
sourceDescriptions: [{name: api, url: openapi.yaml, type: openapi}]
workflows:
  - workflowId: w
    steps:
      - {stepId: one, operationId: get, successCriteria: [{condition: $statusCode == 200}]}
      - {stepId: two, operationId: get}
";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn options(server: &MockServer, vus: usize, stages: &[&str]) -> LoadOptions {
    let stages: Vec<Stage> = stages.iter().map(|s| s.parse().unwrap()).collect();
    LoadOptions {
        vus,
        profile: Profile::stages(&stages).unwrap(),
        timeout: Duration::from_secs(60),
        grace: Duration::from_secs(30),
        thresholds: vec!["dropped<=100%".parse().unwrap()],
        assign: Assign::Iteration,
        unique: Vec::new(),
        once: Vec::new(),
        think: Vec::new(),
        interval: Some(ms(200)),
        on_interval: None,
        base_url: Some(server.uri()),
        no_proxy: true,
        schema_check: SchemaCheck::Off,
        trace: None,
    }
}

async fn load(opts: &LoadOptions) -> Result<LoadReport, String> {
    let mut sources = Sources::new();
    sources.insert(
        "api",
        json!({"paths": {"/": {"get": {"operationId": "get"}}}}),
    );
    let workflow = LoadWorkflow {
        id: "w".into(),
        weight: 1.0,
        inputs: vec![json!({})],
    };
    let doc = parse_str(DOC).unwrap();
    run_load(doc, sources, vec![workflow], opts, std::future::pending()).await
}

async fn answer(server: &MockServer, status: u16, delay: u64, times: Option<u64>) {
    let response = ResponseTemplate::new(status).set_delay(ms(delay));
    let mock = Mock::given(any()).respond_with(response);
    match times {
        Some(n) => mock.up_to_n_times(n).with_priority(1).mount(server).await,
        None => mock.mount(server).await,
    }
}

#[tokio::test]
async fn intervals_show_when_it_slowed_and_add_up() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let server = MockServer::start().await;
    answer(&server, 200, 10, Some(20)).await;
    answer(&server, 503, 150, None).await;
    let mut opts = options(&server, 2, &["0s:2", "1s:2"]);
    opts.on_interval = Some(|_| {
        CALLS.fetch_add(1, Ordering::Relaxed);
    });
    let report = load(&opts).await.unwrap();
    let t = &report.timeline;
    assert!((4..=5).contains(&t.len()), "{t:?}");
    assert_eq!(CALLS.load(Ordering::Relaxed), t.len());
    assert!(t[0].from == 0.0 && t.windows(2).all(|w| w[0].to == w[1].from));
    assert_eq!(t.last().unwrap().to, report.seconds);
    assert!(
        t.iter()
            .all(|i| i.vus.is_some_and(|v| (v - 2.0).abs() < 1e-6))
    );

    assert_eq!(t.iter().map(|i| i.requests).sum::<u64>(), report.requests);
    let failed: u64 = report.steps.values().map(|s| s.failed).sum();
    assert_eq!(t.iter().map(|i| i.failed).sum::<u64>(), failed);
    let started: u64 = t.iter().map(|i| i.started_iterations).sum();
    assert_eq!(started, report.iterations);

    // Every phase adds its part to the mean latency. What is left is what
    // hornet does with the response.
    for i in t.iter().filter(|i| i.requests > 0) {
        let phases = i.mean_phases.unwrap();
        let sum: Duration = phases.phases().into_iter().flatten().sum();
        let (sum, mean) = (sum.as_secs_f64() * 1000.0, i.latency.as_ref().unwrap().mean);
        assert!(sum > mean * 0.8 && sum < mean * 1.02, "{sum} {mean}");
    }
    let phases = &report.phases;
    assert_eq!(phases.wait.as_ref().unwrap().count, report.requests);
    let opened = phases.tcp.as_ref().unwrap().count;
    assert!((2..report.requests).contains(&opened), "{phases:?}");
    assert!(phases.tls.is_none());

    let p50 = |i: usize| t[i].latency.as_ref().unwrap().p50;
    assert!(p50(0) < 100.0 && p50(t.len() - 1) >= 148.0, "{t:?}");
    let (id, slowest) = t[0].slowest_step().unwrap();
    assert!(t[0].steps.contains_key(id) && slowest.latency.count > 0);
}

#[tokio::test]
async fn the_last_interval_lasts_until_the_last_answer() {
    let server = MockServer::start().await;
    answer(&server, 200, 700, None).await;
    let report = load(&options(&server, 10, &["0s:10/s", "450ms:10/s"])).await;
    let report = report.unwrap();
    let t = &report.timeline;
    // The 50 ms after the second cut are too short for another one.
    assert_eq!(t.len(), 2, "{t:?}");
    assert!(t[0].latency.is_none() && t[0].slowest_step().is_none());
    assert!(t[1].to > 1.3 && t[1].requests == report.requests, "{t:?}");
    for i in t {
        assert!((i.rate.unwrap() - 10.0).abs() < 1e-6 && i.vus.is_none());
        assert!((i.started_per_second.unwrap() - 10.0).abs() < 5.0, "{i:?}");
    }

    let mut opts = options(&server, 1, &["1s:1"]);
    opts.interval = Some(Duration::ZERO);
    assert!(load(&opts).await.unwrap_err().contains("at least 100ms"));
}
