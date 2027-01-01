//! `hornet load`: load testing with the workflows `hornet run` uses.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, ValueEnum};
use hornet_core::import::parse_har;
use hornet_core::load::Latency;
use hornet_core::mix::captured_mix;
use hornet_core::profile::parse_duration;
use hornet_core::timing::Timings;
use hornet_core::{
    ArazzoDocument, Assign, Interval, LoadOptions, LoadReport, LoadTracing, LoadWorkflow, Profile,
    Sources, Stage, Target, Think, Threshold, run_load,
};

use tokio::sync::mpsc;

use crate::TraceUrl;

#[derive(Args)]
pub struct LoadArgs {
    /// Arazzo file (YAML or JSON).
    file: PathBuf,
    /// Workflow to run (repeatable), as `id` or, to run some more often than
    /// others, `id=weight`. May be omitted when the file has only one.
    #[arg(short, long = "workflow", value_name = "ID[=WEIGHT]")]
    workflows: Vec<String>,
    /// Run the workflows as often as the traffic in this HAR file suggests.
    /// Considers every workflow unless some are chosen.
    #[arg(long, value_name = "HAR")]
    mix_from: Option<PathBuf>,
    /// Workflow input as `name=value`, read as in `hornet run`.
    #[arg(short, long = "input", value_parser = crate::parse_input)]
    inputs: Vec<(String, String)>,
    /// Rows of inputs, so that not every iteration acts as the same user: a
    /// CSV file whose header names the inputs, or a JSON array of objects.
    /// They take precedence over `--input`.
    #[arg(long, value_name = "FILE")]
    data: Option<PathBuf>,
    /// Who gets a row of the data file.
    #[arg(long, value_enum, default_value_t = DataPer::Iteration, requires = "data")]
    data_per: DataPer,
    /// Text input that differs in every iteration and every run, as
    /// `name=text` where `{}` stands for the part that differs, such as
    /// `email=user-{}@example.com` (repeatable).
    #[arg(long, value_name = "NAME=TEXT", value_parser = parse_unique)]
    unique: Vec<(String, String)>,
    /// Step that each virtual user runs only the first time, such as a login
    /// (repeatable). Later iterations use its outputs and keep the cookies.
    /// After a failed iteration the user runs it again.
    #[arg(long, value_name = "STEP")]
    once: Vec<String>,
    /// Time to wait after each step, like a user who reads and types: `2s`, or
    /// `1s-3s` for a random time in between. `list:5s-10s` sets it for one step
    /// (repeatable).
    #[arg(long, value_name = "[STEP:]TIME")]
    think_time: Vec<Think>,
    /// Send every request to this base URL instead of the OpenAPI servers.
    #[arg(long)]
    base_url: Option<String>,
    /// Also fail steps whose response does not match the OpenAPI description,
    /// as `hornet run` does. Slower, because every JSON body is read whole.
    #[arg(long)]
    schema_check: bool,
    /// Also fail responses with properties their schema does not declare.
    /// Schemas that declare none or set additionalProperties stay as they are.
    #[arg(long, requires = "schema_check")]
    no_additional_properties: bool,
    /// Virtual users running the workflow at the same time; with a rate, the
    /// most that may run at once.
    #[arg(long, default_value_t = 10)]
    vus: usize,
    /// How long to start iterations, such as `30s` or `5m`.
    #[arg(long, value_parser = parse_duration, default_value = "10s")]
    duration: Duration,
    /// Workflow iterations to start per second, instead of as many as the
    /// VUs can run.
    #[arg(long)]
    rate: Option<f64>,
    /// Change the load linearly over a time to a number of VUs (`30s:50`) or
    /// to a rate (`30s:200/s`); repeat for more stages. The first stage
    /// starts from no load.
    #[arg(long = "stage", value_name = "TIME:TARGET", conflicts_with_all = ["duration", "rate"])]
    stages: Vec<Stage>,
    /// How often to print the results of the time since, such as `10s`. By
    /// default a round time that makes 20 lines or fewer.
    #[arg(long, value_parser = parse_duration, value_name = "TIME")]
    interval: Option<Duration>,
    /// Limit to meet, such as `p95<500ms`, `errors<1%`, `rps>100` or, for one
    /// step, `login:p95<200ms` (repeatable). Metrics: p50, p95, p99, mean,
    /// max, errors, dropped, rps.
    #[arg(long = "threshold", value_name = "LIMIT")]
    thresholds: Vec<Threshold>,
    /// Longest time to wait for a response, unless the step sets a `timeout`.
    #[arg(long, value_parser = parse_duration, default_value = "60s")]
    timeout: Duration,
    /// How long iterations may go on after the end; those still running then
    /// are ended and count as failed.
    #[arg(long, value_parser = parse_duration, default_value = "30s")]
    grace: Duration,
    /// Output format.
    #[arg(long, value_enum, default_value_t = LoadFormat::Text)]
    format: LoadFormat,
    /// Also write a report with charts to this HTML file.
    #[arg(long, value_name = "FILE")]
    html: Option<PathBuf>,
    /// Share of the iterations to trace, such as `1%`. Their requests have a
    /// `traceparent` header that asks services to record them; the results name
    /// the traces of failed and slow requests.
    #[arg(long, value_name = "PERCENT", value_parser = parse_share)]
    trace_sample_rate: Option<f64>,
    /// Address of a trace in the tool that shows your traces, as in `hornet run`.
    #[arg(long, value_name = "URL", requires = "trace_sample_rate")]
    trace_url: Option<TraceUrl>,
    /// Also send the traced iterations as OpenTelemetry spans to this OTLP/HTTP
    /// address, as in `hornet run`.
    #[arg(long, value_name = "URL", requires = "trace_sample_rate")]
    otlp_endpoint: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum DataPer {
    /// Each iteration takes the next row, starting over after the last.
    Iteration,
    /// Each virtual user keeps one row.
    Vu,
    /// Each row is used once; the run ends when none is left.
    Once,
}

/// The unit is there so that `1` cannot be taken for everything.
fn parse_share(s: &str) -> Result<f64, String> {
    let percent = s.strip_suffix('%').and_then(|n| n.trim().parse().ok());
    percent
        .filter(|p| (0.0..=100.0).contains(p))
        .map(|p: f64| p / 100.0)
        .ok_or_else(|| "expected a share from 0% to 100%, such as `1%`".into())
}

fn parse_unique(s: &str) -> Result<(String, String), String> {
    let (name, text) = crate::parse_input(s)?;
    match text.contains("{}") {
        true => Ok((name, text)),
        false => Err("the text needs a `{}`, where the part that differs goes".into()),
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum LoadFormat {
    Text,
    Json,
}

pub fn run(args: LoadArgs) -> ExitCode {
    let (format, html) = (args.format, args.html.clone());
    let trace_url = args.trace_url.clone();
    // A long run should not end with a report that has nowhere to go.
    if let Some(path) = &html
        && let Err(e) = std::fs::File::create(path)
    {
        let path = path.display();
        eprintln!("{path}: error: failed to write HTML report: {e}");
        return ExitCode::from(2);
    }
    let result = tokio::runtime::Runtime::new()
        .map_err(|e| format!("failed to start: {e}"))
        .and_then(|rt| rt.block_on(load(args)));
    let (title, report) = match result {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match format {
        LoadFormat::Text => print_report(&report, trace_url.as_ref()),
        LoadFormat::Json => match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(e) => eprintln!("failed to encode report: {e}"),
        },
    }
    if let Some(path) = html {
        let page = crate::html::render_load(&title, &report, trace_url.as_ref());
        if let Err(e) = std::fs::write(&path, page) {
            let path = path.display();
            eprintln!("{path}: error: failed to write HTML report: {e}");
            return ExitCode::from(2);
        }
    }
    if report.dropped_iterations > 0 {
        eprintln!(
            "warning: {} iterations did not start in time because no VU was free; \
             raise --vus or lower the rate",
            report.dropped_iterations
        );
    }
    if report.iterations == 0 && report.interrupted_iterations > 0 && !report.stopped {
        eprintln!("warning: no iteration finished; raise --duration above the time one takes");
    }
    if report.data_used_up {
        eprintln!("the run ended early: every row of the data was used");
    }
    if report.stopped {
        ExitCode::from(130)
    } else if report.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Traced iterations that wait to be sent, before more are left out.
const WAITING_TRACES: usize = 1000;

/// The title of the Arazzo document and the results.
async fn load(args: LoadArgs) -> Result<(String, LoadReport), String> {
    let (doc, sources) = crate::open(&args.file, &reqwest::Client::new()).await?;
    let weights = match &args.mix_from {
        Some(file) => weights_from(file, &doc, &sources, &args.workflows)?,
        None => weights(&doc, &args.workflows)?,
    };
    if args.data.is_some() && !args.once.is_empty() && !matches!(args.data_per, DataPer::Vu) {
        return Err("--once with --data needs --data-per vu, so that a user stays the same".into());
    }
    let rows = args.data.as_deref().map(crate::data::read).transpose()?;
    let ids: Vec<&str> = weights.iter().map(|(id, _)| id.as_str()).collect();
    for name in crate::data::undeclared(&doc, &ids, rows.as_ref(), &args.unique) {
        eprintln!("warning: no workflow that runs declares an input `{name}`");
    }
    let workflows: Vec<LoadWorkflow> = weights
        .into_iter()
        .map(|(id, weight)| {
            let common = crate::coerce_inputs(&doc, &id, &args.inputs);
            LoadWorkflow {
                inputs: match &rows {
                    Some(rows) => rows.inputs(&doc, &id, &common),
                    None => vec![common.into()],
                },
                id,
                weight,
            }
        })
        .collect();
    let profile = if args.stages.is_empty() {
        let target = args.rate.map_or(Target::Vus(args.vus), Target::Rate);
        Profile::constant(target, args.duration)?
    } else {
        Profile::stages(&args.stages)?
    };
    let vus = profile.max_vus().unwrap_or(args.vus);
    let rows_used = workflows.first().map_or(0, |w| w.inputs.len());
    if rows.is_some() && !matches!(args.data_per, DataPer::Once) && rows_used < vus {
        eprintln!(
            "warning: {vus} virtual users share {rows_used} rows of data, \
             so several may act as the same user at once"
        );
    }
    // Only an explicit share makes this command trace, so `OTEL_*` variables
    // alone do not add to the load.
    let exporter = match args.trace_sample_rate {
        Some(_) => crate::exporter(args.otlp_endpoint.as_deref())?,
        None => None,
    };
    let (finished, sending) = match exporter {
        Some(e) => {
            let (finished, reports) = mpsc::channel(WAITING_TRACES);
            (Some(finished), Some(tokio::spawn(e.stream(reports))))
        }
        None => (None, None),
    };
    let trace = args
        .trace_sample_rate
        .map(|share| LoadTracing { share, finished });
    let opts = LoadOptions {
        vus,
        profile,
        timeout: args.timeout,
        grace: args.grace,
        thresholds: args.thresholds,
        assign: match args.data_per {
            DataPer::Iteration => Assign::Iteration,
            DataPer::Vu => Assign::Vu,
            DataPer::Once => Assign::Once,
        },
        unique: args.unique,
        once: args.once,
        think: args.think_time,
        interval: args.interval,
        on_interval: Some(match args.format {
            LoadFormat::Text => |i| print!("{}", interval_line(i)),
            // Progress only: the report has the same numbers.
            LoadFormat::Json => |i| eprint!("{}", interval_line(i)),
        }),
        base_url: args.base_url,
        no_proxy: false,
        schema_check: crate::schema_check(args.schema_check, args.no_additional_properties),
        trace,
    };
    let stop = crate::stop_signal().map_err(|e| e.to_string())?;
    let title = doc.info.title.clone();
    let report = run_load(doc, sources, workflows, &opts, stop).await?;
    if let Some(sending) = sending {
        // Nothing more comes, so the rest is sent.
        drop(opts);
        if let Err(e) = sending.await.map_err(|e| e.to_string())? {
            eprintln!("warning: {e}");
        }
        if report.traces_left_out > 0 {
            eprintln!(
                "warning: {} traced iterations were not sent as spans, because they came \
                 faster than the receiver took them; lower --trace-sample-rate",
                report.traces_left_out
            );
        }
    }
    Ok((title, report))
}

/// Reads `id` and `id=weight` arguments.
fn weights(doc: &ArazzoDocument, args: &[String]) -> Result<Vec<(String, f64)>, String> {
    if args.is_empty() {
        return match doc.workflows.as_slice() {
            [one] => Ok(vec![(one.workflow_id.clone(), 1.0)]),
            _ => Err("choose workflows with --workflow, or give --mix-from".into()),
        };
    }
    let mut out: Vec<(String, f64)> = Vec::new();
    for arg in args {
        let (id, weight) = match arg.rsplit_once('=') {
            Some((id, weight)) if doc.workflow(arg).is_none() => {
                let weight = weight.parse();
                (
                    id,
                    weight.map_err(|_| format!("invalid weight in `{arg}`"))?,
                )
            }
            _ => (arg.as_str(), 1.0),
        };
        if doc.workflow(id).is_none() {
            return Err(format!("no workflow with workflowId `{id}`"));
        }
        if out.iter().any(|(o, _)| o == id) {
            return Err(format!("workflow `{id}` is given twice"));
        }
        out.push((id.to_string(), weight));
    }
    Ok(out)
}

/// Estimates weights from captured traffic and shows on stderr how close the
/// workflows come to it.
fn weights_from(
    file: &Path,
    doc: &ArazzoDocument,
    sources: &Sources,
    ids: &[String],
) -> Result<Vec<(String, f64)>, String> {
    let fail = |e: String| format!("{}: {e}", file.display());
    let ids: Vec<&str> = if ids.is_empty() {
        let all = doc.workflows.iter();
        all.map(|w| w.workflow_id.as_str()).collect()
    } else {
        ids.iter().map(String::as_str).collect()
    };
    if let Some(id) = ids.iter().find(|id| doc.workflow(id).is_none()) {
        return Err(format!(
            "no workflow with workflowId `{id}` (--mix-from sets the weights)"
        ));
    }
    let text = std::fs::read_to_string(file).map_err(|e| fail(e.to_string()))?;
    let har = parse_har(&text).map_err(|e| fail(e.to_string()))?;
    let mix = captured_mix(doc, sources, &ids, &har).map_err(fail)?;
    let total: f64 = mix.weights.iter().map(|(_, w)| w).sum();
    eprintln!("workflows by the traffic in {}:", file.display());
    for (id, weight) in &mix.weights {
        eprintln!("  {id}: {:.1}%", weight * 100.0 / total);
    }
    eprintln!("requests, captured -> planned:");
    for o in &mix.operations {
        eprintln!("  {}: {:.1}% -> {:.1}%", o.operation, o.captured, o.planned);
    }
    if mix.unmatched > 0 {
        eprintln!(
            "ignored {} requests that are not in the OpenAPI descriptions",
            mix.unmatched
        );
    }
    Ok(mix.weights)
}

/// A line of the table of results over time, with its header before the first.
fn interval_line(i: &Interval) -> String {
    let mut line = String::new();
    if i.from == 0.0 {
        let load = if i.rate.is_some() {
            "  target/s  started/s"
        } else {
            "       VUs"
        };
        line = format!(
            "{:>8}{load}{:>12}{:>10}{:>10}{:>10}{:>8}  slowest step by p95\n",
            "until", "requests/s", "p50 ms", "p95 ms", "p99 ms", "failed"
        );
    }
    line += &format!("{:>7.1}s", i.to);
    line += &match (i.rate, i.started_per_second) {
        (Some(rate), Some(started)) => format!("{rate:>10.1}{started:>11.1}"),
        _ => format!("{:>10.1}", i.vus.unwrap_or_default()),
    };
    line += &format!("{:>12.0}", i.requests_per_second);
    match &i.latency {
        Some(l) => line += &format!("{:>10.2}{:>10.2}{:>10.2}", l.p50, l.p95, l.p99),
        None => line += &format!("{:>10}{:>10}{:>10}", "-", "-", "-"),
    }
    line += &format!("{:>8}", i.failed);
    if let Some((id, s)) = i.slowest_step() {
        line += &format!("  {id} ({:.2} ms)", s.latency.p95);
    }
    line + "\n"
}

fn print_report(r: &LoadReport, trace_url: Option<&TraceUrl>) {
    if r.stopped {
        println!(
            "stopped before the end; {} iterations under way are not counted",
            r.interrupted_iterations
        );
    } else if r.interrupted_iterations > 0 {
        println!(
            "{} iterations were between steps at the end and are not counted",
            r.interrupted_iterations
        );
    }
    println!(
        "{} iterations in {:.1} s, {} failed, {} dropped",
        r.iterations, r.seconds, r.failed_iterations, r.dropped_iterations
    );
    for (id, w) in &r.workflows {
        println!("  {id}: {} iterations, {} failed", w.iterations, w.failed);
    }
    println!(
        "  {} requests, {:.0} per second",
        r.requests, r.requests_per_second
    );
    let times = |l: &Latency| {
        format!(
            "p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, max {:.2} ms",
            l.p50, l.p95, l.p99, l.max
        )
    };
    if r.resent_requests > 0 {
        println!(
            "  {} requests sent again after their connection closed",
            r.resent_requests
        );
    }
    println!("  all steps: {}", times(&r.latency));
    if let Some(l) = r.passed_latency.as_ref().filter(|l| l.count < r.requests) {
        println!("    passed only: {}", times(l));
    }
    let phases = Timings::NAMES.into_iter().zip(r.phases.all());
    let phases: Vec<String> = phases
        .filter_map(|(name, l)| Some(format!("{name} {:.2} ms", l?.p95)))
        .collect();
    if !phases.is_empty() {
        println!("    p95 by phase: {}", phases.join(", "));
    }
    if let Some(l) = &r.phases.tcp {
        println!("    {} requests opened a connection", l.count);
    }
    for (id, s) in &r.steps {
        println!("  {id}: {}, {} failed", times(&s.latency), s.failed);
        if let Some(t) = s.slowest_traces.first() {
            let trace = crate::trace_text(&t.span, trace_url);
            println!("    slowest traced: {:.2} ms, {trace}", t.ms);
        }
        if s.failed > 0 {
            if let Some(l) = &s.passed_latency {
                println!("    passed only: {}", times(l));
            }
            let codes = s.status_codes.iter();
            let codes: Vec<String> = codes.map(|(code, n)| format!("{n} x {code}")).collect();
            if !codes.is_empty() {
                println!("    status codes: {}", codes.join(", "));
            }
        }
    }
    for t in &r.thresholds {
        let mark = if t.passed { "✓" } else { "✗" };
        match t.actual {
            Some(a) => println!("  {mark} {} (was {a:.2}{})", t.threshold, t.unit),
            None => println!("  {mark} {} (no requests)", t.threshold),
        }
    }
    for (message, n) in &r.errors {
        println!("  {n} x {message}");
        if let Some(example) = r.error_examples.get(message) {
            println!("    for example: {example}");
        }
        if let Some(e) = r.error_samples.get(message).and_then(|s| s.first()) {
            crate::print_body(e, "    ");
        }
        if let Some(span) = r.error_traces.get(message).and_then(|t| t.first()) {
            println!("    trace: {}", crate::trace_text(span, trace_url));
        }
    }
}
