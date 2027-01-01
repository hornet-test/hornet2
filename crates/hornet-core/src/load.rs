//! Runs one workflow over and over from many virtual users (VUs).
//!
//! Every iteration runs like [`run_workflow`](crate::run_workflow), so load tests resolve,
//! send and check requests exactly as `hornet run` does.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

use crate::model::ArazzoDocument;
use crate::openapi::Sources;
use crate::profile::Profile;
use crate::run::{RunOptions, SessionPool, StepReport, WorkflowReport, run_pooled};
use crate::threshold::{Threshold, ThresholdResult};

#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// Virtual users; each runs one iteration at a time on its own
    /// connections.
    pub vus: usize,
    /// When iterations start. A profile that sets a number of VUs has them
    /// start their next iteration as soon as the previous one ends.
    pub profile: Profile,
    /// Limits the run has to meet. Unless one of them limits the errors of the
    /// whole run, no iteration may fail.
    pub thresholds: Vec<Threshold>,
    pub base_url: Option<String>,
    /// Ignore proxy settings.
    pub no_proxy: bool,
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
    #[serde(flatten)]
    pub latency: Latency,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadReport {
    pub workflow_id: String,
    /// Whether every threshold was met.
    pub passed: bool,
    pub thresholds: Vec<ThresholdResult>,
    pub seconds: f64,
    pub iterations: u64,
    pub failed_iterations: u64,
    /// Iterations a rate asked for that no VU was free to start.
    pub dropped_iterations: u64,
    /// Steps that sent a request.
    pub requests: u64,
    pub requests_per_second: f64,
    pub latency: Latency,
    /// Results of the steps that sent requests, by `workflowId/stepId`.
    pub steps: IndexMap<String, StepStats>,
    /// Failure messages and how often each occurred.
    pub errors: BTreeMap<String, u64>,
}

/// Distinct failure messages to keep; messages can hold generated values.
const MAX_ERRORS: usize = 20;
/// Collectors shared between VUs: enough to avoid contention without paying
/// for histograms per VU.
const SHARDS: usize = 16;

struct Stats {
    iterations: u64,
    failed: u64,
    all: Histogram<u64>,
    steps: IndexMap<String, (Histogram<u64>, u64)>,
    errors: BTreeMap<String, u64>,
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
            iterations: 0,
            failed: 0,
            all: histogram(),
            steps: IndexMap::new(),
            errors: BTreeMap::new(),
        }
    }

    fn add(&mut self, report: &WorkflowReport) {
        self.iterations += 1;
        if !report.passed {
            self.failed += 1;
        }
        self.workflow(report);
    }

    fn workflow(&mut self, report: &WorkflowReport) {
        for s in &report.steps {
            self.step(&report.workflow_id, s);
        }
        if let Some(e) = &report.error {
            self.error(e.clone());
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
            self.all.saturating_record(us);
            let new = || (histogram(), 0);
            let (h, failed) = self.steps.entry(id.clone()).or_insert_with(new);
            h.saturating_record(us);
            *failed += u64::from(!s.passed);
        }
        if let Some(e) = &s.error {
            self.error(format!("{id}: {e}"));
        }
        for c in s.criteria.iter().filter(|c| !c.passed) {
            self.error(format!("{id}: criterion failed: {}", c.condition));
        }
    }

    fn error(&mut self, message: String) {
        self.count_error(message, 1);
    }

    fn count_error(&mut self, message: String, n: u64) {
        let full = self.errors.len() >= MAX_ERRORS && !self.errors.contains_key(&message);
        let key = if full { "other".into() } else { message };
        *self.errors.entry(key).or_insert(0) += n;
    }

    fn merge(&mut self, other: Stats) {
        self.iterations += other.iterations;
        self.failed += other.failed;
        self.all += other.all;
        for (id, (h, failed)) in other.steps {
            let step = self.steps.entry(id).or_insert_with(|| (histogram(), 0));
            step.0 += h;
            step.1 += failed;
        }
        for (message, n) in other.errors {
            self.count_error(message, n);
        }
    }
}

fn latency(h: &Histogram<u64>) -> Latency {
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
    /// Waits until VU number `vu` should start an iteration; false when it has
    /// none left.
    async fn wait(&self, vu: usize) -> bool {
        let by_rate = self.profile.max_vus().is_none();
        loop {
            let now = self.started.elapsed().as_secs_f64();
            let at = if by_rate {
                self.profile
                    .start_of(self.next.fetch_add(1, Ordering::Relaxed))
            } else {
                self.profile.vu_active(vu, now)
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

/// Runs a workflow under load. Iterations that are under way when the
/// duration ends are finished and counted.
pub async fn run_load(
    doc: ArazzoDocument,
    sources: Sources,
    workflow_id: &str,
    inputs: Value,
    opts: &LoadOptions,
) -> Result<LoadReport, String> {
    if opts.vus == 0 {
        return Err("at least one VU is needed".into());
    }
    let mut thresholds = opts.thresholds.clone();
    for t in &mut thresholds {
        t.bind(&doc, &[workflow_id])?;
    }
    let doc = Arc::new(doc);
    let sources = Arc::new(sources);
    let shards: Arc<Vec<Mutex<Stats>>> =
        Arc::new((0..SHARDS).map(|_| Mutex::new(Stats::new())).collect());
    let mut clients = Vec::new();
    for _ in 0..opts.vus {
        let mut builder = reqwest::Client::builder();
        if opts.no_proxy {
            builder = builder.no_proxy();
        }
        clients.push(RunOptions {
            base_url: opts.base_url.clone(),
            client: builder.build().map_err(|e| e.to_string())?,
            no_proxy: opts.no_proxy,
            exchanges: None,
        });
    }

    let started = Instant::now();
    let schedule = Arc::new(Schedule {
        started,
        profile: opts.profile.clone(),
        next: AtomicU64::new(0),
    });
    let mut vus = tokio::task::JoinSet::new();
    for (vu, run_opts) in clients.into_iter().enumerate() {
        let (doc, sources, shards) = (doc.clone(), sources.clone(), shards.clone());
        let (schedule, inputs) = (schedule.clone(), inputs.clone());
        let id = workflow_id.to_string();
        vus.spawn(async move {
            let sessions = SessionPool::default();
            while schedule.wait(vu).await {
                let inputs = inputs.clone();
                let report = run_pooled(&doc, &sources, &id, inputs, &run_opts, &sessions).await;
                shards[vu % SHARDS]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .add(&report);
            }
        });
    }
    while let Some(joined) = vus.join_next().await {
        joined.map_err(|e| format!("a virtual user stopped: {e}"))?;
    }
    let seconds = started.elapsed().as_secs_f64();

    let mut total = Stats::new();
    for shard in shards.iter() {
        let mut stats = shard.lock().unwrap_or_else(PoisonError::into_inner);
        total.merge(std::mem::replace(&mut *stats, Stats::new()));
    }
    let planned = opts.profile.planned().unwrap_or(0);
    let mut report = LoadReport {
        workflow_id: workflow_id.to_string(),
        passed: false,
        thresholds: Vec::new(),
        seconds,
        iterations: total.iterations,
        failed_iterations: total.failed,
        dropped_iterations: planned.saturating_sub(total.iterations),
        requests: total.all.len(),
        requests_per_second: total.all.len() as f64 / seconds,
        latency: latency(&total.all),
        steps: total
            .steps
            .iter()
            .map(|(id, (h, failed))| {
                let stats = StepStats {
                    failed: *failed,
                    latency: latency(h),
                };
                (id.clone(), stats)
            })
            .collect(),
        errors: total.errors,
    };
    report.thresholds = thresholds.iter().map(|t| t.check(&report)).collect();
    let errors_allowed = thresholds.iter().any(Threshold::limits_errors);
    report.passed = report.iterations > 0
        && (errors_allowed || report.failed_iterations == 0)
        && report.thresholds.iter().all(|t| t.passed);
    Ok(report)
}
