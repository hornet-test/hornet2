use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use hornet_core::{Diagnostic, has_errors, load_file, validate};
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
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Json,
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
