//! Results over time: a load run cut into intervals of equal length.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use hdrhistogram::Histogram;
use indexmap::IndexMap;
use serde::Serialize;

use crate::load::{Latency, latency};
use crate::profile::Profile;
use crate::run::StepReport;
use crate::timing::{Timings, small_histogram};

/// What happened in one stretch of a run. Requests count where they ended,
/// including those of iterations that the end of the run cut short.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Interval {
    /// Seconds since the start of the run.
    pub from: f64,
    pub to: f64,
    /// The VUs the profile asked for, on average.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vus: Option<f64>,
    /// The iterations per second the profile asked for, on average.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<f64>,
    /// Iterations that started.
    pub started_iterations: u64,
    /// The same per second, to compare with `rate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_per_second: Option<f64>,
    /// Steps that sent a request.
    pub requests: u64,
    pub requests_per_second: f64,
    /// Steps with a request that failed.
    pub failed: u64,
    /// Absent when no request ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency: Option<Latency>,
    /// What each phase adds to the mean latency: its time over all requests,
    /// also those without it. Absent when no request ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_phases: Option<Timings>,
    /// By `workflowId/stepId`, without steps that had no request.
    pub steps: IndexMap<String, IntervalStep>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntervalStep {
    pub failed: u64,
    #[serde(flatten)]
    pub latency: Latency,
}

impl Interval {
    /// The step with the highest 95th percentile.
    pub fn slowest_step(&self) -> Option<(&str, &IntervalStep)> {
        let steps = self.steps.iter().map(|(id, s)| (id.as_str(), s));
        steps.max_by(|(_, a), (_, b)| a.latency.p95.total_cmp(&b.latency.p95))
    }
}

/// An interval that cuts a run of this length into 20 or fewer.
pub(crate) fn default_interval(run: Duration) -> Duration {
    let round = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600];
    let mut round = round.into_iter().map(Duration::from_secs);
    round.find(|i| *i * 20 >= run).unwrap_or(run / 20)
}

struct Counts {
    times: Histogram<u64>,
    failed: u64,
    /// The sum over all requests.
    phases: Timings,
}

impl Counts {
    fn new() -> Self {
        Counts {
            times: small_histogram(),
            failed: 0,
            phases: Timings::default(),
        }
    }
}

/// Collects the current interval. Shared between VUs in shards, to avoid
/// contention.
pub(crate) struct Timeline {
    shards: Vec<Mutex<IndexMap<String, Counts>>>,
    started: AtomicU64,
}

impl Timeline {
    pub(crate) fn new(shards: usize) -> Self {
        Timeline {
            shards: (0..shards).map(|_| Mutex::default()).collect(),
            started: AtomicU64::new(0),
        }
    }

    pub(crate) fn iteration_started(&self) {
        self.started.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record(&self, vu: usize, workflow_id: &str, s: &StepReport) {
        if s.method.is_none() {
            return;
        }
        let shard = &self.shards[vu % self.shards.len()];
        let mut shard = shard.lock().unwrap_or_else(PoisonError::into_inner);
        let id = format!("{workflow_id}/{}", s.step_id);
        let counts = shard.entry(id).or_insert_with(Counts::new);
        let us = (s.elapsed.as_micros() as u64).max(1);
        counts.times.record(us).expect("a histogram that grows");
        counts.failed += u64::from(!s.passed);
        if let Some(t) = &s.timings {
            counts.phases.add(t);
        }
    }

    /// Ends the current interval and begins the next one.
    pub(crate) fn cut(&self, from: f64, to: f64, profile: &Profile) -> Interval {
        let mut steps: IndexMap<String, Counts> = IndexMap::new();
        for shard in &self.shards {
            let mut shard = shard.lock().unwrap_or_else(PoisonError::into_inner);
            for (id, counts) in shard.iter_mut().filter(|(_, c)| !c.times.is_empty()) {
                let sum = steps.entry(id.clone()).or_insert_with(Counts::new);
                sum.times += &counts.times;
                sum.failed += std::mem::take(&mut counts.failed);
                sum.phases.add(&std::mem::take(&mut counts.phases));
                counts.times.reset();
            }
        }
        let mut all = Counts::new();
        for step in steps.values() {
            all.times += &step.times;
            all.failed += step.failed;
            all.phases.add(&step.phases);
        }
        let load = profile.mean(from, to);
        let by_rate = profile.max_vus().is_none();
        // None start after the end of the profile.
        let until = to.min(profile.duration().as_secs_f64());
        let started = self.started.swap(0, Ordering::Relaxed);
        Interval {
            from,
            to,
            vus: (!by_rate).then_some(load),
            rate: by_rate.then_some(load),
            started_iterations: started,
            started_per_second: by_rate.then(|| started as f64 / (until - from).max(1e-6)),
            requests: all.times.len(),
            requests_per_second: all.times.len() as f64 / (to - from).max(1e-6),
            failed: all.failed,
            latency: (!all.times.is_empty()).then(|| latency(&all.times)),
            mean_phases: (!all.times.is_empty())
                .then(|| all.phases.map(|sum| sum.div_f64(all.times.len() as f64))),
            steps: steps
                .into_iter()
                .map(|(id, c)| {
                    let (failed, latency) = (c.failed, latency(&c.times));
                    (id, IntervalStep { failed, latency })
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_round_intervals() {
        for (run, interval) in [(1, 1), (10, 1), (60, 5), (600, 30), (3600, 300)] {
            let picked = default_interval(Duration::from_secs(run));
            assert_eq!(picked, Duration::from_secs(interval), "{run}");
        }
        let days = Duration::from_secs(4 * 86_400);
        assert_eq!(default_interval(days), days / 20);
    }
}
