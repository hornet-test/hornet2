//! The report of `hornet run --html`: every step with its request and
//! response, on a common time axis.

use std::fmt::Write;
use std::time::{Duration, SystemTime};

use hornet_core::har::{Exchange, Masker, timestamp};
use hornet_core::timing::Timings;
use hornet_core::{StepReport, WorkflowReport};
use reqwest::Url;
use serde_json::Value;

use super::chart::number;
use super::{mark, page, tile, trace_link};
use crate::TraceUrl;
use crate::junit::escape;

/// Longer bodies are cut; `--har` has them whole.
const MAX_BODY: usize = 20_000;

pub fn render(
    title: &str,
    reports: &[WorkflowReport],
    exchanges: &[Exchange],
    trace_url: Option<&TraceUrl>,
) -> String {
    let all: Vec<&StepReport> = reports.iter().flat_map(steps).collect();
    let (start, end) = span_of(&all).unwrap_or((SystemTime::now(), SystemTime::now()));
    let mut view = View {
        mask: Masker::new(exchanges),
        exchanges,
        trace_url,
        start,
        end,
        out: String::new(),
    };
    let failed = reports.iter().filter(|r| !r.passed).count();
    let took = since(start, end);
    let requests = all.iter().filter(|s| s.method.is_some()).count();
    let _ = write!(
        view.out,
        "<h1>{}</h1>\n<div>{} <span class=\"muted\">{}</span></div>\n<div class=\"tiles\">{}{}{}{}</div>\n",
        escape(title),
        mark(failed == 0),
        timestamp(start),
        tile("Workflows passed", reports.len() - failed),
        tile("Workflows failed", failed),
        tile("Requests", requests),
        tile("Duration", duration(took)),
    );
    if requests > 0 {
        view.push(&legend());
    }
    for r in reports {
        // Each workflow has a time axis of its own, shared with those it calls.
        let steps = steps(r);
        (view.start, view.end) = span_of(&steps).unwrap_or((start, start));
        view.workflow(r);
    }
    page(title, &view.out)
}

/// The steps of a workflow and of those it called.
fn steps(r: &WorkflowReport) -> Vec<&StepReport> {
    let mut out = Vec::new();
    for s in &r.steps {
        out.push(s);
        out.extend(s.workflow.iter().flat_map(|w| steps(w)));
    }
    out.extend(r.transferred_to.iter().flat_map(|w| steps(w)));
    out
}

fn span_of(steps: &[&StepReport]) -> Option<(SystemTime, SystemTime)> {
    let start = steps.iter().map(|s| s.started).min()?;
    let end = steps.iter().map(|s| s.started + s.elapsed).max()?;
    Some((start, end))
}

fn since(start: SystemTime, t: SystemTime) -> Duration {
    t.duration_since(start).unwrap_or_default()
}

fn duration(d: Duration) -> String {
    match d.as_secs_f64() {
        s if s >= 1.0 => format!("{s:.2} s"),
        s => format!("{:.0} ms", s * 1000.0),
    }
}

/// The phases of a request that there were, as text.
fn phases(t: &Timings, separator: &str) -> String {
    let all = Timings::NAMES.into_iter().zip(t.phases());
    let all = all.filter_map(|(name, took)| {
        let ms = took?.as_secs_f64() * 1000.0;
        Some(format!("{name} {} ms", number(ms)))
    });
    all.collect::<Vec<_>>().join(separator)
}

/// A step on the time axis, by percent, with a part for each phase. What is
/// left is hornet's own work, such as checking the response.
fn bar(s: &StepReport, offset: f64, width: f64) -> String {
    let place = format!("style=\"margin-left:{offset:.2}%;width:{width:.2}%\"");
    let Some(t) = &s.timings else {
        return format!("<i class=\"rest\" {place}></i>");
    };
    let mut out = format!("<span {place} title=\"{}\">", escape(&phases(t, "\n")));
    let mut rest = s.elapsed;
    for (i, took) in t.phases().into_iter().enumerate() {
        let Some(took) = took.filter(|d| !d.is_zero()) else {
            continue;
        };
        rest = rest.saturating_sub(took);
        let share = took.as_secs_f64() * 1000.0;
        let _ = write!(
            out,
            "<i class=\"s{}\" style=\"flex-grow:{share:.3}\"></i>",
            i + 1
        );
    }
    let share = rest.as_secs_f64() * 1000.0;
    let _ = write!(
        out,
        "<i class=\"rest\" style=\"flex-grow:{share:.3}\"></i></span>"
    );
    out
}

/// What the colors of the bars stand for.
fn legend() -> String {
    let mut out = String::from("<p class=\"legend muted\">");
    for (i, name) in Timings::NAMES.iter().enumerate() {
        let _ = write!(
            out,
            "<span class=\"key\"><i class=\"s{}\"></i>{name}</span>",
            i + 1
        );
    }
    out.push_str("<span class=\"key\"><i class=\"rest\"></i>Other</span></p>\n");
    out
}

struct View<'a> {
    mask: Masker,
    exchanges: &'a [Exchange],
    trace_url: Option<&'a TraceUrl>,
    /// The ends of the time axis.
    start: SystemTime,
    end: SystemTime,
    out: String,
}

impl View<'_> {
    fn push(&mut self, markup: &str) {
        self.out.push_str(markup);
    }

    /// Text from the run, without credentials, as markup.
    fn text(&self, text: &str) -> String {
        escape(&self.mask.text(text))
    }

    fn workflow(&mut self, r: &WorkflowReport) {
        let took = span_of(&steps(r)).map_or(Duration::ZERO, |(start, end)| since(start, end));
        let _ = writeln!(
            self.out,
            "<section class=\"card\">\n<div class=\"head\"><h2>{}</h2>{}<span class=\"muted\">{}</span></div>",
            escape(&r.workflow_id),
            mark(r.passed),
            duration(took),
        );
        if let Some(e) = &r.error {
            let e = self.text(e);
            let _ = writeln!(self.out, "<p class=\"bad\">{e}</p>");
        }
        for (i, s) in r.steps.iter().enumerate() {
            // What ended the workflow. An onFailure action made up for others.
            let fatal = !r.passed && i + 1 == r.steps.len() && r.transferred_to.is_none();
            self.step(s, fatal && !s.passed);
        }
        if let Some(t) = &r.transferred_to {
            self.push("<h3>Continued in</h3>\n");
            self.workflow(t);
        }
        self.outputs("Workflow outputs", &r.outputs);
        self.push("</section>\n");
    }

    fn step(&mut self, s: &StepReport, fatal: bool) {
        let open = if fatal { " open" } else { "" };
        let status = match (s.passed, fatal) {
            (true, _) => "<span class=\"ok\" title=\"passed\">✓</span>",
            (false, true) => "<span class=\"bad\" title=\"failed\">✗</span>",
            (false, false) => "<span class=\"bad\">✗ handled</span>",
        };
        let mut request = String::new();
        if let (Some(method), Some(url)) = (&s.method, &s.url) {
            let url = match Url::parse(url) {
                Ok(url) => self.mask.url(&url),
                Err(_) => self.mask.text(url),
            };
            request = format!(" <code>{} {}", escape(method), escape(&url));
            if let Some(code) = s.status_code {
                let _ = write!(request, " → {code}");
            }
            request.push_str("</code>");
        }
        let total = since(self.start, self.end).as_secs_f64().max(1e-9);
        let percent = |d: Duration| d.as_secs_f64() * 100.0 / total;
        let offset = percent(since(self.start, s.started));
        let _ = writeln!(
            self.out,
            "<details class=\"step\"{open}>\n<summary><span>{status} <b>{}</b>{request}</span>\
             <span class=\"ms\">{}</span><span class=\"track\">{}</span></summary>\n<div class=\"body\">",
            escape(&s.step_id),
            duration(s.elapsed),
            bar(s, offset, percent(s.elapsed)),
        );
        if let Some(t) = &s.timings {
            let _ = writeln!(self.out, "<p>{}</p>", escape(&phases(t, " · ")));
        }
        if let Some(e) = &s.error {
            let e = self.text(e);
            let _ = writeln!(self.out, "<p class=\"bad\">{e}</p>");
        }
        if let Some(span) = &s.span {
            let id = trace_link(span, &span.trace_id.to_string(), self.trace_url);
            let _ = writeln!(self.out, "<p>Trace <code>{id}</code></p>");
        }
        if !s.criteria.is_empty() {
            self.push("<h3>Criteria</h3>\n<ul class=\"plain\">\n");
            for c in &s.criteria {
                let why = c.error.iter().map(|e| format!(": {}", self.text(e)));
                let why: String = why.collect();
                let condition = self.text(&c.condition);
                let mark = mark(c.passed);
                let _ = writeln!(self.out, "<li>{mark} <code>{condition}</code>{why}</li>");
            }
            self.push("</ul>\n");
        }
        self.outputs("Outputs", &s.outputs);
        if let Some(e) = s.exchange.and_then(|i| self.exchanges.get(i)) {
            self.exchange(e);
        }
        if let Some(w) = &s.workflow {
            self.workflow(w);
        }
        self.push("</div>\n</details>\n");
    }

    fn outputs<'v>(
        &mut self,
        title: &str,
        outputs: impl IntoIterator<Item = (&'v String, &'v Value)>,
    ) {
        let rows: Vec<(String, String)> = outputs
            .into_iter()
            .map(|(k, v)| (k.clone(), self.mask.value(k, v).to_string()))
            .collect();
        self.table(title, &rows);
    }

    fn table(&mut self, title: &str, rows: &[(String, String)]) {
        if rows.is_empty() {
            return;
        }
        let _ = writeln!(self.out, "<h3>{title}</h3>\n<table>");
        for (k, v) in rows {
            let (k, v) = (escape(k), escape(&cut(v)));
            let _ = writeln!(
                self.out,
                "<tr><td><code>{k}</code></td><td><code>{v}</code></td></tr>"
            );
        }
        self.push("</table>\n");
    }

    fn exchange(&mut self, e: &Exchange) {
        let entry = self.mask.entry(e);
        let headers = |message: &Value| -> Vec<(String, String)> {
            let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
            let list = message["headers"].as_array().into_iter().flatten();
            list.map(|h| (text(&h["name"]), text(&h["value"])))
                .collect()
        };
        let request = &entry["request"];
        self.table("Request headers", &headers(request));
        self.body("Request body", &request["postData"]);
        if e.response.is_some() {
            let response = &entry["response"];
            self.table("Response headers", &headers(response));
            self.body("Response body", &response["content"]);
        }
    }

    /// The body in a HAR `postData` or `content` object.
    fn body(&mut self, title: &str, body: &Value) {
        let Some(text) = body["text"].as_str().filter(|t| !t.is_empty()) else {
            return;
        };
        let shown = if body["encoding"] == "base64" {
            format!(
                "({}, not shown)",
                body["mimeType"].as_str().unwrap_or("binary")
            )
        } else {
            let json = serde_json::from_str::<Value>(text).ok();
            let json = json.filter(|v| v.is_object() || v.is_array());
            let pretty = json.and_then(|v| serde_json::to_string_pretty(&v).ok());
            cut(pretty.as_deref().unwrap_or(text))
        };
        let _ = writeln!(self.out, "<h3>{title}</h3>\n<pre>{}</pre>", escape(&shown));
    }
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_BODY) {
        Some((end, _)) => format!(
            "{}\n… ({} more bytes; --har writes all of it)",
            &text[..end],
            text.len() - end
        ),
        None => text.to_string(),
    }
}
