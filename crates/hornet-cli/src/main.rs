mod junit;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use hornet_core::model::SourceType;
use hornet_core::{
    ArazzoDocument, Diagnostic, RunOptions, Sources, WorkflowReport, has_errors, load_file,
    run_workflow, validate,
};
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
    /// Run workflows against the APIs their source descriptions describe.
    Run {
        /// Arazzo file (YAML or JSON).
        file: PathBuf,
        /// Workflow to run (repeatable). Runs every workflow when omitted.
        #[arg(short, long = "workflow")]
        workflows: Vec<String>,
        /// Workflow input as `name=value`; the value is read as JSON when it
        /// parses, otherwise as a string.
        #[arg(short, long = "input", value_parser = parse_input)]
        inputs: Vec<(String, serde_json::Value)>,
        /// Send every request to this base URL instead of the OpenAPI servers.
        #[arg(long)]
        base_url: Option<String>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = RunFormat::Text)]
        format: RunFormat,
        /// Also write the JUnit XML report to this file.
        #[arg(long, value_name = "FILE")]
        junit: Option<PathBuf>,
    },
}

fn parse_input(s: &str) -> Result<(String, serde_json::Value), String> {
    let (k, v) = s.split_once('=').ok_or("expected name=value")?;
    let value = serde_json::from_str(v).unwrap_or_else(|_| v.into());
    Ok((k.to_string(), value))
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
        Command::Run {
            file,
            workflows,
            inputs,
            base_url,
            format,
            junit,
        } => {
            let runtime = match tokio::runtime::Runtime::new() {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("failed to start: {e}");
                    return ExitCode::from(2);
                }
            };
            let inputs = inputs.into_iter().collect();
            runtime.block_on(run(&file, &workflows, inputs, base_url, format, junit))
        }
    }
}

async fn run(
    file: &std::path::Path,
    workflows: &[String],
    inputs: serde_json::Map<String, serde_json::Value>,
    base_url: Option<String>,
    format: RunFormat,
    junit_file: Option<PathBuf>,
) -> ExitCode {
    let doc = match load_file(file) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{}: error: {e}", file.display());
            return ExitCode::from(2);
        }
    };
    let diagnostics = validate(&doc);
    if has_errors(&diagnostics) {
        for d in &diagnostics {
            eprintln!("{}: {d}", file.display());
        }
        return ExitCode::from(2);
    }
    let opts = RunOptions {
        base_url,
        client: reqwest::Client::new(),
    };
    let base_dir = file.parent().unwrap_or(std::path::Path::new("."));
    let (mut sources, errors) = Sources::load_files(&doc, base_dir);
    if let Err(e) = fetch_remote(&doc, &mut sources, &opts.client).await {
        eprintln!("{e}");
        return ExitCode::from(2);
    }
    if let Some(e) = errors.first() {
        eprintln!("{e}");
        return ExitCode::from(2);
    }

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
        let report = run_workflow(&doc, &sources, id, inputs.clone().into(), &opts).await;
        if let RunFormat::Text = format {
            print_report(&report, "");
        }
        reports.push(report);
    }
    match format {
        RunFormat::Json => match serde_json::to_string_pretty(&reports) {
            Ok(json) => println!("{json}"),
            Err(e) => eprintln!("failed to encode report: {e}"),
        },
        RunFormat::Junit => print!("{}", junit::render(&reports)),
        RunFormat::Text => {}
    }
    if let Some(path) = junit_file
        && let Err(e) = std::fs::write(&path, junit::render(&reports))
    {
        eprintln!(
            "{}: error: failed to write JUnit report: {e}",
            path.display()
        );
        return ExitCode::from(2);
    }
    if reports.iter().all(|r| r.passed) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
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

fn print_report(r: &WorkflowReport, indent: &str) {
    let mark = |ok: bool| if ok { "✓" } else { "✗" };
    println!("{indent}{} {}", mark(r.passed), r.workflow_id);
    for s in &r.steps {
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
            print_report(w, &format!("{indent}    "));
        }
        for c in s.criteria.iter().filter(|c| !c.passed) {
            match &c.error {
                Some(e) => println!("{indent}      criterion `{}`: {e}", c.condition),
                None => println!("{indent}      criterion failed: {}", c.condition),
            }
        }
        if let Some(e) = &s.error {
            println!("{indent}      error: {e}");
        }
    }
    if let Some(t) = &r.transferred_to {
        println!("{indent}  → goto workflow {}", t.workflow_id);
        print_report(t, &format!("{indent}    "));
    }
    if let Some(e) = &r.error {
        println!("{indent}  error: {e}");
    }
    for (k, v) in &r.outputs {
        println!("{indent}  output {k} = {v}");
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
