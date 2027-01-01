//! Matching captured requests to a supplied OpenAPI description and
//! generating OpenAPI documents for the traffic it does not cover.

use std::collections::HashSet;

use indexmap::IndexMap;
use reqwest::Url;
use serde_json::{Map, Value, json};

use crate::encoding::percent_decode;

use super::capture::split_path;
use super::naming::words;

/// The fixed fields of a Path Item Object that hold operations (`query` since
/// OpenAPI 3.2.0).
const METHODS: [&str; 9] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace", "query",
];

#[derive(Debug, Clone)]
pub(crate) enum Seg {
    Lit(String),
    Param(String),
}

#[derive(Debug, Clone)]
pub(crate) struct Matched {
    pub source: String,
    pub operation_id: Option<String>,
    pub operation_path: String,
    pub path_template: String,
    pub path_param_values: IndexMap<String, String>,
    pub path_param_at: Vec<Option<String>>,
    /// Set when the request origin differs from the matched operation's
    /// absolute server and no captured origin matched the document.
    pub server_origin_mismatch: Option<String>,
}

#[derive(Clone)]
struct Candidate {
    source: String,
    operation_id: Option<String>,
    operation_path: String,
    path_template: String,
    method: String,
    template: Vec<Seg>,
    full: Vec<Seg>,
    origin: Option<String>,
    order: usize,
}

#[derive(Clone)]
pub(crate) struct ApiMatcher {
    candidates: Vec<Candidate>,
    absolute_origins: HashSet<String>,
    /// When any captured origin matches an absolute server in the document,
    /// only those origins may match operations.
    allowed_origins: Option<HashSet<String>>,
}

fn parse_seg(raw: String) -> Seg {
    if raw.len() > 2 && raw.starts_with('{') && raw.ends_with('}') {
        Seg::Param(raw[1..raw.len() - 1].to_string())
    } else {
        Seg::Lit(percent_decode(&raw, false))
    }
}

fn servers_for(doc: &Value, item: &Value, op: &Value) -> Vec<Value> {
    for value in [op.get("servers"), item.get("servers"), doc.get("servers")] {
        if let Some(list) = value.and_then(Value::as_array)
            && !list.is_empty()
        {
            return list.clone();
        }
    }
    vec![json!({"url": "/"})]
}

fn server_parts(server: &Value) -> (Option<String>, Vec<Seg>) {
    let mut url = server
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();
    if let Some(vars) = server.get("variables").and_then(Value::as_object) {
        for (name, var) in vars {
            if let Some(default) = var.get("default").and_then(Value::as_str) {
                url = url.replace(&format!("{{{name}}}"), default);
            }
        }
    }
    let (origin, path) = if url.starts_with("http://") || url.starts_with("https://") {
        match Url::parse(&url) {
            Ok(u) => (Some(u.origin().ascii_serialization()), u.path().to_string()),
            Err(_) => (None, url.clone()),
        }
    } else {
        (None, url.clone())
    };
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let base = path.strip_prefix('/').unwrap_or(path);
    let segs = if base.is_empty() {
        Vec::new()
    } else {
        split_path(&format!("/{base}"))
            .into_iter()
            .map(|s| Seg::Lit(percent_decode(&s, false)))
            .collect()
    };
    (origin, segs)
}

impl ApiMatcher {
    pub(crate) fn new(source: &str, doc: &Value) -> Self {
        let mut out = ApiMatcher {
            candidates: Vec::new(),
            absolute_origins: HashSet::new(),
            allowed_origins: None,
        };
        let Some(paths) = doc.get("paths").and_then(Value::as_object) else {
            return out;
        };
        let mut order = 0;
        for (path, item) in paths {
            let template: Vec<Seg> = split_path(path).into_iter().map(parse_seg).collect();
            for method in METHODS {
                let Some(op) = item.get(method) else {
                    continue;
                };
                let id = op
                    .get("operationId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let pointer = format!(
                    "{{$sourceDescriptions.{source}.url}}#/paths/{}/{}",
                    path.replace('~', "~0").replace('/', "~1"),
                    method
                );
                for server in servers_for(doc, item, op) {
                    let (origin, base) = server_parts(&server);
                    if let Some(origin) = &origin {
                        out.absolute_origins.insert(origin.clone());
                    }
                    let mut full = base;
                    full.extend(template.iter().cloned());
                    out.candidates.push(Candidate {
                        source: source.into(),
                        operation_id: id.clone(),
                        operation_path: pointer.clone(),
                        path_template: path.clone(),
                        method: method.into(),
                        template: template.clone(),
                        full,
                        origin,
                        order,
                    });
                }
                order += 1;
            }
        }
        out
    }

    /// Restricts matching to captured origins that match the document's
    /// absolute servers when there is at least one such origin.
    pub(crate) fn restrict_to_captured(&mut self, captured: &HashSet<String>) {
        let matching: HashSet<String> = captured
            .intersection(&self.absolute_origins)
            .cloned()
            .collect();
        if !matching.is_empty() {
            self.allowed_origins = Some(matching);
        }
    }

    pub(crate) fn find(&self, method: &str, decoded: &[String], origin: &str) -> Option<Matched> {
        if let Some(allowed) = &self.allowed_origins
            && !allowed.contains(origin)
        {
            return None;
        }
        let method = method.to_ascii_lowercase();
        let mut best: Option<(bool, bool, bool, usize, usize, &Candidate)> = None;
        for c in &self.candidates {
            if c.method != method || c.full.len() != decoded.len() {
                continue;
            }
            if !c.full.iter().zip(decoded).all(|(seg, value)| match seg {
                Seg::Lit(lit) => lit == value,
                Seg::Param(_) => !value.is_empty(),
            }) {
                continue;
            }
            let concrete = c.template.iter().all(|s| matches!(s, Seg::Lit(_)));
            let origin_ok =
                c.origin.as_deref().is_none_or(|o| o == origin) || self.allowed_origins.is_none();
            let params = c
                .template
                .iter()
                .filter(|s| matches!(s, Seg::Param(_)))
                .count();
            if best.is_none_or(|(bc, bo, bm, bp, bord, _)| {
                (
                    !concrete,
                    !origin_ok,
                    !matches_origin(c.origin.as_deref(), origin),
                    params,
                    c.order,
                ) < (bc, bo, bm, bp, bord)
            }) {
                best = Some((
                    !concrete,
                    !origin_ok,
                    !matches_origin(c.origin.as_deref(), origin),
                    params,
                    c.order,
                    c,
                ));
            }
        }
        let c = best?.5;
        let (mut values, mut at) = (IndexMap::new(), vec![None; decoded.len()]);
        let base_len = c.full.len() - c.template.len();
        for (i, seg) in c.full.iter().enumerate() {
            if let Seg::Param(name) = seg
                && i >= base_len
            {
                values.insert(name.clone(), decoded[i].clone());
                at[i] = Some(name.clone());
            }
        }
        let server_origin_mismatch = match c.origin.as_deref() {
            Some(server) if server != origin && self.allowed_origins.is_none() => {
                Some(server.to_string())
            }
            _ => None,
        };
        Some(Matched {
            source: c.source.clone(),
            operation_id: c.operation_id.clone(),
            operation_path: c.operation_path.clone(),
            path_template: c.path_template.clone(),
            path_param_values: values,
            path_param_at: at,
            server_origin_mismatch,
        })
    }
}

fn matches_origin(server: Option<&str>, origin: &str) -> bool {
    server.is_some_and(|s| s == origin)
}

struct GenOp {
    operation_id: String,
    query: IndexMap<String, bool>,
    headers: IndexMap<String, ()>,
    cookies: IndexMap<String, ()>,
    request_body: IndexMap<String, Value>,
    responses: IndexMap<String, IndexMap<String, Value>>,
}

pub(crate) struct CaptureInfo {
    pub query: Vec<(String, bool)>,
    pub headers: Vec<String>,
    pub cookies: Vec<String>,
    pub request_body: Option<(String, Value)>,
    pub status: u16,
    pub response_content: Option<(String, Value)>,
}

pub(crate) struct GenDoc {
    pub source: String,
    pub origin: String,
    pub file: String,
    paths: IndexMap<String, IndexMap<String, GenOp>>,
    used: HashSet<String>,
}

fn merge_content(map: &mut IndexMap<String, Value>, ct: String, schema: Value) {
    match map.get_mut(&ct) {
        Some(existing) => *existing = merge_schema(existing, &schema),
        None => {
            map.insert(ct, schema);
        }
    }
}

/// A schema that accepts what `a` and `b` accept.
fn merge_schema(a: &Value, b: &Value) -> Value {
    let mut types = types(a);
    types.extend(self::types(b));
    if types.contains(&"number") {
        types.retain(|t| *t != "integer");
    }
    let mut seen = HashSet::new();
    types.retain(|t| seen.insert(*t));
    let mut out = Map::new();
    out.insert(
        "type".into(),
        match types.as_slice() {
            [one] => json!(one),
            all => json!(all),
        },
    );
    let mut props = Map::new();
    for (k, v) in [a, b]
        .iter()
        .filter_map(|s| s.get("properties")?.as_object())
        .flatten()
    {
        let merged = props
            .get(k)
            .map_or_else(|| v.clone(), |e| merge_schema(e, v));
        props.insert(k.clone(), merged);
    }
    if types.contains(&"object") {
        out.insert("properties".into(), props.into());
    }
    match (a.get("items"), b.get("items")) {
        (Some(x), Some(y)) => out.insert("items".into(), merge_schema(x, y)),
        (Some(x), None) | (None, Some(x)) => out.insert("items".into(), x.clone()),
        (None, None) => None,
    };
    Value::Object(out)
}

fn types(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(t)) => vec![t],
        Some(Value::Array(all)) => all.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Leaves open the type of values that were null each time: what they are
/// otherwise is unknown.
fn open_nulls(schema: &Value) -> Value {
    if types(schema) == ["null"] {
        return json!({});
    }
    let mut out = schema.clone();
    if let Some(props) = out.get_mut("properties").and_then(Value::as_object_mut) {
        props.values_mut().for_each(|p| *p = open_nulls(p));
    }
    if let Some(items) = out.get_mut("items") {
        *items = open_nulls(items);
    }
    out
}

/// Whether `value` already satisfies `schema`; used to skip rebuilding and
/// merging the schema of every item in large homogeneous arrays.
fn schema_fits(value: &Value, schema: &Value) -> bool {
    let has = |t: &str| match schema.get("type") {
        Some(Value::Array(all)) => all.iter().any(|a| a == t),
        one => one.is_some_and(|o| o == t),
    };
    match value {
        Value::Object(map) => {
            let props = schema.get("properties").and_then(Value::as_object);
            has("object")
                && map.iter().all(|(key, val)| {
                    let prop = props.and_then(|p| p.get(key));
                    prop.is_some_and(|s| schema_fits(val, s))
                })
        }
        Value::Array(items) => {
            has("array")
                && items.iter().all(|item| {
                    let of = schema.get("items");
                    of.is_some_and(|s| schema_fits(item, s))
                })
        }
        Value::String(_) => has("string"),
        Value::Bool(_) => has("boolean"),
        Value::Number(n) => has("number") || (has("integer") && (n.is_i64() || n.is_u64())),
        Value::Null => has("null"),
    }
}

pub(crate) fn schema_of(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut props = Map::new();
            for (k, val) in m {
                props.insert(k.clone(), schema_of(val));
            }
            json!({"type": "object", "properties": props})
        }
        Value::Array(items) => {
            let mut schema = Map::new();
            schema.insert("type".into(), json!("array"));
            if let Some(first) = items.first() {
                let mut acc = schema_of(first);
                for item in items.iter().skip(1) {
                    // Homogeneous arrays are the common case; checking
                    // compatibility is much cheaper than rebuilding schemas.
                    if !schema_fits(item, &acc) {
                        acc = merge_schema(&acc, &schema_of(item));
                    }
                }
                schema.insert("items".into(), acc);
            }
            Value::Object(schema)
        }
        Value::String(_) => json!({"type": "string"}),
        Value::Bool(_) => json!({"type": "boolean"}),
        Value::Number(n) => {
            json!({"type": if n.is_i64() || n.is_u64() { "integer" } else { "number" }})
        }
        Value::Null => json!({"type": "null"}),
    }
}

impl GenDoc {
    pub(crate) fn new(source: String, origin: String, file: String) -> Self {
        Self {
            source,
            origin,
            file,
            paths: IndexMap::new(),
            used: HashSet::new(),
        }
    }

    pub(crate) fn add(&mut self, method: &str, template: &str, info: CaptureInfo) -> String {
        let method = method.to_ascii_lowercase();
        let methods = self.paths.entry(template.into()).or_default();
        if !methods.contains_key(&method) {
            let base = operation_id(&method, template);
            let mut id = base.clone();
            let mut n = 2;
            while self.used.contains(&id) {
                id = format!("{base}{n}");
                n += 1;
            }
            self.used.insert(id.clone());
            methods.insert(
                method.clone(),
                GenOp {
                    operation_id: id,
                    query: IndexMap::new(),
                    headers: IndexMap::new(),
                    cookies: IndexMap::new(),
                    request_body: IndexMap::new(),
                    responses: IndexMap::new(),
                },
            );
        }
        let op = methods.get_mut(&method).expect("operation");
        for (name, repeated) in info.query {
            let entry = op.query.entry(name).or_insert(false);
            *entry |= repeated;
        }
        for h in info.headers {
            op.headers.insert(h, ());
        }
        for c in info.cookies {
            op.cookies.insert(c, ());
        }
        if let Some((ct, s)) = info.request_body {
            merge_content(&mut op.request_body, ct, s);
        }
        let contents = op.responses.entry(info.status.to_string()).or_default();
        if let Some((ct, s)) = info.response_content {
            merge_content(contents, ct, s);
        }
        op.operation_id.clone()
    }

    pub(crate) fn document(self) -> Value {
        // QUERY is an operation of its own only since OpenAPI 3.2.0.
        let query = self.paths.values().any(|m| m.contains_key("query"));
        let version = if query { "3.2.0" } else { "3.1.0" };
        let mut paths = Map::new();
        for (template, methods) in self.paths {
            let mut item = Map::new();
            for (method, op) in methods {
                item.insert(method, op_value(&template, &op));
            }
            paths.insert(template, Value::Object(item));
        }
        json!({
            "openapi": version,
            "info": {"title": "Imported from HAR", "version": "1.0.0"},
            "servers": [{"url": self.origin}],
            "paths": Value::Object(paths)
        })
    }
}

fn content_map(contents: &IndexMap<String, Value>) -> Value {
    Value::Object(
        contents
            .iter()
            .map(|(ct, s)| (ct.clone(), json!({"schema": open_nulls(s)})))
            .collect(),
    )
}

fn op_value(template: &str, op: &GenOp) -> Value {
    let mut params = Vec::new();
    for seg in split_path(template) {
        if let Seg::Param(name) = parse_seg(seg) {
            params.push(json!({
                "name": name,
                "in": "path",
                "required": true,
                "schema": {"type": "string"}
            }));
        }
    }
    for (name, array) in &op.query {
        let schema = if *array {
            json!({"type": "array", "items": {"type": "string"}})
        } else {
            json!({"type": "string"})
        };
        params.push(json!({"name": name, "in": "query", "schema": schema}));
    }
    for name in op.headers.keys() {
        params.push(json!({"name": name, "in": "header", "schema": {"type": "string"}}));
    }
    for name in op.cookies.keys() {
        params.push(json!({"name": name, "in": "cookie", "schema": {"type": "string"}}));
    }
    let mut obj = Map::new();
    obj.insert("operationId".into(), json!(op.operation_id));
    if !params.is_empty() {
        obj.insert("parameters".into(), Value::Array(params));
    }
    if !op.request_body.is_empty() {
        obj.insert(
            "requestBody".into(),
            json!({"content": content_map(&op.request_body)}),
        );
    }
    let mut responses = Map::new();
    for (status, contents) in &op.responses {
        let mut r = Map::new();
        r.insert("description".into(), json!(reason(status)));
        if !contents.is_empty() {
            r.insert("content".into(), content_map(contents));
        }
        responses.insert(status.clone(), Value::Object(r));
    }
    obj.insert("responses".into(), Value::Object(responses));
    Value::Object(obj)
}

fn reason(status: &str) -> &'static str {
    match status {
        "200" => "OK",
        "201" => "Created",
        "202" => "Accepted",
        "204" => "No Content",
        "301" => "Moved Permanently",
        "302" => "Found",
        "304" => "Not Modified",
        "400" => "Bad Request",
        "401" => "Unauthorized",
        "403" => "Forbidden",
        "404" => "Not Found",
        "405" => "Method Not Allowed",
        "409" => "Conflict",
        "422" => "Unprocessable Entity",
        "429" => "Too Many Requests",
        "500" => "Internal Server Error",
        "502" => "Bad Gateway",
        "503" => "Service Unavailable",
        _ => "Response",
    }
}

fn operation_id(method: &str, template: &str) -> String {
    let mut id = method.to_string();
    for seg in split_path(template) {
        for word in words(seg.trim_start_matches('{').trim_end_matches('}')) {
            let mut ch = word.chars();
            if let Some(f) = ch.next() {
                id.push(f.to_ascii_uppercase());
                id.extend(ch);
            }
        }
    }
    if id == method {
        id.push_str("Root");
    }
    id
}

/// Step-id base derived from a method and path template.
pub(crate) fn template_base(method: &str, template: &str) -> String {
    let mut parts = vec![method.to_ascii_lowercase()];
    for seg in split_path(template) {
        parts.extend(words(seg.trim_start_matches('{').trim_end_matches('}')));
    }
    parts.join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inferred_schemas_accept_every_value_they_come_from() {
        let values = [
            json!({"milestone": null, "unit": "kg", "price": 1, "tags": [], "x": null}),
            json!({"milestone": {"id": 1}, "unit": null, "price": 1.5, "tags": ["a", null], "x": null}),
            json!({"milestone": null, "unit": 3, "extra": [[1], ["a"]]}),
            json!([{"a": null}, {"a": "s"}, {"a": null, "b": {}}]),
            json!(null),
        ];
        let mut content = IndexMap::new();
        for v in &values {
            merge_content(&mut content, "application/json".into(), schema_of(v));
        }
        let schema = &content_map(&content)["application/json"]["schema"];
        for v in &values {
            assert!(jsonschema::is_valid(schema, v), "{v} against {schema:#}");
        }
        assert!(!jsonschema::is_valid(schema, &json!({"unit": true})));
        assert_eq!(
            schema["properties"]["unit"]["type"],
            json!(["string", "null", "integer"])
        );
        assert_eq!(schema["properties"]["x"], json!({}), "unknown until seen");
    }
}
