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

fn hornet_exit(args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_hornet"))
        .args(args)
        .output()
        .expect("run hornet");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into(),
        String::from_utf8_lossy(&out.stderr).into(),
    )
}

fn hornet(args: &[&str]) -> (bool, String, String) {
    let (code, out, err) = hornet_exit(args);
    (code == Some(0), out, err)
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

#[tokio::test]
async fn downloads_remote_sources() {
    let server = server().await;
    let openapi = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../conformance/resolve/petstore.openapi.yaml"),
    )
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/openapi.yaml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(openapi))
        .mount(&server)
        .await;
    let src = |url: &str| {
        format!(
            "arazzo: 1.1.0\ninfo: {{title: t, version: '1'}}\nsourceDescriptions:\n  - {{name: petstore, url: '{url}'}}\nworkflows:\n  - workflowId: w\n    steps:\n      - stepId: get\n        operationId: getPet\n        parameters: [{{name: petId, in: path, value: '1'}}]\n"
        )
    };
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let ok_file = dir.join("run-remote.yaml");
    std::fs::write(&ok_file, src(&format!("{}/openapi.yaml", server.uri()))).unwrap();
    let (ok, out, err) = hornet(&[
        "run",
        ok_file.to_str().unwrap(),
        "--base-url",
        &server.uri(),
    ]);
    assert!(ok, "{out}{err}");

    let missing = dir.join("run-remote-missing.yaml");
    std::fs::write(&missing, src(&format!("{}/nope.yaml", server.uri()))).unwrap();
    let (ok, _, err) = hornet(&["run", missing.to_str().unwrap()]);
    assert!(
        !ok && err.contains("source description `petstore`"),
        "{err}"
    );

    let local_missing = dir.join("run-local-missing.yaml");
    std::fs::write(&local_missing, src("does-not-exist.yaml")).unwrap();
    let (ok, _, err) = hornet(&["run", local_missing.to_str().unwrap()]);
    assert!(!ok && err.contains("does-not-exist.yaml"), "{err}");
}

#[tokio::test]
async fn prints_nested_and_transferred_workflows() {
    let server = server().await;
    let openapi = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance/resolve/petstore.openapi.yaml")
        .canonicalize()
        .unwrap();
    let src = format!(
        "arazzo: 1.1.0\ninfo: {{title: t, version: '1'}}\nsourceDescriptions:\n  - {{name: petstore, url: '{}'}}\nworkflows:\n  - workflowId: inner\n    steps:\n      - stepId: get\n        operationId: getPet\n        parameters: [{{name: petId, in: path, value: '1'}}]\n  - workflowId: outer\n    steps:\n      - stepId: call\n        workflowId: inner\n        onSuccess: [{{name: next, type: goto, workflowId: inner}}]\n",
        openapi.display()
    );
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-nested.yaml");
    std::fs::write(&file, src).unwrap();
    let (ok, out, err) = hornet(&[
        "run",
        file.to_str().unwrap(),
        "-w",
        "outer",
        "--base-url",
        &server.uri(),
    ]);
    assert!(ok, "{out}{err}");
    assert!(out.contains("    ✓ inner"), "{out}");
    assert!(out.contains("→ goto workflow inner"), "{out}");
}

#[tokio::test]
async fn writes_junit_xml() {
    let server = server().await;
    let file = arazzo_file("run-junit.yaml");
    let uri = server.uri();
    let junit = |input: &str| {
        hornet(&[
            "run",
            &file,
            "--base-url",
            &uri,
            "-i",
            input,
            "--format",
            "junit",
        ])
    };

    let (ok, out, _) = junit("id=1");
    assert!(ok);
    assert!(out.starts_with("<?xml"), "{out}");
    assert!(
        out.contains(r#"<testsuites name="hornet" tests="1" failures="0""#),
        "{out}"
    );
    assert!(
        out.contains(r#"<testcase name="get" classname="get-pet""#),
        "{out}"
    );

    let (ok, out, _) = junit("id=2");
    assert!(!ok);
    assert!(out.contains(r#"failures="1""#), "{out}");
    assert!(out.contains("<failure message=\"output `name`"), "{out}");
    assert!(out.contains("-&gt; 404"), "{out}");
}

#[tokio::test]
async fn junit_notes_retries_and_workflow_errors() {
    let server = server().await;
    let openapi = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance/resolve/petstore.openapi.yaml")
        .canonicalize()
        .unwrap();
    let src = format!(
        "arazzo: 1.1.0\ninfo: {{title: t, version: '1'}}\nsourceDescriptions:\n  - {{name: petstore, url: '{}'}}\nworkflows:\n  - workflowId: retry\n    steps:\n      - stepId: get\n        operationId: getPet\n        parameters: [{{name: petId, in: path, value: '2'}}]\n        onFailure: [{{name: r, type: retry, retryLimit: 1}}]\n  - workflowId: broken\n    steps:\n      - stepId: ok\n        operationId: getPet\n        parameters: [{{name: petId, in: path, value: '1'}}]\n    outputs:\n      missing: $inputs.nope\n  - workflowId: hop\n    steps:\n      - stepId: ok\n        operationId: getPet\n        parameters: [{{name: petId, in: path, value: '1'}}]\n        onSuccess: [{{name: g, type: goto, workflowId: retry}}]\n",
        openapi.display()
    );
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-junit-retry.yaml");
    std::fs::write(&file, src).unwrap();
    let (ok, out, err) = hornet(&[
        "run",
        file.to_str().unwrap(),
        "--base-url",
        &server.uri(),
        "--format",
        "junit",
    ]);
    assert!(!ok, "{out}{err}");
    assert!(out.contains("<testcase name=\"(workflow)\""), "{out}");
    assert!(out.contains("failed: GET"), "{out}");
    assert!(out.contains("output `missing`"), "{out}");
    assert!(out.contains("<testcase name=\"(goto retry)\""), "{out}");
    assert!(
        out.contains("<failure message=\"workflow `retry` failed\">"),
        "{out}"
    );
}

#[tokio::test]
async fn writes_junit_file_for_passing_and_failing_runs() {
    let server = server().await;
    let file = arazzo_file("run-junit-file.yaml");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));

    let report = dir.join("junit-pass.xml");
    let _ = std::fs::remove_file(&report);
    let (code, out, err) = hornet_exit(&[
        "run",
        &file,
        "--base-url",
        &server.uri(),
        "-i",
        "id=1",
        "--junit",
        report.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("✓ get-pet"), "{out}");
    assert!(!out.contains("<?xml"), "{out}");
    let xml = std::fs::read_to_string(&report).unwrap();
    assert!(
        xml.contains(r#"<testsuites name="hornet" tests="1" failures="0""#),
        "{xml}"
    );
    assert!(
        xml.contains(r#"<testcase name="get" classname="get-pet""#),
        "{xml}"
    );

    let report = dir.join("junit-fail.xml");
    let _ = std::fs::remove_file(&report);
    let (code, out, err) = hornet_exit(&[
        "run",
        &file,
        "--base-url",
        &server.uri(),
        "-i",
        "id=2",
        "--format",
        "json",
        "--junit",
        report.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.trim_start().starts_with('['), "{out}");
    let xml = std::fs::read_to_string(&report).unwrap();
    assert!(xml.contains(r#"failures="1""#), "{xml}");
    assert!(xml.contains("<failure message=\"output `name`"), "{xml}");
}

#[tokio::test]
async fn unwritable_junit_file_exits_two() {
    let server = server().await;
    let file = arazzo_file("run-junit-unwritable.yaml");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let (code, out, err) = hornet_exit(&[
        "run",
        &file,
        "--base-url",
        &server.uri(),
        "-i",
        "id=1",
        "--format",
        "json",
        "--junit",
        dir.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(2), "{err}");
    assert!(out.trim_start().starts_with('['), "{out}");
    assert!(out.contains("get-pet"), "{out}");
    assert!(err.contains("JUnit report"), "{err}");
}

#[tokio::test]
async fn string_typed_inputs_keep_cli_text_verbatim() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/pets/12345678"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"name": "Rex"})))
        .expect(2)
        .mount(&server)
        .await;
    let openapi = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance/resolve/petstore.openapi.yaml")
        .canonicalize()
        .unwrap();
    let src = format!(
        "arazzo: 1.1.0\ninfo: {{title: t, version: '1'}}\nsourceDescriptions:\n  - {{name: petstore, url: '{}'}}\nworkflows:\n  - workflowId: echo\n    inputs:\n      type: object\n      properties:\n        id: {{type: string}}\n    steps:\n      - stepId: get\n        operationId: getPet\n        parameters: [{{name: petId, in: path, value: $inputs.id}}]\n    outputs:\n      seen: $inputs.id\n",
        openapi.display()
    );
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-string-input.yaml");
    std::fs::write(&file, src).unwrap();
    let (code, out, err) = hornet_exit(&[
        "run",
        file.to_str().unwrap(),
        "--base-url",
        &server.uri(),
        "-i",
        "id=12345678",
        "--format",
        "json",
    ]);
    assert_eq!(code, Some(0), "{out}{err}");
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json[0]["outputs"]["seen"], serde_json::json!("12345678"));

    let numeric = format!(
        "arazzo: 1.1.0\ninfo: {{title: t, version: '1'}}\nsourceDescriptions:\n  - {{name: petstore, url: '{}'}}\nworkflows:\n  - workflowId: numeric\n    steps:\n      - stepId: get\n        operationId: getPet\n        parameters: [{{name: petId, in: path, value: $inputs.id}}]\n    outputs:\n      seen: $inputs.id\n",
        openapi.display()
    );
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-untyped-input.yaml");
    std::fs::write(&file, numeric).unwrap();
    let (code, out, err) = hornet_exit(&[
        "run",
        file.to_str().unwrap(),
        "--base-url",
        &server.uri(),
        "-i",
        "id=12345678",
        "--format",
        "json",
    ]);
    assert_eq!(code, Some(0), "{out}{err}");
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json[0]["outputs"]["seen"], serde_json::json!(12345678));
    server.verify().await;
}

#[tokio::test]
async fn load_reports_requests_and_failures() {
    let server = server().await;
    let file = arazzo_file("load.yaml");
    let uri = server.uri();
    let load = |extra: &[&str]| {
        let mut args = vec!["load", &file, "--base-url", &uri, "--duration", "1"];
        args.extend(extra);
        hornet_exit(&args)
    };
    let ok = ["-w", "get-pet", "-i", "id=1", "--vus", "2", "--rate", "20"];
    let (code, out, err) = load(&[&ok[..], &["--format", "json"]].concat());
    assert_eq!(code, Some(0), "{out}{err}");
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["failedIterations"], 0);
    assert_eq!(json["requests"], json["iterations"]);

    let (code, out, _) = load(&["-w", "get-pet", "-i", "id=2", "--vus", "1", "--rate", "5"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("  get: p50 "), "{out}");
    assert!(
        out.contains("x get: criterion failed: $statusCode == 200"),
        "{out}"
    );

    for (args, message) in [
        (vec!["-w", "nope"], "no workflow with workflowId `nope`"),
        (vec!["-w", "get-pet", "--vus", "0"], "at least one VU"),
        (vec!["-w", "get-pet", "--rate", "0"], "greater than zero"),
    ] {
        let (code, _, err) = load(&args);
        assert_eq!(code, Some(2));
        assert!(err.contains(message), "{err}");
    }
}
