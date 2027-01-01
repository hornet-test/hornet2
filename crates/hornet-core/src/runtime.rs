//! Runtime data and evaluation of runtime expressions against it.
//!
//! [`Runtime`] holds what a running workflow knows at one point in time:
//! its inputs, the outputs of earlier steps and the current request and
//! response. The executor fills it in; criteria and outputs read from it.

use std::sync::OnceLock;

use indexmap::IndexMap;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::expr::{self, ExprError, Expression, Segment, Source, WorkflowField};
use crate::pointer::JsonPointer;

/// A request, response or message as seen by runtime expressions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MessageData {
    /// Header names compare case-insensitively.
    pub headers: IndexMap<String, String>,
    pub query: IndexMap<String, String>,
    pub path: IndexMap<String, String>,
    /// JSON bodies are parsed; other bodies are kept as a string.
    pub body: Option<Value>,
    /// A received body, parsed only when an expression reads it.
    #[serde(skip)]
    pub(crate) received: Option<ReceivedBody>,
}

/// The text of a body and, once it was needed, its value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReceivedBody {
    text: String,
    value: OnceLock<Value>,
    /// Set by each value read straight from the text.
    reads: [OnceLock<()>; MAX_READS],
}

/// Values to read from a body's text before parsing all of it. Each read goes
/// through the whole text, at a fraction of the cost of parsing it.
const MAX_READS: usize = 4;

impl ReceivedBody {
    /// `None` for an empty body.
    pub(crate) fn new(text: String) -> Option<Self> {
        (!text.is_empty()).then(|| ReceivedBody {
            text,
            value: OnceLock::new(),
            reads: Default::default(),
        })
    }

    fn value(&self) -> &Value {
        self.value.get_or_init(|| {
            serde_json::from_str(&self.text).unwrap_or_else(|_| Value::String(self.text.clone()))
        })
    }

    /// The body if it is valid JSON.
    fn json(&self) -> Option<&Value> {
        // Text that is not JSON is kept as a string, as a JSON string is.
        let value = self.value();
        let is_json = !value.is_string() || serde_json::from_str::<IgnoredAny>(&self.text).is_ok();
        is_json.then_some(value)
    }

    fn at(&self, pointer: &JsonPointer) -> Option<Value> {
        let read_text = !pointer.is_root()
            && self.value.get().is_none()
            && self.reads.iter().any(|r| r.set(()).is_ok());
        if read_text && let Ok(found) = pointer.read(&self.text) {
            return found;
        }
        pointer.resolve(self.value()).cloned()
    }
}

impl MessageData {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The received body: `None` when it is empty, an error when it is not JSON.
    pub(crate) fn received_json(&self) -> Option<Result<&Value, ()>> {
        self.received.as_ref().map(|r| r.json().ok_or(()))
    }

    /// The text of the received body, up to about `max` bytes.
    pub(crate) fn received_start(&self, max: usize) -> String {
        let text = self.received.as_ref().map_or("", |r| &r.text);
        let end = (max..text.len()).find(|i| text.is_char_boundary(*i));
        text[..end.unwrap_or(text.len())].to_string()
    }

    fn body(&self) -> Option<&Value> {
        self.body
            .as_ref()
            .or_else(|| self.received.as_ref().map(ReceivedBody::value))
    }
}

/// Inputs and outputs of a workflow that already ran.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkflowValues {
    pub inputs: IndexMap<String, Value>,
    pub outputs: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Runtime {
    pub url: Option<String>,
    pub method: Option<String>,
    pub status_code: Option<u16>,
    /// The current workflow's inputs (a JSON object).
    pub inputs: Value,
    /// Outputs of steps that ran in the current workflow, by step id.
    pub steps: IndexMap<String, IndexMap<String, Value>>,
    /// Outputs of the step that is being evaluated (`$outputs.*`).
    pub outputs: IndexMap<String, Value>,
    pub workflows: IndexMap<String, WorkflowValues>,
    /// Source description URLs by name.
    pub source_descriptions: IndexMap<String, String>,
    pub request: Option<MessageData>,
    pub response: Option<MessageData>,
    pub message: Option<MessageData>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvalError {
    #[error(transparent)]
    Syntax(#[from] ExprError),
    #[error("`{0}` has no value")]
    Unresolved(String),
}

impl Runtime {
    /// Evaluates an expression. `None` means the value is undefined.
    pub fn evaluate(&self, e: &Expression) -> Option<Value> {
        match e {
            Expression::Url => self.url.clone().map(Value::String),
            Expression::Method => self.method.clone().map(Value::String),
            Expression::StatusCode => self.status_code.map(Value::from),
            Expression::Request(s) => source(self.request.as_ref()?, s),
            Expression::Response(s) => source(self.response.as_ref()?, s),
            Expression::Message(s) => source(self.message.as_ref()?, s),
            Expression::Inputs { name, pointer } => {
                lookup_object(self.inputs.as_object()?, name, pointer.as_ref())
            }
            Expression::Outputs { name, pointer } => lookup(&self.outputs, name, pointer.as_ref()),
            Expression::Steps {
                step_id,
                output,
                pointer,
            } => lookup(self.steps.get(step_id)?, output, pointer.as_ref()),
            Expression::Workflows {
                workflow_id,
                field,
                name,
                pointer,
            } => {
                let wf = self.workflows.get(workflow_id)?;
                let map = match field {
                    WorkflowField::Inputs => &wf.inputs,
                    WorkflowField::Outputs => &wf.outputs,
                };
                lookup(map, name, pointer.as_ref())
            }
            Expression::SourceDescriptions { name, reference } if reference == "url" => self
                .source_descriptions
                .get(name)
                .cloned()
                .map(Value::String),
            Expression::SourceDescriptions { .. }
            | Expression::Components { .. }
            | Expression::SelfUri => None,
        }
    }

    /// Replaces every `{$...}` in `template` with its value as text.
    pub fn render(&self, template: &str) -> Result<String, EvalError> {
        let mut out = String::new();
        for segment in expr::parse_template(template)? {
            match segment {
                Segment::Literal(s) => out.push_str(&s),
                Segment::Expression(e) => {
                    let v = self
                        .evaluate(&e)
                        .ok_or_else(|| EvalError::Unresolved(e.to_string()))?;
                    out.push_str(&to_text(&v));
                }
            }
        }
        Ok(out)
    }

    /// Resolves a parameter value or payload: a string that is a whole
    /// expression becomes that expression's value (keeping its JSON type),
    /// other strings have their `{$...}` parts rendered, and arrays and
    /// objects are resolved element by element.
    pub fn resolve(&self, value: &Value) -> Result<Value, EvalError> {
        match value {
            Value::String(s) if expr::looks_like_expression(s) => {
                let e = expr::parse(s)?;
                self.evaluate(&e)
                    .ok_or_else(|| EvalError::Unresolved(e.to_string()))
            }
            Value::String(s) => self.render(s).map(Value::String),
            Value::Array(items) => items
                .iter()
                .map(|v| self.resolve(v))
                .collect::<Result<_, _>>()
                .map(Value::Array),
            Value::Object(map) => map
                .iter()
                .map(|(k, v)| Ok((k.clone(), self.resolve(v)?)))
                .collect::<Result<_, EvalError>>()
                .map(Value::Object),
            other => Ok(other.clone()),
        }
    }
}

/// How a value reads when embedded in a string.
pub fn to_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn source(m: &MessageData, s: &Source) -> Option<Value> {
    match s {
        Source::Header(n) => m.header(n).map(|v| Value::String(v.to_string())),
        Source::Query(n) => m.query.get(n).map(|v| Value::String(v.clone())),
        Source::Path(n) => m.path.get(n).map(|v| Value::String(v.clone())),
        Source::Body(p) | Source::Payload(p) => match (p, &m.body, &m.received) {
            (Some(p), None, Some(received)) => received.at(p),
            (Some(p), ..) => p.resolve(m.body()?).cloned(),
            (None, ..) => m.body().cloned(),
        },
    }
}

fn lookup(
    map: &IndexMap<String, Value>,
    name: &str,
    pointer: Option<&JsonPointer>,
) -> Option<Value> {
    lookup_with(|k| map.get(k), name, pointer)
}

fn lookup_object(
    map: &serde_json::Map<String, Value>,
    name: &str,
    pointer: Option<&JsonPointer>,
) -> Option<Value> {
    lookup_with(|k| map.get(k), name, pointer)
}

/// Finds `name`; when it is absent and contains dots, reads `a.b.c` as
/// field `a` followed by properties `b` and `c`.
fn lookup_with<'v>(
    get: impl Fn(&str) -> Option<&'v Value>,
    name: &str,
    pointer: Option<&JsonPointer>,
) -> Option<Value> {
    let found = get(name).or_else(|| {
        let mut parts = name.split('.');
        let first = get(parts.next()?)?;
        parts.try_fold(first, |v, key| match v {
            Value::Object(m) => m.get(key),
            Value::Array(a) => key.parse::<usize>().ok().and_then(|i| a.get(i)),
            _ => None,
        })
    })?;
    match pointer {
        Some(p) => p.resolve(found).cloned(),
        None => Some(found.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn runtime() -> Runtime {
        let mut rt = Runtime {
            status_code: Some(201),
            inputs: json!({"user": {"name": "ann"}, "id": 7}),
            ..Runtime::default()
        };
        rt.steps
            .entry("login".into())
            .or_default()
            .insert("token".into(), json!("t0k"));
        rt.response = Some(MessageData {
            headers: [("Location".to_string(), "/pets/7".to_string())].into(),
            body: Some(json!({"pet": {"id": 7, "tags": ["a"]}})),
            ..MessageData::default()
        });
        rt
    }

    fn eval(s: &str) -> Option<Value> {
        runtime().evaluate(&expr::parse(s).unwrap())
    }

    #[test]
    fn evaluates_sources() {
        assert_eq!(eval("$statusCode"), Some(json!(201)));
        assert_eq!(eval("$response.header.location"), Some(json!("/pets/7")));
        assert_eq!(eval("$response.body#/pet/tags/0"), Some(json!("a")));
        assert_eq!(eval("$inputs.user#/name"), Some(json!("ann")));
        assert_eq!(eval("$inputs.user.name"), Some(json!("ann")));
        assert_eq!(eval("$steps.login.outputs.token"), Some(json!("t0k")));
        assert_eq!(eval("$steps.nope.outputs.token"), None);
        assert_eq!(eval("$request.body"), None);
    }

    #[test]
    fn evaluates_request_workflow_and_source_data() {
        let mut rt = runtime();
        rt.url = Some("https://x.test/pets/7".into());
        rt.method = Some("GET".into());
        rt.request = Some(MessageData {
            query: [("page".to_string(), "2".to_string())].into(),
            path: [("id".to_string(), "7".to_string())].into(),
            body: Some(json!({"a": 1})),
            ..MessageData::default()
        });
        rt.message = Some(MessageData {
            body: Some(json!({"e": true})),
            ..MessageData::default()
        });
        rt.outputs.insert("o".into(), json!([1, 2]));
        rt.workflows.insert(
            "wf".into(),
            WorkflowValues {
                inputs: [("i".to_string(), json!("in"))].into(),
                outputs: [("r".to_string(), json!({"x": 1}))].into(),
            },
        );
        rt.source_descriptions
            .insert("api".into(), "https://x.test/openapi.yaml".into());
        let e = |s: &str| rt.evaluate(&expr::parse(s).unwrap());
        assert_eq!(e("$url"), Some(json!("https://x.test/pets/7")));
        assert_eq!(e("$method"), Some(json!("GET")));
        assert_eq!(e("$request.query.page"), Some(json!("2")));
        assert_eq!(e("$request.path.id"), Some(json!("7")));
        assert_eq!(e("$request.body"), Some(json!({"a": 1})));
        assert_eq!(e("$message.payload#/e"), Some(json!(true)));
        assert_eq!(e("$outputs.o#/1"), Some(json!(2)));
        assert_eq!(e("$outputs.o.1"), Some(json!(2)));
        assert_eq!(e("$workflows.wf.inputs.i"), Some(json!("in")));
        assert_eq!(e("$workflows.wf.outputs.r#/x"), Some(json!(1)));
        assert_eq!(
            e("$sourceDescriptions.api.url"),
            Some(json!("https://x.test/openapi.yaml"))
        );
        assert_eq!(e("$sourceDescriptions.api.getPet"), None);
        assert_eq!(e("$components.parameters.p"), None);
        assert_eq!(e("$self"), None);
        assert_eq!(e("$inputs.id.deeper"), None);
        assert_eq!(rt.render("{$inputs.user}").unwrap(), r#"{"name":"ann"}"#);
        assert!(matches!(rt.render("{$nope.x}"), Err(EvalError::Syntax(_))));
    }

    #[test]
    fn parses_received_bodies_on_use() {
        let read = |text: &str, e: &str| {
            let rt = Runtime {
                response: Some(MessageData {
                    received: ReceivedBody::new(text.into()),
                    ..MessageData::default()
                }),
                ..Runtime::default()
            };
            rt.evaluate(&expr::parse(e).unwrap())
        };
        assert_eq!(read(r#"{"id": 7}"#, "$response.body#/id"), Some(json!(7)));
        assert_eq!(read("null", "$response.body"), Some(Value::Null));
        assert_eq!(read("<p>", "$response.body"), Some(json!("<p>")));
        assert_eq!(read("<p>", "$response.body#/id"), None);
        assert_eq!(read("", "$response.body"), None);
        assert_eq!(read("", "$response.body#/id"), None);
    }

    #[test]
    fn repeated_reads_of_a_received_body_agree() {
        let rt = Runtime {
            response: Some(MessageData {
                received: ReceivedBody::new(r#"{"a": [1, 2]}"#.into()),
                ..MessageData::default()
            }),
            ..Runtime::default()
        };
        let e = expr::parse("$response.body#/a/1").unwrap();
        for _ in 0..MAX_READS + 2 {
            assert_eq!(rt.evaluate(&e), Some(json!(2)));
        }
        let received = rt.response.unwrap().received.unwrap();
        assert!(received.value.get().is_some(), "many reads parse the body");
    }

    #[test]
    fn renders_and_resolves() {
        let rt = runtime();
        assert_eq!(
            rt.render("Bearer {$steps.login.outputs.token}").unwrap(),
            "Bearer t0k"
        );
        assert_eq!(rt.render("/pets/{$inputs.id}").unwrap(), "/pets/7");
        assert!(matches!(
            rt.render("{$inputs.missing}"),
            Err(EvalError::Unresolved(_))
        ));
        let payload =
            json!({"id": "$inputs.id", "who": "{$inputs.user#/name}!", "n": [1, "$statusCode"]});
        assert_eq!(
            rt.resolve(&payload).unwrap(),
            json!({"id": 7, "who": "ann!", "n": [1, 201]})
        );
    }
}
