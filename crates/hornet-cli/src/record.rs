//! `hornet record`: run the recording proxy, then write what it saw.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use hornet_core::har::{to_har, to_unmasked_har};
use hornet_core::import::parse_har;
use hornet_core::record::{parse_target, record};
use reqwest::Url;

use crate::import;

#[derive(clap::Args)]
pub struct Args {
    /// API to pass requests on to, such as `https://api.example.com`.
    #[arg(long, value_parser = parse_target)]
    target: Url,
    /// Address to listen on; port 0 picks a free one.
    #[arg(long, default_value = "127.0.0.1:4010", value_name = "HOST:PORT")]
    listen: String,
    /// Arazzo file to write, with the OpenAPI description next to it.
    #[arg(short, long, required_unless_present = "har")]
    output: Option<PathBuf>,
    /// HAR file to write, with credentials masked.
    #[arg(long, value_name = "FILE")]
    har: Option<PathBuf>,
    /// OpenAPI description to reuse for matching requests.
    #[arg(long, requires = "output")]
    openapi: Option<PathBuf>,
    /// Workflow id to use.
    #[arg(long, requires = "output")]
    workflow_id: Option<String>,
    /// Overwrite existing output files.
    #[arg(long)]
    force: bool,
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("error: {msg}");
    ExitCode::from(2)
}

pub fn run(args: Args) -> ExitCode {
    // Find out now, not after a recording session.
    let mut outputs: Vec<PathBuf> = args.output.iter().chain(&args.har).cloned().collect();
    if let Some(output) = &args.output {
        let api = format!("{}.openapi.yaml", import::output_stem(output));
        outputs.push(output.with_file_name(api));
        if args
            .har
            .as_ref()
            .is_some_and(|h| import::same_file(h, output))
        {
            return fail("-o and --har name the same file");
        }
    }
    for path in &outputs {
        let is_input = |p: &PathBuf| import::same_file(p, path);
        if !args.force && path.exists() && !args.openapi.as_ref().is_some_and(is_input) {
            let path = path.display();
            return fail(format!("{path} already exists (use --force to overwrite)"));
        }
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
        if dir.is_some_and(|d| !d.is_dir()) {
            return fail(format!("no directory for {}", path.display()));
        }
    }
    if let Some(path) = args.openapi.as_ref().filter(|p| !p.is_file()) {
        return fail(format!("{}: no such file", path.display()));
    }

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let recorded = runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(&args.listen)
            .await
            .map_err(|e| format!("cannot listen on {}: {e}", args.listen))?;
        let address = listener.local_addr().map_err(|e| e.to_string())?;
        // Registered before the address is announced, so that a stop right
        // after it still writes the files.
        let stop = stop_signal().map_err(|e| e.to_string())?;
        let target = args.target.origin().ascii_serialization();
        eprintln!("recording {target} at http://{address}");
        eprintln!("Ctrl-C stops recording and writes the files");
        record(listener, args.target.clone(), stop).await
    });
    let exchanges = match recorded {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    eprintln!("\nrecorded {} requests", exchanges.len());
    if exchanges.is_empty() {
        return fail("no request came through the proxy");
    }

    let mut code = ExitCode::SUCCESS;
    let save_har = |path: &Path| match std::fs::write(path, format!("{:#}\n", to_har(&exchanges))) {
        Ok(()) => {
            eprintln!("wrote {} (credentials masked)", path.display());
            ExitCode::SUCCESS
        }
        Err(e) => fail(format!("cannot write {}: {e}", path.display())),
    };
    if let Some(path) = &args.har {
        code = save_har(path);
    }
    if let Some(output) = &args.output {
        let har = match parse_har(&to_unmasked_har(&exchanges).to_string()) {
            Ok(h) => h,
            Err(e) => return fail(e),
        };
        let imported = import::write(
            &har,
            Path::new("recording"),
            &import::Options {
                output,
                openapi: args.openapi.as_deref(),
                origins: Vec::new(),
                workflow_id: args.workflow_id.clone(),
                force: args.force,
            },
        );
        if imported != ExitCode::SUCCESS {
            code = imported;
            // Keep the session: it may be hard to repeat.
            let rescue = output.with_extension("recorded.har");
            if args.har.is_none() && !rescue.exists() {
                let _ = save_har(&rescue);
            }
        }
    }
    code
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
