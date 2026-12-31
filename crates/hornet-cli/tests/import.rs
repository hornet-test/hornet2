//! CLI and end-to-end tests for `hornet import har`.

mod cli_import {
    use serde_json::{Value, json};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn hornet(args: &[&str]) -> (Option<i32>, String, String) {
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
    fn dir(name: &str) -> PathBuf {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn s(p: &Path) -> String {
        p.display().to_string()
    }
    fn headers(pairs: &[(&str, &str)]) -> Value {
        Value::Array(
            pairs
                .iter()
                .map(|(k, v)| json!({"name": k, "value": v}))
                .collect(),
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn entry(
        sec: u32,
        method: &str,
        url: &str,
        req_h: &[(&str, &str)],
        post: Option<(&str, &str)>,
        status: u16,
        resp_h: &[(&str, &str)],
        mime: &str,
        body: Option<&Value>,
    ) -> Value {
        let mut request = json!({"method": method, "url": url, "headers": headers(req_h)});
        if let Some((ct, text)) = post {
            request["postData"] = json!({"mimeType": ct, "text": text});
        }
        let text = body
            .map(|b| match b {
                Value::String(t) => t.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        json!({"startedDateTime": format!("2024-01-01T00:00:{sec:02}.000Z"), "request": request,
            "response": {"status": status, "headers": headers(resp_h), "content": {"mimeType": mime, "text": text}}})
    }
    fn write_har(p: &Path, entries: Vec<Value>) {
        fs::write(
            p,
            json!({"log": {"version": "1.2", "entries": entries}}).to_string(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn imported_workflow_runs_with_runtime_values() {
        let d = dir("import-e2e");
        let har = d.join("e2e.har");
        let (tok, pass) = ("capture-token-abcdef123456", "capture-pass-123");
        write_har(
            &har,
            vec![
                entry(
                    1,
                    "POST",
                    "http://api.test/login",
                    &[("Content-Type", "application/json")],
                    Some((
                        "application/json",
                        &json!({"username": "alice", "password": pass}).to_string(),
                    )),
                    200,
                    &[],
                    "application/json",
                    Some(&json!({"access_token": tok, "user": {"id": 41}})),
                ),
                entry(
                    2,
                    "GET",
                    "http://api.test/users/41",
                    &[("Authorization", &format!("Bearer {tok}"))],
                    None,
                    200,
                    &[],
                    "application/json",
                    Some(&json!({"id": 41, "name": "Alice"})),
                ),
                entry(
                    3,
                    "POST",
                    "http://api.test/orders",
                    &[
                        ("Content-Type", "application/json"),
                        ("Authorization", &format!("Bearer {tok}")),
                    ],
                    Some((
                        "application/json",
                        &json!({"userId": 41, "item": "book"}).to_string(),
                    )),
                    201,
                    &[],
                    "application/json",
                    Some(&json!({"orderId": 77})),
                ),
            ],
        );
        let out = d.join("e2e.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&["import", "har", &s(&har), "-o", &s(&out)]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        let (arazzo, openapi) = (
            fs::read_to_string(&out).unwrap(),
            fs::read_to_string(d.join("e2e.openapi.yaml")).unwrap(),
        );
        for secret in [tok, pass] {
            assert!(
                !arazzo.contains(secret) && !openapi.contains(secret) && !stderr.contains(secret),
                "{secret} leaked"
            );
        }
        assert!(arazzo.contains("$inputs.password"), "{arazzo}");
        assert!(
            arazzo.contains("Bearer {$steps.post-login.outputs.access_token}"),
            "{arazzo}"
        );
        assert!(arazzo.contains("$steps.post-login.outputs.id"), "{arazzo}");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/login"))
            .and(body_json(
                json!({"username": "alice", "password": "runtime-pass-456"}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"access_token": "runtime-token-xyz789", "user": {"id": 99}}),
                ),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users/99"))
            .and(header("authorization", "Bearer runtime-token-xyz789"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": 99, "name": "Bob"})),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/orders"))
            .and(header("authorization", "Bearer runtime-token-xyz789"))
            .and(body_json(json!({"userId": 99, "item": "book"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"orderId": 88})))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let (code, stdout, stderr) = hornet(&[
            "run",
            &s(&out),
            "--base-url",
            &server.uri(),
            "-i",
            "password=runtime-pass-456",
        ]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(stdout.contains("✓ imported"), "{stdout}");
        server.verify().await;
    }

    #[test]
    fn refuses_to_overwrite_without_force() {
        let har = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../conformance/import/captures/skips-redirect.har");
        let d = dir("import-overwrite");
        let out = d.join("out.arazzo.yaml");
        fs::write(&out, "keep me").unwrap();
        let (code, _, err) = hornet(&["import", "har", &s(&har), "-o", &s(&out)]);
        assert_eq!(code, Some(2), "{err}");
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(fs::read_to_string(&out).unwrap(), "keep me");
        assert!(!d.join("out.openapi.yaml").exists());
        let d2 = dir("import-overwrite-gen");
        let out2 = d2.join("out.arazzo.yaml");
        fs::write(d2.join("out.openapi.yaml"), "keep me").unwrap();
        let (code, _, err) = hornet(&["import", "har", &s(&har), "-o", &s(&out2)]);
        assert_eq!(code, Some(2), "{err}");
        assert!(err.contains("out.openapi.yaml"), "{err}");
        assert!(!out2.exists());
        let (code, _, err) = hornet(&["import", "har", &s(&har), "-o", &s(&out2), "--force"]);
        assert_eq!(code, Some(0), "{err}");
        assert!(out2.exists() && d2.join("out.openapi.yaml").exists());
        assert_ne!(fs::read_to_string(&out2).unwrap(), "keep me");
    }

    fn openapi_fixture() -> &'static str {
        "openapi: 3.1.0\ninfo: {title: pets, version: \"1.0.0\"}\nservers:\n  - url: http://api.test/v1\npaths:\n  /pets/{petId}:\n    get:\n      operationId: getPet\n      parameters:\n        - {name: petId, in: path, required: true, schema: {type: string}}\n      responses:\n        \"200\": {description: ok}\n  /pets/special:\n    get:\n      operationId: getSpecial\n      responses:\n        \"200\": {description: ok}\n"
    }

    #[test]
    fn matches_supplied_openapi_and_generates_only_the_difference() {
        let d = dir("import-openapi");
        let openapi = d.join("openapi.yaml");
        fs::write(&openapi, openapi_fixture()).unwrap();
        let har = d.join("api.har");
        write_har(
            &har,
            vec![
                entry(
                    1,
                    "GET",
                    "http://api.test/v1/pets/7",
                    &[],
                    None,
                    200,
                    &[],
                    "application/json",
                    Some(&json!({"id": 7, "name": "Rex"})),
                ),
                entry(
                    2,
                    "GET",
                    "http://api.test/v1/pets/special",
                    &[],
                    None,
                    200,
                    &[],
                    "application/json",
                    Some(&json!({"id": 7})),
                ),
                entry(
                    3,
                    "GET",
                    "http://api.test/v1/status",
                    &[],
                    None,
                    200,
                    &[],
                    "application/json",
                    Some(&json!({"ok": true})),
                ),
            ],
        );
        let out = d.join("out.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&[
            "import",
            "har",
            &s(&har),
            "-o",
            &s(&out),
            "--openapi",
            &s(&openapi),
        ]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        let doc: Value = serde_yaml_ng::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
        let sources = doc["sourceDescriptions"].as_array().unwrap();
        assert_eq!(sources.len(), 2, "{doc}");
        assert_eq!(sources[0]["url"], "openapi.yaml");
        assert_eq!(sources[1]["url"], "out.openapi.yaml");
        let steps = doc["workflows"][0]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3);
        let ids: Vec<&str> = steps
            .iter()
            .filter_map(|st| st["operationId"].as_str())
            .collect();
        assert!(
            ids.contains(&"$sourceDescriptions.openapi.getPet"),
            "{ids:?}"
        );
        assert!(
            ids.contains(&"$sourceDescriptions.openapi.getSpecial"),
            "{ids:?}"
        );
        assert!(
            ids.iter()
                .any(|id| id.starts_with("$sourceDescriptions.out.")),
            "{ids:?}"
        );
        let generated: Value =
            serde_yaml_ng::from_str(&fs::read_to_string(d.join("out.openapi.yaml")).unwrap())
                .unwrap();
        assert_eq!(
            generated["paths"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            vec!["/v1/status"],
            "{generated}"
        );
        assert_eq!(generated["servers"][0]["url"], "http://api.test");
        let (code, stdout, stderr) = hornet(&["validate", &s(&out)]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(stdout.contains(": ok"), "{stdout}");
        let har2 = d.join("all.har");
        write_har(
            &har2,
            vec![entry(
                1,
                "GET",
                "http://api.test/v1/pets/7",
                &[],
                None,
                200,
                &[],
                "application/json",
                Some(&json!({"id": 7})),
            )],
        );
        let sub = d.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let out2 = sub.join("rel.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&[
            "import",
            "har",
            &s(&har2),
            "-o",
            &s(&out2),
            "--openapi",
            &s(&openapi),
        ]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(!sub.join("rel.openapi.yaml").exists());
        let doc: Value = serde_yaml_ng::from_str(&fs::read_to_string(&out2).unwrap()).unwrap();
        assert_eq!(doc["sourceDescriptions"].as_array().unwrap().len(), 1);
        assert_eq!(doc["sourceDescriptions"][0]["url"], "../openapi.yaml");
    }

    #[test]
    fn filters_by_origin_and_generates_one_document_per_origin() {
        let d = dir("import-origins");
        let har = d.join("two.har");
        write_har(
            &har,
            vec![
                entry(
                    1,
                    "GET",
                    "http://one.test/a",
                    &[],
                    None,
                    200,
                    &[],
                    "application/json",
                    Some(&json!({"a": 1})),
                ),
                entry(
                    2,
                    "GET",
                    "https://two.test/b",
                    &[],
                    None,
                    200,
                    &[],
                    "application/json",
                    Some(&json!({"b": 2})),
                ),
            ],
        );
        let out = d.join("all.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&["import", "har", &s(&har), "-o", &s(&out)]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(
            d.join("all.one_test.openapi.yaml").exists()
                && d.join("all.two_test.openapi.yaml").exists(),
            "{stderr}"
        );
        let doc: Value = serde_yaml_ng::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(doc["sourceDescriptions"].as_array().unwrap().len(), 2);
        assert_eq!(doc["workflows"][0]["steps"].as_array().unwrap().len(), 2);
        let one: Value = serde_yaml_ng::from_str(
            &fs::read_to_string(d.join("all.one_test.openapi.yaml")).unwrap(),
        )
        .unwrap();
        assert!(
            one["paths"].get("/a").is_some() && one["paths"].get("/b").is_none(),
            "{one}"
        );
        let out2 = d.join("one.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&[
            "import",
            "har",
            &s(&har),
            "-o",
            &s(&out2),
            "--origin",
            "http://one.test",
        ]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        let doc: Value = serde_yaml_ng::from_str(&fs::read_to_string(&out2).unwrap()).unwrap();
        assert_eq!(doc["sourceDescriptions"].as_array().unwrap().len(), 1);
        assert_eq!(doc["workflows"][0]["steps"].as_array().unwrap().len(), 1);
        let generated: Value =
            serde_yaml_ng::from_str(&fs::read_to_string(d.join("one.openapi.yaml")).unwrap())
                .unwrap();
        assert!(
            generated["paths"].get("/a").is_some() && generated["paths"].get("/b").is_none(),
            "{generated}"
        );
    }

    #[test]
    fn unusable_inputs_exit_two() {
        let d = dir("import-errors");
        let out = d.join("out.arazzo.yaml");
        let (code, _, err) = hornet(&["import", "har", &s(&d.join("missing.har")), "-o", &s(&out)]);
        assert_eq!(code, Some(2), "{err}");
        let bad = d.join("bad.har");
        fs::write(&bad, "{not json").unwrap();
        let (code, _, err) = hornet(&["import", "har", &s(&bad), "-o", &s(&out)]);
        assert_eq!(code, Some(2), "{err}");
        let not_har = d.join("not-har.json");
        fs::write(&not_har, r#"{"hello":"world"}"#).unwrap();
        let (code, _, err) = hornet(&["import", "har", &s(&not_har), "-o", &s(&out)]);
        assert_eq!(code, Some(2), "{err}");
        let static_only = d.join("static.har");
        write_har(
            &static_only,
            vec![entry(
                1,
                "GET",
                "http://x.test/app.js",
                &[],
                None,
                200,
                &[],
                "application/javascript",
                Some(&Value::String("x".into())),
            )],
        );
        let (code, _, err) = hornet(&["import", "har", &s(&static_only), "-o", &s(&out)]);
        assert_eq!(code, Some(2), "{err}");
        assert!(
            err.contains("nothing left to import") && err.contains("static=1"),
            "{err}"
        );
        assert!(!out.exists());
    }

    #[test]
    fn secrets_never_appear_in_files_or_output() {
        let d = dir("import-secrets");
        let har = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../conformance/import/captures/secrets.har");
        let out = d.join("secrets-out.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&["import", "har", &s(&har), "-o", &s(&out)]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        let secrets = [
            "UltraSecretPassw0rd!",
            "SessionCookieValue12345",
            "QueryApiKeyValue67890",
            "HeaderBearerTokenABCDEF123",
            "XApiKeyValue567890",
            "ClientSecretValue012345",
            "NestedTokenValue98765",
            "DifferentPasswordValue!",
        ];
        let files = [
            fs::read_to_string(&out).unwrap(),
            fs::read_to_string(d.join("secrets-out.openapi.yaml")).unwrap(),
        ];
        for secret in secrets {
            assert!(
                !stdout.contains(secret) && !stderr.contains(secret),
                "{secret} in output"
            );
            assert!(
                files.iter().all(|f| !f.contains(secret)),
                "{secret} in file"
            );
        }
        for want in [
            "required inputs:",
            "hornet run",
            "password",
            "cookie `sid`",
            "no cookie jar",
        ] {
            assert!(stderr.contains(want), "{want}: {stderr}");
        }
    }
    #[test]
    fn never_overwrites_inputs_and_uses_captured_openapi_name() {
        let d = dir("import-protect-inputs");
        let har = d.join("capture.har");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../conformance/import/captures/skips-redirect.har"),
            &har,
        )
        .unwrap();
        let openapi = d.join("shop.openapi.yaml");
        fs::write(&openapi, openapi_fixture()).unwrap();
        let out = d.join("shop.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&[
            "import",
            "har",
            &s(&har),
            "-o",
            &s(&out),
            "--openapi",
            &s(&openapi),
            "--force",
        ]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert_eq!(fs::read_to_string(&openapi).unwrap(), openapi_fixture());
        let captured = d.join("shop.captured.openapi.yaml");
        assert!(captured.exists(), "{stderr}");
        assert!(!d.join("shop.openapi.yaml.bak").exists());
        let arazzo = fs::read_to_string(&out).unwrap();
        assert!(arazzo.contains("shop.captured.openapi.yaml"), "{arazzo}");

        let har_before = fs::read(&har).unwrap();
        let (code, _, err) = hornet(&["import", "har", &s(&har), "-o", &s(&har), "--force"]);
        assert_eq!(code, Some(2), "{err}");
        assert!(err.contains("HAR"), "{err}");
        assert_eq!(fs::read(&har).unwrap(), har_before);

        let (code, _, err) = hornet(&[
            "import",
            "har",
            &s(&har),
            "-o",
            &s(&openapi),
            "--openapi",
            &s(&openapi),
            "--force",
        ]);
        assert_eq!(code, Some(2), "{err}");
        assert!(err.contains("--openapi"), "{err}");
        assert_eq!(fs::read_to_string(&openapi).unwrap(), openapi_fixture());

        let d2 = dir("import-protect-har-name");
        let har2 = d2.join("shop.openapi.yaml");
        fs::copy(&har, &har2).unwrap();
        let out2 = d2.join("shop.arazzo.yaml");
        let (code, _, err) = hornet(&["import", "har", &s(&har2), "-o", &s(&out2), "--force"]);
        assert_eq!(code, Some(0), "{err}");
        assert_eq!(fs::read(&har2).unwrap(), har_before);
        assert!(d2.join("shop.captured.openapi.yaml").exists(), "{err}");
    }

    #[test]
    fn inputs_use_the_captured_json_type() {
        let d = dir("import-input-types");
        let har = d.join("numeric.har");
        write_har(
            &har,
            vec![entry(
                1,
                "POST",
                "http://types.test/login",
                &[("Content-Type", "application/json")],
                Some(("application/json", r#"{"password":12345678}"#)),
                200,
                &[],
                "application/json",
                Some(&json!({"ok": true})),
            )],
        );
        let out = d.join("types.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&["import", "har", &s(&har), "-o", &s(&out)]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        let doc: Value = serde_yaml_ng::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(
            doc["workflows"][0]["inputs"]["properties"]["password"]["type"], "integer",
            "{doc}"
        );
    }

    #[tokio::test]
    async fn imported_numeric_to_string_dependency_runs() {
        let d = dir("import-numeric-string-run");
        let har = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../conformance/import/captures/value-only.har");
        let out = d.join("value.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&["import", "har", &s(&har), "-o", &s(&out)]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/home"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"landing": "dashboard", "theme": "shipped"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/dashboard"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/cart"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 48213})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/orders"))
            .and(body_json(json!({"cartId": "48213"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        let (code, stdout, stderr) = hornet(&["run", &s(&out), "--base-url", &server.uri()]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        server.verify().await;
    }

    #[test]
    fn secret_safety_failure_exits_two_without_writing_files() {
        let d = dir("import-secret-safety-net");
        let har = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../conformance/import/captures/safety-net.har");
        let out = d.join("out.arazzo.yaml");
        let (code, stdout, stderr) = hornet(&[
            "import",
            "har",
            &s(&har),
            "-o",
            &s(&out),
            "--workflow-id",
            "LEAKeee",
        ]);
        assert_eq!(code, Some(2), "{stdout}{stderr}");
        assert!(
            stderr.contains("could not be safely removed") && !stderr.contains("LEAKeee"),
            "{stderr}"
        );
        assert!(!out.exists());
        assert!(!d.join("out.openapi.yaml").exists());
    }
}
