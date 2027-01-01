//! A request and its response, as both reports show them.

use std::fmt::Write;
use std::time::Duration;

use hornet_core::har::{Exchange, Masker};
use hornet_core::timing::Timings;
use serde_json::Value;

use super::chart::number;
use crate::curl::curl;
use crate::junit::escape;

/// Longer bodies are cut.
const MAX_BODY: usize = 20_000;

/// The request and response of `e`, and for a step that failed the command
/// that sends the request again.
pub fn exchange(mask: &mut Masker, e: &Exchange, failed: bool) -> String {
    let entry = mask.entry(e);
    let headers = |message: &Value| -> Vec<(String, String)> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let list = message["headers"].as_array().into_iter().flatten();
        list.map(|h| (text(&h["name"]), text(&h["value"])))
            .collect()
    };
    let request = &entry["request"];
    let mut out = table("Request headers", &headers(request));
    out += &body("Request body", &request["postData"]);
    if e.response.is_some() {
        let response = &entry["response"];
        out += &table("Response headers", &headers(response));
        out += &body("Response body", &response["content"]);
    }
    if failed {
        let command = curl(request);
        let _ = writeln!(out, "<h3>Send it again</h3>");
        if command.contains("$MASKED_") {
            out.push_str(
                "<p>Credentials are left out: set the <code>MASKED_</code> variables to yours first.</p>\n",
            );
        }
        let _ = writeln!(out, "<pre>{}</pre>", escape(&command));
    }
    out
}

pub fn table(title: &str, rows: &[(String, String)]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut out = format!("<h3>{title}</h3>\n<table>\n");
    for (k, v) in rows {
        let (k, v) = (escape(k), escape(&cut(v)));
        let _ = writeln!(
            out,
            "<tr><td><code>{k}</code></td><td><code>{v}</code></td></tr>"
        );
    }
    out + "</table>\n"
}

/// The body in a HAR `postData` or `content` object.
fn body(title: &str, body: &Value) -> String {
    let Some(text) = body["text"].as_str().filter(|t| !t.is_empty()) else {
        return String::new();
    };
    let shown = if body["encoding"] == "base64" {
        format!(
            "({}, not shown)",
            body["mimeType"].as_str().unwrap_or("binary")
        )
    } else {
        let json = serde_json::from_str::<Value>(text).ok();
        let json = json.filter(|v| v.is_object() || v.is_array());
        let pretty = json.and_then(|v| serde_json::to_string_pretty(&v).ok());
        cut(pretty.as_deref().unwrap_or(text))
    };
    format!("<h3>{title}</h3>\n<pre>{}</pre>\n", escape(&shown))
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_BODY) {
        Some((end, _)) => format!(
            "{}\n… (cut here; `hornet run --har` writes all of it)",
            &text[..end]
        ),
        None => text.to_string(),
    }
}

/// The phases of a request that there were, as text.
pub fn phases(t: &Timings, separator: &str) -> String {
    let all = Timings::NAMES.into_iter().zip(t.phases());
    let all = all.filter_map(|(name, took)| {
        let ms = took?.as_secs_f64() * 1000.0;
        Some(format!("{name} {} ms", number(ms)))
    });
    all.collect::<Vec<_>>().join(separator)
}

pub fn duration(d: Duration) -> String {
    match d.as_secs_f64() {
        s if s >= 1.0 => format!("{s:.2} s"),
        s => format!("{:.0} ms", s * 1000.0),
    }
}
