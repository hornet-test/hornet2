//! The report of `hornet load --html`.

use std::fmt::Write;
use std::time::{Duration, SystemTime};

use hornet_core::har::{Masker, timestamp};
use hornet_core::load::Latency;
use hornet_core::timing::{Phases, Timings};
use hornet_core::{Interval, LoadReport, SpanContext};

use super::chart::{Series, columns, lines, number};
use super::exchange::{duration, exchange, phases as phase_text};
use super::{mark, page, tile, trace_link};
use crate::TraceUrl;
use crate::junit::escape;

/// Writes the page for a run that has just ended.
pub fn render(title: &str, r: &LoadReport, trace_url: Option<&TraceUrl>) -> String {
    let started = SystemTime::now() - Duration::from_secs_f64(r.seconds);
    let mut out = format!(
        "<h1>{}</h1>\n<div>{} <span class=\"muted\">load test, {}, {:.1} s</span></div>\n",
        escape(title),
        mark(r.passed),
        timestamp(started),
        r.seconds,
    );
    let _ = writeln!(
        out,
        "<div class=\"tiles\">{}{}{}{}{}{}</div>",
        tile("Requests per second", number(r.requests_per_second)),
        tile("p95", format!("{} ms", number(r.latency.p95))),
        tile("Requests", number(r.requests as f64)),
        tile("Iterations", number(r.iterations as f64)),
        tile("Failed iterations", number(r.failed_iterations as f64)),
        tile("Dropped iterations", number(r.dropped_iterations as f64)),
    );
    for note in notes(r) {
        let _ = writeln!(out, "<p>{note}</p>");
    }
    let rows = r.thresholds.iter().map(|t| {
        let actual = t.actual.map(|a| format!("{}{}", number(a), t.unit));
        vec![
            mark(t.passed).to_string(),
            code(&t.threshold.to_string()),
            actual.unwrap_or("no requests".into()),
        ]
    });
    table(&mut out, "Thresholds", &["", "Limit", "Result"], rows);
    let traced = !r.error_traces.is_empty();
    let rows = r.errors.iter().map(|(message, n)| {
        let example = r.error_examples.get(message);
        let example = example.map(|e| format!("<br><span class=\"muted\">{}</span>", escape(e)));
        let message_cell = code(message) + &example.unwrap_or_default();
        let mut row = vec![number(*n as f64), message_cell];
        if traced {
            let spans = r.error_traces.get(message).into_iter().flatten();
            let links = spans.map(|s| trace(s, trace_url));
            row.push(links.collect::<Vec<_>>().join(" "));
        }
        row
    });
    let head = ["Count", "Message", "Traces"];
    table(&mut out, "Errors", &head[..2 + usize::from(traced)], rows);
    samples(&mut out, r);
    charts(&mut out, &r.timeline);
    let traced = r.steps.values().any(|s| !s.slowest_traces.is_empty());
    let rows = r.steps.iter().map(|(id, s)| {
        let codes = s.status_codes.iter();
        let codes: Vec<String> = codes
            .map(|(code, n)| format!("{code}: {}", number(*n as f64)))
            .collect();
        let mut row = vec![
            code(id),
            number(s.latency.count as f64),
            number(s.failed as f64),
        ];
        row.extend(times(Some(&s.latency)));
        row.push(number(s.latency.max));
        row.push(codes.join(", "));
        if traced {
            let slowest = s.slowest_traces.iter();
            let links =
                slowest.map(|t| format!("{} ms {}", number(t.ms), trace(&t.span, trace_url)));
            row.push(links.collect::<Vec<_>>().join("<br>"));
        }
        row
    });
    let head = [
        "Step",
        "Requests",
        "Failed",
        "p50 ms",
        "p95 ms",
        "p99 ms",
        "Max ms",
        "Status codes",
        "Slowest traced",
    ];
    table(&mut out, "Steps", &head[..8 + usize::from(traced)], rows);
    phases(&mut out, r);
    if r.workflows.len() > 1 {
        let rows = r.workflows.iter().map(|(id, w)| {
            vec![
                code(id),
                number(w.iterations as f64),
                number(w.failed as f64),
            ]
        });
        table(
            &mut out,
            "Workflows",
            &["Workflow", "Iterations", "Failed"],
            rows,
        );
    }
    let rows = r.timeline.iter().map(|i| {
        let load = i.vus.or(i.rate).unwrap_or_default();
        let mut row = vec![
            format!("{:.1}–{:.1} s", i.from, i.to),
            match i.started_per_second {
                Some(started) => format!("{} / {}", number(load), number(started)),
                None => number(load),
            },
            number(i.requests_per_second),
            number(i.failed as f64),
        ];
        row.extend(times(i.latency.as_ref()));
        row.push(i.slowest_step().map_or(String::new(), |(id, s)| {
            format!("{} ({} ms)", code(id), number(s.latency.p95))
        }));
        row
    });
    let load = match r.timeline.first().is_some_and(|i| i.rate.is_some()) {
        true => "Target / started iterations/s",
        false => "VUs",
    };
    let head = [
        "Time",
        load,
        "Requests/s",
        "Failed",
        "p50 ms",
        "p95 ms",
        "p99 ms",
        "Slowest step by p95",
    ];
    table(&mut out, "Over time", &head, rows);
    page(title, &out)
}

/// Some of the requests behind each failure message, folded.
fn samples(out: &mut String, r: &LoadReport) {
    if r.error_samples.is_empty() {
        return;
    }
    let all = r.error_samples.values().flatten();
    let mut mask = Masker::new(all.map(|e| &**e));
    out.push_str("<section class=\"card wide\"><h2>Failed requests</h2>\n");
    for (message, samples) in &r.error_samples {
        let _ = writeln!(out, "<h3>{}</h3>", code(message));
        for e in samples {
            let url = escape(&mask.url(&e.url));
            let status = e.response.as_ref().map(|r| format!(" → {}", r.status));
            let _ = writeln!(
                out,
                "<details class=\"sample\"><summary><code>{} {url}{}</code> \
                 <span class=\"muted\">{}, {}</span></summary>\n<div class=\"body\">",
                escape(&e.method),
                status.unwrap_or_default(),
                duration(e.elapsed),
                timestamp(e.started),
            );
            if let Some(t) = &e.timings {
                let _ = writeln!(out, "<p>{}</p>", escape(&phase_text(t, " · ")));
            }
            out.push_str(&exchange(&mut mask, e, true));
            out.push_str("</div>\n</details>\n");
        }
    }
    out.push_str("</section>\n");
}

/// What a reader has to know to judge the numbers.
fn notes(r: &LoadReport) -> Vec<String> {
    let mut out = Vec::new();
    if r.stopped {
        out.push("The run was stopped before its end.".into());
    }
    if r.data_used_up {
        out.push("The run ended early: every row of the data was used.".into());
    }
    if r.interrupted_iterations > 0 {
        let n = number(r.interrupted_iterations as f64);
        out.push(format!(
            "{n} iterations were under way at the end and are not counted."
        ));
    }
    if r.resent_requests > 0 {
        let n = number(r.resent_requests as f64);
        out.push(format!(
            "{n} requests were sent again after their connection closed."
        ));
    }
    if let Some(l) = r.passed_latency.as_ref().filter(|l| l.count < r.requests) {
        let [p50, p95, p99] = times(Some(l));
        out.push(format!(
            "Times of passed steps only: p50 {p50} ms, p95 {p95} ms, p99 {p99} ms."
        ));
    }
    out
}

/// Where the time went, for all steps in full and for each at a glance.
fn phases(out: &mut String, r: &LoadReport) {
    let all = Timings::NAMES.into_iter().zip(r.phases.all());
    let rows = all.filter_map(|(name, l)| {
        let l = l?;
        let mut row = vec![name.to_string(), number(l.count as f64), number(l.mean)];
        row.extend(times(Some(l)));
        row.push(number(l.max));
        Some(row)
    });
    let head = [
        "Phase", "Requests", "Mean ms", "p50 ms", "p95 ms", "p99 ms", "Max ms",
    ];
    table(out, "Phases of all requests", &head, rows);
    if r.steps.len() < 2 {
        return;
    }
    // Only those that a step had.
    let there = r.phases.all().map(|l| l.is_some());
    let cells = |p: &Phases| {
        let p95 = p.all().into_iter().zip(there).filter(|(_, there)| *there);
        let p95 = p95.map(|(l, _)| l.map_or("–".into(), |l| number(l.p95)));
        p95.collect::<Vec<String>>()
    };
    let rows = r.steps.iter().map(|(id, s)| {
        let opened = s.phases.tcp.as_ref().map_or(0, |l| l.count);
        let mut row = vec![code(id), number(opened as f64)];
        row.extend(cells(&s.phases));
        row
    });
    let names = Timings::NAMES.into_iter().zip(there).filter(|(_, t)| *t);
    let mut head = vec!["Step", "New connections"];
    head.extend(names.map(|(name, _)| name));
    table(out, "Phases by step, p95 in ms", &head, rows);
}

fn charts(out: &mut String, timeline: &[Interval]) {
    let times: Vec<(f64, f64)> = timeline.iter().map(|i| (i.from, i.to)).collect();
    let series = |name, value: &dyn Fn(&Interval) -> Option<f64>| Series {
        name,
        values: timeline.iter().map(value).collect(),
    };
    let latency = |of: fn(&Latency) -> f64| move |i: &Interval| i.latency.as_ref().map(of);
    let response = [
        series("p50", &latency(|l| l.p50)),
        series("p95", &latency(|l| l.p95)),
        series("p99", &latency(|l| l.p99)),
    ];
    let per_second = |n: u64, i: &Interval| Some(n as f64 / (i.to - i.from).max(1e-6));
    let load = if timeline.iter().any(|i| i.rate.is_some()) {
        let all = [
            series("target", &|i| i.rate),
            series("started", &|i| i.started_per_second),
        ];
        lines("Iterations", "per second", &times, &all)
    } else {
        lines("Virtual users", "VUs", &times, &[series("VUs", &|i| i.vus)])
    };
    out.push_str("<div class=\"charts\">\n");
    out.push_str(&lines("Response time", "ms", &times, &response));
    let names = Timings::NAMES.into_iter().enumerate();
    let phases: Vec<Series> = names
        .map(|(n, name)| {
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            series(name, &|i| i.mean_phases?.phases()[n].map(ms))
        })
        .collect();
    let title = "Mean response time by phase";
    out.push_str(&columns(title, "ms", &times, &phases));
    out.push_str(&load);
    let requests = [series("requests", &|i| Some(i.requests_per_second))];
    out.push_str(&lines("Requests", "per second", &times, &requests));
    if timeline.iter().any(|i| i.failed > 0) {
        let failed = [series("failed", &|i| per_second(i.failed, i))];
        out.push_str(&lines("Failed steps", "per second", &times, &failed));
    }
    out.push_str("</div>\n");
}

/// A trace id: its start as a link or, to be copied, all of it.
fn trace(span: &SpanContext, url: Option<&TraceUrl>) -> String {
    let id = span.trace_id.to_string();
    let label = if url.is_some() { &id[..8] } else { &id };
    format!("<code>{}</code>", trace_link(span, label, url))
}

fn code(text: &str) -> String {
    format!("<code>{}</code>", escape(text))
}

fn times(l: Option<&Latency>) -> [String; 3] {
    match l {
        Some(l) => [l.p50, l.p95, l.p99].map(number),
        None => [(); 3].map(|()| "–".into()),
    }
}

/// A table of cells that are markup, unless it has no rows.
fn table(out: &mut String, title: &str, head: &[&str], rows: impl Iterator<Item = Vec<String>>) {
    let rows: Vec<Vec<String>> = rows.collect();
    if rows.is_empty() {
        return;
    }
    let cells = |tag: &str, cells: &[String]| -> String {
        let one = |c: &String| format!("<{tag}>{c}</{tag}>");
        cells.iter().map(one).collect()
    };
    let head: Vec<String> = head.iter().map(|h| h.to_string()).collect();
    let _ = write!(
        out,
        "<section class=\"card wide\"><h2>{title}</h2>\n<table class=\"numbers\">\n<tr>{}</tr>\n",
        cells("th", &head)
    );
    for row in rows {
        let _ = writeln!(out, "<tr>{}</tr>", cells("td", &row));
    }
    out.push_str("</table></section>\n");
}
