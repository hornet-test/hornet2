//! Runs one workflow over and over from many virtual users (VUs).
//!
//! Every iteration runs like [`run_workflow`](crate::run_workflow), so load tests resolve,
//! send and check requests exactly as `hornet run` does. This is a prototype
//! for the M3 `hornet load` milestone: no stages and no thresholds yet.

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
use crate::run::{RunOptions, SessionPool, StepReport, WorkflowReport, run_pooled};

#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// Virtual users; each runs one iteration at a time on its own
    /// connections.
    pub vus: usize,
    pub duration: Duration,
    /// Iterations to start per second. Without it every VU starts its next
    /// iteration as soon as the previous one ends.
    pub rate: Option<f64>,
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadReport {
    pub workflow_id: String,
    pub seconds: f64,
    pub iterations: u64,
    pub failed_iterations: u64,
    /// Iterations `rate` asked for that no VU was free to start.
    pub dropped_iterations: u64,
    /// Steps that sent a request.
    pub requests: u64,
    pub requests_per_second: f64,
    pub latency: Latency,
    pub steps: IndexMap<String, Latency>,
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
    steps: IndexMap<String, Histogram<u64>>,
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
            self.step(s);
        }
        if let Some(e) = &report.error {
            self.error(e.clone());
        }
        if let Some(t) = &report.transferred_to {
            self.workflow(t);
        }
    }

    fn step(&mut self, s: &StepReport) {
        if let Some(w) = &s.workflow {
            self.workflow(w);
        }
        if s.method.is_some() {
            let us = (s.elapsed.as_micros() as u64).max(1);
            self.all.saturating_record(us);
            match self.steps.get_mut(&s.step_id) {
                Some(h) => h.saturating_record(us),
                None => {
                    let mut h = histogram();
                    h.saturating_record(us);
                    self.steps.insert(s.step_id.clone(), h);
                }
            }
        }
        if let Some(e) = &s.error {
            self.error(format!("{}: {e}", s.step_id));
        }
        for c in s.criteria.iter().filter(|c| !c.passed) {
            self.error(format!("{}: criterion failed: {}", s.step_id, c.condition));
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
        for (id, h) in other.steps {
            *self.steps.entry(id).or_insert_with(histogram) += h;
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

/// When iterations start.
struct Schedule {
    started: Instant,
    deadline: Instant,
    rate: Option<f64>,
    next: AtomicU64,
}

impl Schedule {
    /// Waits for the next start; false when the test is over.
    async fn wait(&self) -> bool {
        if let Some(rate) = self.rate {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            let at = self.started + Duration::from_secs_f64(n as f64 / rate);
            if at >= self.deadline {
                return false;
            }
            tokio::time::sleep_until(at.into()).await;
        }
        Instant::now() < self.deadline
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
    if opts.rate.is_some_and(|r| !r.is_finite() || r <= 0.0) {
        return Err("the rate must be greater than zero".into());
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
        deadline: started + opts.duration,
        rate: opts.rate,
        next: AtomicU64::new(0),
    });
    let mut vus = tokio::task::JoinSet::new();
    for (vu, run_opts) in clients.into_iter().enumerate() {
        let (doc, sources, shards) = (doc.clone(), sources.clone(), shards.clone());
        let (schedule, inputs) = (schedule.clone(), inputs.clone());
        let id = workflow_id.to_string();
        vus.spawn(async move {
            let sessions = SessionPool::default();
            while schedule.wait().await {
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
    let planned = opts
        .rate
        .map_or(0, |r| (r * opts.duration.as_secs_f64()).ceil() as u64);
    Ok(LoadReport {
        workflow_id: workflow_id.to_string(),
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
            .map(|(id, h)| (id.clone(), latency(h)))
            .collect(),
        errors: total.errors,
    })
}
