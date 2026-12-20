//! Arazzo runtime expressions.
//!
//! Implements the ABNF of the Arazzo Specification 1.1.0, section
//! "Runtime Expressions", plus the `{$...}` form used to embed expressions in
//! string values.

use std::fmt;

use crate::pointer::JsonPointer;

/// A parsed runtime expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expression {
    Url,
    Method,
    StatusCode,
    Request(Source),
    Response(Source),
    Message(Source),
    Inputs {
        name: String,
        pointer: Option<JsonPointer>,
    },
    Outputs {
        name: String,
        pointer: Option<JsonPointer>,
    },
    Steps {
        step_id: String,
        output: String,
        pointer: Option<JsonPointer>,
    },
    Workflows {
        workflow_id: String,
        field: WorkflowField,
        name: String,
        pointer: Option<JsonPointer>,
    },
    SourceDescriptions {
        name: String,
        reference: String,
    },
    Components {
        kind: ComponentKind,
        name: String,
    },
    SelfUri,
}

/// The part of a request, response or message an expression reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Header(String),
    Query(String),
    Path(String),
    Body(Option<JsonPointer>),
    Payload(Option<JsonPointer>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowField {
    Inputs,
    Outputs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentKind {
    Parameters,
    SuccessActions,
    FailureActions,
}

impl ComponentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ComponentKind::Parameters => "parameters",
            ComponentKind::SuccessActions => "successActions",
            ComponentKind::FailureActions => "failureActions",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid runtime expression `{input}`: {reason}")]
pub struct ExprError {
    pub input: String,
    pub reason: String,
}

fn err(input: &str, reason: impl Into<String>) -> ExprError {
    ExprError {
        input: input.to_string(),
        reason: reason.into(),
    }
}

/// Expression roots, used to tell expressions from literal strings that
/// happen to start with `$`.
const ROOTS: &[&str] = &[
    "$url",
    "$method",
    "$statusCode",
    "$request",
    "$response",
    "$message",
    "$inputs",
    "$outputs",
    "$steps",
    "$workflows",
    "$sourceDescriptions",
    "$components",
    "$self",
];

/// Whether `s` starts like a runtime expression (`$inputs.x`, `$statusCode`,
/// `$response.body#/id`, ...). Literal strings such as `$5` return false.
pub fn looks_like_expression(s: &str) -> bool {
    ROOTS.iter().any(|root| {
        s.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '#']))
    })
}

/// Parses a complete runtime expression such as `$steps.login.outputs.token`.
pub fn parse(input: &str) -> Result<Expression, ExprError> {
    match input {
        "$url" => return Ok(Expression::Url),
        "$method" => return Ok(Expression::Method),
        "$statusCode" => return Ok(Expression::StatusCode),
        "$self" => return Ok(Expression::SelfUri),
        _ => {}
    }
    if let Some(rest) = input.strip_prefix("$request.") {
        return parse_source(input, rest).map(Expression::Request);
    }
    if let Some(rest) = input.strip_prefix("$response.") {
        return parse_source(input, rest).map(Expression::Response);
    }
    if let Some(rest) = input.strip_prefix("$message.") {
        return parse_source(input, rest).map(Expression::Message);
    }
    if let Some(rest) = input.strip_prefix("$inputs.") {
        let (name, pointer) = parse_name_and_pointer(input, rest)?;
        return Ok(Expression::Inputs { name, pointer });
    }
    if let Some(rest) = input.strip_prefix("$outputs.") {
        let (name, pointer) = parse_name_and_pointer(input, rest)?;
        return Ok(Expression::Outputs { name, pointer });
    }
    if let Some(rest) = input.strip_prefix("$steps.") {
        return parse_steps(input, rest);
    }
    if let Some(rest) = input.strip_prefix("$workflows.") {
        return parse_workflows(input, rest);
    }
    if let Some(rest) = input.strip_prefix("$sourceDescriptions.") {
        let (name, reference) = rest.split_once('.').ok_or_else(|| {
            err(
                input,
                "expected `$sourceDescriptions.<name>.<operationId or workflowId>`",
            )
        })?;
        check_strict_identifier(input, name, "source description name")?;
        if reference.is_empty() || reference.contains(['{', '}']) {
            return Err(err(input, "missing or invalid reference after source name"));
        }
        return Ok(Expression::SourceDescriptions {
            name: name.to_string(),
            reference: reference.to_string(),
        });
    }
    if let Some(rest) = input.strip_prefix("$components.") {
        let (kind, name) = rest
            .split_once('.')
            .ok_or_else(|| err(input, "expected `$components.<type>.<name>`"))?;
        let kind = match kind {
            "parameters" => ComponentKind::Parameters,
            "successActions" => ComponentKind::SuccessActions,
            "failureActions" => ComponentKind::FailureActions,
            other => {
                return Err(err(
                    input,
                    format!(
                        "unknown component type `{other}` (expected parameters, successActions or failureActions)"
                    ),
                ));
            }
        };
        check_identifier(input, name, "component name")?;
        return Ok(Expression::Components {
            kind,
            name: name.to_string(),
        });
    }
    if looks_like_expression(input) {
        Err(err(input, "incomplete expression"))
    } else {
        Err(err(input, "unknown expression root"))
    }
}

fn parse_source(input: &str, rest: &str) -> Result<Source, ExprError> {
    if let Some(token) = rest.strip_prefix("header.") {
        if token.is_empty() || !token.chars().all(is_tchar) {
            return Err(err(input, "invalid header name"));
        }
        return Ok(Source::Header(token.to_string()));
    }
    if let Some(name) = rest.strip_prefix("query.") {
        check_name(input, name)?;
        return Ok(Source::Query(name.to_string()));
    }
    if let Some(name) = rest.strip_prefix("path.") {
        check_name(input, name)?;
        return Ok(Source::Path(name.to_string()));
    }
    for (keyword, make) in [
        ("body", Source::Body as fn(Option<JsonPointer>) -> Source),
        ("payload", Source::Payload),
    ] {
        if let Some(after) = rest.strip_prefix(keyword) {
            if after.is_empty() {
                return Ok(make(None));
            }
            if let Some(ptr) = after.strip_prefix('#') {
                return parse_pointer(input, ptr).map(|p| make(Some(p)));
            }
            if let Some(path) = after.strip_prefix('.') {
                let suggestion = format!("/{}", path.replace('.', "/"));
                return Err(err(
                    input,
                    format!(
                        "use a JSON Pointer to select into the {keyword}, e.g. `{keyword}#{suggestion}`"
                    ),
                ));
            }
        }
    }
    Err(err(
        input,
        "expected header.<name>, query.<name>, path.<name>, body or payload",
    ))
}

fn parse_name_and_pointer(
    input: &str,
    rest: &str,
) -> Result<(String, Option<JsonPointer>), ExprError> {
    let (name, pointer) = match rest.split_once('#') {
        Some((name, ptr)) => (name, Some(parse_pointer(input, ptr)?)),
        None => (rest, None),
    };
    check_identifier(input, name, "name")?;
    Ok((name.to_string(), pointer))
}

fn parse_steps(input: &str, rest: &str) -> Result<Expression, ExprError> {
    let (step_id, after) = rest
        .split_once('.')
        .ok_or_else(|| err(input, "expected `$steps.<stepId>.outputs.<name>`"))?;
    check_strict_identifier(input, step_id, "step id")?;
    let after = after
        .strip_prefix("outputs.")
        .ok_or_else(|| err(input, "expected `.outputs.` after the step id"))?;
    let (output, pointer) = parse_name_and_pointer(input, after)?;
    Ok(Expression::Steps {
        step_id: step_id.to_string(),
        output,
        pointer,
    })
}

fn parse_workflows(input: &str, rest: &str) -> Result<Expression, ExprError> {
    let usage = "expected `$workflows.<workflowId>.inputs|outputs.<name>`";
    let (workflow_id, after) = rest.split_once('.').ok_or_else(|| err(input, usage))?;
    check_strict_identifier(input, workflow_id, "workflow id")?;
    let (field, after) = if let Some(a) = after.strip_prefix("inputs.") {
        (WorkflowField::Inputs, a)
    } else if let Some(a) = after.strip_prefix("outputs.") {
        (WorkflowField::Outputs, a)
    } else {
        return Err(err(input, usage));
    };
    let (name, pointer) = parse_name_and_pointer(input, after)?;
    Ok(Expression::Workflows {
        workflow_id: workflow_id.to_string(),
        field,
        name,
        pointer,
    })
}

fn parse_pointer(input: &str, ptr: &str) -> Result<JsonPointer, ExprError> {
    if ptr.contains(['{', '}']) {
        return Err(err(input, "JSON Pointer must not contain `{` or `}`"));
    }
    JsonPointer::parse(ptr).map_err(|e| err(input, e.to_string()))
}

fn check_identifier(input: &str, s: &str, what: &str) -> Result<(), ExprError> {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        Ok(())
    } else {
        Err(err(input, format!("invalid {what} `{s}`")))
    }
}

fn check_strict_identifier(input: &str, s: &str, what: &str) -> Result<(), ExprError> {
    if is_strict_identifier(s) {
        Ok(())
    } else {
        Err(err(input, format!("invalid {what} `{s}`")))
    }
}

fn check_name(input: &str, s: &str) -> Result<(), ExprError> {
    if s.contains(['{', '}']) {
        Err(err(input, "names must not contain `{` or `}`"))
    } else {
        Ok(())
    }
}

/// `[A-Za-z0-9_\-]+`, used for step ids, workflow ids and source names.
pub fn is_strict_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn is_tchar(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

fn fmt_pointer(f: &mut fmt::Formatter<'_>, pointer: &Option<JsonPointer>) -> fmt::Result {
    match pointer {
        Some(p) => write!(f, "#{p}"),
        None => Ok(()),
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Header(n) => write!(f, "header.{n}"),
            Source::Query(n) => write!(f, "query.{n}"),
            Source::Path(n) => write!(f, "path.{n}"),
            Source::Body(p) => {
                f.write_str("body")?;
                fmt_pointer(f, p)
            }
            Source::Payload(p) => {
                f.write_str("payload")?;
                fmt_pointer(f, p)
            }
        }
    }
}

impl fmt::Display for Expression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Expression::Url => f.write_str("$url"),
            Expression::Method => f.write_str("$method"),
            Expression::StatusCode => f.write_str("$statusCode"),
            Expression::SelfUri => f.write_str("$self"),
            Expression::Request(s) => write!(f, "$request.{s}"),
            Expression::Response(s) => write!(f, "$response.{s}"),
            Expression::Message(s) => write!(f, "$message.{s}"),
            Expression::Inputs { name, pointer } => {
                write!(f, "$inputs.{name}")?;
                fmt_pointer(f, pointer)
            }
            Expression::Outputs { name, pointer } => {
                write!(f, "$outputs.{name}")?;
                fmt_pointer(f, pointer)
            }
            Expression::Steps {
                step_id,
                output,
                pointer,
            } => {
                write!(f, "$steps.{step_id}.outputs.{output}")?;
                fmt_pointer(f, pointer)
            }
            Expression::Workflows {
                workflow_id,
                field,
                name,
                pointer,
            } => {
                let field = match field {
                    WorkflowField::Inputs => "inputs",
                    WorkflowField::Outputs => "outputs",
                };
                write!(f, "$workflows.{workflow_id}.{field}.{name}")?;
                fmt_pointer(f, pointer)
            }
            Expression::SourceDescriptions { name, reference } => {
                write!(f, "$sourceDescriptions.{name}.{reference}")
            }
            Expression::Components { kind, name } => {
                write!(f, "$components.{}.{name}", kind.as_str())
            }
        }
    }
}

/// A piece of a string value that may embed expressions as `{$...}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Literal(String),
    Expression(Expression),
}

/// Splits a string into literal text and embedded `{$...}` expressions.
pub fn parse_template(input: &str) -> Result<Vec<Segment>, ExprError> {
    let mut segments = Vec::new();
    let mut rest = input;
    while let Some(start) = rest.find("{$") {
        if start > 0 {
            segments.push(Segment::Literal(rest[..start].to_string()));
        }
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| err(input, "unclosed `{` in embedded expression"))?;
        segments.push(Segment::Expression(parse(&after[..end])?));
        rest = &after[end + 1..];
    }
    if !rest.is_empty() {
        segments.push(Segment::Literal(rest.to_string()));
    }
    Ok(segments)
}

/// Every expression a string value refers to: the whole string when it is
/// an expression, otherwise its embedded `{$...}` expressions.
pub fn expressions_in(value: &str) -> Result<Vec<Expression>, ExprError> {
    if looks_like_expression(value) {
        return parse(value).map(|e| vec![e]);
    }
    Ok(parse_template(value)?
        .into_iter()
        .filter_map(|s| match s {
            Segment::Expression(e) => Some(e),
            Segment::Literal(_) => None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_valid_expressions() {
        for s in [
            "$url",
            "$method",
            "$statusCode",
            "$self",
            "$request.header.X-Request-ID",
            "$request.query.page",
            "$request.path.id",
            "$request.body",
            "$request.body#/user/uuid",
            "$response.header.Server",
            "$response.body#/items/0/id",
            "$message.payload#/orderId",
            "$inputs.username",
            "$inputs.user#/name",
            "$outputs.token",
            "$steps.login.outputs.token",
            "$steps.get-pet.outputs.pet#/id",
            "$workflows.buy-pet.outputs.orderId",
            "$workflows.buy-pet.inputs.petId",
            "$sourceDescriptions.petStore.getPetById",
            "$components.parameters.page",
            "$components.successActions.done",
            "$components.failureActions.retry-on-5xx",
        ] {
            let e = parse(s).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(e.to_string(), s);
        }
    }

    #[test]
    fn suggests_json_pointer_for_dotted_body_access() {
        let e = parse("$response.body.user.id").unwrap_err();
        assert!(e.reason.contains("body#/user/id"), "{}", e.reason);
    }

    #[test]
    fn rejects_invalid_expressions() {
        for s in [
            "$steps.login.token",
            "$steps.lo.gin.outputs.token",
            "$workflows.a.steps.b",
            "$components.inputs.x",
            "$inputs.",
            "$request.cookie.a",
            "$response.header.Bad Header",
            "$statusCodes",
            "$inputs.a#b",
        ] {
            assert!(parse(s).is_err(), "{s} should be rejected");
        }
    }

    #[test]
    fn distinguishes_literals_from_expressions() {
        assert!(looks_like_expression("$inputs.a"));
        assert!(looks_like_expression("$statusCode"));
        assert!(looks_like_expression("$response.body#/a"));
        assert!(!looks_like_expression("$5.00"));
        assert!(!looks_like_expression("plain"));
        assert!(!looks_like_expression("$urlencoded"));
    }

    #[test]
    fn parses_templates() {
        let segs = parse_template("Bearer {$steps.login.outputs.token}").unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0], Segment::Literal("Bearer ".into()));
        assert!(matches!(
            segs[1],
            Segment::Expression(Expression::Steps { .. })
        ));

        assert!(parse_template("{$inputs.a").is_err());
        assert_eq!(
            expressions_in("/pets/{$inputs.id}/photos/{$inputs.photo}")
                .unwrap()
                .len(),
            2
        );
        assert!(expressions_in("no expressions {here}").unwrap().is_empty());
    }
}
