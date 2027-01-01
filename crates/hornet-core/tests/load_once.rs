//! Steps each VU runs only the first time, such as a login.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use hornet_core::{
    Assign, LoadOptions, LoadReport, LoadWorkflow, Profile, SchemaCheck, Sources, Target,
    parse_str, run_load,
};
use serde_json::{Value, json};
use wiremock::matchers::{header, header_exists, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const DOC: &str = "
arazzo: 1.0.1
info: {title: t, version: '1'}
sourceDescriptions: [{name: api, url: openapi.yaml, type: openapi}]
workflows:
  - workflowId: token
    steps:
      - stepId: login
        operationId: login
        requestBody: {payload: {user: $inputs.user}}
        successCriteria: [{condition: $statusCode == 200}]
        outputs: {token: $response.body#/token}
        onSuccess: [{name: on, type: goto, stepId: me}]
      - stepId: skipped
        operationId: nowhere
      - stepId: me
        operationId: me
        parameters: [{name: Authorization, in: header, value: $steps.login.outputs.token}]
        successCriteria: [{condition: $statusCode == 200}]
  - workflowId: cookie
    x-cookie-jar: true
    steps:
      - {stepId: session, workflowId: sign-in}
      - stepId: page
        operationId: page
        parameters: [{name: X-User, in: header, value: $workflows.sign-in.outputs.token}]
        successCriteria: [{condition: $statusCode == 200}]
  - workflowId: sign-in
    steps:
      - stepId: login
        operationId: login
        requestBody: {payload: {user: ann}}
        outputs: {token: $response.body#/token}
    outputs: {token: $steps.login.outputs.token}
";

/// `/login` gives a token and a cookie, `/me` takes the token until `valid`
/// requests were made with any, and `/page` takes the cookie.
async fn server(valid: usize) -> MockServer {
    let server = MockServer::start().await;
    let on = |at: &str| Mock::given(path(at));
    on("/login")
        .respond_with(|r: &Request| {
            let body: Value = r.body_json().unwrap();
            ResponseTemplate::new(200)
                .insert_header("set-cookie", "sid=1; Path=/")
                .set_body_json(json!({"token": format!("t-{}", body["user"].as_str().unwrap())}))
        })
        .mount(&server)
        .await;
    let used = Arc::new(AtomicUsize::new(0));
    on("/me")
        .respond_with(move |_: &Request| {
            // Exactly one request finds its token expired.
            let expired = used.fetch_add(1, SeqCst) == valid;
            ResponseTemplate::new(if expired { 401 } else { 200 })
                .set_delay(Duration::from_millis(5))
        })
        .mount(&server)
        .await;
    on("/page")
        .and(header_exists("cookie"))
        .and(header("x-user", "t-ann"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(5)))
        .mount(&server)
        .await;
    server
}

async fn load(
    server: &MockServer,
    workflows: &[&str],
    once: &[&str],
    assign: Assign,
) -> Result<LoadReport, String> {
    let mut sources = Sources::new();
    let api = json!({"paths": {
        "/login": {"post": {"operationId": "login"}},
        "/me": {"get": {"operationId": "me"}},
        "/page": {"get": {"operationId": "page"}},
        "/nowhere": {"get": {"operationId": "nowhere"}},
    }});
    sources.insert("api", api);
    let workflows = workflows.iter().map(|id| LoadWorkflow {
        id: id.to_string(),
        weight: 1.0,
        inputs: vec![json!({"user": "a"}), json!({"user": "b"})],
    });
    let opts = LoadOptions {
        vus: 2,
        profile: Profile::constant(Target::Vus(2), Duration::from_millis(400)).unwrap(),
        timeout: Duration::from_secs(60),
        grace: Duration::from_secs(30),
        thresholds: Vec::new(),
        assign,
        unique: Vec::new(),
        once: once.iter().map(|s| s.to_string()).collect(),
        think: Vec::new(),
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
        workflows.collect(),
        &opts,
        std::future::pending(),
    )
    .await
}

/// How many requests went to a path with a header value.
async fn count(server: &MockServer, at: &str, token: Option<&str>) -> usize {
    let requests = server.received_requests().await.unwrap();
    let sent = |r: &&Request| {
        let value = r.headers.get("authorization").map(|v| v.to_str().unwrap());
        r.url.path() == at && (token.is_none() || value == token)
    };
    requests.iter().filter(sent).count()
}

#[tokio::test]
async fn each_vu_logs_in_once_as_its_own_user() {
    let server = server(usize::MAX).await;
    let report = load(&server, &["token"], &["login"], Assign::Vu).await;
    // `login` is a step of two workflows, but only one of them is run.
    let report = report.unwrap();
    assert!(report.passed && report.iterations > 6, "{report:?}");
    assert_eq!(report.steps["token/login"].latency.count, 2);
    assert_eq!(report.steps["token/me"].latency.count, report.iterations);
    assert_eq!(count(&server, "/login", None).await, 2);
    for token in ["t-a", "t-b"] {
        assert!(count(&server, "/me", Some(token)).await > 2, "{token}");
    }
}

#[tokio::test]
async fn a_failed_iteration_logs_in_again() {
    let server = server(6).await;
    let report = load(&server, &["token"], &["login"], Assign::Vu).await;
    let report = report.unwrap();
    assert_eq!(report.failed_iterations, 1, "{report:?}");
    assert!(report.iterations > 8, "{report:?}");
    assert_eq!(report.steps["token/login"].latency.count, 3);
}

#[tokio::test]
async fn cookies_and_called_workflows_are_kept() {
    let server = server(usize::MAX).await;
    let once = ["session", "token/login"];
    let report = load(&server, &["cookie", "token"], &once, Assign::Vu).await;
    let report = report.unwrap();
    assert!(report.passed && report.iterations > 6, "{report:?}");
    // Each of two VUs logs in once in each of two workflows.
    assert_eq!(count(&server, "/login", None).await, 4);
    let pages = report.steps["cookie/page"].latency.count;
    assert_eq!(pages, report.workflows["cookie"].iterations);
    // Cookies do not spill over into the other workflow.
    let requests = server.received_requests().await.unwrap();
    let mut me = requests.iter().filter(|r| r.url.path() == "/me");
    assert!(me.all(|r| !r.headers.contains_key("cookie")));
}

#[tokio::test]
async fn rejects_steps_that_cannot_run_once() {
    let server = server(usize::MAX).await;
    let both = ["token", "sign-in"];
    for (workflows, step, assign, message) in [
        (&both[..1], "nope", Assign::Vu, "no step `nope`"),
        (&both[..], "login", Assign::Vu, "could be any of"),
        (&both[..1], "login", Assign::Iteration, "keeps its row"),
    ] {
        let e = load(&server, workflows, &[step], assign).await.unwrap_err();
        assert!(e.contains(message), "{e}");
    }
}
