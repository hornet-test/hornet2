//! Runs a workflow's HTTP steps one after another.
//!
//! Each step's operation is resolved against the loaded sources, its
//! parameters and request body are resolved against the [`Runtime`], the
//! request is sent and the response is checked with the step's
//! `successCriteria`. The workflow stops at the first step that fails.
//! Success and failure actions, retries and nested workflows come later.

use std::time::{Duration, Instant};

use indexmap::IndexMap;
use reqwest::Url;
use serde::Serialize;
use serde_json::Value;

use crate::criteria::{self, CriterionResult};
use crate::model::{
    ArazzoDocument, Components, OrReusable, OutputValue, Parameter, ParameterLocation, Step,
    Workflow,
};
use crate::openapi::Sources;
use crate::runtime::{MessageData, Runtime, to_text};

/// How requests are sent.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Sends every request to this base URL instead of the OpenAPI servers.
    pub base_url: Option<String>,
    pub client: reqwest::Client,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepReport {
    pub step_id: String,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub duration_ms: u64,
    pub criteria: Vec<CriterionResult>,
    pub outputs: IndexMap<String, Value>,
    /// Why the step could not run or its outputs could not be computed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowReport {
    pub workflow_id: String,
    pub passed: bool,
    pub steps: Vec<StepReport>,
    pub outputs: IndexMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Runs one workflow with the given inputs (a JSON object).
pub async fn run_workflow(
    doc: &ArazzoDocument,
    sources: &Sources,
    workflow_id: &str,
    inputs: Value,
    opts: &RunOptions,
) -> WorkflowReport {
    let mut report = WorkflowReport {
        workflow_id: workflow_id.to_string(),
        passed: false,
        steps: Vec::new(),
        outputs: IndexMap::new(),
        error: None,
    };
    let Some(workflow) = doc.workflow(workflow_id) else {
        report.error = Some(format!("no workflow with workflowId `{workflow_id}`"));
        return report;
    };
    let mut rt = Runtime {
        inputs,
        source_descriptions: doc
            .source_descriptions
            .iter()
            .map(|s| (s.name.clone(), s.url.clone()))
            .collect(),
        ..Runtime::default()
    };
    let components = doc.components.as_ref();
    for step in &workflow.steps {
        let started = Instant::now();
        let mut sr = StepReport {
            step_id: step.step_id.clone(),
            passed: false,
            method: None,
            url: None,
            status_code: None,
            duration_ms: 0,
            criteria: Vec::new(),
            outputs: IndexMap::new(),
            error: None,
        };
        let result = run_step(workflow, step, components, sources, opts, &mut rt, &mut sr).await;
        sr.duration_ms = started.elapsed().as_millis() as u64;
        if let Err(e) = result {
            sr.error = Some(e);
        }
        sr.passed = sr.error.is_none() && criteria::all_passed(&sr.criteria);
        rt.steps.insert(step.step_id.clone(), sr.outputs.clone());
        let passed = sr.passed;
        report.steps.push(sr);
        if !passed {
            return report;
        }
    }
    for (name, value) in &workflow.outputs {
        match output(value, &rt) {
            Ok(v) => {
                report.outputs.insert(name.clone(), v);
            }
            Err(e) => {
                report.error = Some(format!("output `{name}`: {e}"));
                return report;
            }
        }
    }
    report.passed = true;
    report
}

async fn run_step(
    workflow: &Workflow,
    step: &Step,
    components: Option<&Components>,
    sources: &Sources,
    opts: &RunOptions,
    rt: &mut Runtime,
    sr: &mut StepReport,
) -> Result<(), String> {
    let target = match step.targets().as_slice() {
        [t] => *t,
        _ => return Err("step must declare exactly one target".into()),
    };
    let op = sources.resolve(target).map_err(|e| e.to_string())?;
    let base = opts
        .base_url
        .clone()
        .or(op.server.clone())
        .ok_or("no server URL: the OpenAPI document has no servers; pass a base URL")?;

    let mut request = MessageData::default();
    let mut path = op.path.clone();
    let mut query_string = None;
    for p in parameters(workflow, step, components)? {
        let value = to_text(&rt.resolve(&p.value).map_err(|e| e.to_string())?);
        match p.location {
            Some(ParameterLocation::Path) => {
                path = path.replace(&format!("{{{}}}", p.name), &encode_segment(&value));
                request.path.insert(p.name, value);
            }
            Some(ParameterLocation::Query) => {
                request.query.insert(p.name, value);
            }
            Some(ParameterLocation::Querystring) => query_string = Some(value),
            Some(ParameterLocation::Header) => {
                request.headers.insert(p.name, value);
            }
            Some(ParameterLocation::Cookie) => {
                let cookie = format!("{}={value}", p.name);
                let all = match request.header("cookie") {
                    Some(c) => format!("{c}; {cookie}"),
                    None => cookie,
                };
                request.headers.insert("Cookie".into(), all);
            }
            None => return Err(format!("parameter `{}` has no `in`", p.name)),
        }
    }
    let mut url = Url::parse(&format!("{}{path}", base.trim_end_matches('/')))
        .map_err(|e| format!("invalid request URL: {e}"))?;
    if let Some(q) = query_string {
        url.set_query(Some(&q));
    } else if !request.query.is_empty() {
        url.query_pairs_mut().extend_pairs(&request.query);
    }

    let mut body = None;
    if let Some(rb) = &step.request_body {
        let content_type = rb.content_type.as_deref().unwrap_or("application/json");
        let mut payload = match &rb.payload {
            Some(p) => rt.resolve(p).map_err(|e| e.to_string())?,
            None => Value::Null,
        };
        for r in &rb.replacements {
            let value = rt.resolve(&r.value).map_err(|e| e.to_string())?;
            replace(&mut payload, &r.target, value)?;
        }
        let bytes = match &payload {
            Value::String(s) if !content_type.contains("json") => s.clone(),
            other => other.to_string(),
        };
        if request.header("content-type").is_none() {
            request
                .headers
                .insert("Content-Type".into(), content_type.into());
        }
        request.body = Some(payload);
        body = Some(bytes);
    }

    sr.method = Some(op.method.clone());
    sr.url = Some(url.to_string());
    rt.url = Some(url.to_string());
    rt.method = Some(op.method.clone());
    let method = reqwest::Method::from_bytes(op.method.as_bytes()).map_err(|e| e.to_string())?;
    let mut req = opts.client.request(method, url);
    for (k, v) in &request.headers {
        req = req.header(k, v);
    }
    if let Some(b) = body {
        req = req.body(b);
    }
    if let Some(ms) = step.timeout {
        req = req.timeout(Duration::from_millis(ms));
    }
    rt.request = Some(request);

    let resp = req
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status().as_u16();
    let mut response = MessageData::default();
    for (k, v) in resp.headers() {
        response
            .headers
            .insert(k.to_string(), String::from_utf8_lossy(v.as_bytes()).into());
    }
    let text = resp
        .text()
        .await
        .map_err(|e| format!("reading response: {e}"))?;
    response.body = match serde_json::from_str(&text) {
        Ok(v) => Some(v),
        Err(_) if text.is_empty() => None,
        Err(_) => Some(Value::String(text)),
    };
    sr.status_code = Some(status);
    rt.status_code = Some(status);
    rt.response = Some(response);
    rt.outputs.clear();

    sr.criteria = criteria::evaluate_all(&step.success_criteria, rt);
    for (name, value) in &step.outputs {
        let v = output(value, rt).map_err(|e| format!("output `{name}`: {e}"))?;
        rt.outputs.insert(name.clone(), v.clone());
        sr.outputs.insert(name.clone(), v);
    }
    Ok(())
}

/// The step's parameters with the workflow's added; a step parameter wins
/// over a workflow parameter with the same name and location.
fn parameters(
    workflow: &Workflow,
    step: &Step,
    components: Option<&Components>,
) -> Result<Vec<Parameter>, String> {
    let mut out: Vec<Parameter> = Vec::new();
    for p in step.parameters.iter().chain(&workflow.parameters) {
        let p = match p {
            OrReusable::Inline(p) => p.clone(),
            OrReusable::Reusable(r) => {
                let name = r
                    .reference
                    .strip_prefix("$components.parameters.")
                    .ok_or_else(|| format!("`{}` is not a parameter reference", r.reference))?;
                let mut p = components
                    .and_then(|c| c.parameters.get(name))
                    .cloned()
                    .ok_or_else(|| format!("unknown component `{}`", r.reference))?;
                if let Some(v) = &r.value {
                    p.value = v.clone();
                }
                p
            }
        };
        if !out
            .iter()
            .any(|q| q.name == p.name && q.location == p.location)
        {
            out.push(p);
        }
    }
    Ok(out)
}

fn output(value: &OutputValue, rt: &Runtime) -> Result<Value, String> {
    match value {
        OutputValue::Expression(e) => rt
            .resolve(&Value::String(e.clone()))
            .map_err(|e| e.to_string()),
        OutputValue::Selector(s) if s.selector_type.name() == "jsonpath" => {
            let ctx = rt
                .resolve(&Value::String(s.context.clone()))
                .map_err(|e| e.to_string())?;
            let path = serde_json_path::JsonPath::parse(&s.selector).map_err(|e| e.to_string())?;
            let nodes: Vec<Value> = path.query(&ctx).all().into_iter().cloned().collect();
            Ok(match <[Value; 1]>::try_from(nodes) {
                Ok([one]) => one,
                Err(many) => Value::Array(many),
            })
        }
        OutputValue::Selector(s) => Err(format!(
            "selector type `{}` is not supported yet",
            s.selector_type.name()
        )),
    }
}

/// Sets the value at a JSON Pointer `target` inside `payload`.
fn replace(payload: &mut Value, target: &str, value: Value) -> Result<(), String> {
    let missing = || format!("replacement target `{target}` is not in the payload");
    let pointer = crate::pointer::JsonPointer::parse(target).map_err(|e| e.to_string())?;
    let mut cur = payload;
    for t in pointer.tokens() {
        cur = match cur {
            Value::Object(m) => m.get_mut(t).ok_or_else(missing)?,
            Value::Array(a) => t
                .parse::<usize>()
                .ok()
                .and_then(|i| a.get_mut(i))
                .ok_or_else(missing)?,
            _ => return Err(missing()),
        };
    }
    *cur = value;
    Ok(())
}

/// Percent-encodes a path parameter value for one path segment.
fn encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replaces_inside_objects_and_arrays() {
        let mut v = json!({"a": [{"b": 1}]});
        replace(&mut v, "/a/0/b", json!(2)).unwrap();
        assert_eq!(v, json!({"a": [{"b": 2}]}));
        assert!(replace(&mut v, "/a/5", json!(0)).is_err());
        assert!(replace(&mut v, "/a/0/b/c", json!(0)).is_err());
        assert!(replace(&mut v, "a", json!(0)).is_err());
    }

    async fn run_yaml(steps: &str, base_url: Option<String>) -> WorkflowReport {
        let src = format!(
            "arazzo: 1.1.0\ninfo: {{title: t, version: '1'}}\nsourceDescriptions:\n  - {{name: api, url: x.yaml}}\ncomponents:\n  parameters:\n    p: {{name: p, in: query, value: 1}}\nworkflows:\n  - workflowId: w\n    steps:\n{steps}"
        );
        let doc = crate::parse_str(&src).unwrap();
        let mut sources = Sources::new();
        sources.insert(
            "api",
            json!({"paths": {"/t": {"post": {"operationId": "t"}}}}),
        );
        let opts = RunOptions {
            base_url,
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        run_workflow(&doc, &sources, "w", json!({}), &opts).await
    }

    async fn first_error(steps: &str, base_url: Option<String>) -> String {
        let r = run_yaml(steps, base_url).await;
        r.steps[0].error.clone().unwrap_or_default()
    }

    #[tokio::test]
    async fn reports_steps_that_cannot_run() {
        let base = Some("http://127.0.0.1:9".to_string());
        let cases = [
            (
                "      - {stepId: a, operationId: t, workflowId: w}\n",
                "exactly one target",
            ),
            ("      - {stepId: a, operationId: nope}\n", "was not found"),
            (
                "      - stepId: a\n        operationId: t\n        parameters: [{name: x, value: 1}]\n",
                "has no `in`",
            ),
            (
                "      - stepId: a\n        operationId: t\n        parameters: [{reference: $components.inputs.x}]\n",
                "not a parameter reference",
            ),
            (
                "      - stepId: a\n        operationId: t\n        parameters: [{reference: $components.parameters.q}]\n",
                "unknown component",
            ),
            (
                "      - stepId: a\n        operationId: t\n        requestBody: {payload: {}, replacements: [{target: /x/y, value: 1}]}\n",
                "not in the payload",
            ),
            ("      - {stepId: a, operationId: t}\n", "request failed"),
        ];
        for (steps, want) in cases {
            let got = first_error(steps, base.clone()).await;
            assert!(got.contains(want), "{want}: {got}");
        }
        let got = first_error("      - {stepId: a, operationId: t}\n", None).await;
        assert!(got.contains("no server URL"), "{got}");
        let r = run_yaml("      - {stepId: a, operationId: t}\n", base).await;
        let doc = crate::parse_str("arazzo: 1.1.0\ninfo: {title: t, version: '1'}\nsourceDescriptions: []\nworkflows: []\n").unwrap();
        let missing = run_workflow(
            &doc,
            &Sources::new(),
            "zz",
            json!({}),
            &RunOptions::default(),
        )
        .await;
        assert!(!r.passed && missing.error.unwrap().contains("`zz`"));
    }

    #[tokio::test]
    async fn sends_text_bodies_and_reads_text_responses() {
        use wiremock::matchers::{body_string, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string("hello"))
            .respond_with(ResponseTemplate::new(200).set_body_string("plain"))
            .mount(&server)
            .await;
        let steps = "      - stepId: a\n        operationId: t\n        parameters: [{reference: $components.parameters.p, value: 2}]\n        requestBody: {contentType: text/plain, payload: hello}\n        outputs:\n          body: $response.body\n          bad: {context: $response.body, selector: //a, type: xpath}\n";
        let r = run_yaml(steps, Some(server.uri())).await;
        let step = &r.steps[0];
        assert_eq!(step.status_code, Some(200));
        assert!(step.url.as_deref().unwrap().ends_with("/t?p=2"));
        assert_eq!(step.outputs.get("body"), Some(&json!("plain")));
        assert!(
            step.error
                .as_deref()
                .unwrap()
                .contains("`xpath` is not supported")
        );
    }

    #[test]
    fn encodes_path_segments() {
        assert_eq!(encode_segment("a b/ç~"), "a%20b%2F%C3%A7~");
    }
}
