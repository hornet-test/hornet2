//! Runs the labelled HAR cases in `/conformance/import` and reports
//! dependency precision and recall over the whole set.

mod import_cases {
    use hornet_core::import::{
        Dependency, ImportOptions, ImportResult, OpenApiSource, import_har, parse_har,
    };
    use hornet_core::model::OrReusable;
    use indexmap::IndexMap;
    use serde::Deserialize;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Case {
        #[serde(default)]
        name: Option<String>,
        har: String,
        #[serde(default)]
        origins: Vec<String>,
        openapi: Option<String>,
        workflow_id: Option<String>,
        #[serde(default)]
        keep_pages: bool,
        expect: Expect,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Expect {
        steps: Option<usize>,
        error: Option<String>,
        #[serde(default)]
        dependencies: Vec<DepExpect>,
        #[serde(default)]
        inputs: Vec<String>,
        #[serde(default)]
        forbidden: Vec<String>,
        #[serde(default, rename = "warnings_contain")]
        warnings: Vec<String>,
        skipped: Option<IndexMap<String, usize>>,
        /// Whether the workflow must declare `x-cookie-jar: true`.
        #[serde(default)]
        cookie_jar: bool,
        /// Names of the parameters with `x-from-cookie`, in step order.
        #[serde(default)]
        headers_from_cookies: Vec<String>,
    }
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
    struct DepExpect {
        consumer: String,
        producer: String,
        output: String,
    }

    fn deps(list: &[Dependency]) -> Vec<DepExpect> {
        let mut out: Vec<_> = list
            .iter()
            .map(|d| DepExpect {
                consumer: d.consumer.clone(),
                producer: d.producer.clone(),
                output: d.output.clone(),
            })
            .collect();
        out.sort();
        out
    }
    fn text(r: &ImportResult) -> String {
        let mut s = serde_yaml_ng::to_string(&r.arazzo).unwrap();
        for d in &r.openapi {
            s += &serde_yaml_ng::to_string(&d.document).unwrap();
        }
        for d in &r.dependencies {
            s += &format!("{}{}{}{}", d.consumer, d.expression, d.producer, d.output);
        }
        s += &r.inputs.concat();
        s += &r.warnings.concat();
        s
    }

    #[test]
    fn import_cases() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/import");
        let mut files: Vec<_> = fs::read_dir(&dir)
            .expect("conformance/import exists")
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
            .collect();
        files.sort();
        assert!(!files.is_empty());
        let (mut failures, mut want_all, mut got_all) =
            (Vec::new(), BTreeSet::new(), BTreeSet::new());
        let (mut want_count, mut got_count) = (0usize, 0usize);
        for path in &files {
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let case: Case = match serde_yaml_ng::from_str(&fs::read_to_string(path).unwrap()) {
                Ok(c) => c,
                Err(e) => {
                    failures.push(format!("{stem}: bad case: {e}"));
                    continue;
                }
            };
            let label = case.name.clone().unwrap_or_else(|| stem.clone());
            let har = match parse_har(&fs::read_to_string(dir.join(&case.har)).unwrap()) {
                Ok(h) => h,
                Err(e) => {
                    failures.push(format!("{label}: {e}"));
                    continue;
                }
            };
            let openapi = case.openapi.as_ref().map(|f| {
                let p = dir.join(f);
                OpenApiSource {
                    name: p.file_stem().unwrap().to_string_lossy().to_string(),
                    url: p.file_name().unwrap().to_string_lossy().to_string(),
                    doc: serde_yaml_ng::from_str(&fs::read_to_string(&p).unwrap()).unwrap(),
                }
            });
            let opts = ImportOptions {
                origins: case.origins.clone(),
                workflow_id: case.workflow_id.clone(),
                openapi,
                keep_pages: case.keep_pages,
                output_stem: "out".into(),
            };
            let r = match import_har(&har, &opts) {
                Ok(r) => r,
                Err(error) => {
                    if case.expect.error.as_deref() != Some(error) {
                        failures.push(format!("{label}: unexpected import error: {error}"));
                    }
                    continue;
                }
            };
            if let Some(expected) = &case.expect.error {
                failures.push(format!("{label}: expected import error {expected:?}"));
                continue;
            }
            let again = import_har(&har, &opts).expect("repeat import");
            if text(&r) != text(&again)
                || r.openapi.len() != again.openapi.len()
                || r.openapi
                    .iter()
                    .zip(&again.openapi)
                    .any(|(a, b)| a.file_name != b.file_name || a.document != b.document)
            {
                failures.push(format!("{label}: output is not deterministic"));
            }
            let jar = r.arazzo.workflows[0]
                .extensions
                .contains_key("x-cookie-jar");
            let copied: Vec<_> = r.arazzo.workflows[0]
                .steps
                .iter()
                .flat_map(|s| &s.parameters)
                .filter_map(|p| match p {
                    OrReusable::Inline(p) if p.extensions.contains_key("x-from-cookie") => {
                        Some(p.name.clone())
                    }
                    _ => None,
                })
                .collect();
            if copied != case.expect.headers_from_cookies {
                failures.push(format!("{label}: headers from cookies {copied:?}"));
            }
            if jar != case.expect.cookie_jar {
                failures.push(format!("{label}: x-cookie-jar is {jar}"));
            }
            if r.arazzo.arazzo != "1.1.0" {
                failures.push(format!("{label}: version {}", r.arazzo.arazzo));
            }
            let diags = hornet_core::validate(&r.arazzo);
            if !diags.is_empty() {
                let list: Vec<String> = diags.iter().map(ToString::to_string).collect();
                failures.push(format!("{label}: validation:\n    {}", list.join("\n    ")));
            }
            if let Some(n) = case.expect.steps
                && r.steps != n
            {
                failures.push(format!("{label}: expected {n} steps, got {}", r.steps));
            }
            if r.inputs != case.expect.inputs {
                failures.push(format!(
                    "{label}: inputs expected {:?}, got {:?}",
                    case.expect.inputs, r.inputs
                ));
            }
            if let Some(s) = &case.expect.skipped
                && *s != r.skipped
            {
                failures.push(format!(
                    "{label}: skipped expected {s:?}, got {:?}",
                    r.skipped
                ));
            }
            for w in &case.expect.warnings {
                if !r.warnings.iter().any(|x| x.contains(w)) {
                    failures.push(format!("{label}: no warning like {w:?}: {:?}", r.warnings));
                }
            }
            let out = text(&r);
            for secret in &case.expect.forbidden {
                if out.contains(secret) {
                    failures.push(format!(
                        "{label}: captured value {secret:?} appears in output"
                    ));
                }
            }
            let (mut want, got) = (case.expect.dependencies.clone(), deps(&r.dependencies));
            want.sort();
            if want != got {
                failures.push(format!(
                    "{label}: dependencies expected {want:?}, got {got:?}"
                ));
            }
            for d in &want {
                want_all.insert((label.clone(), d.clone()));
                want_count += 1;
            }
            for d in &got {
                got_all.insert((label.clone(), d.clone()));
                got_count += 1;
            }
        }
        let tp = want_all.intersection(&got_all).count();
        let precision = if got_all.is_empty() {
            1.0
        } else {
            tp as f64 / got_all.len() as f64
        };
        let recall = if want_all.is_empty() {
            1.0
        } else {
            tp as f64 / want_all.len() as f64
        };
        println!(
            "import conformance: precision {precision:.3} ({tp}/{}), recall {recall:.3} ({tp}/{})",
            got_all.len(),
            want_all.len()
        );
        assert_eq!((want_all.len(), got_all.len()), (want_count, got_count));
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }
    fn run_fixture(har_name: &str, openapi: Option<&str>) -> ImportResult {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/import");
        let har =
            parse_har(&fs::read_to_string(dir.join("captures").join(har_name)).unwrap()).unwrap();
        let openapi = openapi.map(|file| {
            let path = dir.join(file);
            OpenApiSource {
                name: path.file_stem().unwrap().to_string_lossy().to_string(),
                url: file.to_string(),
                doc: serde_yaml_ng::from_str(&fs::read_to_string(path).unwrap()).unwrap(),
            }
        });
        let opts = ImportOptions {
            origins: Vec::new(),
            keep_pages: false,
            workflow_id: None,
            openapi,
            output_stem: "out".into(),
        };
        import_har(&har, &opts).unwrap()
    }

    fn yaml_text(r: &ImportResult) -> String {
        let mut s = serde_yaml_ng::to_string(&r.arazzo).unwrap();
        for doc in &r.openapi {
            s += &serde_yaml_ng::to_string(&doc.document).unwrap();
        }
        s
    }

    #[test]
    fn value_only_words_stay_literal_and_number_to_string_uses_embedded_form() {
        let r = run_fixture("value-only.har", None);
        let text = yaml_text(&r);
        assert!(text.contains("'{$steps.get-cart.outputs.id}'"), "{text}");
        let generated = &r.openapi[0].document;
        let paths = generated["paths"].as_object().unwrap();
        assert!(paths.contains_key("/dashboard"), "{paths:?}");
        assert!(paths.contains_key("/search"), "{paths:?}");
    }

    #[test]
    fn remaining_import_rules_redact_path_secrets_and_reject_weak_links() {
        let r = run_fixture("remaining-rules.har", None);
        let text = yaml_text(&r);
        assert!(!text.contains("LEAKeee"), "{text}");
        assert_eq!(r.dependencies.len(), 0, "{:?}", deps(&r.dependencies));
        let paths = r.openapi[0].document["paths"].as_object().unwrap();
        assert!(paths.contains_key("/e/{eId}"), "{paths:?}");
        assert!(
            r.warnings
                .iter()
                .any(|w| { w.contains("unsupported") && w.contains("application/yaml") }),
            "{:?}",
            r.warnings
        );
    }

    #[test]
    fn matched_openapi_literal_secret_path_is_not_rewritten() {
        let r = run_fixture(
            "remaining-rules.har",
            Some("sources/literal-secret.openapi.yaml"),
        );
        let step = r.arazzo.workflows[0]
            .steps
            .iter()
            .find(|step| {
                step.operation_id
                    .as_deref()
                    .is_some_and(|id| id.ends_with(".literalCredentialPath"))
            })
            .expect("literal OpenAPI path matched");
        assert!(step.operation_path.is_none());
        assert!(step.parameters.iter().all(|parameter| match parameter {
            hornet_core::model::OrReusable::Inline(parameter) => {
                parameter.location != Some(hornet_core::model::ParameterLocation::Path)
            }
            hornet_core::model::OrReusable::Reusable(_) => true,
        }));
    }

    #[test]
    fn capture_rules_drop_conditionals_and_keep_direct_redirects() {
        let r = run_fixture("capture-rules.har", None);
        let steps: Vec<String> = r.arazzo.workflows[0]
            .steps
            .iter()
            .map(|s| s.step_id.clone())
            .collect();
        assert_eq!(
            steps,
            [
                "post-login",
                "get-data",
                "get-thing",
                "get-old2",
                "get-other",
                "get-target",
                "get-api-png",
                "get-a",
                "get-c",
                "get-b",
                "get-d",
            ]
        );
        let generated = &r.openapi[0].document;
        let paths = generated["paths"].as_object().unwrap();
        assert!(paths.contains_key("/login"), "{paths:?}");
        assert!(!paths.contains_key("/app"), "{paths:?}");
        assert!(
            generated["paths"]["/login"]["post"]["responses"]["200"]["content"]["text/html"]
                .is_object()
        );
        let data = &generated["paths"]["/data"]["get"]["responses"]["200"];
        assert!(data.get("content").is_none(), "{data}");
        let thing = &generated["paths"]["/thing"]["get"];
        let params = thing["parameters"].as_array().unwrap();
        assert_eq!(params.len(), 1, "{params:?}");
        assert_eq!(params[0]["name"], "If-Match");
        assert!(paths.contains_key("/api.png"), "{paths:?}");
        let text = yaml_text(&r);
        assert!(!text.contains("If-None-Match"), "{text}");
        assert!(!text.contains("If-Modified-Since"), "{text}");
        assert!(!text.contains("Accept"), "{text}");
        assert!(!text.contains("304"), "{text}");
    }

    #[test]
    fn text_body_json_keeps_content_type_and_structured_secrets_become_inputs() {
        let r = run_fixture("text-secrets.har", None);
        let text = yaml_text(&r);
        assert!(text.contains("text/plain;charset=UTF-8"), "{text}");
        assert!(text.contains("'{$inputs.password}'"), "{text}");
        assert!(text.contains("$inputs.body"), "{text}");
        for secret in [
            "plain-text-pass-999",
            "xml-pass-888",
            "nested-pass-777",
            "passphrase-secret-666",
            "private-key-secret-555",
            "access-key-secret-444",
            "jwt-secret-333",
            "x-session-secret-222",
            "query-access-secret-111",
            "header-session-secret-222",
        ] {
            assert!(!text.contains(secret), "{secret} leaked in {text}");
        }
        assert!(r.warnings.iter().any(|w| w.contains("secret-like key")));
        let login = &r.openapi[0].document["paths"]["/json-text"]["post"]["requestBody"]["content"]
            ["text/plain;charset=UTF-8"]["schema"];
        assert_eq!(login["type"], "object");
        assert!(login["properties"]["password"].is_object(), "{login}");
    }

    #[test]
    fn openapi_matching_respects_captured_origins() {
        let r = run_fixture("server-origins.har", Some("sources/servers.openapi.yaml"));
        let arazzo = serde_yaml_ng::to_string(&r.arazzo).unwrap();
        assert!(
            arazzo.contains("$sourceDescriptions.servers_openapi.getPet"),
            "{arazzo}"
        );
        assert!(
            arazzo.contains("$sourceDescriptions.out.getV1PetsPetId"),
            "{arazzo}"
        );
        assert_eq!(r.openapi.len(), 1);
        assert_eq!(r.openapi[0].origin, "http://analytics.test");
        assert!(
            r.openapi[0].document["paths"]
                .get("/v1/pets/{petId}")
                .is_some(),
            "{}",
            r.openapi[0].document
        );
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);

        let staging = run_fixture("staging-origin.har", Some("sources/servers.openapi.yaml"));
        let arazzo = serde_yaml_ng::to_string(&staging.arazzo).unwrap();
        assert!(
            arazzo.contains("$sourceDescriptions.servers_openapi.getPet"),
            "{arazzo}"
        );
        assert!(staging.openapi.is_empty());
        assert!(
            staging
                .warnings
                .iter()
                .any(|w| w.contains("base-url") && w.contains("server")),
            "{:?}",
            staging.warnings
        );
    }

    #[test]
    fn auth_schemes_keep_scheme_text_and_input_the_credential() {
        let r = run_fixture("auth-schemes.har", None);
        let arazzo = serde_yaml_ng::to_string(&r.arazzo).unwrap();
        assert!(
            arazzo.contains("Token {$steps.post-login.outputs.token}"),
            "{arazzo}"
        );
        assert!(arazzo.contains("ApiKey {$inputs.token}"), "{arazzo}");
        assert!(arazzo.contains("$inputs.Authorization"), "{arazzo}");
        assert!(!arazzo.contains("dXNlcjpwYXNzd29yZA=="), "{arazzo}");
    }

    #[test]
    fn secret_scan_ignores_text_that_was_not_captured() {
        let har = parse_har(
            r#"{"log":{"entries":[{"request":{"method":"GET","url":"https://petstore.test/pets",
            "headers":[{"name":"Cookie","value":"tenant=petstore; fmt=string"}]},
            "response":{"status":200,"content":{"mimeType":"application/json","text":"[{\"n\":\"x\"}]"}}}]}}"#,
        )
        .unwrap();
        let r = import_har(&har, &ImportOptions::default()).unwrap();
        assert_eq!(r.inputs, ["tenant", "fmt"]);
    }

    #[test]
    fn query_requests_need_openapi_3_2() {
        let import = |method: &str| {
            let har = format!(
                r#"{{"log":{{"entries":[{{"request":{{"method":"{method}","url":"https://petstore.test/pets"}},
                "response":{{"status":200}}}}]}}}}"#
            );
            let r = import_har(&parse_har(&har).unwrap(), &ImportOptions::default()).unwrap();
            r.openapi[0].document.clone()
        };
        let doc = import("QUERY");
        assert_eq!(doc["openapi"], "3.2.0");
        assert_eq!(doc["paths"]["/pets"]["query"]["operationId"], "queryPets");
        assert_eq!(import("GET")["openapi"], "3.1.0");
    }
}
