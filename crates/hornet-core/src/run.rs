//! Runs a workflow's HTTP steps one after another.
//!
//! Each step's operation is resolved against the loaded sources, its
//! parameters and request body are resolved against the [`Runtime`], the
//! request is sent and the response is checked with the step's
//! `successCriteria`. Then the step's (or workflow's) success or failure
//! actions decide what runs next: the next step, a `goto` target, a retry
//! or the end. A step with `workflowId` runs that workflow.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use hyper::body::Bytes;
use indexmap::IndexMap;
use reqwest::Url;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::HeaderValue;
use serde::Serialize;
use serde_json::{Value, json};

use crate::criteria::{self, CriterionResult};
use crate::encoding::{decode_cookie, encode_form_component, encode_path_segment};
use crate::har::{self, Exchange, Masker, ResponseData};
use crate::model::{
    ArazzoDocument, Components, Criterion, FailureAction, FailureActionType, OrReusable,
    OutputValue, Parameter, ParameterLocation, Step, SuccessAction, SuccessActionType, Workflow,
};
use crate::multipart::{self, is_multipart};
use crate::openapi::Sources;
use crate::runtime::{MessageData, ReceivedBody, Runtime, WorkflowValues, to_text};
use crate::schema::SchemaCheck;
use crate::think::Pauses;
use crate::timeline::Timeline;
use crate::timing::{Timings, client_builder, timed};
use crate::trace::{SpanContext, TraceId};

/// How requests are sent.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Sends every request to this base URL instead of the OpenAPI servers.
    pub base_url: Option<String>,
    pub client: reqwest::Client,
    /// Ignore proxy settings in the clients made for `x-cookie-jar` workflows.
    pub no_proxy: bool,
    /// Like the timeout of `client`, for the clients made for `x-cookie-jar`
    /// workflows. A step's own `timeout` wins over both.
    pub timeout: Option<Duration>,
    /// Fails steps whose response does not match the OpenAPI description:
    /// its content type and, for JSON, its schema.
    pub schema_check: SchemaCheck,
    /// Collects every request sent, in order, for a HAR file.
    pub exchanges: Option<Arc<Mutex<Vec<Exchange>>>>,
    /// Sends a `traceparent` header with every request, unless the step sets
    /// one, so that services record a trace [`StepReport::span`] leads to. The
    /// requests of a run share one trace, with those of nested workflows.
    pub traceparent: bool,
    /// Keeps the request and response of failed steps in
    /// [`StepReport::failed_exchange`].
    pub keep_failed: bool,
}

/// The client and cookies of one browser-like session (`x-cookie-jar`).
#[derive(Clone)]
struct Session {
    client: reqwest::Client,
    jar: Arc<SessionJar>,
}

/// A cookie jar that can be emptied while its client keeps its connections.
#[derive(Default)]
struct SessionJar(RwLock<Jar>);

impl SessionJar {
    fn add_cookie_str(&self, cookie: &str, url: &Url) {
        self.read().add_cookie_str(cookie, url);
    }

    fn clear(&self) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Jar::default();
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Jar> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }
}

impl CookieStore for SessionJar {
    fn set_cookies(&self, headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        self.read().set_cookies(headers, url);
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        self.read().cookies(url)
    }
}

/// What runs following one another can share, so that a repeated workflow
/// starts without cookies but on connections that are already open.
#[derive(Default)]
pub(crate) struct SessionPool {
    idle: Mutex<Vec<Session>>,
    used: Mutex<Vec<Session>>,
    /// Steps, as `workflowId/stepId`, that later runs do not repeat, such as a
    /// login. With any, cookies are kept too, until a run fails.
    once: Vec<String>,
    done: Mutex<IndexMap<String, Done>>,
    /// Waits between steps.
    pauses: Option<Arc<Pauses>>,
    /// Where steps are counted as they end, and the number of the VU.
    timeline: Option<(Arc<Timeline>, usize)>,
    /// Set when a run was left at a wait, because the load run ends.
    left: AtomicBool,
}

/// What a step that is not repeated leaves to later runs.
#[derive(Clone)]
struct Done {
    outputs: IndexMap<String, Value>,
    /// The workflow the step called.
    workflow: Option<(String, WorkflowValues)>,
    /// The step that came next.
    next: usize,
}

impl SessionPool {
    pub(crate) fn new(
        once: Vec<String>,
        pauses: Arc<Pauses>,
        timeline: (Arc<Timeline>, usize),
    ) -> Self {
        SessionPool {
            once,
            pauses: Some(pauses),
            timeline: Some(timeline),
            ..SessionPool::default()
        }
    }

    /// The name of a step that is not to be repeated.
    fn once(&self, workflow: &Workflow, step: &Step) -> Option<&String> {
        let mut once = self.once.iter();
        once.find(|path| {
            path.strip_prefix(workflow.workflow_id.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                == Some(step.step_id.as_str())
        })
    }

    fn start(&self, opts: &RunOptions) -> Result<Session, String> {
        let idle = lock(&self.idle).pop();
        let session = match idle {
            Some(s) => s,
            None => Session::new(opts)?,
        };
        lock(&self.used).push(session.clone());
        Ok(session)
    }

    /// Waits after a step; false when the run is to be left there.
    async fn pause(&self, workflow: &Workflow, step: &Step) -> bool {
        let Some(pauses) = &self.pauses else {
            return true;
        };
        let go_on = pauses.wait(&workflow.workflow_id, &step.step_id).await;
        self.left.fetch_or(!go_on, Ordering::Relaxed);
        go_on
    }

    /// Whether the last run was left before its end.
    pub(crate) fn left(&self) -> bool {
        self.left.load(Ordering::Relaxed)
    }

    /// Makes the sessions of a run ready for the next one.
    fn reset(&self, passed: bool) {
        let mut used = lock(&self.used);
        if self.once.is_empty() || !passed {
            for s in used.iter() {
                s.jar.clear();
            }
            lock(&self.done).clear();
        }
        // The next run takes them from the end, in the same order.
        used.reverse();
        lock(&self.idle).append(&mut used);
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    fn new(opts: &RunOptions) -> Result<Self, String> {
        let jar = Arc::new(SessionJar::default());
        let mut builder = client_builder()?.cookie_provider(jar.clone());
        if opts.no_proxy {
            builder = builder.no_proxy();
        }
        if let Some(timeout) = opts.timeout {
            builder = builder.timeout(timeout);
        }
        let client = builder.build().map_err(|e| e.to_string())?;
        Ok(Session { client, jar })
    }

    /// The URL-decoded value of a cookie that would be sent to `url`.
    fn cookie(&self, url: &Url, name: &str) -> Option<String> {
        let all = self.jar.cookies(url)?;
        all.to_str()
            .ok()?
            .split("; ")
            .find_map(|c| c.split_once('=').filter(|(n, _)| *n == name))
            .map(|(_, v)| decode_cookie(v))
    }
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
    #[serde(skip)]
    pub started: SystemTime,
    /// The same duration at full precision, for load statistics.
    #[serde(skip)]
    pub elapsed: Duration,
    /// Whether the request went out a second time, because its connection
    /// closed before a response came.
    #[serde(skip)]
    pub resent: bool,
    /// The trace and span named in the request's `traceparent` header.
    #[serde(flatten)]
    pub span: Option<SpanContext>,
    /// Where the time of the request went. The step takes longer, because it
    /// also prepares the request and checks the response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timings: Option<Timings>,
    /// Where the request is in [`RunOptions::exchanges`].
    #[serde(skip)]
    pub exchange: Option<usize>,
    /// The request and response of a failed step, with
    /// [`RunOptions::keep_failed`]. It holds credentials, and long bodies may
    /// be cut.
    #[serde(skip)]
    pub failed_exchange: Option<Arc<Exchange>>,
    pub criteria: Vec<CriterionResult>,
    pub outputs: IndexMap<String, Value>,
    /// The run of the workflow a `workflowId` step calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<Box<WorkflowReport>>,
    /// Why the step could not run or its outputs could not be computed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowReport {
    pub workflow_id: String,
    pub passed: bool,
    /// The trace of the run, if its requests have a `traceparent`.
    #[serde(skip)]
    pub trace_id: Option<TraceId>,
    pub steps: Vec<StepReport>,
    pub outputs: IndexMap<String, Value>,
    /// The workflow a `goto` action handed control to; its result is this
    /// workflow's result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transferred_to: Option<Box<WorkflowReport>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl WorkflowReport {
    pub(crate) fn hide_credentials(&mut self) {
        for s in &mut self.steps {
            s.hide_credentials();
            if let Some(w) = &mut s.workflow {
                w.hide_credentials();
            }
        }
        if let Some(t) = &mut self.transferred_to {
            t.hide_credentials();
        }
    }
}

impl StepReport {
    /// Makes the values that failed criteria read fit to be shown. This takes
    /// too long to do for every failure of a load run.
    pub(crate) fn hide_credentials(&mut self) {
        let mut mask = Masker::new(self.failed_exchange.as_deref());
        for value in self.criteria.iter_mut().flat_map(|c| c.actual.values_mut()) {
            *value = mask.shown(value);
        }
    }
}

/// Upper bound on step runs in one workflow, so `goto` loops terminate.
const MAX_STEP_RUNS: usize = 1000;
/// Upper bound on nested workflow calls.
const MAX_DEPTH: usize = 16;

/// Runs one workflow with the given inputs (a JSON object).
pub async fn run_workflow(
    doc: &ArazzoDocument,
    sources: &Sources,
    workflow_id: &str,
    inputs: Value,
    opts: &RunOptions,
) -> WorkflowReport {
    let sessions = SessionPool::default();
    let trace = opts.traceparent;
    let mut report = run_pooled(doc, sources, workflow_id, inputs, opts, trace, &sessions).await;
    report.hide_credentials();
    report
}

/// Like [`run_workflow`], taking the sessions it needs from `sessions` and
/// giving them back afterwards. A pool must not be used by two runs at once.
/// `trace` stands in for [`RunOptions::traceparent`].
pub(crate) async fn run_pooled(
    doc: &ArazzoDocument,
    sources: &Sources,
    workflow_id: &str,
    inputs: Value,
    opts: &RunOptions,
    trace: bool,
    sessions: &SessionPool,
) -> WorkflowReport {
    let ctx = Ctx {
        doc,
        sources,
        opts,
        sessions,
    };
    let scope = Scope {
        trace_id: trace.then(TraceId::random),
        ..Scope::default()
    };
    let report = ctx.workflow(workflow_id.to_string(), inputs, scope).await;
    sessions.reset(report.passed);
    report
}

struct Ctx<'a> {
    doc: &'a ArazzoDocument,
    sources: &'a Sources,
    opts: &'a RunOptions,
    sessions: &'a SessionPool,
}

/// Where a workflow runs: how deeply it is nested, in which session and trace.
#[derive(Default)]
struct Scope {
    depth: usize,
    session: Option<Session>,
    trace_id: Option<TraceId>,
}

impl Scope {
    /// The scope of a workflow called from this one, which shares its session
    /// and trace.
    fn nested(&self) -> Self {
        Scope {
            depth: self.depth + 1,
            session: self.session.clone(),
            trace_id: self.trace_id,
        }
    }
}

/// What happens after a step ran.
enum Next {
    Step(usize),
    End {
        passed: bool,
    },
    Transfer(String),
    Retry {
        after: f64,
        workflow: Option<String>,
    },
}

impl<'a> Ctx<'a> {
    fn workflow(
        &'a self,
        workflow_id: String,
        inputs: Value,
        mut scope: Scope,
    ) -> Pin<Box<dyn Future<Output = WorkflowReport> + Send + 'a>> {
        Box::pin(async move {
            let mut report = WorkflowReport {
                workflow_id: workflow_id.clone(),
                passed: false,
                trace_id: scope.trace_id,
                steps: Vec::new(),
                outputs: IndexMap::new(),
                transferred_to: None,
                error: None,
            };
            let Some(workflow) = self.doc.workflow(&workflow_id) else {
                report.error = Some(format!("no workflow with workflowId `{workflow_id}`"));
                return report;
            };
            if scope.depth > MAX_DEPTH {
                report.error = Some(format!("workflows nest deeper than {MAX_DEPTH} levels"));
                return report;
            }
            let wants_jar = workflow.extensions.get("x-cookie-jar") == Some(&Value::Bool(true));
            if wants_jar && scope.session.is_none() {
                match self.sessions.start(self.opts) {
                    Ok(s) => scope.session = Some(s),
                    Err(e) => {
                        report.error = Some(e);
                        return report;
                    }
                }
            }
            let mut rt = Runtime {
                inputs,
                source_descriptions: self
                    .doc
                    .source_descriptions
                    .iter()
                    .map(|s| (s.name.clone(), s.url.clone()))
                    .collect(),
                ..Runtime::default()
            };
            let mut index = 0;
            let mut runs = 0;
            let mut retries: IndexMap<usize, u64> = IndexMap::new();
            let passed = loop {
                let Some(step) = workflow.steps.get(index) else {
                    break true;
                };
                // Counts steps that are not repeated too, so that `goto` loops
                // made of them end.
                runs += 1;
                if runs > MAX_STEP_RUNS {
                    report.error = Some(format!("stopped after {MAX_STEP_RUNS} step runs"));
                    return report;
                }
                let once = self.sessions.once(workflow, step);
                if let Some(path) = once
                    && let Some(done) = lock(&self.sessions.done).get(path).cloned()
                {
                    rt.steps.insert(step.step_id.clone(), done.outputs);
                    rt.workflows.extend(done.workflow);
                    index = done.next;
                    continue;
                }
                let mut sr = self.step(workflow, step, &mut rt, &scope).await;
                if let Some((timeline, vu)) = &self.sessions.timeline {
                    timeline.record(*vu, &workflow.workflow_id, &sr);
                }
                if self.sessions.left() {
                    // The step called a workflow that was left. That alone is
                    // no failure.
                    sr.error = None;
                    sr.criteria.clear();
                    report.steps.push(sr);
                    return report;
                }
                let passed = sr.passed;
                report.steps.push(sr);
                let next = match self.next(workflow, step, index, passed, &rt, &mut retries) {
                    Ok(n) => n,
                    Err(e) => {
                        report.error = Some(e);
                        return report;
                    }
                };
                if let (Some(path), Next::Step(next), true) = (once, &next, passed) {
                    let called = step.workflow_id.as_ref();
                    let called = called.and_then(|id| rt.workflows.get_key_value(id));
                    let done = Done {
                        outputs: rt.steps[&step.step_id].clone(),
                        workflow: called.map(|(id, v)| (id.clone(), v.clone())),
                        next: *next,
                    };
                    lock(&self.sessions.done).insert(path.clone(), done);
                }
                let goes_on = match &next {
                    Next::Step(i) => *i < workflow.steps.len(),
                    Next::Transfer(_) => true,
                    // A retry says itself how long to wait.
                    Next::End { .. } | Next::Retry { .. } => false,
                };
                if goes_on && !self.sessions.pause(workflow, step).await {
                    return report;
                }
                match next {
                    Next::Step(i) => index = i,
                    Next::End { passed } => break passed,
                    Next::Transfer(id) => {
                        let target = self.workflow(id, json!({}), scope.nested()).await;
                        let passed = target.passed;
                        report.transferred_to = Some(Box::new(target));
                        break passed;
                    }
                    Next::Retry { after, workflow } => {
                        if let Some(id) = workflow {
                            let w = self.workflow(id.clone(), json!({}), scope.nested()).await;
                            rt.workflows.insert(id, values(&w));
                        }
                        if after > 0.0 {
                            tokio::time::sleep(Duration::from_secs_f64(after)).await;
                        }
                    }
                }
            };
            if !passed {
                return report;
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
        })
    }

    async fn step(
        &self,
        workflow: &Workflow,
        step: &Step,
        rt: &mut Runtime,
        scope: &Scope,
    ) -> StepReport {
        let started = Instant::now();
        let mut sr = StepReport {
            step_id: step.step_id.clone(),
            passed: false,
            method: None,
            url: None,
            status_code: None,
            duration_ms: 0,
            started: SystemTime::now(),
            elapsed: Duration::ZERO,
            resent: false,
            span: None,
            timings: None,
            exchange: None,
            failed_exchange: None,
            criteria: Vec::new(),
            outputs: IndexMap::new(),
            workflow: None,
            error: None,
        };
        let result = match (step.targets().len(), &step.workflow_id) {
            (1, Some(id)) => {
                self.workflow_step(workflow, step, id, rt, scope, &mut sr)
                    .await
            }
            _ => run_step(workflow, step, self, scope, rt, &mut sr).await,
        };
        sr.elapsed = started.elapsed();
        sr.duration_ms = sr.elapsed.as_millis() as u64;
        if let Err(e) = result {
            sr.error = Some(e);
        }
        let nested_ok = sr.workflow.as_ref().is_none_or(|w| w.passed);
        sr.passed = sr.error.is_none() && nested_ok && criteria::all_passed(&sr.criteria);
        rt.steps.insert(step.step_id.clone(), sr.outputs.clone());
        sr
    }

    async fn workflow_step(
        &self,
        workflow: &Workflow,
        step: &Step,
        id: &str,
        rt: &mut Runtime,
        scope: &Scope,
        sr: &mut StepReport,
    ) -> Result<(), String> {
        let mut inputs = serde_json::Map::new();
        for p in parameters(workflow, step, self.doc.components.as_ref())? {
            inputs.insert(p.name, rt.resolve(&p.value).map_err(|e| e.to_string())?);
        }
        let nested = self
            .workflow(id.to_string(), Value::Object(inputs), scope.nested())
            .await;
        rt.workflows.insert(id.to_string(), values(&nested));
        rt.outputs = nested.outputs.clone();
        sr.workflow = Some(Box::new(nested));
        sr.criteria = criteria::evaluate_all(&step.success_criteria, rt);
        step_outputs(step, rt, sr)
    }

    /// Picks the action that applies after a step: the step's own actions
    /// first, then the workflow's, skipping workflow actions the step
    /// overrides by name.
    fn next(
        &self,
        workflow: &Workflow,
        step: &Step,
        index: usize,
        passed: bool,
        rt: &Runtime,
        retries: &mut IndexMap<usize, u64>,
    ) -> Result<Next, String> {
        let goto = |step_id: &Option<String>, workflow_id: &Option<String>| {
            if let Some(id) = workflow_id {
                return Ok(Next::Transfer(id.clone()));
            }
            let id = step_id
                .as_deref()
                .ok_or("goto action needs stepId or workflowId")?;
            workflow
                .steps
                .iter()
                .position(|s| s.step_id == id)
                .map(Next::Step)
                .ok_or_else(|| format!("goto: no step `{id}`"))
        };
        let components = self.doc.components.as_ref();
        if passed {
            let actions = actions(&step.on_success, &workflow.success_actions, |r| {
                let name = r.strip_prefix("$components.successActions.")?;
                components?.success_actions.get(name).cloned()
            })?;
            let Some(a) = actions.into_iter().find(|a| applies(&a.criteria, rt)) else {
                return Ok(Next::Step(index + 1));
            };
            return match a.action_type {
                SuccessActionType::End => Ok(Next::End { passed: true }),
                SuccessActionType::Goto => goto(&a.step_id, &a.workflow_id),
            };
        }
        let actions = actions(&step.on_failure, &workflow.failure_actions, |r| {
            let name = r.strip_prefix("$components.failureActions.")?;
            components?.failure_actions.get(name).cloned()
        })?;
        let Some(a) = actions.into_iter().find(|a| applies(&a.criteria, rt)) else {
            return Ok(Next::End { passed: false });
        };
        match a.action_type {
            FailureActionType::End => Ok(Next::End { passed: false }),
            FailureActionType::Goto => goto(&a.step_id, &a.workflow_id),
            FailureActionType::Retry => {
                let used = retries.entry(index).or_insert(0);
                if *used >= a.retry_limit.unwrap_or(1) {
                    return Ok(Next::End { passed: false });
                }
                *used += 1;
                Ok(Next::Retry {
                    after: a.retry_after.unwrap_or(0.0),
                    workflow: a.workflow_id.clone(),
                })
            }
        }
    }
}

trait Named {
    fn name(&self) -> &str;
}
impl Named for SuccessAction {
    fn name(&self) -> &str {
        &self.name
    }
}
impl Named for FailureAction {
    fn name(&self) -> &str {
        &self.name
    }
}

/// Step actions followed by the workflow actions the step does not
/// override, with Reusable Objects resolved by `lookup`.
fn actions<T: Clone + Named>(
    step: &[OrReusable<T>],
    workflow: &[OrReusable<T>],
    lookup: impl Fn(&str) -> Option<T>,
) -> Result<Vec<T>, String> {
    let resolve = |a: &OrReusable<T>| match a {
        OrReusable::Inline(a) => Ok(a.clone()),
        OrReusable::Reusable(r) => {
            lookup(&r.reference).ok_or_else(|| format!("unknown component `{}`", r.reference))
        }
    };
    let mut out: Vec<T> = step.iter().map(resolve).collect::<Result<_, _>>()?;
    for a in workflow {
        let a = resolve(a)?;
        if !out.iter().any(|b| b.name() == a.name()) {
            out.push(a);
        }
    }
    Ok(out)
}

fn applies(criteria: &[Criterion], rt: &Runtime) -> bool {
    criteria::all_passed(&criteria::evaluate_all(criteria, rt))
}

fn values(report: &WorkflowReport) -> WorkflowValues {
    WorkflowValues {
        inputs: IndexMap::new(),
        outputs: report.outputs.clone(),
    }
}

fn step_outputs(step: &Step, rt: &mut Runtime, sr: &mut StepReport) -> Result<(), String> {
    for (name, value) in &step.outputs {
        let v = output(value, rt).map_err(|e| format!("output `{name}`: {e}"))?;
        rt.outputs.insert(name.clone(), v.clone());
        sr.outputs.insert(name.clone(), v);
    }
    Ok(())
}

async fn run_step(
    workflow: &Workflow,
    step: &Step,
    ctx: &Ctx<'_>,
    scope: &Scope,
    rt: &mut Runtime,
    sr: &mut StepReport,
) -> Result<(), String> {
    let (sources, opts) = (ctx.sources, ctx.opts);
    let session = scope.session.as_ref();
    let components = ctx.doc.components.as_ref();
    let (method, base, mut path, op) = match crate::respect::x_operation(step, rt) {
        Some(x) => {
            let x = x?;
            (x.method, x.url, String::new(), None)
        }
        None => {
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
            (op.method.clone(), base, op.path.clone(), Some(op))
        }
    };

    let mut request = MessageData::default();
    let mut query_string = None;
    let mut values = Vec::new();
    let mut from_cookies = Vec::new();
    for p in parameters(workflow, step, components)? {
        if let Some(cookie) = p.extensions.get("x-from-cookie") {
            match (cookie, p.location) {
                (Value::String(c), Some(ParameterLocation::Header)) => {
                    from_cookies.push((p.name, c.clone()));
                }
                _ => {
                    return Err(format!(
                        "parameter `{}`: x-from-cookie must be a cookie name on an `in: header` parameter",
                        p.name
                    ));
                }
            }
            continue;
        }
        let value = to_text(&rt.resolve(&p.value).map_err(|e| e.to_string())?);
        let location = p
            .location
            .ok_or_else(|| format!("parameter `{}` has no `in`", p.name))?;
        values.push((location, p.name, value));
    }
    let source = op.as_ref().map(|o| o.source.as_str());
    let security = crate::respect::security_parameters(workflow, step, sources, source, rt)?;
    let secrets: Vec<String> = security.iter().map(|(_, _, v)| v.clone()).collect();
    values.extend(security);
    for (location, name, value) in values {
        match location {
            ParameterLocation::Path => {
                path = path.replace(&format!("{{{name}}}"), &encode_path_segment(&value));
                request.path.insert(name, value);
            }
            ParameterLocation::Query => {
                request.query.insert(name, value);
            }
            ParameterLocation::Querystring => query_string = Some(value),
            ParameterLocation::Header => {
                request
                    .headers
                    .retain(|k, _| !k.eq_ignore_ascii_case(&name));
                request.headers.insert(name, value);
            }
            ParameterLocation::Cookie => {
                let cookie = format!("{name}={value}");
                let all = match request.header("cookie") {
                    Some(c) => format!("{c}; {cookie}"),
                    None => cookie,
                };
                request.headers.insert("Cookie".into(), all);
            }
        }
    }
    let mut url = Url::parse(&format!("{}{path}", base.trim_end_matches('/')))
        .map_err(|e| format!("invalid request URL: {e}"))?;
    if let Some(q) = query_string {
        url.set_query(Some(&q));
    } else if !request.query.is_empty() {
        url.query_pairs_mut().extend_pairs(&request.query);
    }
    for (header, cookie) in from_cookies {
        let session = session.ok_or_else(|| {
            format!("header `{header}`: x-from-cookie needs `x-cookie-jar: true` on the workflow")
        })?;
        let value = session.cookie(&url, &cookie).ok_or_else(|| {
            format!("header `{header}`: no earlier response set a cookie `{cookie}` for this URL")
        })?;
        request.headers.insert(header, value);
    }
    // Frameworks also check where a write comes from (Django the Origin,
    // Rails and Laravel Sec-Fetch-Site), so send what a page of the site would.
    if session.is_some() && !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE") {
        for (name, value) in [
            ("Origin", url.origin().ascii_serialization()),
            ("Sec-Fetch-Site", "same-origin".into()),
        ] {
            if request.header(name).is_none() {
                request.headers.insert(name.into(), value);
            }
        }
    }

    sr.span = match (request.header("traceparent"), scope.trace_id) {
        (Some(own), _) => SpanContext::parse(own),
        (None, Some(trace_id)) => {
            let span = SpanContext::new(trace_id);
            let header = ("traceparent".into(), span.traceparent());
            request.headers.extend([header]);
            Some(span)
        }
        (None, None) => None,
    };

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
            Value::Object(_) if is_form_content_type(content_type) => form_encode(&payload)?,
            Value::Object(fields) if is_multipart(content_type) => {
                let (bytes, content_type) = multipart::encode(fields);
                // Without the boundary in it, the server cannot read the body.
                let other = |k: &String, _: &mut String| !k.eq_ignore_ascii_case("content-type");
                request.headers.retain(other);
                request.headers.insert("Content-Type".into(), content_type);
                bytes
            }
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

    sr.method = Some(method.clone());
    sr.url = Some(masked(&url, &secrets));
    rt.url = Some(url.to_string());
    rt.method = Some(method.clone());
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let client = session.map_or(&opts.client, |s| &s.client);
    let mut req = client.request(method, url.clone());
    for (k, v) in &request.headers {
        // An explicit Cookie header would replace the jar's cookies, so the
        // step's own cookies go into the jar.
        if let Some(s) = session
            && k.eq_ignore_ascii_case("cookie")
        {
            for cookie in v.split("; ") {
                s.jar.add_cookie_str(&format!("{cookie}; Path=/"), &url);
            }
            continue;
        }
        req = req.header(k, v);
    }
    let body = body.map(Bytes::from);
    let sent_body = body.clone().unwrap_or_default();
    if let Some(b) = body {
        req = req.body(b);
    }
    if let Some(ms) = step.timeout {
        req = req.timeout(Duration::from_millis(ms));
    }
    // The response may change them.
    let cookies = session
        .filter(|_| opts.exchanges.is_some() || opts.keep_failed)
        .and_then(|s| s.jar.cookies(&url));
    let sent = (SystemTime::now(), rt.method.clone().unwrap_or_default());
    // Most requests need no copy of what was sent.
    let describe_sent = |request: &MessageData| {
        let mut headers: Vec<(String, String)> = request.headers.clone().into_iter().collect();
        if let Some(cookies) = &cookies {
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
            let cookies = String::from_utf8_lossy(cookies.as_bytes()).into();
            headers.push(("Cookie".into(), cookies));
        }
        Exchange {
            started: sent.0,
            elapsed: Duration::ZERO,
            method: sent.1.clone(),
            url: url.clone(),
            request_headers: headers,
            request_body: sent_body.to_vec(),
            response: None,
            timings: None,
            secrets: secrets.clone(),
            comment: Some(format!("{}: {}", workflow.workflow_id, step.step_id)),
        }
    };
    let mut exchange = opts.exchanges.is_some().then(|| describe_sent(&request));
    let started = Instant::now();
    rt.request = Some(request);
    let result = receive(req, exchange.as_mut(), sr).await;
    let elapsed = started.elapsed();
    if let (Some(all), Some(mut e)) = (&opts.exchanges, exchange) {
        e.elapsed = elapsed;
        e.timings = sr.timings;
        if let (Err(why), Some(comment)) = (&result, &mut e.comment) {
            *comment += &format!(" ({why})");
        }
        let mut all = lock(all);
        sr.exchange = Some(all.len());
        all.push(e);
    }
    let result = match result {
        Ok((status, response)) => check(step, sources, op.as_ref(), opts, status, response, rt, sr),
        Err(e) => Err(e),
    };
    if opts.keep_failed && (result.is_err() || !criteria::all_passed(&sr.criteria)) {
        let mut e = describe_sent(rt.request.as_ref().expect("the request just sent"));
        (e.elapsed, e.timings) = (elapsed, sr.timings);
        // Without a status there is only the response of an earlier step.
        let response = rt.response.as_ref().filter(|_| sr.status_code.is_some());
        e.response = response.map(|r| ResponseData {
            status: sr.status_code.unwrap_or_default(),
            http_version: String::new(),
            headers: r.headers.clone().into_iter().collect(),
            body: r.received_start(MAX_KEPT_BODY).into(),
        });
        sr.failed_exchange = Some(Arc::new(e));
    }
    result
}

/// How much of a response to keep of a failed step, as a load run can have
/// many.
const MAX_KEPT_BODY: usize = 64 * 1024;

/// Checks a response and reads the outputs of the step from it.
#[allow(clippy::too_many_arguments)]
fn check(
    step: &Step,
    sources: &Sources,
    op: Option<&crate::openapi::Operation>,
    opts: &RunOptions,
    status: u16,
    response: MessageData,
    rt: &mut Runtime,
    sr: &mut StepReport,
) -> Result<(), String> {
    sr.status_code = Some(status);
    rt.status_code = Some(status);
    // Before the criteria, which then read the body this had to parse.
    let schema_check =
        op.and_then(|op| crate::schema::check(sources, op, status, &response, opts.schema_check));
    rt.response = Some(response);
    rt.outputs.clear();

    sr.criteria = if step.success_criteria.is_empty() {
        vec![default_status_check(op, status)]
    } else {
        criteria::evaluate_all(&step.success_criteria, rt)
    };
    sr.criteria.extend(schema_check);
    step_outputs(step, rt, sr)
}

/// An error without its URL, which may hold secrets, and with the cause at the
/// root of it, such as a refused connection.
pub fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut root: &dyn std::error::Error = &e;
    while let Some(source) = root.source() {
        root = source;
    }
    let (text, cause) = (e.to_string(), root.to_string());
    match text.contains(&cause) {
        true => text,
        false => format!("{text}: {cause}"),
    }
}

/// Whether the connection closed or was reset before a response came, as
/// happens when a server ends an idle connection just as it is used again.
fn connection_lost(e: &reqwest::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};
    if e.is_connect() || e.is_timeout() {
        return false;
    }
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        let closed = s
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_incomplete_message);
        let reset = s
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| matches!(e.kind(), BrokenPipe | ConnectionAborted | ConnectionReset));
        if closed || reset {
            return true;
        }
        source = s.source();
    }
    false
}

/// Sends a request and reads its response, noting it in `exchange` and what
/// it took in `sr`. Like
/// browsers and Go's client (k6), it sends a request that changes nothing once
/// more when the connection is lost.
async fn receive(
    req: reqwest::RequestBuilder,
    exchange: Option<&mut Exchange>,
    sr: &mut StepReport,
) -> Result<(u16, MessageData), String> {
    let (client, req) = req.build_split();
    let req = req.map_err(|e| format!("request failed: {}", describe(e)))?;
    let again = match req.method().as_str() {
        "GET" | "HEAD" | "OPTIONS" | "TRACE" => req.try_clone(),
        _ => None,
    };
    let resent = &mut sr.resent;
    let (result, mut timings) = timed(async {
        let mut result = client.execute(req).await;
        if let (Err(e), Some(again)) = (&result, again)
            && connection_lost(e)
        {
            *resent = true;
            result = client.execute(again).await;
        }
        result
    })
    .await;
    sr.timings = Some(timings);
    let resp = result.map_err(|e| format!("request failed: {}", describe(e)))?;
    let status = resp.status().as_u16();
    let mut response = MessageData::default();
    let mut headers = Vec::new();
    for (k, v) in resp.headers() {
        let value = String::from_utf8_lossy(v.as_bytes());
        if exchange.is_some() {
            headers.push((k.to_string(), value.to_string()));
        }
        response.headers.insert(k.to_string(), value.into());
    }
    let failed = |e: reqwest::Error| format!("reading response: {}", describe(e));
    let http_version = format!("{:?}", resp.version());
    let final_url = resp.url().clone();
    let binary = response.header("content-type").is_some_and(har::is_binary);
    let reading = Instant::now();
    let mut read = || {
        timings.receive = Some(reading.elapsed());
        sr.timings = Some(timings);
    };
    let (text, bytes) = if exchange.is_some() && binary {
        let bytes = resp.bytes().await;
        read();
        let bytes = bytes.map_err(failed)?.to_vec();
        (String::from_utf8_lossy(&bytes).into_owned(), bytes)
    } else {
        let text = resp.text().await;
        read();
        let text = text.map_err(failed)?;
        let bytes = exchange.as_ref().map(|_| text.clone().into_bytes());
        (text, bytes.unwrap_or_default())
    };
    response.received = ReceivedBody::new(text);
    if let Some(e) = exchange {
        if final_url != e.url {
            let mut to = final_url;
            to.set_query(None);
            let comment = e.comment.get_or_insert_default();
            *comment += &format!(" (response after redirects, from {to})");
        }
        e.response = Some(ResponseData {
            status,
            http_version,
            headers,
            body: bytes,
        });
    }
    Ok((status, response))
}

/// Without successCriteria a step passes when the status code is one the
/// operation declares (exact, range such as `2XX`, or `default`), as Redocly
/// Respect checks it, or on any 2xx when there is nothing to check against.
fn default_status_check(op: Option<&crate::openapi::Operation>, status: u16) -> CriterionResult {
    let declared: Vec<&String> = op
        .and_then(|o| o.object.get("responses"))
        .and_then(Value::as_object)
        .map(|r| r.keys().collect())
        .unwrap_or_default();
    let code = status.to_string();
    let range = format!("{}XX", status / 100);
    let (condition, passed) = if declared.is_empty() {
        (
            "$statusCode is 2xx".to_string(),
            (200..300).contains(&status),
        )
    } else {
        let passed = declared
            .iter()
            .any(|k| **k == code || k.eq_ignore_ascii_case(&range) || *k == "default");
        let list: Vec<&str> = declared.iter().map(|k| k.as_str()).collect();
        (
            format!(
                "$statusCode is one of the declared responses ({})",
                list.join(", ")
            ),
            passed,
        )
    };
    let mut result = CriterionResult::new(condition, passed, None);
    if !passed {
        result.actual.insert("$statusCode".into(), status.into());
    }
    result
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
        OutputValue::Selector(s) if s.selector_type.name() == "xpath" => {
            let ctx = rt
                .resolve(&Value::String(s.context.clone()))
                .map_err(|e| e.to_string())?;
            let mut found = crate::html::select(&to_text(&ctx), &s.selector)?;
            match found.len() {
                0 => Err(format!("`{}` matched nothing", s.selector)),
                1 => Ok(Value::String(found.remove(0))),
                _ => Ok(found.into()),
            }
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

/// The URL as reports show it: query values that are x-security
/// credentials are replaced by `***`.
fn masked(url: &Url, secrets: &[String]) -> String {
    if secrets.is_empty() || url.query().is_none() {
        return url.to_string();
    }
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let v = if secrets.iter().any(|s| *s == v) {
                "***".into()
            } else {
                v.into_owned()
            };
            (k.into_owned(), v)
        })
        .collect();
    let mut shown = url.clone();
    shown.query_pairs_mut().clear().extend_pairs(pairs);
    shown.to_string()
}

fn is_form_content_type(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
}

/// Form-encodes an object payload (`application/x-www-form-urlencoded`).
/// Array values repeat their key; nested objects are sent as JSON text.
fn form_encode(payload: &Value) -> Result<String, String> {
    let Some(map) = payload.as_object() else {
        return Err("form body payload must be an object".into());
    };
    let mut pairs = Vec::new();
    for (key, value) in map {
        push_form(&mut pairs, key, value);
    }
    Ok(pairs.join("&"))
}

fn push_form(pairs: &mut Vec<String>, key: &str, value: &Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                push_form(pairs, key, item);
            }
        }
        scalar => {
            let text = match scalar {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Object(_) => scalar.to_string(),
                Value::Array(_) => unreachable!(),
            };
            pairs.push(format!(
                "{}={}",
                encode_form_component(key),
                encode_form_component(&text)
            ));
        }
    }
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
            no_proxy: true,
            timeout: None,
            schema_check: SchemaCheck::On,
            exchanges: None,
            traceparent: false,
            keep_failed: false,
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
            (
                "      - stepId: a\n        operationId: t\n        parameters: [{name: x, in: query, value: '', x-from-cookie: c}]\n",
                "must be a cookie name on an `in: header` parameter",
            ),
            (
                "      - stepId: a\n        operationId: t\n        parameters: [{name: x, in: header, value: '', x-from-cookie: c}]\n",
                "needs `x-cookie-jar: true`",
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
    async fn reports_broken_flows() {
        let base = Some("http://127.0.0.1:9".to_string());
        let cases = [
            (
                "      - {stepId: a, operationId: t, onFailure: [{name: g, type: goto}]}\n",
                "needs stepId or workflowId",
            ),
            (
                "      - {stepId: a, operationId: t, onFailure: [{name: g, type: goto, stepId: zz}]}\n",
                "no step `zz`",
            ),
            (
                "      - {stepId: a, operationId: t, onFailure: [{reference: $components.failureActions.x}]}\n",
                "unknown component",
            ),
            (
                "      - {stepId: a, operationId: t, onFailure: [{name: g, type: goto, stepId: a}]}\n",
                "stopped after 1000",
            ),
            ("      - {stepId: a, workflowId: w}\n", ""),
        ];
        for (steps, want) in cases {
            let r = run_yaml(steps, base.clone()).await;
            assert!(!r.passed);
            let mut deepest = &r;
            while let Some(w) = deepest.steps.last().and_then(|s| s.workflow.as_deref()) {
                deepest = w;
            }
            let err = deepest.error.clone().unwrap_or_default();
            let want = if want.is_empty() { "nest deeper" } else { want };
            assert!(err.contains(want), "{want}: {err}");
        }
        let steps = "      - {stepId: a, operationId: t, onFailure: [{name: r, type: retry, retryAfter: 0.01, workflowId: zz}, {name: e, type: end}]}\n";
        let r = run_yaml(steps, base).await;
        assert_eq!(r.steps.len(), 2);
        assert!(!r.passed);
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
                .contains("`//a` is not supported")
        );
    }

    #[tokio::test]
    async fn masks_credentials_in_reported_urls() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(query_param("api_key", "top-secret"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let steps = "      - stepId: a\n        operationId: t\n        parameters: [{name: page, in: query, value: '2'}]\n        x-security:\n          - scheme: {type: apiKey, in: query, name: api_key}\n            values: {apiKey: top-secret}\n";
        let r = run_yaml(steps, Some(server.uri())).await;
        let url = r.steps[0].url.clone().unwrap();
        assert!(r.passed, "{r:?}");
        assert!(url.ends_with("/t?page=2&api_key=***"), "{url}");
        assert!(!serde_json::to_string(&r).unwrap().contains("top-secret"));
    }

    #[tokio::test]
    async fn keeps_no_cookies_without_the_extension() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).insert_header("set-cookie", "sid=1; Path=/"))
            .mount(&server)
            .await;
        let steps = "      - {stepId: a, operationId: t}\n      - {stepId: b, operationId: t}\n";
        assert!(run_yaml(steps, Some(server.uri())).await.passed);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        for name in ["cookie", "origin", "sec-fetch-site"] {
            assert!(requests.iter().all(|r| !r.headers.contains_key(name)));
        }
    }

    #[test]
    fn encodes_path_segments() {
        assert_eq!(encode_path_segment("a b/ç~"), "a%20b%2F%C3%A7~");
    }

    #[test]
    fn form_encodes_object_payloads() {
        let payload =
            json!({"name": "a b&c", "n": 2, "flag": true, "tags": ["x", "y"], "none": null});
        assert_eq!(
            form_encode(&payload).unwrap(),
            "name=a+b%26c&n=2&flag=true&tags=x&tags=y&none="
        );
        assert!(form_encode(&json!([1])).is_err());
    }

    #[tokio::test]
    async fn sends_form_encoded_bodies() {
        use wiremock::matchers::{body_string, header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string("name=Rex+II&tags=a&tags=b"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let steps = "      - stepId: a\n        operationId: t\n        requestBody: {contentType: application/x-www-form-urlencoded, payload: {name: Rex II, tags: [a, b]}}\n";
        let r = run_yaml(steps, Some(server.uri())).await;
        assert!(r.passed, "{r:?}");
    }

    #[tokio::test]
    async fn sends_multipart_forms() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        // A content type given as a header would lack the boundary.
        let steps = "      - stepId: a\n        operationId: t\n        parameters: [{name: content-type, in: header, value: multipart/form-data}]\n        requestBody: {contentType: multipart/form-data, payload: {name: Rex II, tags: [a, b]}}\n";
        let r = run_yaml(steps, Some(server.uri())).await;
        assert!(r.passed, "{r:?}");
        let sent = &server.received_requests().await.unwrap()[0];
        let types: Vec<_> = sent.headers.get_all("content-type").iter().collect();
        assert_eq!(types.len(), 1, "{types:?}");
        let parts = multipart::parse(&sent.body, types[0].to_str().unwrap()).unwrap();
        let names: Vec<&str> = parts.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["name", "tags", "tags"]);
        assert_eq!(&sent.body[parts[0].value.clone()], b"Rex II");
    }
}
