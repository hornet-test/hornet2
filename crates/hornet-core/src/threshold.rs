//! Pass/fail limits for load runs, such as `p95<500ms` or
//! `checkout/pay:errors<1%`.

use std::str::FromStr;

use serde::Serialize;

use crate::load::{Latency, LoadReport};
use crate::model::ArazzoDocument;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Metric {
    P50,
    P95,
    P99,
    Mean,
    Max,
    Errors,
    Dropped,
    Rps,
}

const METRICS: [(&str, Metric); 8] = [
    ("p50", Metric::P50),
    ("p95", Metric::P95),
    ("p99", Metric::P99),
    ("mean", Metric::Mean),
    ("max", Metric::Max),
    ("errors", Metric::Errors),
    ("dropped", Metric::Dropped),
    ("rps", Metric::Rps),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Lt,
    Le,
    Gt,
    Ge,
}

/// A limit on one metric of a whole run or of one step.
#[derive(Debug, Clone, PartialEq)]
pub struct Threshold {
    text: String,
    /// The step it is about: `stepId` or `workflowId/stepId`.
    step: Option<String>,
    metric: Metric,
    op: Op,
    /// Milliseconds, percent or requests per second.
    limit: f64,
}

/// How a run did against a threshold.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThresholdResult {
    pub threshold: String,
    pub passed: bool,
    /// The measured value in milliseconds, percent or requests per second;
    /// absent when the step never sent a request, which fails the threshold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<f64>,
    #[serde(skip)]
    pub unit: &'static str,
}

/// The `workflowId/stepId` of a step given like that or by its `stepId`,
/// looking first in the workflows that are run and then in the others.
pub(crate) fn find_step(doc: &ArazzoDocument, run: &[&str], step: &str) -> Result<String, String> {
    let found = |in_run: bool| -> Vec<String> {
        doc.workflows
            .iter()
            .filter(|w| !in_run || run.contains(&w.workflow_id.as_str()))
            .flat_map(|w| w.steps.iter().map(|s| (&w.workflow_id, &s.step_id)))
            .map(|(w, s)| (format!("{w}/{s}"), s))
            .filter(|(path, s)| path == step || *s == step)
            .map(|(path, _)| path)
            .collect()
    };
    let mut paths = found(true);
    if paths.is_empty() {
        paths = found(false);
    }
    match paths.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!("no step `{step}`")),
        many => Err(format!(
            "`{step}` could be any of {}; write one of these",
            many.join(", ")
        )),
    }
}

impl Metric {
    fn unit(self) -> &'static str {
        match self {
            Metric::Errors | Metric::Dropped => "%",
            Metric::Rps => "/s",
            _ => "ms",
        }
    }
}

impl FromStr for Threshold {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let text = s.trim();
        let (step, rule) = match text.rsplit_once(':') {
            Some((step, rule)) => (Some(step.trim().to_string()), rule),
            None => (None, text),
        };
        let at = rule
            .find(['<', '>'])
            .ok_or("expected a limit such as `p95<500ms`")?;
        let name = rule[..at].trim();
        let metric = METRICS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, m)| *m)
            .ok_or_else(|| {
                let names: Vec<&str> = METRICS.iter().map(|(n, _)| *n).collect();
                format!("unknown metric `{name}`: use one of {}", names.join(", "))
            })?;
        if step.is_some() && matches!(metric, Metric::Dropped | Metric::Rps) {
            return Err(format!("`{name}` applies to the whole run, not to a step"));
        }
        let rest = &rule[at..];
        let (op, value) = match (rest.strip_prefix("<="), rest.strip_prefix(">=")) {
            (Some(v), _) => (Op::Le, v),
            (_, Some(v)) => (Op::Ge, v),
            _ if rest.starts_with('<') => (Op::Lt, &rest[1..]),
            _ => (Op::Gt, &rest[1..]),
        };
        let value = value.trim();
        let (number, factor) = match metric.unit() {
            "%" => (value.strip_suffix('%'), 1.0),
            "ms" => match value.strip_suffix("ms") {
                Some(v) => (Some(v), 1.0),
                None => (value.strip_suffix('s'), 1000.0),
            },
            _ => (Some(value.strip_suffix("/s").unwrap_or(value)), 1.0),
        };
        let number = number.ok_or_else(|| match metric.unit() {
            "%" => format!("`{name}` needs a percentage such as `1%`"),
            _ => format!("`{name}` needs a unit such as `500ms` or `2s`"),
        })?;
        let limit = number
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| format!("invalid limit `{value}`"))?;
        Ok(Threshold {
            text: text.to_string(),
            step,
            metric,
            op,
            limit: limit * factor,
        })
    }
}

impl Threshold {
    /// Whether this is a limit on failed iterations of the whole run.
    pub(crate) fn limits_errors(&self) -> bool {
        self.step.is_none() && self.metric == Metric::Errors
    }

    /// Whether this is a limit on dropped iterations.
    pub(crate) fn limits_dropped(&self) -> bool {
        self.metric == Metric::Dropped
    }

    /// Finds the step this threshold is about.
    pub(crate) fn bind(&mut self, doc: &ArazzoDocument, run: &[&str]) -> Result<(), String> {
        let Some(step) = &self.step else {
            return Ok(());
        };
        let found = find_step(doc, run, step);
        self.step = Some(found.map_err(|why| format!("threshold `{}`: {why}", self.text))?);
        Ok(())
    }

    pub(crate) fn check(&self, report: &LoadReport) -> ThresholdResult {
        let actual = self.actual(report);
        ThresholdResult {
            threshold: self.text.clone(),
            passed: actual.is_some_and(|a| match self.op {
                Op::Lt => a < self.limit,
                Op::Le => a <= self.limit,
                Op::Gt => a > self.limit,
                Op::Ge => a >= self.limit,
            }),
            actual,
            unit: self.metric.unit(),
        }
    }

    fn actual(&self, r: &LoadReport) -> Option<f64> {
        let (latency, failed, of) = match &self.step {
            Some(id) => {
                let s = r.steps.get(id)?;
                (&s.latency, s.failed, s.latency.count)
            }
            None => (&r.latency, r.failed_iterations, r.iterations),
        };
        let time = |f: fn(&Latency) -> f64| (latency.count > 0).then(|| f(latency));
        match self.metric {
            Metric::P50 => time(|l| l.p50),
            Metric::P95 => time(|l| l.p95),
            Metric::P99 => time(|l| l.p99),
            Metric::Mean => time(|l| l.mean),
            Metric::Max => time(|l| l.max),
            Metric::Errors => percent(failed, of),
            Metric::Dropped => percent(r.dropped_iterations, r.dropped_iterations + r.iterations),
            Metric::Rps => Some(r.requests_per_second),
        }
    }
}

fn percent(part: u64, of: u64) -> Option<f64> {
    (of > 0).then_some(part as f64 * 100.0 / of as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_limits() {
        let t = |s: &str| s.parse::<Threshold>().unwrap();
        assert_eq!((t("p95<500ms").limit, t("p95<500ms").op), (500.0, Op::Lt));
        assert_eq!(
            (t(" p99 <= 1.5s ").limit, t("p99<=1.5s").op),
            (1500.0, Op::Le)
        );
        assert_eq!(t("rps>=100").limit, 100.0);
        assert_eq!(t("rps>100/s").op, Op::Gt);
        let step = t("shop/pay:errors<1%");
        assert_eq!(step.step.as_deref(), Some("shop/pay"));
        assert!(!step.limits_errors() && t("errors<1%").limits_errors());
    }

    #[test]
    fn explains_limits_it_cannot_read() {
        for (text, message) in [
            ("p95", "expected a limit"),
            ("p90<1s", "unknown metric `p90`: use one of p50"),
            ("p95<500", "needs a unit"),
            ("errors<0.01", "needs a percentage"),
            ("p95<xms", "invalid limit"),
            ("max<-1s", "invalid limit"),
            ("pay:rps>1", "whole run"),
        ] {
            let e = text.parse::<Threshold>().unwrap_err();
            assert!(e.contains(message), "{text}: {e}");
        }
    }

    #[test]
    fn finds_the_step_a_limit_is_about() {
        let doc = crate::parse_str(
            "
arazzo: 1.0.1
info: {title: t, version: '1'}
sourceDescriptions: [{name: api, url: a.yaml}]
workflows:
  - {workflowId: a, steps: [{stepId: login, operationId: x}, {stepId: go, workflowId: c}]}
  - {workflowId: b, steps: [{stepId: login, operationId: x}]}
  - {workflowId: c, steps: [{stepId: deep, operationId: x}]}
",
        )
        .unwrap();
        let bind = |s: &str, run: &[&str]| {
            let mut t: Threshold = format!("{s}:p95<1s").parse().unwrap();
            t.bind(&doc, run).map(|()| t.step.unwrap())
        };
        assert_eq!(bind("login", &["a"]).unwrap(), "a/login");
        assert_eq!(bind("b/login", &["a", "b"]).unwrap(), "b/login");
        assert_eq!(bind("deep", &["a"]).unwrap(), "c/deep");
        let e = bind("login", &["a", "b"]).unwrap_err();
        assert!(e.contains("a/login, b/login"), "{e}");
        assert!(bind("nope", &["a"]).unwrap_err().contains("no step `nope`"));
    }
}
