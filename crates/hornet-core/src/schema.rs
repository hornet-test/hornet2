//! Checks responses against the OpenAPI description, as the content-type and
//! schema checks of Redocly Respect do. Properties a schema does not mention
//! are accepted, as JSON Schema defines, unless [`SchemaCheck::Strict`] is chosen.
//!
//! The Schema Object of a response is turned into a self-contained JSON Schema
//! 2020-12 document once and kept with the [`Sources`].

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use jsonschema::Validator;
use serde_json::{Map, Value, json};

use crate::criteria::CriterionResult;
use crate::openapi::{Operation, Sources};
use crate::refs::{Holder, Refs};
use crate::runtime::MessageData;

/// Whether responses are checked against the OpenAPI description.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SchemaCheck {
    #[default]
    Off,
    /// Content types and schemas are checked; undeclared properties may appear.
    On,
    /// Also, objects may only have the properties their schema declares. A
    /// schema that declares none, or sets `additionalProperties`, is taken as
    /// it is.
    Strict,
}

/// Differences to list for one response.
const MAX_LISTED: usize = 5;
/// Checks to keep. Only content types with changing parameters get this far.
const MAX_KEPT: usize = 10_000;

/// Prepared checks by source, method, path, status code, content type and
/// strictness.
#[derive(Debug, Clone, Default)]
pub(crate) struct Checks(Arc<RwLock<HashMap<Key, Arc<Check>>>>);

type Key = (String, String, String, u16, String, SchemaCheck);

#[derive(Debug)]
enum Check {
    /// The description says nothing about the body.
    Nothing,
    /// The content type is not one of these.
    OtherType(String),
    Schema(Box<Validator>),
    /// The schema cannot be used.
    Broken(String),
}

/// Checks a response, or returns `None` if the description says nothing that
/// can be checked.
pub(crate) fn check(
    sources: &Sources,
    op: &Operation,
    status: u16,
    response: &MessageData,
    mode: SchemaCheck,
) -> Option<CriterionResult> {
    if mode == SchemaCheck::Off || op.method == "HEAD" || matches!(status, 204 | 304) {
        return None;
    }
    let header = response.header("content-type");
    // Without a content type, a body that is JSON is checked as JSON.
    let content_type = header.unwrap_or("application/json");
    let check = prepared(sources, op, status, content_type, mode);
    let result = |condition: String, error: Option<String>| CriterionResult {
        condition,
        passed: error.is_none(),
        error,
    };
    let validator = match &*check {
        Check::OtherType(declared) if header.is_some() => {
            return Some(result(
                format!("response content type is one of the declared ({declared})"),
                Some(format!("got {content_type}")),
            ));
        }
        Check::Nothing | Check::OtherType(_) => return None,
        Check::Schema(v) => Ok(v),
        Check::Broken(why) => Err(why.clone()),
    };
    let error = match (validator, response.received_json()) {
        (Err(why), _) => Some(why),
        (_, None | Some(Err(()))) if header.is_none() => return None,
        (_, None) => Some("the body is empty".into()),
        (_, Some(Err(()))) => Some("the body is not valid JSON".into()),
        (Ok(v), Some(Ok(body))) => (!v.is_valid(body)).then(|| differences(v, body)),
    };
    Some(result("response body matches the schema".into(), error))
}

/// Lists how `body` differs from the schema, without the values themselves,
/// which may be secret.
fn differences(validator: &Validator, body: &Value) -> String {
    let mut errors: Vec<_> = validator.iter_errors(body).collect();
    // A part of a composition that fails declares nothing, so its properties
    // would be listed as undeclared next to what is really wrong.
    let undeclared =
        |e: &jsonschema::ValidationError| e.kind().keyword() == "unevaluatedProperties";
    let wrong: Vec<String> = errors
        .iter()
        .filter(|e| !undeclared(e))
        .map(|e| format!("{}/", e.instance_path()))
        .collect();
    errors.retain(|e| {
        let at = format!("{}/", e.instance_path());
        !(undeclared(e) && wrong.iter().any(|w| w.starts_with(&at)))
    });
    let listed: Vec<String> = errors
        .iter()
        .take(MAX_LISTED)
        .map(|e| match e.instance_path().as_str() {
            "" => e.masked_with("the body").to_string(),
            path => format!("{path}: {}", e.masked()),
        })
        .collect();
    match errors.len() - listed.len() {
        0 => listed.join("; "),
        n => format!("{}; and {n} more", listed.join("; ")),
    }
}

fn prepared(
    sources: &Sources,
    op: &Operation,
    status: u16,
    content_type: &str,
    mode: SchemaCheck,
) -> Arc<Check> {
    let key = (
        op.source.clone(),
        op.method.clone(),
        op.path.clone(),
        status,
        content_type.to_string(),
        mode,
    );
    let kept = &sources.checks.0;
    let known = kept.read().unwrap_or_else(PoisonError::into_inner);
    if let Some(check) = known.get(&key) {
        return check.clone();
    }
    drop(known);
    let check = prepare(sources, op, status, content_type, mode);
    let check = Arc::new(check.unwrap_or_else(Check::Broken));
    let mut kept = kept.write().unwrap_or_else(PoisonError::into_inner);
    if kept.len() < MAX_KEPT {
        kept.insert(key, check.clone());
    }
    check
}

fn prepare(
    sources: &Sources,
    op: &Operation,
    status: u16,
    content_type: &str,
    mode: SchemaCheck,
) -> Result<Check, String> {
    let (Some(doc), Some(response)) = (sources.get(&op.source), declared(op, status)) else {
        return Ok(Check::Nothing);
    };
    let mut refs = Refs::new(doc, sources.file(&op.source));
    let (response, holder) = refs.follow(response, &None)?;
    let content = match response.get("content").and_then(Value::as_object) {
        Some(c) if !c.is_empty() => c,
        _ => return Ok(Check::Nothing),
    };
    let Some(media_type) = media_type(content, content_type) else {
        let declared: Vec<&str> = content.keys().map(String::as_str).collect();
        return Ok(Check::OtherType(declared.join(", ")));
    };
    let (media_type, holder) = refs.follow(media_type, &holder)?;
    let Some(schema) = media_type.get("schema").filter(|_| is_json(content_type)) else {
        return Ok(Check::Nothing);
    };
    let version = doc.get("openapi").and_then(Value::as_str);
    let mut bundle = Bundle {
        refs,
        v3_0: version.is_some_and(|v| v.starts_with("3.0")),
        closing: mode == SchemaCheck::Strict,
        names: HashMap::new(),
        defs: Map::new(),
    };
    let root = bundle.whole(schema, &holder)?;
    let schema = json!({"$defs": bundle.defs, "allOf": [root]});
    let in_range = |min: i64, max: i64| {
        move |n: &serde_json::Number| {
            n.as_f64()
                .is_some_and(|f| f >= min as f64 && f <= max as f64)
        }
    };
    jsonschema::draft202012::options()
        .should_validate_formats(true)
        .with_number_format("int32", in_range(i32::MIN.into(), i32::MAX.into()))
        .with_number_format("int64", in_range(i64::MIN, i64::MAX))
        .build(&schema)
        .map(|v| Check::Schema(Box::new(v)))
        .map_err(|e| format!("the schema cannot be used: {e}"))
}

/// The Response Object for a status code: an exact code wins over a range such
/// as `2XX`, and a range over `default` (OpenAPI 3.1, Responses Object).
fn declared(op: &Operation, status: u16) -> Option<&Value> {
    let responses = op.object.get("responses")?.as_object()?;
    let range = format!("{}XX", status / 100);
    responses
        .get(&status.to_string())
        .or_else(|| {
            let mut all = responses.iter();
            all.find(|(k, _)| k.eq_ignore_ascii_case(&range))
                .map(|(_, r)| r)
        })
        .or_else(|| responses.get("default"))
}

/// The Media Type Object for a content type. One with the same parameters
/// wins, then the most specific (`text/plain` over `text/*` over `*/*`).
fn media_type<'a>(content: &'a Map<String, Value>, content_type: &str) -> Option<&'a Value> {
    let whole = |s: &str| {
        let parts: Vec<&str> = s.split(';').map(str::trim).collect();
        parts.join(";").to_ascii_lowercase()
    };
    let wanted = whole(content_type);
    if let Some((_, m)) = content.iter().find(|(k, _)| whole(k) == wanted) {
        return Some(m);
    }
    let wanted = essence(content_type);
    let main_type = wanted.split('/').next().unwrap_or_default();
    [&wanted, &format!("{main_type}/*"), "*/*"]
        .into_iter()
        .find_map(|t| content.iter().find(|(k, _)| essence(k) == *t))
        .map(|(_, m)| m)
}

/// A content type without its parameters, in lower case.
fn essence(content_type: &str) -> String {
    let t = content_type.split(';').next().unwrap_or_default();
    t.trim().to_ascii_lowercase()
}

fn is_json(content_type: &str) -> bool {
    let t = essence(content_type);
    t == "application/json" || t.ends_with("+json")
}

/// Keywords that hold a schema or a list of schemas.
const SCHEMAS: [&str; 15] = [
    "items",
    "prefixItems",
    "contains",
    "additionalProperties",
    "unevaluatedItems",
    "unevaluatedProperties",
    "propertyNames",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];
/// Keywords that hold schemas by name.
const SCHEMA_MAPS: [&str; 5] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "$defs",
    "definitions",
];

/// Copies a schema and everything it refers to into one JSON Schema document.
struct Bundle<'a> {
    refs: Refs<'a>,
    /// The Schema Object of OpenAPI 3.0 differs from JSON Schema.
    v3_0: bool,
    /// Whether the objects being converted may only have declared properties.
    closing: bool,
    /// Names in `defs` by where the schema comes from and `closing`.
    names: HashMap<(Holder, String, bool), String>,
    defs: Map<String, Value>,
}

/// Keywords whose schemas describe the same value as the schema they are in.
const IN_PLACE: [&str; 7] = ["allOf", "anyOf", "oneOf", "not", "if", "then", "else"];

impl Bundle<'_> {
    /// Converts the schema that describes all of a value. Only there can
    /// undeclared properties be told, as the parts of a composition do not
    /// know what the others declare.
    fn whole(&mut self, schema: &Value, holder: &Holder) -> Result<Value, String> {
        let converted = self.convert(schema, holder)?;
        let decided = ["additionalProperties", "unevaluatedProperties"]
            .iter()
            .any(|k| schema.get(k).is_some());
        if !self.closing || decided || !self.declares(schema, holder, 0) {
            return Ok(converted);
        }
        Ok(match converted {
            Value::Object(mut map) => {
                map.insert("unevaluatedProperties".into(), json!(false));
                map.into()
            }
            other => other,
        })
    }

    /// Whether `schema`, or a schema it is composed of, declares properties.
    fn declares(&mut self, schema: &Value, holder: &Holder, depth: usize) -> bool {
        let Ok((target, target_holder)) = self.refs.follow(schema, holder) else {
            return false;
        };
        let here = |s: &Value| {
            ["properties", "patternProperties"].iter().any(|k| {
                let declared = s.get(k).and_then(Value::as_object);
                declared.is_some_and(|d| !d.is_empty())
            })
        };
        here(schema)
            || here(&target)
            || depth < 8
                && [(schema, holder), (&target, &target_holder)]
                    .into_iter()
                    .any(|(s, holder)| {
                        ["allOf", "anyOf", "oneOf"].iter().any(|k| {
                            let parts = s.get(k).and_then(Value::as_array);
                            let mut parts = parts.into_iter().flatten();
                            parts.any(|p| self.declares(p, holder, depth + 1))
                        })
                    })
    }

    /// Converts a schema below `keyword`.
    fn below(&mut self, keyword: &str, schema: &Value, holder: &Holder) -> Result<Value, String> {
        // Closing what a condition looks at would change when it holds.
        let closing = self.closing;
        self.closing &= !matches!(keyword, "not" | "if" | "contains");
        let converted = if IN_PLACE.contains(&keyword) {
            self.convert(schema, holder)
        } else {
            self.whole(schema, holder)
        };
        self.closing = closing;
        let mut converted = converted?;
        // As an alternative, a bare `type: object` allows any properties.
        if self.closing
            && matches!(keyword, "anyOf" | "oneOf")
            && *schema == json!({"type": "object"})
        {
            converted["additionalProperties"] = json!(true);
        }
        Ok(converted)
    }

    fn convert(&mut self, schema: &Value, holder: &Holder) -> Result<Value, String> {
        let Some(object) = schema.as_object() else {
            return Ok(schema.clone());
        };
        let mut out = Map::new();
        if let Some(Value::String(reference)) = object.get("$ref") {
            let name = self.define(reference, holder)?;
            out.insert("$ref".into(), json!(format!("#/$defs/{name}")));
            // OpenAPI 3.0.4, Reference Object: other fields are ignored.
            if self.v3_0 {
                return Ok(out.into());
            }
        }
        for (key, value) in object {
            let value = match key.as_str() {
                // `$id` would change what the rewritten references point to.
                "$ref" | "$id" | "id" | "$schema" | "example" | "examples" => continue,
                k if k.starts_with("x-") => continue,
                "required" => self.required(object, value, holder),
                k if SCHEMAS.contains(&k) => match value {
                    Value::Array(items) => {
                        let items = items.iter().map(|s| self.below(key, s, holder));
                        Value::Array(items.collect::<Result<_, _>>()?)
                    }
                    s => self.below(key, s, holder)?,
                },
                k if SCHEMA_MAPS.contains(&k) && value.is_object() => {
                    let mut map = Map::new();
                    for (name, s) in value.as_object().into_iter().flatten() {
                        let s = if key == "dependentSchemas" {
                            self.convert(s, holder)?
                        } else {
                            self.whole(s, holder)?
                        };
                        map.insert(name.clone(), s);
                    }
                    Value::Object(map)
                }
                _ => value.clone(),
            };
            out.insert(key.clone(), value);
        }
        Ok(if self.v3_0 {
            from_3_0(out)
        } else {
            Value::Object(out)
        })
    }

    /// Adds the target of a reference to `defs` and returns its name there.
    fn define(&mut self, reference: &str, holder: &Holder) -> Result<String, String> {
        let place = self.refs.locate(reference, holder)?;
        let key = (place.0.clone(), place.1.clone(), self.closing);
        if let Some(name) = self.names.get(&key) {
            return Ok(name.clone());
        }
        let name = format!("schema{}", self.names.len());
        let target = self
            .refs
            .get(&place.0, &place.1)
            .ok_or_else(|| format!("cannot follow $ref `{reference}`: nothing is there"))?
            .clone();
        // Named first, so that a schema can refer to itself.
        self.names.insert(key, name.clone());
        let converted = self.convert(&target, &place.0)?;
        self.defs.insert(name.clone(), converted);
        Ok(name)
    }

    /// `required` without the `writeOnly` properties, which a response should
    /// not have (OpenAPI 3.0.4, Schema Object).
    fn required(&mut self, schema: &Map<String, Value>, value: &Value, holder: &Holder) -> Value {
        let Some(names) = value.as_array() else {
            return value.clone();
        };
        let schema = Value::Object(schema.clone());
        let mut kept = names.clone();
        kept.retain(|n| {
            n.as_str()
                .is_none_or(|n| !self.write_only(&schema, n, holder, 0))
        });
        Value::Array(kept)
    }

    /// Whether `schema`, or a schema it is composed of, declares the property
    /// `name` as `writeOnly`.
    fn write_only(&mut self, schema: &Value, name: &str, holder: &Holder, depth: usize) -> bool {
        let Ok((schema, holder)) = self.refs.follow(schema, holder) else {
            return false;
        };
        if let Some(p) = schema.get("properties").and_then(|p| p.get(name))
            && let Ok((p, holder)) = self.refs.follow(p, &holder)
        {
            let parts = p.get("allOf").and_then(Value::as_array);
            let flagged = |s: &Value| s.get("writeOnly") == Some(&Value::Bool(true));
            if flagged(&p)
                || parts.into_iter().flatten().any(|s| {
                    let followed = self.refs.follow(s, &holder);
                    followed.is_ok_and(|(s, _)| flagged(&s))
                })
            {
                return true;
            }
        }
        depth < 4
            && ["allOf", "anyOf", "oneOf"].iter().any(|k| {
                let parts = schema.get(k).and_then(Value::as_array);
                let mut parts = parts.into_iter().flatten();
                parts.any(|s| self.write_only(s, name, &holder, depth + 1))
            })
    }
}

/// Rewrites what OpenAPI 3.0 writes differently from JSON Schema 2020-12.
fn from_3_0(mut schema: Map<String, Value>) -> Value {
    for (exclusive, limit) in [
        ("exclusiveMinimum", "minimum"),
        ("exclusiveMaximum", "maximum"),
    ] {
        if let Some(Value::Bool(on)) = schema.get(exclusive) {
            let on = *on;
            schema.remove(exclusive);
            if on && let Some(l) = schema.remove(limit) {
                schema.insert(exclusive.into(), l);
            }
        }
    }
    if schema.remove("nullable") != Some(Value::Bool(true)) {
        return Value::Object(schema);
    }
    if let Some(t) = schema.get("type").cloned() {
        schema.insert("type".into(), json!([t, "null"]));
        return Value::Object(schema);
    }
    // By the letter `nullable` needs a `type`, but next to `allOf` with a
    // reference it is the usual way to write "this or null".
    json!({"anyOf": [{"type": "null"}, schema]})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::StepTarget;
    use crate::runtime::ReceivedBody;

    /// Checks a 200 response of an operation that declares `content`: `None`
    /// when nothing was checked, else the error, empty when it matches.
    fn run(content: Value, content_type: Option<&str>, body: &str) -> Option<String> {
        run_as(SchemaCheck::On, content, content_type, body)
    }

    fn run_as(
        mode: SchemaCheck,
        content: Value,
        content_type: Option<&str>,
        body: &str,
    ) -> Option<String> {
        let mut sources = Sources::new();
        let composed = json!({"type": "object", "required": ["a", "secret"], "allOf": [
            {"properties": {"secret": {"allOf": [{"type": "string"}, {"writeOnly": true}]}}},
        ]});
        sources.insert(
            "api",
            json!({
                "openapi": "3.1.0",
                "paths": {"/t": {"get": {"operationId": "t", "responses": {"200": {"content": content}}}}},
                "components": {"schemas": {"Composed": composed}},
            }),
        );
        let op = sources.resolve(StepTarget::OperationId("t")).unwrap();
        let mut response = MessageData {
            received: ReceivedBody::new(body.into()),
            ..MessageData::default()
        };
        if let Some(t) = content_type {
            response.headers.insert("Content-Type".into(), t.into());
        }
        let first = check(&sources, &op, 200, &response, mode);
        assert_eq!(
            first,
            check(&sources, &op, 200, &response, mode),
            "kept check"
        );
        first.map(|r| r.error.unwrap_or_default())
    }

    fn json_body(schema: Value, body: &str) -> String {
        let content = json!({"application/json": {"schema": schema}});
        run(content, Some("application/json"), body).expect("a check")
    }

    #[test]
    fn checks_a_body_without_content_type_only_as_json() {
        let object = json!({"application/json": {"schema": {"type": "object"}}});
        assert_eq!(run(object.clone(), None, "{}").unwrap(), "");
        assert!(run(object.clone(), None, "[]").unwrap().contains("object"));
        assert_eq!(run(object.clone(), None, "plain"), None);
        assert_eq!(run(object, None, ""), None);
        assert_eq!(run(json!({"text/html": {}}), None, "{}"), None);
    }

    #[test]
    fn picks_the_most_specific_media_type() {
        let content = json!({
            "*/*": {"schema": false},
            "application/*": {"schema": {"type": "array"}},
            "application/json; v=2": {"schema": {"type": "string"}},
        });
        let run = |t, body| run(content.clone(), Some(t), body);
        assert_eq!(run("application/json;V=2", "\"a\"").unwrap(), "");
        assert_eq!(run("application/hal+json", "[]").unwrap(), "");
        assert_eq!(run("text/plain", "anything"), None);
    }

    #[test]
    fn explains_what_it_cannot_check() {
        assert_eq!(json_body(json!({}), ""), "the body is empty");
        for reference in [
            "https://example.com/s.yaml",
            "other.yaml#/a",
            "#/nope",
            "#anchor",
        ] {
            let error = json_body(json!({"$ref": reference}), "{}");
            let expected = format!("cannot follow $ref `{reference}`");
            assert!(error.contains(&expected), "{error}");
        }
        let error = json_body(json!({"type": "objct"}), "{}");
        assert!(error.starts_with("the schema cannot be used"), "{error}");
    }

    #[test]
    fn lists_a_few_differences() {
        let items = json!({"items": {"type": "integer", "format": "int32"}});
        let error = json_body(items.clone(), r#"["a", "b", "c", "d", "e", "f", "g"]"#);
        assert!(error.ends_with("; and 2 more"), "{error}");
        let error = json_body(items, "[1, 3000000000]");
        assert!(
            error.starts_with("/1: ") && error.contains("int32"),
            "{error}"
        );
    }

    #[test]
    fn finds_write_only_properties_in_composed_schemas() {
        let schema = json!({"$ref": "#/components/schemas/Composed"});
        assert_eq!(json_body(schema.clone(), r#"{"a": 1}"#), "");
        assert!(json_body(schema, "{}").contains("\"a\" is a required"));
    }

    #[test]
    fn strict_checks_reject_undeclared_properties_of_whole_objects() {
        let strict = |schema: &Value, body: &str| {
            let content = json!({"application/json": {"schema": schema}});
            run_as(SchemaCheck::Strict, content, Some("application/json"), body).unwrap()
        };
        let a = json!({"properties": {"a": {"properties": {"x": {"type": "integer"}}}}});
        let b = json!({"properties": {"b": {"type": "integer"}}, "required": ["b"]});
        let all = json!({"allOf": [a, b]});
        let one = json!({"oneOf": [a, b]});
        let any = json!({"anyOf": [b, {"type": "object"}]});
        let not =
            json!({"properties": {"a": {}}, "not": {"properties": {"a": a}, "required": ["a"]}});
        let open = json!({"properties": {"a": {}}, "additionalProperties": {"type": "integer"}});
        for (schema, body, error) in [
            (&a, r#"{"a": {"x": 1}}"#, ""),
            (&a, r#"{"a": {"x": 1, "y": 1}}"#, "/a: "),
            (&all, r#"{"a": {}, "b": 1}"#, ""),
            (&all, r#"{"b": 1, "c": 1}"#, "'c'"),
            (&one, r#"{"a": {}}"#, ""),
            (&one, r#"{"a": {}, "c": 1}"#, "'c'"),
            (&any, r#"{"c": 1}"#, ""),
            (&not, r#"{"a": {"a": {"y": 1}}}"#, "not"),
            (&open, r#"{"c": 1}"#, ""),
            (&json!({"type": "object"}), r#"{"c": 1}"#, ""),
        ] {
            let got = strict(schema, body);
            assert!(
                got.contains(error) && got.is_empty() == error.is_empty(),
                "{schema} {body}: {got}"
            );
        }
        // A wrong value does not make the declared properties undeclared.
        let got = strict(&all, r#"{"a": {}, "b": "1"}"#);
        assert_eq!(got, "/b: value is not of type \"integer\"");
    }
}
