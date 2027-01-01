//! Runs workflows over and over from many virtual users (VUs).
//!
//! Every iteration runs like [`run_workflow`](crate::run_workflow), so load tests resolve,
//! send and check requests as `hornet run` does, except that responses are
//! compared with their OpenAPI schema only on request, because that costs time.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use hdrhistogram::Histogram;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

use crate::har::Exchange;
use crate::model::ArazzoDocument;
use crate::openapi::Sources;
use crate::profile::Profile;
use crate::run::{RunOptions, SessionPool, StepReport, WorkflowReport, run_pooled};
use crate::schema::SchemaCheck;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::think::{Pauses, Think};
use crate::threshold::{Threshold, ThresholdResult, find_step};
use crate::timeline::{Interval, Timeline, default_interval};
use crate::timing::{PhaseTimes, Phases, client_builder};
use crate::trace::{SpanContext, in_share};

/// A workflow to put load on with.
#[derive(Debug, Clone)]
pub struct LoadWorkflow {
    pub id: String,
    /// How often it runs relative to the other workflows.
    pub weight: f64,
    /// Its inputs as JSON objects: one for all iterations, or one for each row
    /// of input data. All workflows of a run need the same number.
    pub inputs: Vec<Value>,
}

/// Which iteration gets which row of input data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Assign {
    /// Each iteration takes the next row, starting over after the last.
    #[default]
    Iteration,
    /// Each VU keeps one row.
    Vu,
    /// Each row is used once; the run ends when none is left.
    Once,
}

/// Which iterations to trace.
#[derive(Debug, Clone)]
pub struct LoadTracing {
    /// The share of iterations, from 0 to 1, whose requests have a
    /// `traceparent`, each iteration with a trace of its own. The requests of
    /// the others have none, so that services decide as usual what to record.
    pub share: f64,
    /// Gets the traced iterations as they finish. Those it has no room for are
    /// left out, so that a slow reader does not slow down the load.
    pub finished: Option<mpsc::Sender<WorkflowReport>>,
}

#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// Virtual users; each runs one iteration at a time on its own
    /// connections.
    pub vus: usize,
    /// When iterations start. A profile that sets a number of VUs has them
    /// start their next iteration as soon as the previous one ends.
    pub profile: Profile,
    /// How long to wait for a response, unless the step sets a `timeout`.
    pub timeout: Duration,
    /// How long iterations may go on after the profile ends. Those that do not
    /// finish in time are ended and count as failed.
    pub grace: Duration,
    /// Limits the run has to meet. Unless one of them limits the errors of the
    /// whole run, no iteration may fail. Unless one limits dropped iterations,
    /// a rate may drop less than 1% of them.
    pub thresholds: Vec<Threshold>,
    /// How rows of input data are given out.
    pub assign: Assign,
    /// Inputs that differ in every iteration and every run: a name and a text
    /// in which `{}` stands for the part that differs.
    pub unique: Vec<(String, String)>,
    /// Steps, as `stepId` or `workflowId/stepId`, that each VU runs only the
    /// first time, such as a login. Later iterations use their outputs and the
    /// cookies so far. After a failed iteration the VU starts afresh.
    pub once: Vec<String>,
    /// How long to wait after steps, like users who read and type. With a
    /// number of VUs this includes the last step of an iteration. Iterations
    /// that wait when the profile ends are left there and count as interrupted.
    pub think: Vec<Think>,
    /// Length of the intervals in [`LoadReport::timeline`]; by default a round
    /// time that makes 20 or fewer.
    pub interval: Option<Duration>,
    /// Called with each interval as it ends.
    pub on_interval: Option<fn(&Interval)>,
    pub base_url: Option<String>,
    /// Ignore proxy settings.
    pub no_proxy: bool,
    /// Like [`RunOptions::schema_check`].
    pub schema_check: SchemaCheck,
    /// Traces some iterations. Without it requests have no `traceparent`.
    pub trace: Option<LoadTracing>,
}

/// Latency percentiles in milliseconds.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Latency {
    pub count: u64,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

/// One step's results over all iterations.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepStats {
    /// Step runs that failed, including those a retry made up for.
    pub failed: u64,
    /// Responses by status code.
    pub status_codes: BTreeMap<u16, u64>,
    #[serde(flatten)]
    pub latency: Latency,
    /// Latency of the step runs that passed: failures are often much faster
    /// or slower. Absent when none passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passed_latency: Option<Latency>,
    /// Where the time of the requests went.
    pub phases: Phases,
    /// The slowest of the requests that were traced, slowest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub slowest_traces: Vec<TracedRequest>,
}

/// A request with a trace, and how long its step took.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TracedRequest {
    #[serde(flatten)]
    pub span: SpanContext,
    pub ms: f64,
}

/// How often a workflow ran as an iteration, not counting nested runs.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStats {
    /// Finished iterations.
    pub iterations: u64,
    pub failed: u64,
    /// Iterations that the end of the run left unfinished.
    pub interrupted: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadReport {
    pub workflows: IndexMap<String, WorkflowStats>,
    /// Whether the run went on to its end and met every threshold.
    pub passed: bool,
    /// Whether the run was stopped before its end.
    pub stopped: bool,
    /// Whether the run ended early because every row of input data was used.
    pub data_used_up: bool,
    pub thresholds: Vec<ThresholdResult>,
    pub seconds: f64,
    pub iterations: u64,
    pub failed_iterations: u64,
    /// Iterations a rate asked for that no VU was free to start.
    pub dropped_iterations: u64,
    /// Iterations under way when the run was stopped, or waiting between steps
    /// when it ended. They count neither as finished nor as failed.
    pub interrupted_iterations: u64,
    /// Steps that sent a request.
    pub requests: u64,
    /// Requests sent once more because their connection closed.
    pub resent_requests: u64,
    pub requests_per_second: f64,
    pub latency: Latency,
    /// Like [`StepStats::passed_latency`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passed_latency: Option<Latency>,
    /// Where the time of the requests went.
    pub phases: Phases,
    /// Results of the steps that sent requests, by `workflowId/stepId`.
    pub steps: IndexMap<String, StepStats>,
    /// Failure messages and how often each occurred.
    pub errors: BTreeMap<String, u64>,
    /// For those messages, some of the requests that were traced.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub error_traces: BTreeMap<String, Vec<SpanContext>>,
    /// For those messages about a criterion, the values one of the failures
    /// had, without credentials.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub error_examples: BTreeMap<String, String>,
    /// For those messages, some of the requests and responses. They hold
    /// credentials: show them through a [`Masker`](crate::har::Masker).
    #[serde(skip)]
    pub error_samples: BTreeMap<String, Vec<Arc<Exchange>>>,
    /// Traced iterations [`LoadTracing::finished`] had no room for.
    #[serde(skip)]
    pub traces_left_out: u64,
    /// The results over time. The last interval goes on until the last
    /// iteration ends.
    pub timeline: Vec<Interval>,
}

/// Distinct failure messages to keep; messages can hold generated values.
const MAX_ERRORS: usize = 20;
/// Traced requests to keep for each step and for each failure message.
const MAX_TRACES: usize = 3;
/// Requests and responses to keep for each failure message.
const MAX_SAMPLES: usize = 3;
/// Collectors shared between VUs: enough to avoid contention without paying
/// for histograms per VU.
const SHARDS: usize = 16;

struct StepTimes {
    passed: Histogram<u64>,
    failed: Histogram<u64>,
    phases: PhaseTimes,
    status_codes: BTreeMap<u16, u64>,
    slowest_traces: Vec<TracedRequest>,
}

impl StepTimes {
    fn new() -> Self {
        StepTimes {
            passed: histogram(),
            failed: histogram(),
            phases: PhaseTimes::default(),
            status_codes: BTreeMap::new(),
            slowest_traces: Vec::new(),
        }
    }

    fn traced(&mut self, request: TracedRequest) {
        let slower = |t: &TracedRequest| t.ms >= request.ms;
        let at = self.slowest_traces.partition_point(slower);
        if at < MAX_TRACES {
            self.slowest_traces.insert(at, request);
            self.slowest_traces.truncate(MAX_TRACES);
        }
    }
}

struct Stats {
    workflows: IndexMap<String, WorkflowStats>,
    steps: IndexMap<String, StepTimes>,
    resent: u64,
    errors: BTreeMap<String, u64>,
    error_traces: BTreeMap<String, Vec<SpanContext>>,
    error_examples: BTreeMap<String, String>,
    error_samples: BTreeMap<String, Vec<Arc<Exchange>>>,
}

/// Microseconds with 3 significant digits, growing as needed.
fn histogram() -> Histogram<u64> {
    let mut h = Histogram::new_with_bounds(1, 1_000_000, 3).expect("valid histogram bounds");
    h.auto(true);
    h
}

impl Stats {
    fn new() -> Self {
        Stats {
            workflows: IndexMap::new(),
            steps: IndexMap::new(),
            resent: 0,
            errors: BTreeMap::new(),
            error_traces: BTreeMap::new(),
            error_examples: BTreeMap::new(),
            error_samples: BTreeMap::new(),
        }
    }

    fn add(&mut self, report: &WorkflowReport, left: bool) {
        let id = report.workflow_id.clone();
        let w = self.workflows.entry(id).or_default();
        if left {
            w.interrupted += 1;
        } else {
            w.iterations += 1;
            w.failed += u64::from(!report.passed);
        }
        self.workflow(report);
    }

    fn workflow(&mut self, report: &WorkflowReport) {
        for s in &report.steps {
            self.step(&report.workflow_id, s);
        }
        if let Some(e) = &report.error {
            self.count_error(e.clone(), 1, &[], &[]);
        }
        if let Some(t) = &report.transferred_to {
            self.workflow(t);
        }
    }

    fn step(&mut self, workflow_id: &str, s: &StepReport) {
        let id = format!("{workflow_id}/{}", s.step_id);
        if let Some(w) = &s.workflow {
            self.workflow(w);
        }
        if s.method.is_some() {
            let us = (s.elapsed.as_micros() as u64).max(1);
            let step = self.steps.entry(id.clone()).or_insert_with(StepTimes::new);
            let times = match s.passed {
                true => &mut step.passed,
                false => &mut step.failed,
            };
            // Unlike `saturating_record`, this makes room for longer times.
            times.record(us).expect("a histogram that grows");
            if let Some(t) = &s.timings {
                step.phases.record(t);
            }
            if let Some(code) = s.status_code {
                *step.status_codes.entry(code).or_insert(0) += 1;
            }
            if let Some(span) = s.span {
                let ms = us as f64 / 1000.0;
                step.traced(TracedRequest { span, ms });
            }
            self.resent += u64::from(s.resent);
        }
        if let Some(e) = &s.error {
            let message = format!("{id}: {e}");
            self.count_error(message, 1, s.span.as_slice(), s.failed_exchange.as_slice());
        }
        for (i, c) in s.criteria.iter().enumerate().filter(|(_, c)| !c.passed) {
            let why = c.error.iter().map(|e| format!(" ({e})"));
            let why: String = why.collect();
            let status = s.status_code.map(|code| format!(" (status {code})"));
            let status = status.unwrap_or_default();
            let what = &c.condition;
            let message = format!("{id}: criterion failed: {what}{status}{why}");
            let samples = s.failed_exchange.as_slice();
            let message = self.count_error(message, 1, s.span.as_slice(), samples);
            // The message says the status already.
            let told = c.actual.keys().all(|k| k == "$statusCode");
            if !told && !self.error_examples.contains_key(&message) {
                let mut s = s.clone();
                s.hide_credentials();
                let example = s.criteria[i].actual_text().unwrap_or_default();
                self.error_examples.insert(message, example);
            }
        }
    }

    /// Returns the message it was counted under.
    fn count_error(
        &mut self,
        message: String,
        n: u64,
        traces: &[SpanContext],
        samples: &[Arc<Exchange>],
    ) -> String {
        let full = self.errors.len() >= MAX_ERRORS && !self.errors.contains_key(&message);
        let key = if full { "other".into() } else { message };
        if !traces.is_empty() {
            let kept = self.error_traces.entry(key.clone()).or_default();
            kept.extend(traces.iter().take(MAX_TRACES - kept.len()));
        }
        if !samples.is_empty() {
            let kept = self.error_samples.entry(key.clone()).or_default();
            kept.extend(samples.iter().take(MAX_SAMPLES - kept.len()).cloned());
        }
        *self.errors.entry(key.clone()).or_insert(0) += n;
        key
    }

    fn merge(&mut self, other: Stats) {
        for (id, stats) in other.workflows {
            let w = self.workflows.entry(id).or_default();
            w.iterations += stats.iterations;
            w.failed += stats.failed;
            w.interrupted += stats.interrupted;
        }
        self.resent += other.resent;
        for (id, times) in other.steps {
            let step = self.steps.entry(id).or_insert_with(StepTimes::new);
            step.passed += times.passed;
            step.failed += times.failed;
            step.phases.add(&times.phases);
            for (code, n) in times.status_codes {
                *step.status_codes.entry(code).or_insert(0) += n;
            }
            for request in times.slowest_traces {
                step.traced(request);
            }
        }
        for (message, n) in other.errors {
            let traces = other.error_traces.get(&message);
            let traces = traces.map_or(&[][..], Vec::as_slice);
            let samples = other.error_samples.get(&message);
            let samples = samples.map_or(&[][..], Vec::as_slice);
            let key = self.count_error(message.clone(), n, traces, samples);
            if let Some(example) = other.error_examples.get(&message) {
                let example = example.clone();
                self.error_examples.entry(key).or_insert(example);
            }
        }
    }
}

pub(crate) fn latency(h: &Histogram<u64>) -> Latency {
    let ms = |us: u64| us as f64 / 1000.0;
    Latency {
        count: h.len(),
        mean: h.mean() / 1000.0,
        p50: ms(h.value_at_quantile(0.50)),
        p95: ms(h.value_at_quantile(0.95)),
        p99: ms(h.value_at_quantile(0.99)),
        max: ms(h.max()),
    }
}

/// Latency of all runs and, if there are any, of those that passed.
fn latencies(passed: &Histogram<u64>, failed: &Histogram<u64>) -> (Latency, Option<Latency>) {
    let mut all = passed.clone();
    all += failed;
    (latency(&all), (!passed.is_empty()).then(|| latency(passed)))
}

/// An iteration of a rate that cannot start this long after it was due is
/// dropped, so that an overloaded run does not catch up later.
const MAX_DELAY: f64 = 0.1;

/// When iterations start.
struct Schedule {
    started: Instant,
    profile: Profile,
    next: AtomicU64,
}

impl Schedule {
    /// Waits until VU number `vu` should start an iteration, with a number of
    /// VUs at least for `pause`; false when it has none left.
    async fn wait(&self, vu: usize, pause: Duration) -> bool {
        let by_rate = self.profile.max_vus().is_none();
        loop {
            let now = self.started.elapsed().as_secs_f64();
            let at = if by_rate {
                self.profile
                    .start_of(self.next.fetch_add(1, Ordering::Relaxed))
            } else {
                self.profile.vu_active(vu, now + pause.as_secs_f64())
            };
            let Some(at) = at else {
                return false;
            };
            if at > now {
                let at = self.started + Duration::from_secs_f64(at);
                tokio::time::sleep_until(at.into()).await;
                return true;
            }
            if !by_rate || now - at <= MAX_DELAY {
                return true;
            }
        }
    }
}

/// Gives iterations their inputs.
struct Inputs {
    assign: Assign,
    rows: usize,
    unique: Vec<(String, String)>,
    /// Sets the unique values of this run apart from those of other runs.
    run: u128,
    next: AtomicU64,
    /// Seconds into the run when there was no row left to use once.
    used_up: OnceLock<f64>,
}

impl Inputs {
    fn new(workflows: &[LoadWorkflow], opts: &LoadOptions) -> Result<Self, String> {
        let rows = workflows.first().map_or(0, |w| w.inputs.len());
        if rows == 0 || workflows.iter().any(|w| w.inputs.len() != rows) {
            return Err("every workflow needs the same number of input rows, at least one".into());
        }
        let run = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        Ok(Inputs {
            assign: opts.assign,
            rows,
            unique: opts.unique.clone(),
            run: run.map_or(0, |d| d.as_nanos()),
            next: AtomicU64::new(0),
            used_up: OnceLock::new(),
        })
    }

    /// The row and number of the next iteration, run by VU number `vu`.
    fn next(&self, vu: usize, started: Instant) -> Option<(usize, u64)> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let row = match self.assign {
            Assign::Iteration => (n % self.rows as u64) as usize,
            Assign::Vu => vu % self.rows,
            Assign::Once if n < self.rows as u64 => n as usize,
            Assign::Once => {
                self.used_up.get_or_init(|| started.elapsed().as_secs_f64());
                return None;
            }
        };
        Some((row, n))
    }

    fn of(&self, workflow: &LoadWorkflow, row: usize, n: u64) -> Value {
        let mut inputs = workflow.inputs[row].clone();
        if let Value::Object(map) = &mut inputs
            && !self.unique.is_empty()
        {
            let id = base36(self.run) + &base36(n.into());
            for (name, text) in &self.unique {
                map.insert(name.clone(), text.replace("{}", &id).into());
            }
        }
        inputs
    }
}

fn base36(mut n: u128) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize] as char);
        n /= 36;
        if n == 0 {
            return digits.iter().rev().collect();
        }
    }
}

/// Picks workflows in proportion to their weights.
struct Picker {
    /// Upper end of each workflow's share of `0.0..1.0`.
    ends: Vec<f64>,
    next: AtomicU64,
}

impl Picker {
    fn new(workflows: &[LoadWorkflow]) -> Result<Self, String> {
        if workflows.is_empty() {
            return Err("no workflow to run".into());
        }
        if let Some(w) = workflows
            .iter()
            .find(|w| !w.weight.is_finite() || w.weight <= 0.0)
        {
            return Err(format!("the weight of `{}` must be above zero", w.id));
        }
        let total: f64 = workflows.iter().map(|w| w.weight).sum();
        let mut sum = 0.0;
        let ends = workflows.iter().map(|w| {
            sum += w.weight / total;
            sum
        });
        Ok(Picker {
            ends: ends.collect(),
            next: AtomicU64::new(0),
        })
    }

    /// Multiples of the golden ratio spread evenly over the shares, so even a
    /// short run is close to the weights, and the order is the same each time.
    fn pick(&self) -> usize {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let at = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) as f64 / 2f64.powi(64);
        let last = self.ends.len() - 1;
        self.ends.iter().position(|end| at < *end).unwrap_or(last)
    }
}

/// The workflow and step an iteration ended with.
fn last_step(report: &WorkflowReport) -> Option<(&str, &str)> {
    match &report.transferred_to {
        Some(target) => last_step(target),
        None => {
            let step = report.steps.last()?;
            Some((&report.workflow_id, &step.step_id))
        }
    }
}

/// How long waiting iterations have to report when a run is stopped.
const LEAVE_TIME: Duration = Duration::from_millis(200);

/// Shorter intervals hold too little to tell anything.
const MIN_INTERVAL: Duration = Duration::from_millis(100);

/// Why a run ended with iterations under way.
enum Cut {
    Stopped,
    GraceOver,
}

/// Runs workflows under load. Iterations that are under way when the
/// duration ends are finished and counted, if that takes no longer than the
/// grace period. When `stop` completes, the run ends at once and reports what
/// it has so far.
pub async fn run_load(
    doc: ArazzoDocument,
    sources: Sources,
    workflows: Vec<LoadWorkflow>,
    opts: &LoadOptions,
    stop: impl Future<Output = ()>,
) -> Result<LoadReport, String> {
    if opts.vus == 0 {
        return Err("at least one VU is needed".into());
    }
    let picker = Arc::new(Picker::new(&workflows)?);
    let inputs = Arc::new(Inputs::new(&workflows, opts)?);
    let ids: Vec<&str> = workflows.iter().map(|w| w.id.as_str()).collect();
    let mut thresholds = opts.thresholds.clone();
    if opts.profile.max_vus().is_none() && !thresholds.iter().any(Threshold::limits_dropped) {
        thresholds.push("dropped<1%".parse()?);
    }
    for t in &mut thresholds {
        t.bind(&doc, &ids)?;
    }
    let once: Vec<String> = opts
        .once
        .iter()
        .map(|step| find_step(&doc, &ids, step))
        .collect::<Result<_, _>>()
        .map_err(|why| format!("step to run once: {why}"))?;
    let run = opts.profile.duration();
    let interval = opts.interval.unwrap_or_else(|| default_interval(run));
    if interval < MIN_INTERVAL {
        return Err(format!("the interval must be at least {MIN_INTERVAL:?}"));
    }
    let mut think = opts.think.clone();
    for t in &mut think {
        if let Some(step) = &t.step {
            let found = find_step(&doc, &ids, step);
            t.step = Some(found.map_err(|why| format!("think time: {why}"))?);
        }
    }
    if !once.is_empty() && inputs.rows > 1 && opts.assign != Assign::Vu {
        return Err("steps can run once only when each VU keeps its row of data".into());
    }
    let workflows = Arc::new(workflows);
    let doc = Arc::new(doc);
    let sources = Arc::new(sources);
    let shards: Arc<Vec<Mutex<Stats>>> =
        Arc::new((0..SHARDS).map(|_| Mutex::new(Stats::new())).collect());
    let mut clients = Vec::new();
    for _ in 0..opts.vus {
        let mut builder = client_builder()?.timeout(opts.timeout);
        if opts.no_proxy {
            builder = builder.no_proxy();
        }
        clients.push(RunOptions {
            base_url: opts.base_url.clone(),
            client: builder.build().map_err(|e| e.to_string())?,
            no_proxy: opts.no_proxy,
            timeout: Some(opts.timeout),
            schema_check: opts.schema_check,
            exchanges: None,
            traceparent: false,
            keep_failed: true,
        });
    }

    let started = Instant::now();
    let end = started.checked_add(opts.profile.duration());
    let pauses = Arc::new(Pauses::new(think, end));
    let schedule = Arc::new(Schedule {
        started,
        profile: opts.profile.clone(),
        next: AtomicU64::new(0),
    });
    // Iterations started of each workflow.
    let begun: Arc<Vec<AtomicU64>> =
        Arc::new(workflows.iter().map(|_| AtomicU64::new(0)).collect());
    let timeline = Arc::new(Timeline::new(SHARDS));
    let left_out = Arc::new(AtomicU64::new(0));
    let mut vus = tokio::task::JoinSet::new();
    for (vu, run_opts) in clients.into_iter().enumerate() {
        let (doc, sources, shards) = (doc.clone(), sources.clone(), shards.clone());
        let (schedule, picker, inputs) = (schedule.clone(), picker.clone(), inputs.clone());
        let (workflows, begun, once) = (workflows.clone(), begun.clone(), once.clone());
        let (pauses, timeline) = (pauses.clone(), timeline.clone());
        let (tracing, left_out) = (opts.trace.clone(), left_out.clone());
        vus.spawn(async move {
            // Workflows that stay logged in must not share their cookies.
            let pools = if once.is_empty() { 1 } else { workflows.len() };
            let sessions: Vec<SessionPool> = (0..pools)
                .map(|_| SessionPool::new(once.clone(), pauses.clone(), (timeline.clone(), vu)))
                .collect();
            let mut pause = Duration::ZERO;
            while schedule.wait(vu, pause).await {
                let Some((row, n)) = inputs.next(vu, started) else {
                    break;
                };
                let picked = picker.pick();
                let w = &workflows[picked];
                begun[picked].fetch_add(1, Ordering::Relaxed);
                timeline.iteration_started();
                let inputs = inputs.of(w, row, n);
                let sessions = &sessions[picked % pools];
                let trace = tracing.as_ref().is_some_and(|t| in_share(t.share));
                let mut report =
                    run_pooled(&doc, &sources, &w.id, inputs, &run_opts, trace, sessions).await;
                let last = last_step(&report);
                pause = last.map_or(Duration::ZERO, |(w, s)| pauses.after(w, s));
                shards[vu % SHARDS]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .add(&report, sessions.left());
                if sessions.left() {
                    break;
                }
                let finished = tracing.as_ref().and_then(|t| t.finished.as_ref());
                if let (true, Some(finished)) = (trace, finished) {
                    report.hide_credentials();
                    if finished.try_send(report).is_err() {
                        left_out.fetch_add(1, Ordering::Relaxed);
                    }
                }
                // Lets the run end even if no step had to wait for anything.
                tokio::task::yield_now().await;
            }
        });
    }
    let mut stop = std::pin::pin!(stop);
    let longest = opts.profile.duration().saturating_add(opts.grace);
    let mut grace_over = std::pin::pin!(tokio::time::sleep(longest));
    let mut intervals: Vec<Interval> = Vec::new();
    let mut end_interval = |to: f64| {
        let from = intervals.last().map_or(0.0, |i| i.to);
        let ended = timeline.cut(from, to, &opts.profile);
        if let Some(f) = opts.on_interval {
            f(&ended);
        }
        intervals.push(ended);
    };
    let first = (started + interval).into();
    let mut ticks = tokio::time::interval_at(first, interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let cut = loop {
        tokio::select! {
            _ = ticks.tick() => {
                let now = started.elapsed();
                // What is left is long enough to be an interval of its own.
                if now + interval / 2 <= run {
                    end_interval(now.as_secs_f64());
                }
            }
            joined = vus.join_next() => match joined {
                Some(joined) => joined.map_err(|e| format!("a virtual user stopped: {e}"))?,
                None => break None,
            },
            () = &mut stop => break Some(Cut::Stopped),
            () = &mut grace_over => break Some(Cut::GraceOver),
        }
    };
    if matches!(cut, Some(Cut::Stopped)) && !pauses.is_empty() {
        // Most iterations are at a wait: lets them report the steps so far.
        pauses.stop();
        let all_left = async { while vus.join_next().await.is_some() {} };
        let _ = tokio::time::timeout(LEAVE_TIME, all_left).await;
    }
    let seconds = started.elapsed().as_secs_f64();
    vus.shutdown().await;
    end_interval(seconds);

    let mut total = Stats::new();
    for shard in shards.iter() {
        let mut stats = shard.lock().unwrap_or_else(PoisonError::into_inner);
        total.merge(std::mem::replace(&mut *stats, Stats::new()));
    }
    let stopped = matches!(cut, Some(Cut::Stopped));
    for (w, begun) in workflows.iter().zip(begun.iter()) {
        let begun = begun.load(Ordering::Relaxed);
        if begun == 0 {
            continue;
        }
        let stats = total.workflows.entry(w.id.clone()).or_default();
        let unfinished = begun - stats.iterations - stats.interrupted;
        if stopped {
            stats.interrupted += unfinished;
        } else if unfinished > 0 {
            stats.iterations += unfinished;
            stats.failed += unfinished;
            let message = format!("{}: not finished {:?} after the end", w.id, opts.grace);
            total.count_error(message, unfinished, &[], &[]);
        }
    }
    let used_up = inputs.used_up.get().copied();
    let due = match used_up.or(stopped.then_some(seconds)) {
        Some(end) => opts.profile.planned_until(end),
        None => opts.profile.planned(),
    };
    let iterations = total.workflows.values().map(|w| w.iterations).sum();
    let interrupted_iterations = total.workflows.values().map(|w| w.interrupted).sum();
    let (mut passed, mut failed) = (histogram(), histogram());
    let mut phases = PhaseTimes::default();
    for step in total.steps.values() {
        phases.add(&step.phases);
        passed += &step.passed;
        failed += &step.failed;
    }
    let requests = passed.len() + failed.len();
    let (all_latency, passed_latency) = latencies(&passed, &failed);
    let mut report = LoadReport {
        passed: false,
        stopped,
        data_used_up: used_up.is_some(),
        thresholds: Vec::new(),
        seconds,
        iterations,
        failed_iterations: total.workflows.values().map(|w| w.failed).sum(),
        dropped_iterations: due
            .unwrap_or(0)
            .saturating_sub(iterations)
            .saturating_sub(interrupted_iterations),
        interrupted_iterations,
        requests,
        resent_requests: total.resent,
        requests_per_second: requests as f64 / seconds,
        latency: all_latency,
        passed_latency,
        phases: phases.stats(),
        steps: total
            .steps
            .into_iter()
            .map(|(id, times)| {
                let (latency, passed_latency) = latencies(&times.passed, &times.failed);
                let stats = StepStats {
                    failed: times.failed.len(),
                    status_codes: times.status_codes,
                    latency,
                    passed_latency,
                    phases: times.phases.stats(),
                    slowest_traces: times.slowest_traces,
                };
                (id, stats)
            })
            .collect(),
        errors: total.errors,
        error_traces: total.error_traces,
        error_examples: total.error_examples,
        error_samples: total.error_samples,
        traces_left_out: left_out.load(Ordering::Relaxed),
        timeline: intervals,
        workflows: total.workflows,
    };
    report.thresholds = thresholds.iter().map(|t| t.check(&report)).collect();
    let errors_allowed = thresholds.iter().any(Threshold::limits_errors);
    report.passed = !stopped
        && report.iterations > 0
        && (errors_allowed || report.failed_iterations == 0)
        && report.thresholds.iter().all(|t| t.passed);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_workflows_by_weight() {
        let workflow = |id: &str, weight| LoadWorkflow {
            id: id.into(),
            weight,
            inputs: vec![Value::Null],
        };
        let all = [workflow("a", 90.0), workflow("b", 9.0), workflow("c", 1.0)];
        let picker = Picker::new(&all).unwrap();
        let mut counts = [0; 3];
        for _ in 0..1000 {
            counts[picker.pick()] += 1;
        }
        for (count, expected) in counts.iter().zip([900i32, 90, 10]) {
            assert!((count - expected).abs() <= 3, "{counts:?}");
        }
        assert!(Picker::new(&[]).is_err() && Picker::new(&[workflow("a", 0.0)]).is_err());
    }
}
