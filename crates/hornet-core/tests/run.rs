//! Runs the workflow cases in `/conformance/run` against a mock server.

use std::fs;
use std::path::Path;

use hornet_core::{ArazzoDocument, RunOptions, Sources, run_workflow};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    arazzo: ArazzoDocument,
    workflow_id: String,
    #[serde(default)]
    inputs: Option<Value>,
    exchanges: Vec<Exchange>,
    expect: Expect,
}

#[derive(Deserialize)]
struct Exchange {
    request: Request,
    response: Response,
}

#[derive(Deserialize)]
struct Request {
    method: String,
    path: String,
    #[serde(default)]
    query: IndexMap<String, String>,
    #[serde(default)]
    headers: IndexMap<String, String>,
    body: Option<Value>,
}

#[derive(Deserialize)]
struct Response {
    status: u16,
    #[serde(default)]
    headers: IndexMap<String, String>,
    body: Option<Value>,
}

#[derive(Deserialize)]
struct Expect {
    passed: bool,
    steps: IndexMap<String, bool>,
    /// Step ids in the order they ran, when a step runs more than once or
    /// steps are skipped.
    attempts: Option<Vec<String>>,
    #[serde(default)]
    outputs: IndexMap<String, Value>,
}

async fn run_case(file: &Path) -> Result<(), String> {
    let case: Case = serde_yaml_ng::from_str(&fs::read_to_string(file).unwrap())
        .map_err(|e| format!("bad case: {e}"))?;
    let server = MockServer::start().await;
    for ex in &case.exchanges {
        let r = &ex.request;
        let mut mock = Mock::given(method(r.method.as_str())).and(path(r.path.as_str()));
        for (k, v) in &r.query {
            mock = mock.and(query_param(k.as_str(), v.as_str()));
        }
        for (k, v) in &r.headers {
            mock = mock.and(header(k.as_str(), v.as_str()));
        }
        if let Some(b) = &r.body {
            mock = mock.and(body_json(b));
        }
        let mut resp = ResponseTemplate::new(ex.response.status);
        for (k, v) in &ex.response.headers {
            resp = resp.insert_header(k.as_str(), v.as_str());
        }
        resp = match &ex.response.body {
            Some(Value::String(s)) => resp.set_body_string(s),
            Some(v) => resp.set_body_json(v),
            None => resp,
        };
        mock.respond_with(resp)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }

    let (sources, errors) = Sources::load_files(&case.arazzo, file.parent().unwrap());
    assert!(errors.is_empty(), "{errors:?}");
    let opts = RunOptions {
        base_url: Some(server.uri()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        no_proxy: true,
        exchanges: None,
    };
    let mut inputs = case.inputs.unwrap_or(Value::Object(Default::default()));
    if let Some(map) = inputs.as_object_mut() {
        for v in map.values_mut() {
            if v == "MOCK" {
                *v = Value::String(server.uri());
            }
        }
    }
    let report = run_workflow(&case.arazzo, &sources, &case.workflow_id, inputs, &opts).await;
    let steps: IndexMap<String, bool> = report
        .steps
        .iter()
        .map(|s| (s.step_id.clone(), s.passed))
        .collect();
    let attempts: Vec<String> = report.steps.iter().map(|s| s.step_id.clone()).collect();
    if case
        .expect
        .attempts
        .as_ref()
        .is_some_and(|a| *a != attempts)
    {
        return Err(format!(
            "expected attempts {:?}, got {attempts:?}",
            case.expect.attempts
        ));
    }
    if report.passed != case.expect.passed
        || steps != case.expect.steps
        || report.outputs != case.expect.outputs
    {
        return Err(format!(
            "expected passed={} steps={:?} outputs={:?}\n    got {}",
            case.expect.passed,
            case.expect.steps,
            case.expect.outputs,
            serde_json::to_string_pretty(&report).unwrap()
        ));
    }
    let unmatched = server.received_requests().await.unwrap_or_default().len();
    if unmatched != case.exchanges.len() {
        return Err(format!(
            "expected {} requests, got {unmatched}",
            case.exchanges.len()
        ));
    }
    server.verify().await;
    Ok(())
}

#[tokio::test]
async fn run_cases() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/run");
    let mut files: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    let mut failures = Vec::new();
    for f in &files {
        if let Err(e) = run_case(f).await {
            failures.push(format!("{}: {e}", f.file_name().unwrap().to_string_lossy()));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
