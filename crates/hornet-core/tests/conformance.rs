//! Runs the shared cases in `/conformance`.

use std::fs;
use std::path::{Path, PathBuf};

use hornet_core::expr::{self, Segment};
use serde::Deserialize;

fn conformance_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance")
}

fn expected_codes(src: &str) -> Vec<String> {
    let mut codes: Vec<String> = src
        .lines()
        .take_while(|l| l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("# expect:"))
        .map(|c| c.trim().to_string())
        .collect();
    codes.sort();
    codes
}

#[test]
fn validate_cases() {
    let dir = conformance_dir().join("validate");
    let mut entries: Vec<_> = fs::read_dir(&dir)
        .expect("conformance/validate exists")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
        .collect();
    entries.sort();
    assert!(entries.len() >= 20, "expected at least 20 cases");

    let mut failures = Vec::new();
    for path in &entries {
        let src = fs::read_to_string(path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let doc = match hornet_core::parse_str(&src) {
            Ok(doc) => doc,
            Err(e) => {
                failures.push(format!("{name}: failed to parse: {e}"));
                continue;
            }
        };
        let diags = hornet_core::validate(&doc);
        let mut actual: Vec<String> = diags.iter().map(|d| d.code.to_string()).collect();
        actual.sort();
        let expected = expected_codes(&src);
        if actual != expected {
            let detail: Vec<String> = diags.iter().map(ToString::to_string).collect();
            failures.push(format!(
                "{name}: expected {expected:?}, got {actual:?}\n    {}",
                detail.join("\n    ")
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[derive(Deserialize)]
struct ExpressionCases {
    valid: Vec<String>,
    invalid: Vec<String>,
    templates: Vec<TemplateCase>,
}

#[derive(Deserialize)]
struct TemplateCase {
    text: String,
    expressions: serde_json::Value,
}

#[test]
fn expression_cases() {
    let src = fs::read_to_string(conformance_dir().join("expressions.yaml")).unwrap();
    let cases: ExpressionCases = serde_yaml_ng::from_str(&src).unwrap();
    let mut failures = Vec::new();

    for s in &cases.valid {
        match expr::parse(s) {
            Ok(e) if e.to_string() == *s => {}
            Ok(e) => failures.push(format!("{s}: printed back as {e}")),
            Err(e) => failures.push(format!("{s}: {e}")),
        }
    }
    for s in &cases.invalid {
        if let Ok(e) = expr::parse(s) {
            failures.push(format!("{s}: should be rejected, parsed as {e:?}"));
        }
    }
    for t in &cases.templates {
        let result = expr::parse_template(&t.text);
        match (&t.expressions, result) {
            (serde_json::Value::String(s), Err(_)) if s == "error" => {}
            (serde_json::Value::Number(n), Ok(segs)) => {
                let count = segs
                    .iter()
                    .filter(|s| matches!(s, Segment::Expression(_)))
                    .count() as u64;
                if Some(count) != n.as_u64() {
                    failures.push(format!("{}: expected {n} expressions, got {count}", t.text));
                }
            }
            (want, got) => failures.push(format!("{}: expected {want}, got {got:?}", t.text)),
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[derive(Deserialize)]
struct CriteriaCases {
    runtime: hornet_core::Runtime,
    cases: Vec<CriteriaCase>,
}

#[derive(Deserialize)]
struct CriteriaCase {
    #[serde(flatten)]
    criterion: hornet_core::model::Criterion,
    pass: bool,
    #[serde(default)]
    error: bool,
    /// Checked only where it is given, and always empty without a failure.
    actual: Option<indexmap::IndexMap<String, serde_json::Value>>,
}

#[test]
fn criteria_cases() {
    let src = fs::read_to_string(conformance_dir().join("criteria.yaml")).unwrap();
    let mut cases: CriteriaCases = serde_yaml_ng::from_str(&src).unwrap();
    // Runtime data in the file holds steps' outputs as plain maps.
    if cases.runtime.inputs.is_null() {
        cases.runtime.inputs = serde_json::json!({});
    }
    let mut failures = Vec::new();
    for case in &cases.cases {
        let result = hornet_core::criteria::evaluate(&case.criterion, &cases.runtime);
        if result.passed && !result.actual.is_empty()
            || case.actual.as_ref().is_some_and(|a| *a != result.actual)
        {
            failures.push(format!(
                "{:?}: expected actual {:?}, got {:?}",
                case.criterion.condition, case.actual, result.actual
            ));
        }
        if result.passed != case.pass || result.error.is_some() != case.error {
            failures.push(format!(
                "{:?} ({}): expected pass={} error={}, got pass={} error={:?}",
                case.criterion.condition,
                case.criterion
                    .criterion_type
                    .as_ref()
                    .map_or("simple", |t| t.name()),
                case.pass,
                case.error,
                result.passed,
                result.error
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[derive(Deserialize)]
struct ResolveCases {
    sources: indexmap::IndexMap<String, String>,
    cases: Vec<ResolveCase>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveCase {
    name: String,
    operation_id: Option<String>,
    operation_path: Option<String>,
    expect: Option<ExpectedOperation>,
    error: Option<String>,
}

#[derive(Debug, PartialEq, Deserialize)]
struct ExpectedOperation {
    source: String,
    method: String,
    path: String,
    server: Option<String>,
}

#[test]
fn resolve_cases() {
    use hornet_core::model::StepTarget;

    let dir = conformance_dir().join("resolve");
    let src = fs::read_to_string(dir.join("cases.yaml")).unwrap();
    let cases: ResolveCases = serde_yaml_ng::from_str(&src).unwrap();
    let mut sources = hornet_core::Sources::new();
    for (name, file) in &cases.sources {
        let doc = fs::read_to_string(dir.join(file)).unwrap();
        sources.insert(name.clone(), serde_yaml_ng::from_str(&doc).unwrap());
    }

    let mut failures = Vec::new();
    for case in &cases.cases {
        let target = match (&case.operation_id, &case.operation_path) {
            (Some(id), None) => StepTarget::OperationId(id),
            (None, Some(p)) => StepTarget::OperationPath(p),
            _ => panic!(
                "{}: give exactly one of operationId, operationPath",
                case.name
            ),
        };
        let got = sources.resolve(target).map(|op| ExpectedOperation {
            source: op.source,
            method: op.method,
            path: op.path,
            server: op.server,
        });
        match (&case.expect, &case.error, got) {
            (Some(want), None, Ok(got)) if *want == got => {}
            (None, Some(kind), Err(e)) if e.kind() == kind => {}
            (want, kind, got) => failures.push(format!(
                "{}: expected {want:?} / error {kind:?}, got {got:?}",
                case.name
            )),
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
