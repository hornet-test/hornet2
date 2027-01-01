//! Drives `hornet record` as a client would, up to the files it writes.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};

use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Recording {
    child: Child,
    err: BufReader<ChildStderr>,
    base: String,
}

fn start(target: &str, args: &[&str]) -> Recording {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hornet"))
        .args(["record", "--target", target, "--listen", "127.0.0.1:0"])
        .args(args)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    err.read_line(&mut line).unwrap();
    let base = line.trim().rsplit(' ').next().unwrap().to_string();
    assert!(base.starts_with("http://127.0.0.1:"), "{line}");
    Recording { child, err, base }
}

impl Recording {
    /// Sends `signal` and returns the exit code and the rest of stderr.
    fn stop(mut self, signal: &str) -> (Option<i32>, String) {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args([signal, &pid])
                .status()
                .unwrap()
                .success()
        );
        let mut err = String::new();
        self.err.read_to_string(&mut err).unwrap();
        (self.child.wait().unwrap().code(), err)
    }
}

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn client() -> reqwest::Client {
    let builder = reqwest::Client::builder().no_proxy();
    builder
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

#[tokio::test]
async fn records_a_flow_and_writes_a_workflow() {
    let api = MockServer::start().await;
    let origin = api.uri();
    Mock::given(method("POST"))
        .and(path("/login"))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("location", format!("{origin}/me").as_str())
                .append_header(
                    "set-cookie",
                    "sid=cookie-91ab; Domain=api.test; Path=/; Secure",
                )
                .append_header("set-cookie", "theme=dark; Path=/")
                .set_body_json(json!({"token": "tok-5f1e7a9c22", "user": {"id": 7}})),
        )
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path("/users/7"))
        .and(header("authorization", "Bearer tok-5f1e7a9c22"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"name": "Al"})))
        .mount(&api)
        .await;
    let dir = dir("record-flow");
    let (out, har) = (dir.join("flow.arazzo.yaml"), dir.join("flow.har"));
    let (out, har) = (out.to_str().unwrap(), har.to_str().unwrap());
    let rec = start(&origin, &["-o", out, "--har", har]);
    let login = client()
        .post(format!("{}/login", rec.base))
        .header("origin", &rec.base)
        .header("accept-encoding", "gzip")
        .header("content-type", "application/json")
        .body(r#"{"password": "pass-0091"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 201);
    assert_eq!(login.headers()["location"], format!("{}/me", rec.base));
    let cookies: Vec<_> = login.headers().get_all("set-cookie").iter().collect();
    assert_eq!(cookies, ["sid=cookie-91ab; Path=/", "theme=dark; Path=/"]);
    assert!(login.text().await.unwrap().contains("tok-5f1e7a9c22"));
    let me = client().get(format!("{}/users/7", rec.base));
    let me = me
        .header("authorization", "Bearer tok-5f1e7a9c22")
        .send()
        .await
        .unwrap();
    assert_eq!(me.text().await.unwrap(), r#"{"name":"Al"}"#);
    let mut upgrade = client().get(format!("{}/ws", rec.base));
    upgrade = upgrade
        .header("connection", "upgrade")
        .header("upgrade", "websocket");
    assert_eq!(upgrade.send().await.unwrap().status(), 501);

    let (code, err) = rec.stop("-INT");
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("recorded 2 requests"), "{err}");
    assert!(
        err.contains("get-users-user-id <- $steps.post-login.outputs.id"),
        "{err}"
    );
    assert!(
        err.contains("get-users-user-id <- $steps.post-login.outputs.token"),
        "{err}"
    );
    let mut written = String::new();
    for file in std::fs::read_dir(&dir).unwrap() {
        written += &std::fs::read_to_string(file.unwrap().path()).unwrap();
    }
    for secret in ["tok-5f1e7a9c22", "cookie-91ab", "pass-0091"] {
        assert!(!written.contains(secret), "{secret} in {written}");
    }
    let har: Value = serde_json::from_str(&std::fs::read_to_string(har).unwrap()).unwrap();
    let first = &har["log"]["entries"][0]["request"];
    assert_eq!(first["url"], format!("{origin}/login"));

    // The API saw its own origin, as CSRF checks demand, and no compression.
    let seen = &api.received_requests().await.unwrap()[0].headers;
    assert_eq!(seen["origin"], origin.as_str());
    assert_eq!(seen["accept-encoding"], "identity");

    let run = Command::new(env!("CARGO_BIN_EXE_hornet"))
        .args(["run", out, "-i", "password=pass-0091"])
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{text}");
}

#[tokio::test]
async fn reports_an_unreachable_target_and_keeps_what_it_cannot_import() {
    let dir = dir("record-down");
    let out = dir.join("down.yaml");
    let rec = start("http://127.0.0.1:1", &["-o", out.to_str().unwrap()]);
    let r = client()
        .get(format!("{}/x", rec.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 502);
    assert!(
        r.text()
            .await
            .unwrap()
            .contains("no response from http://127.0.0.1:1")
    );
    let (code, err) = rec.stop("-TERM");
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("nothing left to import"), "{err}");
    let har = std::fs::read_to_string(dir.join("down.recorded.har")).unwrap();
    assert!(har.contains("\"status\": 0"), "{har}");
}

#[test]
fn refuses_before_recording() {
    let dir = dir("record-refuse");
    let taken = dir.join("taken.yaml");
    std::fs::write(dir.join("taken.openapi.yaml"), "x").unwrap();
    let (taken, missing) = (taken.to_str().unwrap(), dir.join("no/x.har"));
    let cases: [(&[&str], &str); 5] = [
        (&["-o", taken], "taken.openapi.yaml already exists"),
        (&["--har", missing.to_str().unwrap()], "no directory for"),
        (&["-o", "a", "--har", "a"], "same file"),
        (&["-o", "a", "--openapi", "nope.yaml"], "no such file"),
        (&[], "required"),
    ];
    for (args, message) in cases {
        let out = Command::new(env!("CARGO_BIN_EXE_hornet"))
            .args(["record", "--target", "http://127.0.0.1:1"])
            .args(args)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains(message), "{args:?}: {err}");
    }
    let rec = start(
        "http://127.0.0.1:1",
        &["--har", dir.join("a.har").to_str().unwrap()],
    );
    let (code, err) = rec.stop("-TERM");
    assert_eq!(code, Some(2));
    assert!(err.contains("no request came through"), "{err}");
}

#[tokio::test]
async fn keeps_pages_when_asked_to() {
    let app = MockServer::start().await;
    let page = ResponseTemplate::new(200).set_body_raw("<h1>About</h1>", "text/html");
    let ok = ResponseTemplate::new(200).set_body_json(json!({"ok": true}));
    for (at, response) in [("/about", page), ("/api/status", ok)] {
        Mock::given(path(at))
            .respond_with(response)
            .mount(&app)
            .await;
    }
    let dir = dir("record-keep-pages");
    for (flag, steps) in [(None, 1), (Some("--keep-pages"), 2)] {
        let out = dir.join(format!("{steps}.arazzo.yaml"));
        let args: Vec<&str> = ["-o", out.to_str().unwrap()]
            .into_iter()
            .chain(flag)
            .collect();
        let recording = start(&app.uri(), &args);
        for at in ["/about", "/api/status"] {
            let url = format!("{}{at}", recording.base);
            client().get(url).send().await.unwrap();
        }
        let (code, err) = recording.stop("-INT");
        assert_eq!(code, Some(0), "{err}");
        assert!(err.contains(&format!("imported {steps} step")), "{err}");
    }
}
