//! Think time: how long users wait between steps in a load run.

use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::profile::parse_duration;

/// How long to wait after a step, evenly spread between two times.
#[derive(Debug, Clone, PartialEq)]
pub struct Think {
    /// The step it follows, as `stepId` or `workflowId/stepId`; `None` for
    /// every step without a time of its own.
    pub step: Option<String>,
    pub shortest: Duration,
    pub longest: Duration,
}

impl FromStr for Think {
    type Err = String;

    /// Reads `2s`, `1s-3s` or, for one step, `list:5s-10s`.
    fn from_str(s: &str) -> Result<Self, String> {
        let (step, time) = match s.rsplit_once(':') {
            Some((step, time)) => (Some(step.trim().to_string()), time),
            None => (None, s),
        };
        let (shortest, longest) = time.split_once('-').unwrap_or((time, time));
        let (shortest, longest) = (parse_duration(shortest)?, parse_duration(longest)?);
        if shortest > longest {
            return Err(format!("`{}` goes from long to short", time.trim()));
        }
        Ok(Think {
            step,
            shortest,
            longest,
        })
    }
}

/// The waits of one run.
#[derive(Debug)]
pub(crate) struct Pauses {
    /// Steps are named `workflowId/stepId` here.
    times: Vec<Think>,
    /// The end of the run. Waits that would pass it are not worth starting.
    end: Option<Instant>,
    next: AtomicU64,
    stopped: watch::Sender<bool>,
}

impl Pauses {
    pub(crate) fn new(times: Vec<Think>, end: Option<Instant>) -> Self {
        Pauses {
            times,
            end,
            next: AtomicU64::new(0),
            stopped: watch::Sender::new(false),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.times.is_empty()
    }

    /// Ends all waits, now and later.
    pub(crate) fn stop(&self) {
        self.stopped.send_replace(true);
    }

    /// How long to wait after a step.
    pub(crate) fn after(&self, workflow_id: &str, step_id: &str) -> Duration {
        let is_step = |path: &str| {
            let rest = path.strip_prefix(workflow_id);
            rest.and_then(|r| r.strip_prefix('/')) == Some(step_id)
        };
        let own = |t: &&Think| t.step.as_deref().is_some_and(is_step);
        let time = self.times.iter().find(own);
        let Some(t) = time.or_else(|| self.times.iter().find(|t| t.step.is_none())) else {
            return Duration::ZERO;
        };
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        t.shortest + (t.longest - t.shortest).mul_f64(spread(n))
    }

    /// Waits after a step; false, without waiting, if the run ends before, and
    /// false as soon as it is stopped.
    pub(crate) async fn wait(&self, workflow_id: &str, step_id: &str) -> bool {
        let time = self.after(workflow_id, step_id);
        if time.is_zero() {
            return true;
        }
        let in_time = match (Instant::now().checked_add(time), self.end) {
            (Some(until), Some(end)) => until < end,
            (until, _) => until.is_some(),
        };
        if !in_time {
            return false;
        }
        let mut stopped = self.stopped.subscribe();
        tokio::select! {
            _ = stopped.wait_for(|stopped| *stopped) => false,
            () = tokio::time::sleep(time) => true,
        }
    }
}

/// The `n`th of a series of numbers that look random, in `0.0..1.0`
/// (SplitMix64). The series is the same in every run.
fn spread(n: u64) -> f64 {
    let mut z = n.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (z >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_times() {
        let ms = Duration::from_millis;
        for (text, step, shortest, longest) in [
            ("2s", None, ms(2000), ms(2000)),
            ("500ms-1.5s", None, ms(500), ms(1500)),
            ("shop/list: 1-3s", Some("shop/list"), ms(1000), ms(3000)),
        ] {
            let think: Think = text.parse().unwrap();
            assert_eq!(think.step.as_deref(), step);
            assert_eq!((think.shortest, think.longest), (shortest, longest));
        }
        for bad in ["", "3s-1s", "-1s", "1s-", "list", "1s-2s-3s"] {
            assert!(bad.parse::<Think>().is_err(), "{bad}");
        }
    }

    #[test]
    fn spreads_waits_evenly() {
        let pauses = Pauses::new(
            vec!["1s-3s".parse().unwrap(), "w/a:5s".parse().unwrap()],
            None,
        );
        assert_eq!(pauses.after("w", "a"), Duration::from_secs(5));
        let waits: Vec<f64> = (0..3000)
            .map(|_| pauses.after("w", "b").as_secs_f64())
            .collect();
        assert!(waits.iter().all(|w| (1.0..=3.0).contains(w)));
        for third in 0..3 {
            let from = 1.0 + f64::from(third) * 2.0 / 3.0;
            let n = waits
                .iter()
                .filter(|w| (from..from + 2.0 / 3.0).contains(*w));
            assert!((900..1100).contains(&n.count()));
        }
        assert!(Pauses::new(Vec::new(), None).after("w", "a").is_zero());
    }
}
