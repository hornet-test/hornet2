//! Extensions from Redocly Respect that hornet runs as Respect does:
//! `x-operation` (call a URL without an OpenAPI operation) and `x-security`
//! (authentication values for a security scheme), on workflows and steps.

use serde_json::Value;

use crate::model::{ParameterLocation, Step, Workflow};
use crate::openapi::Sources;
use crate::runtime::{Runtime, to_text};

/// A step's `x-operation`.
#[derive(Debug, Clone, PartialEq)]
pub struct XOperation {
    /// The URL with embedded expressions rendered.
    pub url: String,
    /// Upper-case HTTP method.
    pub method: String,
}

/// Reads and renders a step's `x-operation`, if it has one.
pub fn x_operation(step: &Step, rt: &Runtime) -> Option<Result<XOperation, String>> {
    let x = step.extensions.get("x-operation")?;
    Some((|| {
        let field = |k: &str| {
            x.get(k)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("x-operation needs a string `{k}`"))
        };
        // Like Respect, accept a whole expression (`$inputs.url`) as well as
        // a template (`{$inputs.host}/health`).
        let url = rt
            .resolve(&Value::String(field("url")?.to_string()))
            .map_err(|e| e.to_string())?;
        let url = to_text(&url);
        Ok(XOperation {
            url,
            method: field("method")?.to_ascii_uppercase(),
        })
    })())
}

/// The parameters that the workflow's and then the step's `x-security`
/// entries add to the request. `source` names the source description of
/// the step's operation, where a plain `schemeName` is looked up.
pub fn security_parameters(
    workflow: &Workflow,
    step: &Step,
    sources: &Sources,
    source: Option<&str>,
    rt: &Runtime,
) -> Result<Vec<(ParameterLocation, String, String)>, String> {
    let mut entries = Vec::new();
    for ext in [&workflow.extensions, &step.extensions] {
        match ext.get("x-security") {
            None => {}
            Some(Value::Array(list)) => entries.extend(list.iter().cloned()),
            Some(_) => return Err("x-security must be a list of entries".into()),
        }
    }
    let mut out = Vec::new();
    for entry in entries {
        let scheme = scheme(&entry, sources, source)?;
        let values = rt
            .resolve(entry.get("values").unwrap_or(&Value::Null))
            .map_err(|e| e.to_string())?;
        let value = |k: &str| {
            values
                .get(k)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
                .map(to_text)
                .ok_or_else(|| format!("x-security: missing value `{k}`"))
        };
        let kind = scheme.get("type").and_then(Value::as_str).unwrap_or("");
        let http = scheme
            .get("scheme")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let header = |v: String| (ParameterLocation::Header, "Authorization".to_string(), v);
        out.push(match (kind, http.as_str()) {
            ("apiKey", _) => {
                let location = match scheme.get("in").and_then(Value::as_str) {
                    Some("header") => ParameterLocation::Header,
                    Some("query") => ParameterLocation::Query,
                    Some("cookie") => ParameterLocation::Cookie,
                    other => return Err(format!("x-security: apiKey `in` {other:?}")),
                };
                let name = scheme.get("name").and_then(Value::as_str).unwrap_or("");
                (location, name.to_string(), value("apiKey")?)
            }
            ("http", "basic") => {
                let pair = format!("{}:{}", value("username")?, value("password")?);
                header(format!("Basic {}", base64(pair.as_bytes())))
            }
            ("http", "bearer") => header(format!("Bearer {}", value("token")?)),
            ("oauth2" | "openIdConnect", _) => header(format!("Bearer {}", value("accessToken")?)),
            _ => {
                let name = if kind == "http" { http.as_str() } else { kind };
                return Err(format!(
                    "x-security: `{name}` schemes are not supported yet"
                ));
            }
        });
    }
    Ok(out)
}

/// The Security Scheme Object an `x-security` entry uses.
fn scheme(entry: &Value, sources: &Sources, source: Option<&str>) -> Result<Value, String> {
    if let Some(s) = entry.get("scheme") {
        // Respect rejects this too: it checks the scheme before following it.
        if s.get("$ref").is_some() {
            return Err(
                "x-security: `scheme` cannot be a `$ref`; name the scheme with \
                 `schemeName: $sourceDescriptions.<source>.<scheme>`"
                    .into(),
            );
        }
        return Ok(s.clone());
    }
    let name = entry
        .get("schemeName")
        .and_then(Value::as_str)
        .ok_or("x-security entries need `scheme` or `schemeName`")?;
    let (doc, key) = match name.strip_prefix("$sourceDescriptions.") {
        Some(rest) => {
            let (doc, key) = rest.split_once('.').unwrap_or((rest, ""));
            (Some(doc), key)
        }
        None => (source, name),
    };
    let scheme = doc
        .and_then(|d| sources.get(d))
        .and_then(|d| d.get("components")?.get("securitySchemes")?.get(key))
        .ok_or_else(|| format!("x-security: security scheme `{name}` not found"))?;
    match scheme.get("$ref") {
        // `Sources` replaced every reference it could follow.
        Some(r) => Err(format!(
            "x-security: security scheme `{name}` refers to {r}, which could not be loaded \
             (only references within the document and between local files are followed)"
        )),
        None => Ok(scheme.clone()),
    }
}

fn base64(bytes: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(CHARS[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"alice:s3cret"), "YWxpY2U6czNjcmV0");
    }

    #[test]
    fn reports_unusable_entries() {
        let step: Step = serde_json::from_value(serde_json::json!({
            "stepId": "s", "x-operation": {"url": "http://x"}
        }))
        .unwrap();
        let rt = Runtime::default();
        assert!(
            x_operation(&step, &rt)
                .unwrap()
                .unwrap_err()
                .contains("`method`")
        );

        let workflow: Workflow =
            serde_json::from_value(serde_json::json!({"workflowId": "w"})).unwrap();
        let check = |entry: Value| {
            let step: Step =
                serde_json::from_value(serde_json::json!({"stepId": "s", "x-security": [entry]}))
                    .unwrap();
            security_parameters(&workflow, &step, &Sources::new(), None, &rt).unwrap_err()
        };
        let digest = serde_json::json!({"scheme": {"type": "http", "scheme": "digest"}});
        assert!(check(digest).contains("`digest` schemes are not supported"));
        assert!(check(serde_json::json!({"values": {}})).contains("need `scheme`"));
        assert!(check(serde_json::json!({"schemeName": "nope"})).contains("`nope` not found"));
        let key = serde_json::json!({"scheme": {"type": "apiKey", "in": "body"}});
        assert!(check(key).contains("apiKey `in`"));
        let bearer = serde_json::json!({"scheme": {"type": "http", "scheme": "bearer"}});
        assert!(check(bearer).contains("missing value `token`"));
        let empty = serde_json::json!({"scheme": {"type": "http", "scheme": "bearer"}, "values": {"token": ""}});
        assert!(check(empty).contains("missing value `token`"));

        let inline_ref = serde_json::json!({"scheme": {"$ref": "s.yaml#/a"}});
        assert!(check(inline_ref).contains("cannot be a `$ref`"));

        let mut sources = Sources::new();
        sources.insert(
            "api",
            serde_json::json!({"components": {"securitySchemes": {"a": {"$ref": "s.yaml#/a"}}}}),
        );
        let step: Step = serde_json::from_value(serde_json::json!({
            "stepId": "s", "x-security": [{"schemeName": "$sourceDescriptions.api.a"}]
        }))
        .unwrap();
        let err = security_parameters(&workflow, &step, &sources, None, &rt).unwrap_err();
        assert!(
            err.contains("\"s.yaml#/a\", which could not be loaded"),
            "{err}"
        );

        let step: Step = serde_json::from_value(
            serde_json::json!({"stepId": "s", "x-security": {"scheme": {}}}),
        )
        .unwrap();
        let err = security_parameters(&workflow, &step, &Sources::new(), None, &rt).unwrap_err();
        assert!(err.contains("must be a list"), "{err}");
    }
}
