//! The `curl` command that sends a request again.

use serde_json::Value;

/// The command for a HAR `request` object whose credentials are masked. Each
/// stand-in becomes an environment variable: `masked-0001` is `$MASKED_0001`.
pub fn curl(request: &Value) -> String {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let url = text(&request["url"]);
    let method = text(&request["method"]);
    let post = &request["postData"];
    let body = post["text"].as_str();
    // hornet follows redirects, too.
    let mut args = vec!["curl -iL".to_string()];
    // curl would take these for patterns.
    if url.contains(['[', ']', '{', '}']) {
        args[0].push_str(" --globoff");
    }
    match (method.as_str(), body) {
        ("GET", None) | ("POST", Some(_)) => {}
        ("HEAD", None) => args[0].push_str(" --head"),
        _ => args[0].push_str(&format!(" -X {}", quote(&method))),
    }
    args[0].push_str(&format!(" {}", quote(&url)));
    let mut typed = false;
    for h in request["headers"].as_array().into_iter().flatten() {
        let (name, value) = (text(&h["name"]), text(&h["value"]));
        typed |= name.eq_ignore_ascii_case("content-type");
        // The length may change with the credentials, and the trace is that of
        // the request that failed.
        if ["content-length", "traceparent"].contains(&name.to_ascii_lowercase().as_str()) {
            continue;
        }
        let header = match value.is_empty() {
            true => format!("{name};"),
            false => format!("{name}: {value}"),
        };
        args.push(format!("-H {}", quote(&header)));
    }
    if let Some(body) = body {
        if !typed {
            // Without this curl says that it is a form.
            args.push("-H 'Content-Type:'".into());
        }
        // An argument cannot hold every byte.
        args.push(match post["encoding"] == "base64" || body.contains('\0') {
            true => "--data-binary @body # save the request body to this file first".into(),
            false => format!("--data-raw {}", quote(body)),
        });
    }
    args.join(" \\\n  ")
}

/// Quotes text for a POSIX shell, with variables for the stand-ins in it.
fn quote(text: &str) -> String {
    let literal = |s: &str| match s {
        "" => String::new(),
        s if s.chars().all(|c| c.is_ascii_uppercase()) => s.to_string(),
        s => format!("'{}'", s.replace('\'', r"'\''")),
    };
    const START: &str = "masked-";
    let (mut out, mut from, mut at) = (String::new(), 0, 0);
    while let Some(found) = text[at..].find(START) {
        let start = at + found;
        at = start + START.len();
        let digits = text[at..].bytes().take_while(u8::is_ascii_digit).count();
        if digits < 4 {
            continue;
        }
        out += &literal(&text[from..start]);
        out += &format!("\"$MASKED_{}\"", &text[at..at + digits]);
        at += digits;
        from = at;
    }
    out + &literal(&text[from..])
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use serde_json::json;

    use super::*;

    /// What a shell passes to `curl`.
    fn args(command: &str) -> Vec<String> {
        let script = format!("curl() {{ printf '%s\\0' \"$@\"; }}\n{command}");
        let out = Command::new("sh")
            .args(["-c", &script])
            .env("MASKED_0001", "s3cr3t $x 'y'")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let out = String::from_utf8(out.stdout).unwrap();
        let mut args: Vec<String> = out.split('\0').map(String::from).collect();
        args.pop();
        args
    }

    #[test]
    fn a_shell_reads_back_what_was_sent() {
        let body = "{\"a\": \"it's $HOME `id` masked-1 \\\\ !x\",\n\"t\": \"masked-0001\"}";
        let command = curl(&json!({
            "method": "POST",
            "url": "http://h/a?f[0]=1&t=masked-0001",
            "headers": [
                {"name": "Authorization", "value": "Bearer masked-0001"},
                {"name": "traceparent", "value": "00-1-2-01"},
                {"name": "X-Empty", "value": ""},
            ],
            "postData": {"text": body},
        }));
        let secret = "s3cr3t $x 'y'";
        assert_eq!(
            args(&command),
            [
                "-iL",
                "--globoff",
                &format!("http://h/a?f[0]=1&t={secret}"),
                "-H",
                &format!("Authorization: Bearer {secret}"),
                "-H",
                "X-Empty;",
                "-H",
                "Content-Type:",
                "--data-raw",
                &body.replace("masked-0001", secret),
            ]
        );
    }

    #[test]
    fn methods_and_binary_bodies() {
        let of = |method: &str, post: Value| {
            curl(&json!({"method": method, "url": "http://h/", "postData": post}))
        };
        assert_eq!(of("GET", Value::Null), "curl -iL 'http://h/'");
        assert_eq!(of("HEAD", Value::Null), "curl -iL --head 'http://h/'");
        assert_eq!(of("DELETE", Value::Null), "curl -iL -X DELETE 'http://h/'");
        let binary = of("PUT", json!({"text": "AA==", "encoding": "base64"}));
        assert!(binary.starts_with("curl -iL -X PUT"), "{binary}");
        assert!(binary.contains("--data-binary @body #"), "{binary}");
    }
}
