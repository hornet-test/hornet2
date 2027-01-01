mod curl;
mod data;
mod html;
mod import;
mod junit;
mod load;
mod otlp;
mod record;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use hornet_core::har::{Exchange, Masker, to_har};
use hornet_core::model::SourceType;
use hornet_core::profile::parse_duration;
use hornet_core::timing::client_builder;
use hornet_core::{
    ArazzoDocument, Diagnostic, RunOptions, SchemaCheck, Sources, SpanContext, WorkflowReport,
    has_errors, load_file, run_workflow, validate,
};
use otlp::Exporter;
use serde::Serialize;

/// hornet: run Arazzo workflows as API tests.
#[derive(Parser)]
#[command(name = "hornet", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check Arazzo descriptions against the specification.
    Validate {
        /// Arazzo files (YAML or JSON).
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Text)]
        format: Format,
        /// Treat warnings as errors.
        #[arg(long)]
        strict: bool,
    },
    /// Turn captured traffic into an Arazzo workflow.
    Import {
        #[command(subcommand)]
        command: ImportCommand,
    },
    /// Record traffic through a local proxy and turn it into a workflow.
    ///
    /// Point the client at the address `record` listens on; requests are
    /// passed on to the target. Ctrl-C stops recording and writes the files.
    Record(record::Args),
    /// Run workflows against the APIs their source descriptions describe.
    Run {
        /// Arazzo file (YAML or JSON).
        file: PathBuf,
        /// Workflow to run (repeatable). Runs every workflow when omitted.
        #[arg(short, long = "workflow")]
        workflows: Vec<String>,
        /// Workflow input as `name=value`; the value is read as JSON when it
        /// parses, unless the workflow declares that input as a string.
        #[arg(short, long = "input", value_parser = parse_input)]
        inputs: Vec<(String, String)>,
        /// Send every request to this base URL instead of the OpenAPI servers.
        #[arg(long)]
        base_url: Option<String>,
        /// Do not compare responses with the content types and schemas in the
        /// OpenAPI description.
        #[arg(long)]
        no_schema_check: bool,
        /// Also fail responses with properties their schema does not declare.
        /// Schemas that declare none or set additionalProperties stay as they are.
        #[arg(long, conflicts_with = "no_schema_check")]
        no_additional_properties: bool,
        /// Longest time to wait for a response, unless the step sets a `timeout`.
        #[arg(long, value_parser = parse_duration, default_value = "60s")]
        timeout: Duration,
        /// Do not send a `traceparent` header. Without this option every
        /// request has one, so that the traces of the services it reached can
        /// be found by the trace id in the results.
        #[arg(long)]
        no_traceparent: bool,
        /// Output format.
        #[arg(long, value_enum, default_value_t = RunFormat::Text)]
        format: RunFormat,
        /// Also write the JUnit XML report to this file.
        #[arg(long, value_name = "FILE")]
        junit: Option<PathBuf>,
        /// Also write every request and response to this HAR file, with
        /// credentials masked.
        #[arg(long, value_name = "FILE")]
        har: Option<PathBuf>,
        /// Also write a report to this HTML file: a single file with every
        /// step, request and response, with credentials masked.
        #[arg(long, value_name = "FILE")]
        html: Option<PathBuf>,
        /// Address of a trace in the tool that shows your traces, such as
        /// `http://localhost:16686/trace/{traceId}`, to link to from the
        /// results. `{spanId}` stands for the span of the request.
        #[arg(long, value_name = "URL")]
        trace_url: Option<TraceUrl>,
        /// Also send the results as OpenTelemetry spans to this OTLP/HTTP
        /// address, such as `http://localhost:4318`. Without it, they go where
        /// OTEL_EXPORTER_OTLP_ENDPOINT says, if it is set.
        #[arg(long, value_name = "URL", conflicts_with = "no_traceparent")]
        otlp_endpoint: Option<String>,
    },
    /// Run workflows repeatedly to put load on an API.
    Load(Box<load::LoadArgs>),
}

#[derive(Subcommand)]
enum ImportCommand {
    /// Turn a HAR capture into an Arazzo workflow and its OpenAPI description.
    Har {
        /// HAR file (JSON).
        file: PathBuf,
        /// Arazzo file to write.
        #[arg(short, long)]
        output: PathBuf,
        /// OpenAPI description to reuse for matching requests.
        #[arg(long)]
        openapi: Option<PathBuf>,
        /// Keep only requests to this origin (repeatable).
        #[arg(long)]
        origin: Vec<String>,
        /// Workflow id to use.
        #[arg(long)]
        workflow_id: Option<String>,
        /// Keep every HTML page view as a step, for example to load test them.
        #[arg(long)]
        keep_pages: bool,
        /// Overwrite existing output files.
        #[arg(long)]
        force: bool,
    },
}

fn schema_check(on: bool, strict: bool) -> SchemaCheck {
    match (on, strict) {
        (false, _) => SchemaCheck::Off,
        (true, false) => SchemaCheck::On,
        (true, true) => SchemaCheck::Strict,
    }
}

/// Where traces can be seen, with `{traceId}` in place of the id.
#[derive(Clone)]
struct TraceUrl(String);

impl std::str::FromStr for TraceUrl {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if !(s.starts_with("http://") || s.starts_with("https://")) {
            return Err("expected an http or https URL".into());
        }
        match s.contains("{traceId}") {
            true => Ok(TraceUrl(s.into())),
            false => Err("the URL needs a `{traceId}`, where the trace id goes".into()),
        }
    }
}

/// The address of a trace or, without one, its id.
fn trace_text(span: &SpanContext, url: Option<&TraceUrl>) -> String {
    url.map_or(span.trace_id.to_string(), |url| url.of(span))
}

impl TraceUrl {
    fn of(&self, span: &SpanContext) -> String {
        self.0
            .replace("{traceId}", &span.trace_id.to_string())
            .replace("{spanId}", &span.span_id.to_string())
    }
}

/// What sends spans to `endpoint` or to where the environment says. Only the
/// endpoint the user gave has to be right.
fn exporter(endpoint: Option<&str>) -> Result<Option<Exporter>, String> {
    match Exporter::new(endpoint, |name| std::env::var(name).ok()) {
        Err(e) if endpoint.is_none() => {
            eprintln!("warning: no spans are sent: {e}");
            Ok(None)
        }
        result => result,
    }
}

/// How `run` shows its results.
struct Output {
    format: RunFormat,
    junit: Option<PathBuf>,
    har: Option<PathBuf>,
    html: Option<PathBuf>,
    trace_url: Option<TraceUrl>,
    exporter: Option<Exporter>,
}

fn parse_input(s: &str) -> Result<(String, String), String> {
    let (k, v) = s.split_once('=').ok_or("expected name=value")?;
    Ok((k.to_string(), v.to_string()))
}

/// Completes on Ctrl-C, or on SIGTERM as CI jobs and `kill` send it.
fn stop_signal() -> std::io::Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        })
    }
    #[cfg(not(unix))]
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum RunFormat {
    Text,
    Json,
    /// JUnit XML, one test suite per workflow and one test case per step.
    Junit,
}

#[derive(Serialize)]
struct FileReport {
    file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parse_error: Option<String>,
    diagnostics: Vec<Diagnostic>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Validate {
            files,
            format,
            strict,
        } => run_validate(&files, format, strict),
        Command::Load(args) => load::run(*args),
        Command::Import { command } => match command {
            ImportCommand::Har {
                file,
                output,
                openapi,
                origin,
                workflow_id,
                keep_pages,
                force,
            } => import::run(
                &file,
                &import::Options {
                    output: &output,
                    openapi: openapi.as_deref(),
                    origins: origin,
                    workflow_id,
                    keep_pages,
                    force,
                },
            ),
        },
        Command::Record(args) => record::run(args),
        Command::Run {
            file,
            workflows,
            inputs,
            base_url,
            no_schema_check,
            no_additional_properties,
            timeout,
            no_traceparent,
            format,
            junit,
            har,
            html,
            trace_url,
            otlp_endpoint,
        } => {
            let exporter = match exporter(otlp_endpoint.as_deref()) {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::from(2);
                }
            };
            let client = client_builder()
                .and_then(|b| b.timeout(timeout).build().map_err(|e| e.to_string()));
            let client = match client {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("failed to start: {e}");
                    return ExitCode::from(2);
                }
            };
            let opts = RunOptions {
                base_url,
                client,
                no_proxy: false,
                timeout: Some(timeout),
                schema_check: schema_check(!no_schema_check, no_additional_properties),
                exchanges: (har.is_some() || html.is_some()).then(Default::default),
                traceparent: !no_traceparent,
                keep_failed: true,
            };
            let output = Output {
                format,
                junit,
                har,
                html,
                trace_url,
                exporter,
            };
            let runtime = match tokio::runtime::Runtime::new() {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("failed to start: {e}");
                    return ExitCode::from(2);
                }
            };
            runtime.block_on(run(&file, &workflows, inputs, opts, output))
        }
    }
}

async fn run(
    file: &std::path::Path,
    workflows: &[String],
    inputs: Vec<(String, String)>,
    opts: RunOptions,
    output: Output,
) -> ExitCode {
    let (doc, sources) = match open(file, &opts.client).await {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    let ids: Vec<&str> = if workflows.is_empty() {
        doc.workflows
            .iter()
            .map(|w| w.workflow_id.as_str())
            .collect()
    } else {
        workflows.iter().map(String::as_str).collect()
    };
    let mut reports = Vec::new();
    for id in ids {
        let workflow_inputs = coerce_inputs(&doc, id, &inputs);
        let report = run_workflow(&doc, &sources, id, workflow_inputs.into(), &opts).await;
        if let RunFormat::Text = output.format {
            print_report(&report, "", output.trace_url.as_ref());
        }
        reports.push(report);
    }
    match output.format {
        RunFormat::Json => match serde_json::to_string_pretty(&reports) {
            Ok(json) => println!("{json}"),
            Err(e) => eprintln!("failed to encode report: {e}"),
        },
        RunFormat::Junit => print!("{}", junit::render(&reports)),
        RunFormat::Text => {}
    }
    // The results stand whether or not the spans arrive.
    if let Some(exporter) = &output.exporter
        && let Err(e) = exporter.export(&reports).await
    {
        eprintln!("warning: {e}");
    }
    if let Err(e) = write_files(&output, &doc.info.title, &reports, &opts) {
        eprintln!("{e}");
        return ExitCode::from(2);
    }
    if reports.iter().all(|r| r.passed) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Writes the report files that were asked for.
fn write_files(
    output: &Output,
    title: &str,
    reports: &[WorkflowReport],
    opts: &RunOptions,
) -> Result<(), String> {
    let write = |path: &PathBuf, what: &str, text: String| {
        std::fs::write(path, text)
            .map_err(|e| format!("{}: error: failed to write {what}: {e}", path.display()))
    };
    if let Some(path) = &output.junit {
        write(path, "JUnit report", junit::render(reports))?;
    }
    let Some(all) = &opts.exchanges else {
        return Ok(());
    };
    let all = all.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(path) = &output.har {
        write(path, "HAR", format!("{:#}\n", to_har(&all)))?;
    }
    if let Some(path) = &output.html {
        let page = html::render_run(title, reports, &all, output.trace_url.as_ref());
        write(path, "HTML report", page)?;
    }
    Ok(())
}

/// Loads and validates an Arazzo file and the sources it describes.
async fn open(
    file: &std::path::Path,
    client: &reqwest::Client,
) -> Result<(ArazzoDocument, Sources), String> {
    let doc = load_file(file).map_err(|e| format!("{}: error: {e}", file.display()))?;
    let diagnostics = validate(&doc);
    if has_errors(&diagnostics) {
        let lines: Vec<String> = diagnostics
            .iter()
            .map(|d| format!("{}: {d}", file.display()))
            .collect();
        return Err(lines.join("\n"));
    }
    let base_dir = file.parent().unwrap_or(std::path::Path::new("."));
    let (mut sources, errors) = Sources::load_files(&doc, base_dir);
    fetch_remote(&doc, &mut sources, client).await?;
    match errors.first() {
        Some(e) => Err(e.to_string()),
        None => Ok((doc, sources)),
    }
}

/// Downloads OpenAPI source descriptions given as http(s) URLs.
async fn fetch_remote(
    doc: &ArazzoDocument,
    sources: &mut Sources,
    client: &reqwest::Client,
) -> Result<(), String> {
    for sd in &doc.source_descriptions {
        let is_openapi = matches!(sd.source_type, None | Some(SourceType::Openapi));
        if !is_openapi || !(sd.url.starts_with("http://") || sd.url.starts_with("https://")) {
            continue;
        }
        let fail = |e: String| format!("source description `{}` ({}): {e}", sd.name, sd.url);
        let resp = client
            .get(&sd.url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| fail(e.to_string()))?;
        let text = resp.text().await.map_err(|e| fail(e.to_string()))?;
        let value = serde_yaml_ng::from_str(&text).map_err(|e| fail(e.to_string()))?;
        sources.insert(sd.name.clone(), value);
    }
    Ok(())
}

fn print_report(r: &WorkflowReport, indent: &str, trace_url: Option<&TraceUrl>) {
    let mark = |ok: bool| if ok { "✓" } else { "✗" };
    println!("{indent}{} {}", mark(r.passed), r.workflow_id);
    for (i, s) in r.steps.iter().enumerate() {
        let request = match (&s.method, &s.url, s.status_code) {
            (Some(m), Some(u), Some(c)) => format!(" {m} {u} → {c}"),
            (Some(m), Some(u), None) => format!(" {m} {u}"),
            _ => String::new(),
        };
        println!(
            "{indent}  {} {}{request} ({} ms)",
            mark(s.passed),
            s.step_id,
            s.duration_ms
        );
        if let Some(w) = &s.workflow {
            print_report(w, &format!("{indent}    "), trace_url);
        }
        for c in s.criteria.iter().filter(|c| !c.passed) {
            match &c.error {
                Some(e) => println!("{indent}      criterion `{}`: {e}", c.condition),
                None => println!(
                    "{indent}      criterion failed: {}{}",
                    c.condition,
                    c.actual_suffix()
                ),
            }
        }
        if let Some(e) = &s.error {
            println!("{indent}      error: {e}");
        }
        // Of a step that is tried again only the last response is of interest.
        let again = r.steps.get(i + 1).is_some_and(|n| n.step_id == s.step_id);
        if let (false, Some(e)) = (again, &s.failed_exchange) {
            print_body(e, &format!("{indent}      "));
        }
        if let (false, Some(span)) = (s.passed, &s.span) {
            println!("{indent}      trace: {}", trace_text(span, trace_url));
        }
    }
    if let Some(t) = &r.transferred_to {
        println!("{indent}  → goto workflow {}", t.workflow_id);
        print_report(t, &format!("{indent}    "), trace_url);
    }
    if let Some(e) = &r.error {
        println!("{indent}  error: {e}");
    }
    for (k, v) in &r.outputs {
        println!("{indent}  output {k} = {v}");
    }
}

/// How much of a response body goes to the terminal; reports have more.
const MAX_LINES: usize = 10;
const MAX_LINE: usize = 500;

/// Prints the start of the response to a failed request, without credentials.
fn print_body(e: &Exchange, indent: &str) {
    let content = &Masker::new([e]).entry(e)["response"]["content"];
    let Some(text) = content["text"].as_str() else {
        return;
    };
    if content["encoding"] == "base64" {
        return;
    }
    println!("{indent}response body:");
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    for line in lines.by_ref().take(MAX_LINES) {
        // A body must not control the terminal or the CI system that reads it.
        let mut chars = line.chars().filter(|c| !c.is_control());
        let start: String = chars.by_ref().take(MAX_LINE).collect();
        let more = if chars.next().is_some() { "…" } else { "" };
        println!("{indent}| {start}{more}");
    }
    if lines.next().is_some() {
        println!("{indent}| …");
    }
}

fn run_validate(files: &[PathBuf], format: Format, strict: bool) -> ExitCode {
    let mut failed = false;
    let mut reports = Vec::new();
    for file in files {
        let name = file.display().to_string();
        let report = match load_file(file) {
            Ok(doc) => {
                let diagnostics = validate(&doc);
                failed |= has_errors(&diagnostics) || (strict && !diagnostics.is_empty());
                FileReport {
                    file: name,
                    parse_error: None,
                    diagnostics,
                }
            }
            Err(e) => {
                failed = true;
                FileReport {
                    file: name,
                    parse_error: Some(e.to_string()),
                    diagnostics: Vec::new(),
                }
            }
        };
        reports.push(report);
    }

    match format {
        Format::Json => match serde_json::to_string_pretty(&reports) {
            Ok(json) => println!("{json}"),
            Err(e) => {
                eprintln!("failed to encode report: {e}");
                return ExitCode::from(2);
            }
        },
        Format::Text => {
            for r in &reports {
                if let Some(e) = &r.parse_error {
                    println!("{}: error: {e}", r.file);
                } else if r.diagnostics.is_empty() {
                    println!("{}: ok", r.file);
                } else {
                    for d in &r.diagnostics {
                        println!("{}: {d}", r.file);
                    }
                }
            }
        }
    }

    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
/// Reads CLI inputs as JSON unless the workflow declares the input as a
/// string, in which case the text is kept verbatim.
fn coerce_inputs(
    doc: &ArazzoDocument,
    workflow_id: &str,
    raw: &[(String, String)],
) -> serde_json::Map<String, serde_json::Value> {
    let schema = doc.workflow(workflow_id).and_then(|w| w.inputs.as_ref());
    let mut out = serde_json::Map::new();
    for (name, text) in raw {
        let declared = schema
            .and_then(|s| s.get("properties"))
            .and_then(|p| p.get(name))
            .and_then(|s| s.get("type"));
        let is_string = match declared {
            Some(serde_json::Value::String(t)) => t == "string",
            Some(serde_json::Value::Array(types)) => {
                types.iter().any(|t| t.as_str() == Some("string"))
            }
            _ => false,
        };
        let value = if is_string {
            serde_json::Value::String(text.clone())
        } else {
            serde_json::from_str(text).unwrap_or_else(|_| serde_json::Value::String(text.clone()))
        };
        out.insert(name.clone(), value);
    }
    out
}
