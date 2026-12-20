use std::path::Path;
use std::process::Command;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn arazzo_file(name: &str) -> String {
    let openapi = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance/resolve/petstore.openapi.yaml")
        .canonicalize()
        .unwrap();
    let src = format!(
        r#"arazzo: 1.1.0
info: {{ title: t, version: 1.0.0 }}
sourceDescriptions:
  - {{ name: petstore, url: "{}" }}
workflows:
  - workflowId: get-pet
    steps:
      - stepId: get
        operationId: getPet
        parameters:
          - {{ name: petId, in: path, value: $inputs.id }}
        successCriteria:
          - condition: $statusCode == 200
        outputs:
          name: $response.body#/name
    outputs:
      name: $steps.get.outputs.name
"#,
        openapi.display()
    );
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&file, src).unwrap();
    file.display().to_string()
}

fn hornet(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_hornet"))
        .args(args)
        .output()
        .expect("run hornet");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into(),
        String::from_utf8_lossy(&out.stderr).into(),
    )
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/pets/1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"name": "Rex"})))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn passing_workflow_exits_zero() {
    let server = server().await;
    let file = arazzo_file("run-pass.yaml");
    let (ok, out, err) = hornet(&["run", &file, "--base-url", &server.uri(), "-i", "id=1"]);
    assert!(ok, "{out}{err}");
    assert!(out.contains("✓ get-pet"), "{out}");
    assert!(out.contains("output name = \"Rex\""), "{out}");

    let (ok, out, _) = hornet(&[
        "run",
        &file,
        "--base-url",
        &server.uri(),
        "-i",
        "id=1",
        "--format",
        "json",
        "-w",
        "get-pet",
    ]);
    assert!(ok);
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json[0]["outputs"]["name"], "Rex");
    assert_eq!(json[0]["steps"][0]["statusCode"], 200);
}

#[tokio::test]
async fn failing_workflow_exits_one() {
    let server = server().await;
    let file = arazzo_file("run-fail.yaml");
    let (ok, out, _) = hornet(&["run", &file, "--base-url", &server.uri(), "-i", "id=2"]);
    assert!(!ok);
    assert!(out.contains("✗ get"), "{out}");
    assert!(
        out.contains("criterion failed: $statusCode == 200"),
        "{out}"
    );

    let (ok, out, _) = hornet(&["run", &file, "--base-url", &server.uri()]);
    assert!(!ok);
    assert!(out.contains("error: `$inputs.id` has no value"), "{out}");

    let (ok, out, _) = hornet(&["run", &file, "-w", "nope"]);
    assert!(!ok);
    assert!(out.contains("no workflow with workflowId `nope`"), "{out}");
}

#[test]
fn unusable_files_exit_two() {
    let (ok, _, err) = hornet(&["run", "does-not-exist.yaml"]);
    assert!(!ok && err.contains("error"));
    let bad = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance/validate/invalid-missing-steps.yaml")
        .display()
        .to_string();
    let (ok, _, err) = hornet(&["run", &bad]);
    assert!(!ok && err.contains("missing-steps"), "{err}");
    let (ok, _, err) = hornet(&["run", &bad, "-i", "novalue"]);
    assert!(!ok && err.contains("name=value"), "{err}");
}
