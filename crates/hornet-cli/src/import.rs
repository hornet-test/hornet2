//! `hornet import har`: read a HAR file, write the Arazzo workflow and the
//! generated OpenAPI documents, and refuse to overwrite the inputs.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use hornet_core::import::{Har, ImportOptions, OpenApiSource, import_har, parse_har};

fn normalize(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(parent) = absolute.parent()
        && let Ok(canonical) = parent.canonicalize()
        && let Some(name) = absolute.file_name()
    {
        return canonical.join(name);
    }
    absolute
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    normalize(a) == normalize(b)
}

/// How to turn traffic into files.
pub struct Options<'a> {
    pub output: &'a Path,
    pub openapi: Option<&'a Path>,
    pub origins: Vec<String>,
    pub workflow_id: Option<String>,
    pub keep_pages: bool,
    pub force: bool,
}

/// Imports a HAR file.
pub fn run(file: &Path, opts: &Options) -> ExitCode {
    let output = opts.output;
    let fail = |msg: String| {
        eprintln!("{}: error: {msg}", file.display());
        ExitCode::from(2)
    };
    if same_file(output, file) {
        return fail(format!(
            "-o {} is the HAR input; refusing to overwrite it",
            output.display()
        ));
    }
    let src = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) => return fail(e.to_string()),
    };
    match parse_har(&src) {
        Ok(har) => write(&har, file, opts),
        Err(e) => fail(e.to_string()),
    }
}

/// Writes the workflow and OpenAPI documents for `har`. `file` is where it
/// came from, for messages; it is never overwritten.
pub fn write(har: &Har, file: &Path, opts: &Options) -> ExitCode {
    let Options {
        output,
        openapi,
        origins,
        workflow_id,
        keep_pages,
        force,
    } = opts;
    let fail = |msg: String| {
        eprintln!("{}: error: {msg}", file.display());
        ExitCode::from(2)
    };
    if let Some(openapi) = openapi
        && same_file(output, openapi)
    {
        return fail(format!(
            "-o {} is the --openapi file; refusing to overwrite it",
            output.display()
        ));
    }
    let openapi_source = match openapi {
        None => None,
        Some(path) => {
            let text = match std::fs::read_to_string(path) {
                Ok(t) => t,
                Err(e) => return fail(format!("{}: {e}", path.display())),
            };
            let doc: serde_json::Value = match serde_yaml_ng::from_str(&text) {
                Ok(d) => d,
                Err(e) => return fail(format!("{}: {e}", path.display())),
            };
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("api")
                .to_string();
            let dir = output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Some(OpenApiSource {
                name,
                url: relative_path(dir, path),
                doc,
            })
        }
    };
    let dir = output.parent().unwrap_or(Path::new("."));
    let protected: Vec<&Path> = std::iter::once(file).chain(*openapi).collect();
    let mut stem = output_stem(output);
    let result = loop {
        let opts = ImportOptions {
            origins: origins.clone(),
            workflow_id: workflow_id.clone(),
            openapi: openapi_source.clone(),
            keep_pages: *keep_pages,
            output_stem: stem.clone(),
        };
        let result = match import_har(har, &opts) {
            Ok(result) => result,
            Err(error) => return fail(error.into()),
        };
        let collision = result.openapi.iter().any(|doc| {
            let target = dir.join(&doc.file_name);
            protected.iter().any(|input| same_file(&target, input))
        });
        if collision {
            stem = format!("{stem}.captured");
            continue;
        }
        break result;
    };
    let r = result;
    if r.steps == 0 {
        return fail(format!(
            "nothing left to import{}",
            skipped_text(&r.skipped)
        ));
    }
    let mut files = Vec::new();
    match serde_yaml_ng::to_string(&r.arazzo) {
        Ok(y) => files.push((output.to_path_buf(), y)),
        Err(e) => return fail(format!("cannot encode Arazzo: {e}")),
    }
    for doc in &r.openapi {
        let target = dir.join(&doc.file_name);
        if same_file(&target, output) {
            return fail(format!(
                "generated OpenAPI file {} would overwrite the workflow output",
                target.display()
            ));
        }
        match serde_yaml_ng::to_string(&doc.document) {
            Ok(y) => files.push((target, y)),
            Err(e) => return fail(format!("cannot encode OpenAPI: {e}")),
        }
    }
    if !force {
        let existing: Vec<_> = files
            .iter()
            .map(|(p, _)| p)
            .filter(|p| p.exists())
            .collect();
        if !existing.is_empty() {
            for p in existing {
                eprintln!(
                    "{}: error: {} already exists (use --force to overwrite)",
                    file.display(),
                    p.display()
                );
            }
            return ExitCode::from(2);
        }
    }
    for (path, text) in &files {
        if let Err(e) = std::fs::write(path, text) {
            return fail(format!("cannot write {}: {e}", path.display()));
        }
    }
    eprintln!(
        "imported {} steps from {} entries into {}{}",
        r.steps,
        r.entries,
        output.display(),
        skipped_text(&r.skipped)
    );
    for doc in &r.openapi {
        eprintln!("wrote {}", dir.join(&doc.file_name).display());
    }
    if !r.dependencies.is_empty() {
        eprintln!("dependencies:");
        for d in &r.dependencies {
            eprintln!("  {} <- {}", d.consumer, d.expression);
        }
    }
    if !r.inputs.is_empty() {
        eprintln!("required inputs:");
        for name in &r.inputs {
            eprintln!("  {name}");
        }
    }
    let mut cmd = format!("hornet run {}", shell_arg(&output.display().to_string()));
    for name in &r.inputs {
        cmd.push_str(&format!(" -i {name}=<value>"));
    }
    eprintln!("run:\n  {cmd}");
    if !r.warnings.is_empty() {
        eprintln!("warnings:");
        for w in &r.warnings {
            eprintln!("  - {w}");
        }
    }
    ExitCode::SUCCESS
}

fn skipped_text(s: &indexmap::IndexMap<String, usize>) -> String {
    if s.is_empty() {
        String::new()
    } else {
        format!(
            " (skipped: {})",
            s.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

fn shell_arg(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

pub fn output_stem(output: &Path) -> String {
    let name = output
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workflow");
    for suffix in [".arazzo.yaml", ".arazzo.yml", ".yaml", ".yml"] {
        if let Some(stem) = name.strip_suffix(suffix)
            && !stem.is_empty()
        {
            return stem.to_string();
        }
    }
    Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("workflow")
        .to_string()
}

fn relative_path(from_dir: &Path, to: &Path) -> String {
    let abs = |p: &Path| {
        p.canonicalize()
            .or_else(|_| std::path::absolute(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    let (base, target) = (abs(from_dir), abs(to));
    let (bp, tp): (Vec<_>, Vec<_>) = (base.components().collect(), target.components().collect());
    let common = bp.iter().zip(&tp).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..bp.len() {
        out.push("..");
    }
    for part in &tp[common..] {
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        ".".into()
    } else {
        out.to_string_lossy().into_owned()
    }
}
