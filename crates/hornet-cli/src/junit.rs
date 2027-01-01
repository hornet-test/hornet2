//! JUnit XML for `hornet run --format junit`.
//!
//! One `<testsuite>` per workflow and one `<testcase>` per step id, judged
//! by the step's last run. When the workflow passed, every test case passes
//! (failures that an onFailure action handled are noted in `<system-out>`).
//! When it failed, the step that ran last carries the `<failure>`, and a
//! workflow-level error becomes a test case of its own.

use std::fmt::Write;

use hornet_core::{StepReport, WorkflowReport};
use indexmap::IndexMap;

pub fn render(reports: &[WorkflowReport]) -> String {
    let tests: usize = reports.iter().map(|r| cases(r).len()).sum();
    let failures = reports.iter().filter(|r| !r.passed).count();
    let time: u64 = reports.iter().map(total_ms).sum();
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        out,
        "<testsuites name=\"hornet\" tests=\"{tests}\" failures=\"{failures}\" time=\"{}\">",
        secs(time)
    );
    for r in reports {
        suite(&mut out, r);
    }
    out.push_str("</testsuites>\n");
    out
}

struct Case<'a> {
    name: String,
    runs: Vec<&'a StepReport>,
    failure: Option<String>,
}

fn cases(r: &WorkflowReport) -> Vec<Case<'_>> {
    let mut by_id: IndexMap<&str, Vec<&StepReport>> = IndexMap::new();
    for s in &r.steps {
        by_id.entry(&s.step_id).or_default().push(s);
    }
    let last_id = r.steps.last().map(|s| s.step_id.as_str());
    let mut out: Vec<Case> = by_id
        .into_iter()
        .map(|(id, runs)| {
            let last = runs[runs.len() - 1];
            let failure = (!r.passed && !last.passed && Some(id) == last_id).then(|| reason(last));
            Case {
                name: id.to_string(),
                runs,
                failure,
            }
        })
        .collect();
    if let Some(e) = &r.error {
        out.push(Case {
            name: "(workflow)".into(),
            runs: Vec::new(),
            failure: Some(e.clone()),
        });
    }
    if let Some(t) = &r.transferred_to
        && !t.passed
    {
        out.push(Case {
            name: format!("(goto {})", t.workflow_id),
            runs: Vec::new(),
            failure: Some(format!("workflow `{}` failed", t.workflow_id)),
        });
    }
    out
}

fn suite(out: &mut String, r: &WorkflowReport) {
    let cases = cases(r);
    let failures = cases.iter().filter(|c| c.failure.is_some()).count();
    let _ = writeln!(
        out,
        "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{failures}\" time=\"{}\">",
        escape(&r.workflow_id),
        cases.len(),
        secs(total_ms(r))
    );
    for c in &cases {
        let ms: u64 = c.runs.iter().map(|s| s.duration_ms).sum();
        let _ = write!(
            out,
            "    <testcase name=\"{}\" classname=\"{}\" time=\"{}\"",
            escape(&c.name),
            escape(&r.workflow_id),
            secs(ms)
        );
        let log: Vec<String> = c.runs.iter().map(|s| line(s)).collect();
        if c.failure.is_none() && c.runs.len() <= 1 {
            out.push_str("/>\n");
            continue;
        }
        out.push_str(">\n");
        if let Some(f) = &c.failure {
            let _ = writeln!(
                out,
                "      <failure message=\"{}\">{}</failure>",
                escape(f),
                escape(&log.join("\n"))
            );
        } else {
            let _ = writeln!(
                out,
                "      <system-out>{}</system-out>",
                escape(&log.join("\n"))
            );
        }
        out.push_str("    </testcase>\n");
    }
    out.push_str("  </testsuite>\n");
}

/// Why a step failed, in one line.
fn reason(s: &StepReport) -> String {
    if let Some(e) = &s.error {
        return e.clone();
    }
    if let Some(w) = &s.workflow
        && !w.passed
    {
        return format!("workflow `{}` failed", w.workflow_id);
    }
    let failed: Vec<String> = s
        .criteria
        .iter()
        .filter(|c| !c.passed)
        .map(|c| match &c.error {
            Some(e) => format!("{}: {e}", c.condition),
            None => format!("{}{}", c.condition, c.actual_suffix()),
        })
        .collect();
    format!("criteria failed: {}", failed.join("; "))
}

/// One run of a step, as a log line.
fn line(s: &StepReport) -> String {
    let status = if s.passed { "passed" } else { "failed" };
    match (&s.method, &s.url, s.status_code) {
        (Some(m), Some(u), Some(c)) => format!("{status}: {m} {u} -> {c}"),
        _ if s.passed => status.to_string(),
        _ => format!("{status}: {}", reason(s)),
    }
}

fn total_ms(r: &WorkflowReport) -> u64 {
    let own: u64 = r.steps.iter().map(|s| s.duration_ms).sum();
    own + r.transferred_to.as_deref().map_or(0, total_ms)
}

fn secs(ms: u64) -> String {
    format!("{:.3}", ms as f64 / 1000.0)
}

/// Also right for HTML.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\n' | '\r' | '\t') => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(id: &str, passed: bool) -> StepReport {
        StepReport {
            step_id: id.into(),
            passed,
            method: None,
            url: None,
            status_code: None,
            duration_ms: 1500,
            resent: false,
            span: None,
            started: std::time::SystemTime::now(),
            timings: None,
            exchange: None,
            failed_exchange: None,
            elapsed: std::time::Duration::ZERO,
            criteria: Vec::new(),
            outputs: IndexMap::new(),
            workflow: None,
            error: None,
        }
    }

    fn workflow(id: &str, passed: bool, steps: Vec<StepReport>) -> WorkflowReport {
        WorkflowReport {
            workflow_id: id.into(),
            passed,
            trace_id: None,
            steps,
            outputs: IndexMap::new(),
            transferred_to: None,
            error: None,
        }
    }

    #[test]
    fn notes_handled_failures_and_failed_nested_workflows() {
        let retried = workflow("w", true, vec![step("a", false), step("a", true)]);
        let xml = render(&[retried]);
        assert!(
            xml.contains("<system-out>failed: criteria failed: \npassed</system-out>"),
            "{xml}"
        );
        assert!(xml.contains(r#"time="3.000""#), "{xml}");

        let mut call = step("call", false);
        call.workflow = Some(Box::new(workflow("inner", false, Vec::new())));
        let xml = render(&[workflow("outer", false, vec![call])]);
        assert!(
            xml.contains(r#"<failure message="workflow `inner` failed">"#),
            "{xml}"
        );
    }

    #[test]
    fn escapes_markup_and_control_characters() {
        assert_eq!(escape("a<b>&\"c'\u{1}\n"), "a&lt;b&gt;&amp;&quot;c&apos;\n");
    }
}
