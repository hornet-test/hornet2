//! Evaluation of Criterion Objects (`successCriteria`, action `criteria`).
//!
//! Follows Arazzo 1.1.0 "Condition Evaluation": a criterion passes or
//! fails, and anything that cannot be evaluated fails with an error that
//! explains why.

use std::cmp::Ordering;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

use crate::expr::{self, Expression};
use crate::har::reads_secret;
use crate::model::Criterion;
use crate::runtime::{Runtime, to_text};

/// The result of one criterion.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CriterionResult {
    pub condition: String,
    pub passed: bool,
    /// Why the criterion could not be evaluated, if it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The values that made the criterion fail, by the expressions in it that
    /// read them: `null` for none and `***` for what its name says is a
    /// credential. `run_workflow` also cuts long values and masks credentials
    /// of the request and in the values.
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub actual: IndexMap<String, Value>,
}

impl CriterionResult {
    pub(crate) fn new(condition: String, passed: bool, error: Option<String>) -> Self {
        CriterionResult {
            condition,
            passed,
            error,
            actual: IndexMap::new(),
        }
    }

    /// The values that made the criterion fail, in words.
    pub fn actual_text(&self) -> Option<String> {
        let one = |(expression, value): (&String, &Value)| match value {
            Value::Null => format!("{expression} had no value"),
            value => format!("{expression} was {value}"),
        };
        let all: Vec<String> = self.actual.iter().map(one).collect();
        (!all.is_empty()).then(|| all.join(", "))
    }

    /// The same in parentheses, to follow the condition.
    pub fn actual_suffix(&self) -> String {
        let text = self.actual_text().map(|t| format!(" ({t})"));
        text.unwrap_or_default()
    }
}

/// Evaluates every criterion. The list passes when all of them pass.
pub fn evaluate_all(criteria: &[Criterion], rt: &Runtime) -> Vec<CriterionResult> {
    criteria.iter().map(|c| evaluate(c, rt)).collect()
}

pub fn all_passed(results: &[CriterionResult]) -> bool {
    results.iter().all(|r| r.passed)
}

pub fn evaluate(c: &Criterion, rt: &Runtime) -> CriterionResult {
    let kind = c.criterion_type.as_ref().map_or("simple", |t| t.name());
    let outcome = match kind {
        "simple" => evaluate_simple(&c.condition, rt),
        "regex" => context(c, rt).and_then(|ctx| {
            let pattern = rt.render(&c.condition).map_err(|e| e.to_string())?;
            let re = regex::Regex::new(&pattern).map_err(|e| e.to_string())?;
            Ok(ctx.is_some_and(|v| re.is_match(&to_text(&v))))
        }),
        "jsonpath" => context(c, rt).and_then(|ctx| {
            let query = rt.render(&c.condition).map_err(|e| e.to_string())?;
            let path = serde_json_path::JsonPath::parse(&query).map_err(|e| e.to_string())?;
            Ok(ctx.is_some_and(|v| !path.query(&v).is_empty()))
        }),
        "xpath" => Err("xpath criteria are not supported yet".to_string()),
        other => Err(format!("unknown criterion type `{other}`")),
    };
    let (passed, error) = match outcome {
        Ok(passed) => (passed, None),
        Err(error) => (false, Some(error)),
    };
    let mut result = CriterionResult::new(c.condition.clone(), passed, error);
    if !passed && result.error.is_none() {
        result.actual = match kind {
            "simple" => parse_simple(&c.condition)
                .map(|ast| operands(&ast, rt))
                .unwrap_or_default(),
            _ => context(c, rt)
                .map(|value| {
                    let name = c.context.clone().unwrap_or_default();
                    let value = operand(&name, value.unwrap_or_default());
                    IndexMap::from([(name, value)])
                })
                .unwrap_or_default(),
        };
    }
    result
}

/// What the expressions that decided on a failed condition read.
fn operands(node: &Node, rt: &Runtime) -> IndexMap<String, Value> {
    fn add(node: &Node, rt: &Runtime, out: &mut IndexMap<String, Value>) {
        match node {
            Node::Lit(_) => {}
            Node::Expr(_) | Node::Prop(..) | Node::Index(..) => {
                if let Some(name) = name(node) {
                    let value = operand(&name, eval(node, rt));
                    out.insert(name, value);
                }
            }
            Node::Not(inner) => add(inner, rt, out),
            // The right side does not matter once the left one failed.
            Node::And(a, b) => add(if truthy(&eval(a, rt)) { b } else { a }, rt, out),
            Node::Or(a, b) | Node::Cmp(a, _, b) => {
                add(a, rt, out);
                add(b, rt, out);
            }
        }
    }
    let mut out = IndexMap::new();
    add(node, rt, &mut out);
    out
}

fn operand(name: &str, value: Value) -> Value {
    match reads_secret(name) && !value.is_null() {
        true => "***".into(),
        false => value,
    }
}

/// An expression with what is read from its value, as in the condition.
fn name(node: &Node) -> Option<String> {
    match node {
        Node::Expr(e) => Some(e.to_string()),
        Node::Prop(inner, prop) => Some(format!("{}.{prop}", name(inner)?)),
        Node::Index(inner, Value::String(key)) => Some(format!("{}['{key}']", name(inner)?)),
        Node::Index(inner, key) => Some(format!("{}[{key}]", name(inner)?)),
        _ => None,
    }
}

/// The criterion's context value; `Ok(None)` when it is undefined or null.
fn context(c: &Criterion, rt: &Runtime) -> Result<Option<Value>, String> {
    let ctx = c
        .context
        .as_deref()
        .ok_or("this criterion type needs a context")?;
    let e = expr::parse(ctx).map_err(|e| e.to_string())?;
    Ok(rt.evaluate(&e).filter(|v| !v.is_null()))
}

/// Evaluates a `simple` condition such as `$statusCode == 200 && $response.body.ok`.
pub fn evaluate_simple(condition: &str, rt: &Runtime) -> Result<bool, String> {
    let ast = parse_simple(condition)?;
    Ok(truthy(&eval(&ast, rt)))
}

/// Parses a `simple` condition without evaluating it.
pub fn parse_simple(condition: &str) -> Result<Node, String> {
    let tokens = tokenize(condition)?;
    let mut p = Parser { tokens, pos: 0 };
    let node = p.or()?;
    if p.pos != p.tokens.len() {
        return Err(format!("unexpected `{}`", p.tokens[p.pos].text()));
    }
    Ok(node)
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Expr(String),
    Lit(Value),
    Ident(String),
    Op(&'static str),
}

impl Token {
    fn text(&self) -> String {
        match self {
            Token::Expr(s) | Token::Ident(s) => s.clone(),
            Token::Lit(v) => v.to_string(),
            Token::Op(o) => (*o).to_string(),
        }
    }
}

const OPS: &[&str] = &[
    "==", "!=", "<=", ">=", "&&", "||", "<", ">", "!", "(", ")", "[", "]", ".",
];

fn tokenize(s: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '$' {
            let start = i;
            while i < chars.len() && !is_expr_stop(chars[i]) {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            split_expression(&raw, &mut tokens)?;
        } else if c == '\'' {
            let mut text = String::new();
            i += 1;
            loop {
                match chars.get(i) {
                    None => return Err("unterminated string literal".into()),
                    Some('\'') if chars.get(i + 1) == Some(&'\'') => {
                        text.push('\'');
                        i += 2;
                    }
                    Some('\'') => {
                        i += 1;
                        break;
                    }
                    Some(&ch) => {
                        text.push(ch);
                        i += 1;
                    }
                }
            }
            tokens.push(Token::Lit(Value::String(text)));
        } else if c.is_ascii_digit()
            || (c == '-' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let start = i;
            i += 1;
            while i < chars.len()
                && (chars[i].is_ascii_digit() || matches!(chars[i], '.' | 'e' | 'E' | '+' | '-'))
            {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            let n: serde_json::Number =
                raw.parse().map_err(|_| format!("invalid number `{raw}`"))?;
            tokens.push(Token::Lit(Value::Number(n)));
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '_' | '-'))
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            tokens.push(match word.as_str() {
                "true" => Token::Lit(Value::Bool(true)),
                "false" => Token::Lit(Value::Bool(false)),
                "null" => Token::Lit(Value::Null),
                _ => Token::Ident(word),
            });
        } else {
            let rest: String = chars[i..].iter().take(2).collect();
            let op = OPS
                .iter()
                .find(|op| rest.starts_with(**op))
                .ok_or_else(|| format!("unexpected character `{c}`"))?;
            tokens.push(Token::Op(op));
            i += op.len();
        }
    }
    Ok(tokens)
}

fn is_expr_stop(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '(' | ')' | '!' | '=' | '<' | '>' | '&' | '|' | '[' | ']' | '\''
        )
}

/// Splits `$response.body.count` into the longest valid runtime expression
/// (`$response.body`) followed by property de-references (`.count`).
fn split_expression(raw: &str, tokens: &mut Vec<Token>) -> Result<(), String> {
    let mut end = raw.len();
    loop {
        let head = &raw[..end];
        if expr::parse(head).is_ok() {
            tokens.push(Token::Expr(head.to_string()));
            for prop in raw[end..].split('.').filter(|p| !p.is_empty()) {
                tokens.push(Token::Op("."));
                tokens.push(Token::Ident(prop.to_string()));
            }
            return Ok(());
        }
        match head.rfind('.') {
            Some(dot) => end = dot,
            None => return Err(expr::parse(raw).unwrap_err().to_string()),
        }
    }
}

/// A parsed `simple` condition.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Lit(Value),
    Expr(Expression),
    Prop(Box<Node>, String),
    Index(Box<Node>, Value),
    Not(Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Cmp(Box<Node>, &'static str, Box<Node>),
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek_op(&self, op: &str) -> bool {
        matches!(self.tokens.get(self.pos), Some(Token::Op(o)) if *o == op)
    }

    fn next(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        t
    }

    fn or(&mut self) -> Result<Node, String> {
        let mut left = self.and()?;
        while self.peek_op("||") {
            self.pos += 1;
            left = Node::Or(Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Node, String> {
        let mut left = self.unary()?;
        while self.peek_op("&&") {
            self.pos += 1;
            left = Node::And(Box::new(left), Box::new(self.unary()?));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Node, String> {
        if self.peek_op("!") {
            self.pos += 1;
            return Ok(Node::Not(Box::new(self.unary()?)));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Node, String> {
        let left = self.postfix()?;
        for op in ["==", "!=", "<=", ">=", "<", ">"] {
            if self.peek_op(op) {
                self.pos += 1;
                let right = self.postfix()?;
                return Ok(Node::Cmp(Box::new(left), op, Box::new(right)));
            }
        }
        Ok(left)
    }

    fn postfix(&mut self) -> Result<Node, String> {
        let mut node = self.primary()?;
        loop {
            if self.peek_op(".") {
                self.pos += 1;
                match self.next() {
                    Some(Token::Ident(name)) => node = Node::Prop(Box::new(node), name),
                    _ => return Err("expected a property name after `.`".into()),
                }
            } else if self.peek_op("[") {
                self.pos += 1;
                let key = match self.next() {
                    Some(Token::Lit(v @ (Value::Number(_) | Value::String(_)))) => v,
                    _ => return Err("expected a number or string inside `[]`".into()),
                };
                if !self.peek_op("]") {
                    return Err("expected `]`".into());
                }
                self.pos += 1;
                node = Node::Index(Box::new(node), key);
            } else {
                return Ok(node);
            }
        }
    }

    fn primary(&mut self) -> Result<Node, String> {
        match self.next() {
            Some(Token::Lit(v)) => Ok(Node::Lit(v)),
            Some(Token::Expr(s)) => expr::parse(&s).map(Node::Expr).map_err(|e| e.to_string()),
            Some(Token::Op("(")) => {
                let inner = self.or()?;
                if !self.peek_op(")") {
                    return Err("expected `)`".into());
                }
                self.pos += 1;
                Ok(inner)
            }
            Some(t) => Err(format!("unexpected `{}`", t.text())),
            None => Err("unexpected end of condition".into()),
        }
    }
}

fn eval(node: &Node, rt: &Runtime) -> Value {
    match node {
        Node::Lit(v) => v.clone(),
        Node::Expr(e) => rt.evaluate(e).unwrap_or(Value::Null),
        Node::Prop(inner, name) => match eval(inner, rt) {
            Value::Object(mut m) => m.remove(name).unwrap_or(Value::Null),
            _ => Value::Null,
        },
        Node::Index(inner, key) => match (eval(inner, rt), key) {
            (Value::Array(a), Value::Number(n)) => n
                .as_u64()
                .and_then(|i| a.get(usize::try_from(i).ok()?).cloned())
                .unwrap_or(Value::Null),
            (Value::Object(mut m), Value::String(k)) => m.remove(k).unwrap_or(Value::Null),
            _ => Value::Null,
        },
        Node::Not(inner) => Value::Bool(!truthy(&eval(inner, rt))),
        Node::And(a, b) => Value::Bool(truthy(&eval(a, rt)) && truthy(&eval(b, rt))),
        Node::Or(a, b) => Value::Bool(truthy(&eval(a, rt)) || truthy(&eval(b, rt))),
        Node::Cmp(a, op, b) => Value::Bool(compare(&eval(a, rt), op, &eval(b, rt))),
    }
}

/// `null` and `false` fail; every other value passes.
fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
}

fn compare(a: &Value, op: &str, b: &Value) -> bool {
    match op {
        "==" => equals(a, b),
        "!=" => !equals(a, b),
        _ => {
            let Some(ord) = order(a, b) else { return false };
            match op {
                "<" => ord == Ordering::Less,
                "<=" => ord != Ordering::Greater,
                ">" => ord == Ordering::Greater,
                ">=" => ord != Ordering::Less,
                _ => false,
            }
        }
    }
}

fn as_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `null` only equals `null`; strings compare case-insensitively; a
/// numeric string equals the number it spells.
fn equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::String(x), Value::String(y)) => x.to_lowercase() == y.to_lowercase(),
        (Value::Number(_), _) | (_, Value::Number(_)) => {
            matches!((as_number(a), as_number(b)), (Some(x), Some(y)) if x == y)
        }
        _ => a == b,
    }
}

fn order(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::String(x), Value::String(y)) => match (as_number(a), as_number(b)) {
            (Some(x), Some(y)) => x.partial_cmp(&y),
            _ => Some(x.to_lowercase().cmp(&y.to_lowercase())),
        },
        _ => as_number(a)?.partial_cmp(&as_number(b)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_dotted_body_access() {
        let mut tokens = Vec::new();
        split_expression("$response.body.data.count", &mut tokens).unwrap();
        assert_eq!(tokens[0], Token::Expr("$response.body".into()));
        assert_eq!(tokens.len(), 5);
    }

    use crate::model::{Criterion, TypeSpec};
    use crate::runtime::Runtime;
    use serde_json::json;

    fn simple(cond: &str, rt: &Runtime) -> Result<bool, String> {
        evaluate_simple(cond, rt)
    }

    #[test]
    fn literals_and_operators() {
        let rt = Runtime::default();
        assert_eq!(simple("1.5e1 >= 15", &rt), Ok(true));
        assert_eq!(simple("-1 < 0", &rt), Ok(true));
        assert_eq!(simple("'b' > 'A'", &rt), Ok(true));
        assert_eq!(simple("'10' <= '9'", &rt), Ok(false));
        assert_eq!(simple("true == true", &rt), Ok(true));
        assert_eq!(simple("!null", &rt), Ok(true));
        assert_eq!(simple("null < 1", &rt), Ok(false));
        assert_eq!(simple("null != 1", &rt), Ok(true));
        assert_eq!(simple("false || 'x'", &rt), Ok(true));
        assert!(simple("1 == 1 #", &rt).is_err());
        assert!(simple("maybe", &rt).is_err());
        assert!(simple("1.2.3 == 1", &rt).is_err());
    }

    #[test]
    fn indexes_objects_and_arrays() {
        let rt = Runtime {
            inputs: json!({"m": {"k": [10, 20]}}),
            ..Runtime::default()
        };
        assert_eq!(simple("$inputs.m['k'][1] == 20", &rt), Ok(true));
        assert_eq!(simple("$inputs.m[0] == null", &rt), Ok(true));
        assert_eq!(simple("$inputs.m.k.x == null", &rt), Ok(true));
        assert!(simple("$inputs.m[true]", &rt).is_err());
        assert!(simple("$inputs.m[0", &rt).is_err());
        assert!(simple("$inputs.m[0] .", &rt).is_err());
    }

    #[test]
    fn criterion_type_errors() {
        let rt = Runtime::default();
        let mk = |t: &str, ctx: Option<&str>| Criterion {
            context: ctx.map(str::to_string),
            condition: "x".into(),
            criterion_type: Some(TypeSpec::Name(t.into())),
            extensions: Default::default(),
        };
        for c in [mk("yaml", Some("$statusCode")), mk("regex", None)] {
            let r = evaluate(&c, &rt);
            assert!(!r.passed && r.error.is_some());
        }
        let results = evaluate_all(&[mk("regex", Some("$statusCode"))], &rt);
        assert!(!all_passed(&results));
        assert!(results[0].error.is_none());
    }

    #[test]
    fn parse_errors_are_reported() {
        assert!(parse_simple("$statusCode ==").is_err());
        assert!(parse_simple("($statusCode == 200").is_err());
        assert!(parse_simple("'open").is_err());
        assert!(parse_simple("$statusCode == 200 200").is_err());
    }
}
