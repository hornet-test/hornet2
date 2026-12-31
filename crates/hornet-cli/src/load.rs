//! `hornet load`: load testing with the workflows `hornet run` uses.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, ValueEnum};
use hornet_core::load::Latency;
use hornet_core::{LoadOptions, LoadReport, Threshold, run_load};

#[derive(Args)]
pub struct LoadArgs {
    /// Arazzo file (YAML or JSON).
    file: PathBuf,
    /// Workflow to run.
    #[arg(short, long)]
    workflow: String,
    /// Workflow input as `name=value`, read as in `hornet run`.
    #[arg(short, long = "input", value_parser = crate::parse_input)]
    inputs: Vec<(String, String)>,
    /// Send every request to this base URL instead of the OpenAPI servers.
    #[arg(long)]
    base_url: Option<String>,
    /// Virtual users running the workflow at the same time.
    #[arg(long, default_value_t = 10)]
    vus: usize,
    /// How long to start iterations, in seconds.
    #[arg(long, value_name = "SECONDS", default_value_t = 10)]
    duration: u64,
    /// Workflow iterations to start per second, instead of as many as the
    /// VUs can run.
    #[arg(long)]
    rate: Option<f64>,
    /// Limit to meet, such as `p95<500ms`, `errors<1%`, `rps>100` or, for one
    /// step, `login:p95<200ms` (repeatable). Metrics: p50, p95, p99, mean,
    /// max, errors, dropped, rps.
    #[arg(long = "threshold", value_name = "LIMIT")]
    thresholds: Vec<Threshold>,
    /// Output format.
    #[arg(long, value_enum, default_value_t = LoadFormat::Text)]
    format: LoadFormat,
}

#[derive(Clone, Copy, ValueEnum)]
enum LoadFormat {
    Text,
    Json,
}

pub fn run(args: LoadArgs) -> ExitCode {
    let format = args.format;
    let result = tokio::runtime::Runtime::new()
        .map_err(|e| format!("failed to start: {e}"))
        .and_then(|rt| rt.block_on(load(args)));
    let report = match result {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match format {
        LoadFormat::Text => print_report(&report),
        LoadFormat::Json => match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(e) => eprintln!("failed to encode report: {e}"),
        },
    }
    if report.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn load(args: LoadArgs) -> Result<LoadReport, String> {
    let (doc, sources) = crate::open(&args.file, &reqwest::Client::new()).await?;
    if doc.workflow(&args.workflow).is_none() {
        return Err(format!("no workflow with workflowId `{}`", args.workflow));
    }
    let inputs = crate::coerce_inputs(&doc, &args.workflow, &args.inputs);
    let opts = LoadOptions {
        vus: args.vus,
        duration: Duration::from_secs(args.duration),
        rate: args.rate,
        thresholds: args.thresholds,
        base_url: args.base_url,
        no_proxy: false,
    };
    run_load(doc, sources, &args.workflow, inputs.into(), &opts).await
}

fn print_report(r: &LoadReport) {
    println!(
        "{}: {} iterations in {:.1} s, {} failed, {} dropped",
        r.workflow_id, r.iterations, r.seconds, r.failed_iterations, r.dropped_iterations
    );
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
    println!("  all steps: {}", times(&r.latency));
    for (id, s) in &r.steps {
        println!("  {id}: {}, {} failed", times(&s.latency), s.failed);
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
    }
}
