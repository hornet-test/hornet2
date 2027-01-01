//! Workflow runs as OpenTelemetry spans, in the JSON encoding of OTLP 1.x.
//!
//! A run is one trace: a span for each workflow, in it one for each step, and
//! in a step with `workflowId` the span of the workflow it called. The span of
//! a request is the one its `traceparent` header names, so the spans of the
//! service that got it come below.

use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Url;
use serde_json::{Value, json};

use crate::har::Masker;
use crate::run::{StepReport, WorkflowReport};
use crate::trace::{SpanId, TraceId};

// SpanKind and StatusCode of the OTLP protocol.
const INTERNAL: u8 = 1;
const CLIENT: u8 = 3;
const ERROR: u8 = 2;

/// The spans of a run, parents first. None for a run without trace ids.
pub fn spans(report: &WorkflowReport) -> Vec<Value> {
    let mut out = Spans {
        mask: Masker::new(&[]),
        all: Vec::new(),
    };
    if let Some(trace_id) = report.trace_id {
        out.workflow(report, trace_id, None);
    }
    out.all
}

/// The body of an export request for spans. `resource` describes what sends
/// them and should have a `service.name`.
pub fn export_request(spans: &[Value], resource: &[(String, String)]) -> Value {
    let resource: Vec<Value> = resource.iter().map(|(k, v)| text(k, v)).collect();
    json!({"resourceSpans": [{
        "resource": {"attributes": resource},
        "scopeSpans": [{
            "scope": {"name": "hornet", "version": env!("CARGO_PKG_VERSION")},
            "spans": spans,
        }],
    }]})
}

fn text(key: &str, value: &str) -> Value {
    json!({"key": key, "value": {"stringValue": value}})
}

/// 64-bit integers are strings in this encoding.
fn int(key: &str, value: impl Into<u64>) -> Value {
    json!({"key": key, "value": {"intValue": value.into().to_string()}})
}

fn nanos(t: SystemTime) -> String {
    let t = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    t.as_nanos().to_string()
}

struct Spans {
    mask: Masker,
    all: Vec<Value>,
}

impl Spans {
    /// Adds a workflow that ran at least one step; others took no time.
    fn workflow(&mut self, r: &WorkflowReport, trace_id: TraceId, parent: Option<SpanId>) {
        let Some(first) = r.steps.first() else {
            return;
        };
        let id = SpanId::random();
        let ends = r.steps.iter().map(|s| s.started + s.elapsed);
        let end = ends.max().unwrap_or(first.started);
        let mut span = json!({
            "traceId": trace_id,
            "spanId": id,
            "name": r.workflow_id,
            "kind": INTERNAL,
            "startTimeUnixNano": nanos(first.started),
            "endTimeUnixNano": nanos(end),
            "attributes": [text("hornet.workflow.id", &r.workflow_id)],
        });
        if let Some(parent) = parent {
            span["parentSpanId"] = json!(parent);
        }
        if !r.passed {
            let failed = r.steps.last().filter(|s| !s.passed);
            let why = failed.map(|s| format!("step `{}` failed", s.step_id));
            let why = r.error.clone().or(why).unwrap_or_default();
            span["status"] = json!({"code": ERROR, "message": why});
        }
        self.all.push(span);
        for s in &r.steps {
            self.step(r, s, trace_id, id);
        }
        // What a `goto` led to belongs to this workflow's result.
        if let Some(t) = &r.transferred_to {
            self.workflow(t, trace_id, Some(id));
        }
    }

    fn step(&mut self, r: &WorkflowReport, s: &StepReport, trace_id: TraceId, parent: SpanId) {
        // A step that sets its own `traceparent` names a span of someone else.
        let (own, other) = match s.span {
            Some(span) if span.trace_id == trace_id => (Some(span.span_id), None),
            other => (None, other),
        };
        let id = own.unwrap_or_else(SpanId::random);
        let mut attributes = vec![
            text("hornet.workflow.id", &r.workflow_id),
            text("hornet.step.id", &s.step_id),
        ];
        self.http_attributes(s, &mut attributes);
        let end = s.started + s.elapsed;
        let mut span = json!({
            "traceId": trace_id,
            "spanId": id,
            "parentSpanId": parent,
            "name": s.step_id,
            "kind": if s.method.is_some() { CLIENT } else { INTERNAL },
            "startTimeUnixNano": nanos(s.started),
            "endTimeUnixNano": nanos(end),
            "attributes": attributes,
        });
        if let Some(other) = other {
            span["links"] = json!([other]);
        }
        if !s.passed {
            span["status"] = json!({"code": ERROR, "message": why(s)});
        }
        self.all.push(span);
        if let Some(w) = &s.workflow {
            self.workflow(w, trace_id, Some(id));
        }
    }

    /// The semantic conventions for HTTP client spans.
    fn http_attributes(&mut self, s: &StepReport, out: &mut Vec<Value>) {
        let Some(method) = &s.method else {
            return;
        };
        out.push(text("http.request.method", method));
        if let Some(url) = s.url.as_deref().and_then(|u| Url::parse(u).ok()) {
            out.push(text("url.full", &self.mask.url(&url)));
            out.extend(url.host_str().map(|h| text("server.address", h)));
            out.extend(url.port_or_known_default().map(|p| int("server.port", p)));
        }
        match s.status_code {
            Some(code) => {
                out.push(int("http.response.status_code", code));
                if code >= 400 {
                    out.push(text("error.type", &code.to_string()));
                }
            }
            None => out.push(text("error.type", "_OTHER")),
        }
        if s.resent {
            out.push(int("http.request.resend_count", 1u8));
        }
    }
}

/// Why a step failed, in one line.
fn why(s: &StepReport) -> String {
    let mut why: Vec<String> = s.error.iter().cloned().collect();
    for c in s.criteria.iter().filter(|c| !c.passed) {
        why.push(match &c.error {
            Some(e) => format!("{}: {e}", c.condition),
            None => format!("criterion failed: {}{}", c.condition, c.actual_suffix()),
        });
    }
    if let Some(w) = s.workflow.as_ref().filter(|w| !w.passed) {
        why.push(format!("workflow `{}` failed", w.workflow_id));
    }
    why.join("; ")
}
