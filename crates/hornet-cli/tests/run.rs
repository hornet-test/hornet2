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
    let timings = &json[0]["steps"][0]["timings"];
    for (phase, there) in [
        ("tcp", true),
        ("tls", false),
        ("wait", true),
        ("receive", true),
    ] {
        assert_eq!(timings[phase].is_f64(), there, "{phase}: {timings}");
    }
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
async fn load_runs_workflows_in_the_mix_of_captured_traffic() {
    let server = server().await;
    Mock::given(path("/store/inventory"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("load-mix");
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, text: &str| {
        let file = dir.join(name);
        std::fs::write(&file, text).unwrap();
        file.display().to_string()
    };
    write(
        "api.yaml",
        "openapi: 3.1.0\ninfo: {title: t, version: '1'}\npaths:\n  /pets/{id}: {get: {operationId: pet}}\n  /store/inventory: {get: {operationId: stock}}\n",
    );
    let file = write(
        "w.arazzo.yaml",
        "arazzo: 1.0.1
info: {title: t, version: '1'}
sourceDescriptions: [{name: api, url: api.yaml, type: openapi}]
workflows:
  - workflowId: pet
    steps: [{stepId: get, operationId: pet, parameters: [{name: id, in: path, value: 1}]}]
  - workflowId: stock
    steps: [{stepId: get, operationId: stock}]
",
    );
    let entry = |path: &str| serde_json::json!({"request": {"method": "GET", "url": format!("https://prod.test{path}")}});
    let mut entries = vec![entry("/pets/5"); 3];
    entries.extend([entry("/store/inventory"), entry("/app.js")]);
    let har = serde_json::json!({"log": {"entries": entries}}).to_string();
    let har = write("t.har", &har);

    let uri = server.uri();
    let load = |extra: &[&str]| {
        let base = ["load", &file, "--base-url", &uri, "--duration", "1s"];
        // A busy machine may drop some.
        let any = ["--threshold", "dropped<=100%"];
        hornet_exit(
            &[
                &base[..],
                &["--rate", "40", "--format", "json"],
                &any,
                extra,
            ]
            .concat(),
        )
    };
    for args in [&["--mix-from", &har][..], &["-w", "pet=3", "-w", "stock"]] {
        let (code, out, err) = load(args);
        assert_eq!(code, Some(0), "{out}{err}");
        assert_eq!(err.contains("ignored 1 requests"), args[0] == "--mix-from");
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        let ran = |id: &str| json["workflows"][id]["iterations"].as_f64().unwrap();
        let share = ran("pet") / (ran("pet") + ran("stock"));
        assert!((0.65..0.85).contains(&share), "{out}");
    }
    for (args, message) in [
        (&[][..], "choose workflows"),
        (&["-w", "pet=x"], "invalid weight"),
        (&["-w", "pet=0"], "must be above zero"),
        (&["-w", "pet", "-w", "pet=2"], "given twice"),
        (&["-w", "nope", "--mix-from", &har], "`nope`"),
        (&["--mix-from", "/no/such.har"], "/no/such.har"),
        (&["--mix-from", &file], "invalid HAR"),
    ] {
        let (code, _, err) = load(args);
        assert_eq!(code, Some(2), "{args:?}");
        assert!(err.contains(message), "{err}");
    }
}

#[tokio::test]
async fn load_reports_requests_and_failures() {
    let server = server().await;
    let file = arazzo_file("load.yaml");
    let uri = server.uri();
    let load = |extra: &[&str]| {
        let mut args = vec!["load", &file, "--base-url", &uri];
        if !extra.contains(&"--stage") {
            args.extend(["--duration", "1s"]);
        }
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
    assert!(out.contains("  get-pet/get: p50 "), "{out}");
    assert!(
        out.contains("x get-pet/get: criterion failed: $statusCode == 200 (status 404)"),
        "{out}"
    );

    let stages = ["--stage", "500ms:40/s", "--stage", "500ms:0/s"];
    let any = ["--threshold", "dropped<=100%"];
    let run = ["-w", "get-pet", "-i", "id=1", "--format", "json"];
    let (code, out, err) = load(&[&run[..], &stages, &any].concat());
    assert_eq!(code, Some(0), "{out}{err}");
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    let count = |k: &str| json[k].as_u64().unwrap();
    assert_eq!(count("iterations") + count("droppedIterations"), 20);

    let base = ["-w", "get-pet", "-i", "id=1", "--rate", "5", "--threshold"];
    let (code, out, _) = load(&[&base[..], &["get:p95<30s"]].concat());
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("✓ get:p95<30s (was "), "{out}");
    let (code, out, _) = load(&[&base[..], &["p95<0ms"]].concat());
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("✗ p95<0ms (was "), "{out}");

    for (args, message) in [
        (
            vec!["-w", "get-pet", "--threshold", "p95<5"],
            "needs a unit",
        ),
        (vec!["-w", "nope"], "no workflow with workflowId `nope`"),
        (vec!["-w", "get-pet", "--vus", "0"], "must be above zero"),
        (vec!["-w", "get-pet", "--rate", "0"], "must be above zero"),
        (vec!["-w", "get-pet", "--stage", "1s"], "expected a stage"),
    ] {
        let (code, _, err) = load(&args);
        assert_eq!(code, Some(2));
        assert!(err.contains(message), "{err}");
    }
}

/// Ctrl-C reports what the run has so far. The server closes each connection
/// on its second request and answers every other one with 503.
#[cfg(unix)]
#[test]
fn load_reports_partial_results_when_interrupted() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let (answered, answers) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            let mut buffer = [0; 4096];
            let _ = stream.read(&mut buffer);
            let status = ["200 OK", "503 Busy"][n % 2];
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: 14\r\n\r\n{{\"name\":\"Rex\"}}"
            );
            let _ = answered.send(());
            let _ = stream.read(&mut buffer);
        }
    });
    let file = arazzo_file("load-stop.yaml");
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_hornet"))
        .args(["load", &file, "--base-url", &uri, "-w", "get-pet"])
        .args(["-i", "id=1", "--vus", "1", "--duration", "10m"])
        .env("NO_PROXY", "127.0.0.1")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..20 {
        let wait = std::time::Duration::from_secs(30);
        answers.recv_timeout(wait).expect("a request");
    }
    let killed = std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    assert!(killed.unwrap().success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130));
    let out = String::from_utf8(out.stdout).unwrap();
    for text in [
        "stopped before the end; ",
        " requests sent again after their connection closed",
        "slowest step by p95\n",
        "  get-pet/get (",
        "    passed only: p50 ",
        " x 200, ",
        " x 503\n",
    ] {
        assert!(out.contains(text), "no `{text}` in {out}");
    }
}

#[tokio::test]
async fn writes_a_har_that_hides_credentials_and_imports_again() {
    let server = MockServer::start().await;
    let on = |verb: &str, at: &str, response: ResponseTemplate| {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(response)
    };
    let token = serde_json::json!({"access_token": "tok-5f1e7a9c22"});
    let login = ResponseTemplate::new(200)
        .insert_header("set-cookie", "sid=cookie-88ab1; Path=/")
        .set_body_json(token);
    on("POST", "/login", login).mount(&server).await;
    on("GET", "/me", ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let moved = ResponseTemplate::new(302).insert_header("location", "/profile");
    on("GET", "/me", moved).mount(&server).await;
    let profile = ResponseTemplate::new(200).set_body_json(serde_json::json!({"name": "Al"}));
    on("GET", "/profile", profile).mount(&server).await;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-har");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("api.yaml"),
        "openapi: 3.1.0\ninfo: {title: t, version: '1'}\npaths:\n  /login: {post: {operationId: login}}\n  /me: {get: {operationId: me}}\n",
    )
    .unwrap();
    let src = r#"arazzo: 1.1.0
info: { title: t, version: 1.0.0 }
sourceDescriptions: [{ name: api, url: api.yaml }]
workflows:
  - workflowId: w
    x-cookie-jar: true
    steps:
      - stepId: login
        operationId: login
        requestBody: { payload: { user: al, password: $inputs.password } }
        outputs: { token: $response.body#/access_token }
      - stepId: me
        operationId: me
        parameters: [{ name: Authorization, in: header, value: "Bearer {$steps.login.outputs.token}" }]
        onFailure: [{ name: again, type: retry }]
"#;
    let file = dir.join("w.arazzo.yaml");
    std::fs::write(&file, src).unwrap();
    let (har, uri) = (dir.join("run.har"), server.uri());
    let har = har.to_str().unwrap();
    let args = ["run", file.to_str().unwrap(), "--base-url", &uri];
    let (ok, out, err) = hornet(&[&args[..], &["-i", "password=pass-0091", "--har", har]].concat());
    assert!(ok, "{out}{err}");
    let text = std::fs::read_to_string(har).unwrap();
    for secret in ["tok-5f1e7a9c22", "cookie-88ab1", "pass-0091"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let entries = json["log"]["entries"].as_array().unwrap();
    let statuses: Vec<_> = entries.iter().map(|e| &e["response"]["status"]).collect();
    assert_eq!(statuses, [200, 503, 200]);
    let timings = &entries[0]["timings"];
    assert!(timings["connect"].as_f64().unwrap() >= 0.0, "{timings}");
    assert_eq!(timings["ssl"], -1.0);
    let comment = entries[2]["comment"].as_str().unwrap();
    assert!(
        comment.starts_with("w: me (response after redirects, from"),
        "{comment}"
    );
    assert!(comment.contains("/profile"), "{comment}");

    let again = dir.join("again.arazzo.yaml");
    let again = again.to_str().unwrap();
    let (ok, _, err) = hornet(&["import", "har", har, "-o", again, "--force"]);
    assert!(ok, "{err}");
    assert!(
        err.contains("get-me <- $steps.post-login.outputs.access_token"),
        "{err}"
    );

    let (code, _, err) =
        hornet_exit(&[&args[..], &["-i", "password=x", "--har", "/no/dir/x"]].concat());
    assert_eq!(code, Some(2), "{err}");
    let (ok, _, _) = hornet(&[
        "run",
        args[1],
        "--base-url",
        "http://127.0.0.1:1",
        "-i",
        "password=x",
        "--har",
        har,
    ]);
    assert!(!ok);
    let failed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(har).unwrap()).unwrap();
    let entry = &failed["log"]["entries"][0];
    assert_eq!(entry["response"]["status"], 0);
    assert!(
        entry["comment"]
            .as_str()
            .unwrap()
            .contains("request failed"),
        "{entry}"
    );
}

#[tokio::test]
async fn schema_check_can_be_turned_off() {
    let server = MockServer::start().await;
    let body = serde_json::json!({"id": 1, "name": ["hunter2"]});
    Mock::given(path("/pets/1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    let openapi = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance/run/sources/schemas.openapi.yaml")
        .canonicalize()
        .unwrap();
    let src = format!(
        r#"arazzo: 1.1.0
info: {{ title: t, version: 1.0.0 }}
sourceDescriptions: [{{ name: api, url: "{}" }}]
workflows:
  - workflowId: w
    steps:
      - {{ stepId: get, operationId: getPet, parameters: [{{ name: id, in: path, value: 1 }}] }}
"#,
        openapi.display()
    );
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("schema-check.yaml");
    std::fs::write(&file, src).unwrap();
    let file = file.display().to_string();
    let uri = server.uri();
    let args = ["run", &file, "--base-url", &uri];
    for format in ["text", "json", "junit"] {
        let (ok, out, err) = hornet(&[&args[..], &["--format", format]].concat());
        assert!(!ok, "{out}{err}");
        assert!(out.contains("/name: value is not of type"), "{out}");
        // Only the response body, which the text output ends with, has it.
        let message = out.split("response body:").next().unwrap();
        assert!(!message.contains("hunter2"), "{out}");
    }
    let (ok, out, err) = hornet(&[&args[..], &["--no-schema-check"]].concat());
    assert!(ok, "{out}{err}");
    let both = ["--no-schema-check", "--no-additional-properties"];
    let (code, _, err) = hornet_exit(&[&args[..], &both].concat());
    assert_eq!(code, Some(2), "{err}");
    let (_, out, _) = hornet(&[&args[..], &both[1..]].concat());
    assert!(out.contains("/name: value is not of type"), "{out}");
}

#[tokio::test]
async fn load_reads_inputs_from_a_data_file() {
    let server = MockServer::start().await;
    let pet = ResponseTemplate::new(200).set_body_json(serde_json::json!({"name": "Rex"}));
    Mock::given(method("GET"))
        .respond_with(pet)
        .mount(&server)
        .await;
    let file = arazzo_file("load-data.yaml");
    let uri = server.uri();
    let write = |name: &str, text: &str| {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    };
    let load = |data: &str, extra: &[&str]| {
        let base = ["load", &file, "-w", "get-pet", "--base-url", &uri];
        hornet_exit(&[&base[..], &["--data", data, "--vus", "2"], extra].concat())
    };
    let csv = write("pets.csv", "\u{feff}id,note\n1,\"a, b\"\n2,\n3,x\n");
    let json = write("pets.json", r#"[{"id": 4}, {"id": "five"}]"#);
    for data in [&csv, &json] {
        // The file wins over `-i`.
        let (code, out, err) = load(data, &["--data-per", "once", "-i", "id=9"]);
        assert_eq!(code, Some(0), "{out}{err}");
        assert!(err.contains("every row of the data was used"), "{err}");
    }
    let requests = server.received_requests().await.unwrap();
    let mut paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        ["/pets/1", "/pets/2", "/pets/3", "/pets/4", "/pets/five"]
    );

    let one = write("one.csv", "id\n1\n");
    let (code, out, err) = load(&one, &["--unique", "id=new-{}", "--duration", "100ms"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(err.contains("2 virtual users share 1 rows"), "{err}");
    let requests = server.received_requests().await.unwrap();
    let last = requests.last().unwrap().url.path();
    assert!(last.starts_with("/pets/new-"), "{last}");

    for (name, text, message) in [
        ("empty.csv", "id\n", "has no data rows"),
        ("twice.csv", "id,id\n1,2\n", "`id` is there twice"),
        ("unnamed.csv", "id,\n1,2\n", "column 2 has no name"),
        ("short.csv", "id,b\n1\n", "fields"),
        ("object.json", "{}", "expected a JSON array of objects"),
        ("rows.txt", "id\n1\n", "expected a .csv or .json file"),
    ] {
        let (code, _, err) = load(&write(name, text), &[]);
        assert_eq!(code, Some(2), "{name}");
        assert!(err.contains(message), "{err}");
    }
    let (code, out, err) = load(
        &one,
        &["--once", "get", "--data-per", "vu", "--duration", "200ms"],
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("  2 requests, "), "{out}");
    let (code, _, err) = load(&one, &["--once", "get"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("needs --data-per vu"), "{err}");
    let think = ["--think-time", "1ms-2ms", "--duration", "300ms"];
    let (code, out, err) = load(&one, &think);
    assert_eq!(code, Some(0), "{out}{err}");
    // The results over time stay out of the JSON, which has them too.
    let json = ["--format", "json", "--duration", "300ms"];
    let (code, out, err) = load(&one, &[&json[..], &["--interval", "100ms"]].concat());
    assert_eq!(code, Some(0), "{out}{err}");
    let out: serde_json::Value = serde_json::from_str(&out).unwrap();
    let intervals = out["timeline"].as_array().unwrap().len();
    assert!(intervals > 1, "{out}");
    assert!(err.contains("   until       VUs  requests/s"), "{err}");
    assert_eq!(err.matches("get-pet/get (").count(), intervals, "{err}");
    let (code, out, err) = load(&one, &["--rate", "20", "--duration", "300ms"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("  target/s  started/s  requests/s"), "{out}");
    assert!(out.contains("s      20.0  "), "{out}");
    let (code, _, err) = load(&one, &["--unique", "id=same"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("needs a `{}`"), "{err}");
}

#[test]
fn run_gives_up_on_a_response_that_does_not_end() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 4096]);
        let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n{";
        let _ = stream.write_all(head.as_bytes());
        // Keeps the connection open until the client leaves.
        let _ = stream.read(&mut [0; 4096]);
    });
    let file = arazzo_file("run-timeout.yaml");
    let args = ["run", &file, "-w", "get-pet", "-i", "id=1"];
    let (code, out, err) =
        hornet_exit(&[&args[..], &["--base-url", &uri, "--timeout", "300ms"]].concat());
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("timed out"), "{out}{err}");
}

#[tokio::test]
async fn requests_carry_a_trace_that_failures_name() {
    let server = server().await;
    let file = arazzo_file("run-trace.yaml");
    let base = server.uri();
    let args = ["run", &file, "--base-url", &base, "-i"];
    let (_, json, _) = hornet(&[&args[..], &["id=1", "--format", "json"]].concat());
    let (ok, text, _) = hornet(&[&args[..], &["id=2"]].concat());
    assert!(!ok);
    hornet(&[&args[..], &["id=1", "--no-traceparent"]].concat());

    let requests = server.received_requests().await.unwrap();
    let sent: Vec<Option<&str>> = requests
        .iter()
        .map(|r| r.headers.get("traceparent").map(|v| v.to_str().unwrap()))
        .collect();
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    let step = &json[0]["steps"][0];
    let id = |name: &str| step[name].as_str().unwrap();
    let expected = format!("00-{}-{}-01", id("traceId"), id("spanId"));
    assert_eq!(sent[0], Some(expected.as_str()));
    let failed = sent[1].unwrap().split('-').nth(1).unwrap();
    assert!(text.contains(&format!("trace: {failed}")), "{text}");
    assert_ne!(failed, id("traceId"));
    assert_eq!(sent[2], None);
}

#[tokio::test]
async fn the_html_report_follows_goto_and_shortens_bodies() {
    let server = MockServer::start().await;
    let on = |p: &str, response: ResponseTemplate| {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(response)
    };
    let image = ResponseTemplate::new(503).set_body_raw(vec![0xff, 0xfe, 0x00], "image/png");
    on("/image", image).mount(&server).await;
    let long = ResponseTemplate::new(200).set_body_string("é".repeat(100_000));
    on("/long", long).mount(&server).await;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-html-goto");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("api.yaml"),
        "openapi: 3.1.0\ninfo: {title: t, version: '1'}\npaths:\n  /image: {get: {operationId: image}}\n  /long: {get: {operationId: long}}\n",
    )
    .unwrap();
    let src = r#"arazzo: 1.1.0
info: { title: t, version: 1.0.0 }
sourceDescriptions: [{ name: api, url: api.yaml }]
workflows:
  - workflowId: first
    steps:
      - stepId: image
        operationId: image
        onFailure: [{ name: on, type: goto, workflowId: second }]
  - workflowId: second
    steps:
      - stepId: long
        operationId: long
        successCriteria: [{ condition: $statusCode == 200 }]
"#;
    let file = dir.join("w.arazzo.yaml");
    std::fs::write(&file, src).unwrap();
    let html = dir.join("r.html");
    let (file, html, uri) = (file.to_str().unwrap(), html.to_str().unwrap(), server.uri());
    let args = [
        "run",
        file,
        "-w",
        "first",
        "--base-url",
        &uri,
        "--html",
        html,
    ];
    let (ok, out, err) = hornet(&args);
    assert!(ok, "{out}{err}");
    let page = std::fs::read_to_string(html).unwrap();
    for part in [
        "✗ handled",
        "<h3>Continued in</h3>",
        "<h2>second</h2>",
        "(image/png, not shown)",
        "… (cut here; `hornet run --har` writes all of it)",
    ] {
        assert!(page.contains(part), "{part} not in {page}");
    }
    assert!(!page.contains("<a href"), "a link without --trace-url");
}

#[tokio::test]
async fn writes_an_html_report() {
    let server = MockServer::start().await;
    let on = |m: &str, p: &str, status: u16, body: serde_json::Value| {
        let response = ResponseTemplate::new(status).set_body_json(body);
        Mock::given(method(m)).and(path(p)).respond_with(response)
    };
    let token = serde_json::json!({"access_token": "tok-5f1e7a9c22"});
    on("POST", "/login", 200, token).mount(&server).await;
    let busy = serde_json::json!({"error": "busy"});
    on("GET", "/me", 503, busy)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let echo = serde_json::json!({"note": "<script>x</script> tok-5f1e7a9c22"});
    on("GET", "/me", 500, echo).mount(&server).await;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-html");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("api.yaml"),
        "openapi: 3.1.0\ninfo: {title: t, version: '1'}\npaths:\n  /login: {post: {operationId: login}}\n  /me: {get: {operationId: me}}\n",
    )
    .unwrap();
    let src = r#"arazzo: 1.1.0
info: { title: Shop & co, version: 1.0.0 }
sourceDescriptions: [{ name: api, url: api.yaml }]
workflows:
  - workflowId: sign-in
    steps:
      - stepId: login
        operationId: login
        requestBody: { payload: { user: al, password: $inputs.password } }
        outputs: { token: $response.body#/access_token }
    outputs: { token: $steps.login.outputs.token }
  - workflowId: w
    steps:
      - stepId: call
        workflowId: sign-in
        parameters: [{ name: password, value: $inputs.password }]
      - stepId: me
        operationId: me
        onFailure: [{ name: again, type: retry }]
"#;
    let file = dir.join("w.arazzo.yaml");
    std::fs::write(&file, src).unwrap();
    let html = dir.join("r.html");
    let (html, uri) = (html.to_str().unwrap(), server.uri());
    let run = |url: &str| {
        hornet_exit(&[
            "run",
            file.to_str().unwrap(),
            "-w",
            "w",
            "--base-url",
            &uri,
            "-i",
            "password=pass-0091",
            "--html",
            html,
            "--trace-url",
            url,
        ])
    };
    let (code, out, err) = run("http://traces.test/{traceId}?span={spanId}&a");
    assert_eq!(code, Some(1), "{out}{err}");
    let page = std::fs::read_to_string(html).unwrap();
    for secret in ["tok-5f1e7a9c22", "pass-0091", "<script"] {
        assert!(!page.contains(secret), "{secret} in {page}");
    }
    let requests = server.received_requests().await.unwrap();
    let last = requests[2].headers.get("traceparent").unwrap();
    let ids: Vec<&str> = last.to_str().unwrap().split('-').collect();
    let link = format!("http://traces.test/{}?span={}&", ids[1], ids[2]);
    assert!(out.contains(&format!("trace: {link}a")), "{out}");
    for part in [
        "<title>Shop &amp; co</title>",
        "<h2>sign-in</h2>",
        "&lt;script&gt;x&lt;/script&gt; masked-",
        "✗ handled",
        "TCP connect",
        "<i class=\"s4\"",
        &format!("href=\"{}amp;a\"", link),
    ] {
        assert!(page.contains(part), "{part} not in {page}");
    }
    // Only the run that failed the workflow is open.
    assert_eq!(page.matches("<details class=\"step\" open>").count(), 1);

    for bad in ["javascript:{traceId}", "http://traces.test/"] {
        assert_eq!(run(bad).0, Some(2), "{bad}");
    }
}

#[tokio::test]
async fn spans_follow_nested_workflows_and_goto() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let collector = MockServer::start().await;
    Mock::given(path("/v1/traces"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&collector)
        .await;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-otlp-nested");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("api.yaml"),
        "openapi: 3.1.0\ninfo: {title: t, version: '1'}\npaths: {}\n",
    )
    .unwrap();
    // Nothing listens on port 1.
    let src = r#"arazzo: 1.1.0
info: { title: t, version: 1.0.0 }
sourceDescriptions: [{ name: api, url: api.yaml }]
workflows:
  - workflowId: outer
    steps:
      - stepId: call
        workflowId: inner
        onFailure: [{ name: on, type: goto, workflowId: other }]
  - workflowId: inner
    steps:
      - stepId: refused
        x-operation: { url: "http://127.0.0.1:1/x?access_token=tok-5f1e7a9c22", method: get }
  - workflowId: other
    steps:
      - stepId: own
        x-operation: { url: "SERVER/own", method: get }
        parameters: [{ name: traceparent, in: header, value: 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01 }]
        successCriteria: [{ condition: $response.header.missing == 'x' }]
"#;
    let file = dir.join("w.arazzo.yaml");
    std::fs::write(&file, src.replace("SERVER", &server.uri())).unwrap();
    let (file, to) = (file.to_str().unwrap(), collector.uri());
    let (code, out, _) = hornet_exit(&["run", file, "-w", "outer", "--otlp-endpoint", &to]);
    assert_eq!(code, Some(1), "{out}");

    let got = collector.received_requests().await.unwrap();
    let text = String::from_utf8_lossy(&got[0].body);
    assert!(!text.contains("tok-5f1e7a9c22"), "{text}");
    let body: serde_json::Value = got[0].body_json().unwrap();
    let spans = body["resourceSpans"][0]["scopeSpans"][0]["spans"].clone();
    let spans = spans.as_array().unwrap();
    // Each span with the one it is in, and why it failed.
    let name = |id: &serde_json::Value| {
        let parent = spans.iter().find(|s| s["spanId"] == *id);
        parent.map_or("", |s| s["name"].as_str().unwrap())
    };
    let tree: Vec<(&str, &str)> = spans
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), name(&s["parentSpanId"])))
        .collect();
    let expected = [
        ("outer", ""),
        ("call", "outer"),
        ("inner", "call"),
        ("refused", "inner"),
        ("other", "outer"),
        ("own", "other"),
    ];
    assert_eq!(tree, expected);
    let why = |i: usize| spans[i]["status"]["message"].as_str().unwrap();
    assert_eq!(why(1), "workflow `inner` failed");
    assert!(why(3).starts_with("request failed: "), "{}", why(3));
    assert!(why(5).contains("$response.header.missing"), "{}", why(5));
    assert!(spans[3]["attributes"].to_string().contains("_OTHER"));
    // The step's own header names a span of another trace.
    let link = &spans[5]["links"][0];
    assert_eq!(link["traceId"], "0af7651916cd43dd8448eb211c80319c");
    assert_eq!(link["spanId"], "b7ad6b7169203331");
    assert_ne!(spans[5]["spanId"], link["spanId"]);
}

#[tokio::test]
async fn sends_spans_over_otlp() {
    let server = server().await;
    let collector = MockServer::start().await;
    let on = |status| {
        Mock::given(method("POST"))
            .and(path("/v1/traces"))
            .respond_with(ResponseTemplate::new(status))
    };
    // A failure that may pass is tried again.
    on(503).up_to_n_times(1).mount(&collector).await;
    on(200).mount(&collector).await;
    let file = arazzo_file("run-otlp.yaml");
    let run = |id: &str, args: &[&str], env: &[(&str, &str)]| {
        let out = Command::new(env!("CARGO_BIN_EXE_hornet"))
            .args(["run", &file, "--base-url", &server.uri(), "-i", id])
            .args(args)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        (out.status.code(), err)
    };
    let to = collector.uri();
    let (code, err) = run("id=2", &["--otlp-endpoint", &to], &[]);
    assert_eq!((code, err.as_str()), (Some(1), ""));
    let env = [
        ("OTEL_EXPORTER_OTLP_ENDPOINT", to.as_str()),
        ("OTEL_EXPORTER_OTLP_HEADERS", "api-key=k1"),
    ];
    assert_eq!(run("id=1", &[], &env).0, Some(0));
    run("id=1", &["--no-traceparent"], &env);

    let got = collector.received_requests().await.unwrap();
    assert_eq!(got.len(), 3);
    assert_eq!(got[2].headers.get("api-key").unwrap(), "k1");
    let body: serde_json::Value = got[1].body_json().unwrap();
    let sent = &body["resourceSpans"][0];
    let service = &sent["resource"]["attributes"][0];
    assert_eq!(service["value"]["stringValue"], "hornet");
    let spans = sent["scopeSpans"][0]["spans"].as_array().unwrap();
    let names: Vec<_> = spans.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["get-pet", "get"]);
    assert_eq!(spans[1]["parentSpanId"], spans[0]["spanId"]);
    assert_eq!(
        (&spans[0]["kind"], &spans[1]["kind"]),
        (&1.into(), &3.into())
    );
    assert_eq!(spans[1]["status"]["code"], 2);
    let id = |name: &str| spans[1][name].as_str().unwrap();
    let requests = server.received_requests().await.unwrap();
    let header = requests[0].headers.get("traceparent").unwrap();
    assert_eq!(*header, format!("00-{}-{}-01", id("traceId"), id("spanId")));
    let attributes = spans[1]["attributes"].as_array().unwrap();
    let status = attributes
        .iter()
        .find(|a| a["key"] == "http.response.status_code");
    assert_eq!(status.unwrap()["value"]["intValue"], "404");

    // The results stand when the spans do not arrive.
    let refused = MockServer::start().await;
    let (code, err) = run("id=1", &["--otlp-endpoint", &refused.uri()], &[]);
    assert_eq!(code, Some(0));
    assert!(err.contains("could not send spans"), "{err}");
    let (code, _) = run("id=1", &["--otlp-endpoint", "localhost:4318"], &[]);
    assert_eq!(code, Some(2));
    let env = [("OTEL_EXPORTER_OTLP_ENDPOINT", "localhost:4318")];
    let (code, err) = run("id=1", &[], &env);
    assert_eq!(code, Some(0));
    assert!(err.contains("warning: no spans are sent"), "{err}");
}

#[tokio::test]
async fn the_load_report_explains_its_numbers() {
    let server = server().await;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("load-html-notes");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("api.yaml"),
        "openapi: 3.1.0\ninfo: {title: t, version: '1'}\npaths: {}\n",
    )
    .unwrap();
    let workflow = |id: &str| {
        format!(
            "  - workflowId: {id}
    inputs: {{ type: object, properties: {{ id: {{ type: integer }} }} }}
    steps:
      - stepId: get
        x-operation: {{ url: '{}/pets/{{$inputs.id}}', method: get }}
        successCriteria: [{{ condition: $statusCode == 200 }}]
      - stepId: again
        x-operation: {{ url: '{}/pets/1', method: get }}
",
            server.uri(),
            server.uri()
        )
    };
    let src = format!(
        "arazzo: 1.1.0\ninfo: {{ title: t, version: 1.0.0 }}\nsourceDescriptions: [{{ name: api, url: api.yaml }}]\nworkflows:\n{}{}",
        workflow("one"),
        workflow("two")
    );
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let (file, data, html) = (path("w.arazzo.yaml"), path("ids.csv"), path("r.html"));
    std::fs::write(&file, src).unwrap();
    std::fs::write(&data, "id\n1\n1\n2\n1\n").unwrap();
    let run = |args: &[&str]| {
        let base = ["load", &file, "-w", "one=1", "-w", "two=1", "--vus", "1"];
        let more = ["--duration", "1s", "--data", &data, "--html", &html];
        let (_, out, err) = hornet_exit(&[&base[..], &more, args].concat());
        std::fs::read_to_string(&html).unwrap_or_else(|e| panic!("{e}: {out}{err}"))
    };
    let page = run(&["--data-per", "once"]);
    for part in [
        "every row of the data was used",
        "Times of passed steps only: p50 ",
        "<h2>Workflows</h2>",
        "<td><code>two</code></td><td>2</td>",
    ] {
        assert!(page.contains(part), "{part} not in {page}");
    }
    let page = run(&["--think-time", "30s"]);
    assert!(page.contains("1 iterations were under way"), "{page}");
}

#[tokio::test]
async fn load_writes_an_html_report() {
    let server = server().await;
    let file = arazzo_file("load-html.yaml");
    let html = Path::new(env!("CARGO_TARGET_TMPDIR")).join("load.html");
    let (html, uri) = (html.to_str().unwrap(), server.uri());
    let run = |id: &str, args: &[&str]| {
        let base = ["load", &file, "--base-url", &uri, "--duration", "1s", "-i"];
        hornet_exit(&[&base[..], &[id], args].concat())
    };
    let limits = ["--rate", "20", "--threshold", "errors<5%"];
    let (code, out, _) = run("id=2", &[&limits[..], &["--html", html]].concat());
    assert_eq!(code, Some(1));
    assert!(out.contains("20 failed"), "{out}");
    assert!(out.contains("    p95 by phase: "), "{out}");
    assert!(out.contains(" requests opened a connection\n"), "{out}");
    let page = std::fs::read_to_string(html).unwrap();
    for part in [
        "<title>t</title>",
        "✗ failed</span></td><td><code>errors&lt;5%</code></td><td>100%",
        "criterion failed: $statusCode == 200 (status 404)",
        "404: 20",
        "aria-label=\"Response time\"",
        "aria-label=\"Iterations\"",
        "aria-label=\"Mean response time by phase\"",
        "<td>Waiting</td><td>20</td>",
    ] {
        assert!(page.contains(part), "{part} not in {page}");
    }
    run("id=1", &["--vus", "2", "--html", html]);
    let page = std::fs::read_to_string(html).unwrap();
    assert!(page.contains("aria-label=\"Virtual users\""), "{page}");

    // Said before the run, not after it.
    let before = server.received_requests().await.unwrap().len();
    assert_eq!(run("id=1", &["--html", "/no/dir/x"]).0, Some(2));
    assert_eq!(server.received_requests().await.unwrap().len(), before);
}

#[tokio::test]
async fn load_traces_a_share_of_iterations() {
    let server = server().await;
    let collector = MockServer::start().await;
    Mock::given(path("/v1/traces"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&collector)
        .await;
    let file = arazzo_file("load-trace.yaml");
    let (uri, to) = (server.uri(), collector.uri());
    let run = |args: &[&str]| {
        let base = ["load", &file, "--base-url", &uri, "-i", "id=2"];
        let load = ["--rate", "100", "--duration", "1s", "--format", "json"];
        let out = Command::new(env!("CARGO_BIN_EXE_hornet"))
            .args([&base[..], &load, args].concat())
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &to)
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap_or_default()
    };
    let traced = async || {
        let requests = server.received_requests().await.unwrap();
        server.reset().await;
        let headers = requests.iter().filter_map(|r| r.headers.get("traceparent"));
        let ids = headers.map(|h| h.to_str().unwrap()[3..35].to_string());
        (requests.len(), ids.collect::<Vec<_>>())
    };
    let report = run(&[]);
    assert!(report.get("errorTraces").is_none(), "{report}");
    assert_eq!(traced().await, (100, Vec::new()));
    assert!(collector.received_requests().await.unwrap().is_empty());

    let report = run(&["--trace-sample-rate", "30%"]);
    let (all, ids) = traced().await;
    assert!(all == 100 && (10..60).contains(&ids.len()), "{all} {ids:?}");
    let step = &report["steps"]["get-pet/get"]["slowestTraces"];
    let errors = report["errorTraces"].as_object().unwrap();
    for traces in errors.values().chain([step]) {
        let traces = traces.as_array().unwrap();
        assert_eq!(traces.len(), 3);
        for t in traces {
            assert!(ids.contains(&t["traceId"].as_str().unwrap().to_string()));
        }
    }
    assert!(step[0]["ms"].as_f64() >= step[2]["ms"].as_f64());
    let exports = collector.received_requests().await.unwrap();
    let spans = exports.iter().map(|r| {
        let body: serde_json::Value = r.body_json().unwrap();
        let spans = &body["resourceSpans"][0]["scopeSpans"][0]["spans"];
        spans.as_array().unwrap().len()
    });
    assert_eq!(spans.sum::<usize>(), 2 * ids.len());

    // For people: links, in the text and on the page.
    let html = Path::new(env!("CARGO_TARGET_TMPDIR")).join("load-trace.html");
    let refused = MockServer::start().await;
    let more = [
        "--trace-sample-rate",
        "100%",
        "--trace-url",
        "http://traces.test/{traceId}",
        "--otlp-endpoint",
        &refused.uri(),
        "--html",
        html.to_str().unwrap(),
    ];
    let base = ["load", &file, "--base-url", &uri, "-i", "id=2"];
    let load = ["--rate", "20", "--duration", "1s"];
    let (code, out, err) = hornet_exit(&[&base[..], &load, &more].concat());
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("warning: could not send spans"), "{err}");
    let (_, ids) = traced().await;
    let page = std::fs::read_to_string(&html).unwrap();
    for (before, text) in [
        ("    slowest traced: ", &out),
        ("    trace: ", &out),
        ("<a href=\"", &page),
    ] {
        let (_, after) = text.split_once(before).unwrap();
        let (_, id) = after.split_once("http://traces.test/").unwrap();
        assert!(ids.contains(&id[..32].to_string()), "{before}{after}");
    }

    for bad in ["1", "101%", "x%"] {
        let args = ["load", &file, "--trace-sample-rate", bad];
        assert_eq!(hornet_exit(&args).0, Some(2), "{bad}");
    }
}

/// What a failure leaves to look into, without the credentials in it.
#[tokio::test]
async fn shows_what_made_a_step_fail() {
    let server = MockServer::start().await;
    let long = "x".repeat(600);
    let lines: Vec<String> = (0..12).map(|n| format!("line {n}")).collect();
    let text = format!("::error::sk-secret-77\n\n{long}\n{}", lines.join("\n"));
    let answers = [
        (
            "/order",
            "{\"total\":120,\"note\":\"for sk-secret-77\",\"token\":\"tk-55512\"}",
        ),
        ("/text", &text),
    ];
    for (at, body) in answers {
        let body = ResponseTemplate::new(200).set_body_raw(body, "application/json");
        let mock = Mock::given(path(at)).respond_with(body);
        mock.mount(&server).await;
    }
    let image = ResponseTemplate::new(500).set_body_raw(vec![137, 80], "image/png");
    let image = Mock::given(path("/image")).respond_with(image);
    image.mount(&server).await;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("why");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("api.yaml"),
        "openapi: 3.1.0\ninfo: {title: t, version: '1'}\npaths:\n  /order: {post: {operationId: order}}\n  /text: {get: {operationId: text}}\n  /image: {get: {operationId: image}}\n",
    )
    .unwrap();
    let src = r#"arazzo: 1.1.0
info: { title: t, version: 1.0.0 }
sourceDescriptions: [{ name: api, url: api.yaml }]
workflows:
  - workflowId: order
    steps:
      - stepId: create
        operationId: order
        parameters: [{ name: Authorization, in: header, value: Bearer sk-secret-77 }]
        requestBody: { payload: { item: "it's" } }
        successCriteria:
          - condition: $response.body#/total < 100
          - condition: $response.body#/note == 'x'
          - condition: $response.body#/token == 'x'
  - workflowId: text
    steps:
      - stepId: get
        operationId: text
        parameters: [{ name: X-Api-Key, in: header, value: sk-secret-77 }]
        successCriteria: [{ condition: $statusCode == 201 }]
        onFailure: [{ name: again, type: retry, retryLimit: 1 }]
  - workflowId: image
    steps: [{ stepId: get, operationId: image }]
"#;
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let (file, html, junit) = (path("w.arazzo.yaml"), path("r.html"), path("r.xml"));
    std::fs::write(&file, src).unwrap();
    let uri = server.uri();
    let base = [&file, "--base-url", &uri, "--html", &html];
    let clean = |what: &str, text: &str| {
        for secret in ["sk-secret-77", "tk-55512"] {
            assert!(!text.contains(secret), "{secret} in {what}: {text}");
        }
    };

    let (code, out, err) = hornet_exit(&[&["run"], &base[..], &["--junit", &junit]].concat());
    assert_eq!(code, Some(1), "{err}");
    clean("output", &out);
    for part in [
        "criterion failed: $response.body#/total < 100 ($response.body#/total was 120)\n",
        "($response.body#/note was \"for masked-0001\")",
        "($response.body#/token was \"***\")",
        "      response body:\n      | {\"total\":120,\"note\":\"for masked-0001\",",
        "($statusCode was 200)",
        "| ::error::masked-0001\n",
        &format!("| {}…\n", "x".repeat(500)),
        "| line 7\n      | …\n",
        "($statusCode was 500)",
    ] {
        assert!(out.contains(part), "{part} not in {out}");
    }
    // Once for the two tries of `text`, and not for the image.
    assert_eq!(out.matches("response body:").count(), 2, "{out}");
    let junit = std::fs::read_to_string(&junit).unwrap();
    clean("JUnit", &junit);
    assert!(junit.contains("$response.body#/total was 120"), "{junit}");
    let page = std::fs::read_to_string(&html).unwrap();
    clean("report", &page);
    for part in [
        "($response.body#/total was 120)",
        "<h3>Send it again</h3>",
        "curl -iL 'http://127.0.0.1",
        "&apos;Authorization: Bearer &apos;&quot;$MASKED_0001&quot;",
        "--data-raw",
    ] {
        let part = part.replace("'", "&apos;");
        assert!(page.contains(&part), "{part} not in {page}");
    }

    let more = [
        "--rate",
        "20",
        "--duration",
        "1s",
        "-w",
        "order=1",
        "-w",
        "text=1",
    ];
    let (code, out, err) = hornet_exit(&[&["load"], &base[..], &more].concat());
    assert_eq!(code, Some(1), "{err}");
    clean("load output", &out);
    for part in [
        "criterion failed: $response.body#/total < 100 (status 200)\n    for example: $response.body#/total was 120\n",
        "    response body:\n    | {\"total\":120,\"note\":\"for masked-0001\",",
    ] {
        assert!(out.contains(part), "{part} not in {out}");
    }
    let page = std::fs::read_to_string(&html).unwrap();
    clean("load report", &page);
    for part in [
        "<span class=\"muted\">$response.body#/total was 120</span>",
        "<h2>Failed requests</h2>",
        "/order → 200</code>",
        "$MASKED_0001",
    ] {
        assert!(page.contains(part), "{part} not in {page}");
    }
    // Three for each of the four messages.
    assert_eq!(page.matches("<details class=\"sample\">").count(), 12);

    let json = [&base[..3], &more, &["--format", "json"]].concat();
    let (_, out, _) = hornet_exit(&[&["load"], &json[..]].concat());
    clean("JSON", &out);
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    let message = "order/create: criterion failed: $response.body#/total < 100 (status 200)";
    let example = &json["errorExamples"][message];
    assert_eq!(example, "$response.body#/total was 120", "{out}");
}
