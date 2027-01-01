//! How much load a run puts on over time: a number of virtual users (VUs) or
//! a rate of iteration starts, constant or changing linearly in stages.

use std::str::FromStr;
use std::time::Duration;

/// A stretch of time over which the load changes linearly to a target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stage {
    pub duration: Duration,
    pub target: Target,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Target {
    Vus(usize),
    /// Iterations to start per second.
    Rate(f64),
}

impl FromStr for Stage {
    type Err = String;

    /// Reads `30s:50` (VUs) or `1m:200/s` (iterations per second).
    fn from_str(s: &str) -> Result<Self, String> {
        let (duration, target) = s
            .split_once(':')
            .ok_or("expected a stage such as `30s:50` or `1m:200/s`")?;
        let invalid = || format!("invalid target `{target}`: use VUs (`50`) or a rate (`200/s`)");
        let target = match target.trim().strip_suffix("/s") {
            Some(rate) => Target::Rate(
                rate.parse()
                    .ok()
                    .filter(|r: &f64| r.is_finite() && *r >= 0.0)
                    .ok_or_else(invalid)?,
            ),
            None => Target::Vus(target.trim().parse().map_err(|_| invalid())?),
        };
        Ok(Stage {
            duration: parse_duration(duration)?,
            target,
        })
    }
}

/// Reads `500ms`, `30s`, `5m` or `1h`; a bare number is in seconds.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    let units = [("ms", 0.001), ("s", 1.0), ("m", 60.0), ("h", 3600.0)];
    let (number, seconds) = units
        .iter()
        .find_map(|(unit, seconds)| Some((s.strip_suffix(unit)?, *seconds)))
        .unwrap_or((s, 1.0));
    number
        .parse::<f64>()
        .ok()
        .and_then(|n| Duration::try_from_secs_f64(n * seconds).ok())
        .ok_or_else(|| format!("invalid duration `{s}`: use for example `30s` or `5m`"))
}

/// The load over the whole run. Times are seconds since the start.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    by_rate: bool,
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq)]
struct Segment {
    start: f64,
    seconds: f64,
    from: f64,
    to: f64,
}

impl Segment {
    fn end(&self) -> f64 {
        self.start + self.seconds
    }

    fn at(&self, t: f64) -> f64 {
        self.from + (self.to - self.from) * (t - self.start) / self.seconds
    }

    /// Iterations a rate segment starts.
    fn iterations(&self) -> f64 {
        self.iterations_until(self.end())
    }

    /// Iterations a rate segment starts before `t`.
    fn iterations_until(&self, t: f64) -> f64 {
        let t = t.clamp(self.start, self.end());
        (self.from + self.at(t)) / 2.0 * (t - self.start)
    }
}

impl Profile {
    pub fn constant(target: Target, duration: Duration) -> Result<Self, String> {
        let jump = Stage {
            duration: Duration::ZERO,
            target,
        };
        Self::stages(&[jump, Stage { duration, target }])
    }

    /// Goes through the stages in order, starting from no load.
    pub fn stages(stages: &[Stage]) -> Result<Self, String> {
        let by_rate = matches!(stages.first(), Some(s) if matches!(s.target, Target::Rate(_)));
        let mut segments = Vec::new();
        let (mut start, mut from) = (0.0, 0.0);
        for stage in stages {
            let to = match stage.target {
                Target::Vus(n) if !by_rate => n as f64,
                Target::Rate(r) if by_rate => r,
                _ => return Err("stages must be all VUs or all rates".into()),
            };
            let seconds = stage.duration.as_secs_f64();
            if seconds > 0.0 {
                segments.push(Segment {
                    start,
                    seconds,
                    from,
                    to,
                });
            }
            start += seconds;
            from = to;
        }
        if segments.iter().all(|s| s.from == 0.0 && s.to == 0.0) {
            return Err("the load must be above zero for some time".into());
        }
        Ok(Profile { by_rate, segments })
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.segments.last().map_or(0.0, Segment::end))
    }

    /// The most VUs the profile asks for; `None` when it sets a rate.
    pub fn max_vus(&self) -> Option<usize> {
        let peak = self.segments.iter().map(|s| s.from.max(s.to));
        (!self.by_rate).then(|| peak.fold(0.0, f64::max) as usize)
    }

    /// Iterations a rate asks for; `None` for a number of VUs.
    pub(crate) fn planned(&self) -> Option<u64> {
        self.planned_until(f64::INFINITY)
    }

    /// Iterations a rate asks for before `t`.
    pub(crate) fn planned_until(&self, t: f64) -> Option<u64> {
        let total: f64 = self.segments.iter().map(|s| s.iterations_until(t)).sum();
        // Rounding errors must not add an iteration at the very end.
        self.by_rate.then(|| (total - 1e-6).ceil() as u64)
    }

    /// The VUs or the rate between two times, on average. After the end, the
    /// time until then counts.
    pub(crate) fn mean(&self, from: f64, to: f64) -> f64 {
        let to = to.min(self.duration().as_secs_f64());
        let area = |s: &Segment| s.iterations_until(to) - s.iterations_until(from);
        let total: f64 = self.segments.iter().map(area).sum();
        if to > from { total / (to - from) } else { 0.0 }
    }

    /// When VU number `vu` may next start an iteration, from `now` on.
    pub(crate) fn vu_active(&self, vu: usize, now: f64) -> Option<f64> {
        let level = vu as f64 + 0.5;
        self.segments.iter().find_map(|s| {
            let from = now.max(s.start);
            if from >= s.end() {
                None
            } else if s.at(from) >= level {
                Some(from)
            } else if s.to >= level {
                let crossing = (level - s.from) / (s.to - s.from);
                Some(from.max(s.start + s.seconds * crossing))
            } else {
                None
            }
        })
    }

    /// When iteration number `n` of a rate starts.
    pub(crate) fn start_of(&self, n: u64) -> Option<f64> {
        if n >= self.planned()? {
            return None;
        }
        let mut left = n as f64;
        for s in &self.segments {
            let here = s.iterations();
            if here > 0.0 && left < here {
                // Solves left = from * t + slope / 2 * t^2 for t.
                let slope = (s.to - s.from) / s.seconds;
                let root = (s.from * s.from + 2.0 * slope * left).max(0.0).sqrt();
                let t = if left > 0.0 {
                    2.0 * left / (s.from + root)
                } else {
                    0.0
                };
                return Some(s.start + t);
            }
            left -= here;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(stages: &[&str]) -> Result<Profile, String> {
        let stages: Vec<Stage> = stages.iter().map(|s| s.parse().unwrap()).collect();
        Profile::stages(&stages)
    }

    #[test]
    fn parses_durations_and_stages() {
        for (text, ms) in [
            ("30", 30_000),
            ("1.5s", 1500),
            ("20ms", 20),
            ("2m", 120_000),
            ("1h", 3_600_000),
        ] {
            assert_eq!(parse_duration(text), Ok(Duration::from_millis(ms)));
        }
        assert!(parse_duration("-1s").is_err() && parse_duration("1d").is_err());
        assert_eq!("1m:50".parse::<Stage>().unwrap().target, Target::Vus(50));
        let rate = "1m:2.5/s".parse::<Stage>().unwrap();
        assert_eq!(rate.target, Target::Rate(2.5));
        for bad in ["50", "1m:x", "1m:-1/s", "1m:1.5", "x:5"] {
            assert!(bad.parse::<Stage>().is_err(), "{bad}");
        }
    }

    #[test]
    fn starts_and_stops_vus_along_the_stages() {
        // 0 -> 4 VUs in 4 s, 4 VUs for 2 s, back to 0 in 4 s.
        let p = profile(&["4s:4", "2s:4", "4s:0"]).unwrap();
        assert_eq!((p.max_vus(), p.planned()), (Some(4), None));
        assert_eq!(p.duration(), Duration::from_secs(10));
        assert_eq!((p.mean(0.0, 2.0), p.mean(3.0, 5.0)), (1.0, 3.75));
        assert_eq!((p.mean(8.0, 20.0), p.mean(11.0, 12.0)), (1.0, 0.0));
        assert_eq!(p.vu_active(0, 0.0), Some(0.5));
        assert_eq!(p.vu_active(3, 0.0), Some(3.5));
        assert_eq!(p.vu_active(3, 5.0), Some(5.0));
        assert_eq!(p.vu_active(3, 6.6), None);
        assert_eq!(p.vu_active(0, 9.4), Some(9.4));
        assert_eq!(p.vu_active(0, 9.6), None);
        // A VU that stopped starts again when the load rises again.
        let p = profile(&["0s:2", "2s:0", "2s:2"]).unwrap();
        assert_eq!(p.vu_active(1, 1.0), Some(3.5));
    }

    #[test]
    fn spaces_iterations_along_the_stages() {
        // 0 -> 10/s in 2 s is 10 iterations, then 10/s for 1 s.
        let p = profile(&["2s:10/s", "1s:10/s"]).unwrap();
        assert_eq!((p.planned(), p.max_vus()), (Some(20), None));
        let at = |n| p.start_of(n).unwrap();
        assert_eq!(at(0), 0.0);
        assert!((at(5) - 2f64.sqrt()).abs() < 1e-9, "{}", at(5));
        assert!((at(10) - 2.0).abs() < 1e-9 && (at(15) - 2.5).abs() < 1e-9);
        assert_eq!(p.start_of(20), None);
        assert_eq!(
            (p.planned_until(2.5), p.planned_until(0.0)),
            (Some(15), Some(0))
        );
        // Down to a pause and up again.
        let p = profile(&["0s:10/s", "1s:0/s", "5s:0/s", "1s:10/s"]).unwrap();
        assert_eq!(p.planned(), Some(10));
        assert!(p.start_of(4).unwrap() < 1.0 && p.start_of(5).unwrap() >= 6.0);
        let p = Profile::constant(Target::Rate(3.0), Duration::from_secs(1)).unwrap();
        assert_eq!((p.planned(), p.start_of(3)), (Some(3), None));
    }

    #[test]
    fn rejects_profiles_without_load() {
        assert!(profile(&["1s:0"]).is_err());
        assert!(profile(&["0s:5"]).is_err());
        assert!(
            profile(&["1s:5", "1s:5/s"])
                .unwrap_err()
                .contains("all VUs or all rates")
        );
    }
}
