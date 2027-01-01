//! HTML reports: one file without scripts or links to other files, so that it
//! can be kept as a CI artifact, sent to someone and opened anywhere.

mod chart;
mod exchange;
mod load;
mod run;

use std::fmt::Display;

pub use load::render as render_load;
pub use run::render as render_run;

use hornet_core::SpanContext;

use crate::TraceUrl;
use crate::junit::escape;

const STYLE: &str = include_str!("style.css");

/// A page around `body`, which is markup.
fn page(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{}</title>\n<style>\n{STYLE}</style>\n</head>\n<body>\n{body}\n\
         <p class=\"muted\">hornet {}</p>\n</body>\n</html>\n",
        escape(title),
        env!("CARGO_PKG_VERSION"),
    )
}

/// A trace id or what stands for it, as a link if there is somewhere to go.
fn trace_link(span: &SpanContext, label: &str, url: Option<&TraceUrl>) -> String {
    let label = escape(label);
    match url {
        Some(url) => format!(
            "<a href=\"{}\" target=\"_blank\" rel=\"noreferrer\">{label}</a>",
            escape(&url.of(span))
        ),
        None => label,
    }
}

/// A number and what it counts.
fn tile(label: &str, value: impl Display) -> String {
    let value = escape(&value.to_string());
    format!("<div class=\"tile\">{}<b>{value}</b></div>", escape(label))
}

/// Says in words, not only by color, how something ended.
fn mark(passed: bool) -> &'static str {
    match passed {
        true => "<span class=\"ok\">✓ passed</span>",
        false => "<span class=\"bad\">✗ failed</span>",
    }
}
