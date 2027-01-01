//! Inferring data dependencies, inputs and step models from captured steps.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::model::{OutputValue, Selector, TypeSpec};

use super::capture::{BodyKind, JarNames, RawStep, RespBody, in_words, split_path};
use super::naming::{camel, context_key, sanitize, sanitize_output, singularize_last, words};
use super::openapi::{GenDoc, Matched};
use super::secrets::{auth_token, login_name, mentions_secret_key, password_name, secret_name};
use crate::encoding::decode_cookie;

const IGNORED_RESP_HEADERS: &str = "set-cookie date server content-length content-type content-encoding connection keep-alive transfer-encoding vary cache-control expires pragma x-powered-by strict-transport-security access-control-allow-origin access-control-allow-credentials access-control-allow-methods access-control-allow-headers access-control-expose-headers access-control-max-age";

#[derive(Clone)]
pub(crate) enum Slot {
    Literal(String),
    Expr(String),
}

impl Slot {
    pub(crate) fn text(&self) -> String {
        match self {
            Slot::Literal(s) | Slot::Expr(s) => s.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) enum Loc {
    Path(usize),
    Query(usize),
    Header(usize),
    Cookie(usize),
    Json(Vec<String>),
    Form(usize),
    Text,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum JsonKind {
    String,
    Number,
}

#[derive(Clone)]
pub(crate) struct Atom {
    pub loc: Loc,
    pub hint: String,
    pub context: Option<String>,
    pub value: String,
    pub kind: Option<JsonKind>,
    pub secret: bool,
    pub force_input: bool,
    /// Who logs in: sent next to a password.
    pub login: bool,
    /// The value is a number that is unique only within its parent.
    numbered: bool,
}

pub(crate) struct PathModel {
    pub raw: String,
    pub decoded: String,
    pub hint: String,
    pub slot: Slot,
}

pub(crate) struct QueryModel {
    pub name: String,
    pub value: Slot,
}

pub(crate) struct HeaderModel {
    pub name: String,
    pub prefix: String,
    pub value: Slot,
    /// The cookie whose value the client copied into this header.
    pub from_cookie: Option<String>,
}

pub(crate) struct CookieModel {
    pub name: String,
    pub value: Slot,
}

pub(crate) enum BodyModel {
    None,
    Json(Value),
    Form(Vec<(String, Slot)>),
    Text(Slot),
    Omitted,
}

pub(crate) struct RequestModel {
    pub path: Vec<PathModel>,
    pub query: Vec<QueryModel>,
    pub headers: Vec<HeaderModel>,
    pub cookies: Vec<CookieModel>,
    pub body: BodyModel,
    pub content_type: Option<String>,
}

/// The cookie a header is copied from by convention: Angular, axios, Laravel
/// and Spring Security share one pair of names, Django has its own.
pub(crate) fn usual_cookie(header: &str) -> Option<&'static str> {
    [("X-XSRF-TOKEN", "XSRF-TOKEN"), ("X-CSRFToken", "csrftoken")]
        .into_iter()
        .find(|(h, _)| header.eq_ignore_ascii_case(h))
        .map(|(_, cookie)| cookie)
}

struct Producer {
    step_index: usize,
    step_id: String,
    expr: OutputValue,
    hint: String,
    context: Option<String>,
    /// The kind of resource the value belongs to, whatever the value's name.
    owner: Option<String>,
    /// The request path of the step, to tell a resource's own version.
    path: String,
    /// Where in the JSON body the value sits.
    tokens: Vec<String>,
    value: String,
    kind: PKind,
    order: usize,
    output_name: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PKind {
    Text,
    JsonString,
    JsonNumber,
}

pub(crate) struct Leaf {
    pub tokens: Vec<String>,
    pub hint: String,
    pub value: String,
    pub kind: PKind,
    pub secret: bool,
    /// The `type` of the JSON:API resource the value sits in.
    pub resource_type: Option<String>,
}

/// Keys that wrap a resource without saying what it is.
const WRAPPERS: &str = "data items results result nodes node edges records record entries list rows content hits payload response parent";

pub(crate) fn expression_like(s: &str) -> bool {
    crate::expr::looks_like_expression(s) || s.contains("{$")
}

/// E-mail addresses are identifier-like enough to link without a name match.
fn is_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !s.chars().any(char::is_whitespace)
}

/// Values that link by value alone without an agreeing name: UUIDs, long
/// numbers, tokens, mixed-character ids and e-mail addresses. Plain words
/// and short low-information values do not.
pub(crate) fn links_without_name(s: &str) -> bool {
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return false;
    }
    if is_email(s) {
        return true;
    }
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() == 5
        && parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return true;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return s.len() >= 6 && s.parse::<u64>().is_ok_and(|n| n > 1000);
    }
    if s.len() >= 8 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    let has_alpha = s.bytes().any(|b| b.is_ascii_alphabetic());
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    if has_alpha && has_digit && s.len() >= 6 {
        return true;
    }
    has_alpha && s.len() >= 20
}

/// A value that can be a path parameter on its own. Plain words are not.
pub(crate) fn looks_like_identifier(s: &str) -> bool {
    !s.is_empty() && (s.bytes().all(|b| b.is_ascii_digit()) || links_without_name(s))
}

fn low_info(s: &str) -> bool {
    !links_without_name(s)
}

fn low_info_name_is_identifier(hint: &str) -> bool {
    words(hint).last().is_some_and(|word| {
        matches!(
            word.as_str(),
            "id" | "uid"
                | "uuid"
                | "guid"
                | "key"
                | "code"
                | "slug"
                | "ref"
                | "reference"
                | "cursor"
                | "number"
                | "iid"
                | "no"
                | "token"
                | "handle"
                | "username"
                | "login"
        )
    })
}

/// `number` (GitHub, Gitea) and `iid` (GitLab) count within a parent, and
/// URLs use them where the object also has a global `id`.
fn is_number_name(hint: &str) -> bool {
    matches!(words(hint).join(" ").as_str(), "number" | "iid")
}

/// A date with a time says when, not which: it needs an agreeing name.
fn is_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 19
        && (b[..10].iter().enumerate()).all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
        && matches!(b[10], b'T' | b' ')
}

/// Whether a value belongs to a resource that is only mentioned by an item of
/// a list, such as the brand of the third product.
fn is_aside(tokens: &[String]) -> bool {
    let index = |t: &String| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    tokens.iter().position(index).is_some_and(|i| {
        tokens[i + 1..]
            .iter()
            .rev()
            .skip(1)
            .any(|t| !index(t) && !in_words(WRAPPERS, &t.to_ascii_lowercase()))
    })
}

/// The collection a path segment picks an item from, when its name is plural.
fn collection_of(segments: &[String], i: usize) -> Option<String> {
    let before = segments.get(i.checked_sub(1)?)?;
    let one = context_key(before)?;
    (one != camel(&words(before))).then_some(one)
}

/// `/milestones/v1.1` names one milestone; `/projects/v2` may be a version.
fn is_item_name(segments: &[String], i: usize) -> bool {
    let digit = |s: &str| s.bytes().any(|b| b.is_ascii_digit());
    collection_of(segments, i).is_some() && segments[i].contains('.') && digit(&segments[i])
}

fn is_user_name(hint: &str) -> bool {
    words(hint)
        .last()
        .is_some_and(|w| matches!(w.as_str(), "username" | "login" | "handle"))
}

/// `/issues/42` names the issue by its `number`, and `build: 318` does so in
/// a body: a field that refers to a resource can hold any of its identifiers.
fn identifies(hint: &str, ctx: &Option<String>, key: &str, owner: &Option<String>) -> bool {
    let refers_to = if is_id_name(hint) {
        id_context(hint, ctx)
    } else {
        context_key(hint)
    };
    low_info_name_is_identifier(key)
        && words(key).len() == 1
        && owner.is_some()
        && refers_to == *owner
}

/// A short id such as `01ABC`: too weak to link anywhere, but enough for a
/// path segment when the earlier response called it an id.
fn is_short_id(s: &str) -> bool {
    s.len() >= 4
        && s.bytes().any(|b| b.is_ascii_digit())
        && s.bytes().any(|b| b.is_ascii_alphabetic())
}

fn words_agree(a: &[String], b: &[String]) -> bool {
    let id = "id".to_string();
    if a == b
        || (a == [id.clone()] && b.len() > 1 && b.last() == Some(&id))
        || (b == [id.clone()] && a.len() > 1 && a.last() == Some(&id))
    {
        return true;
    }
    if (a.len() == 1 && b.ends_with(a)) || (b.len() == 1 && a.ends_with(b)) {
        return true;
    }
    (a.len() > 1 && a.last() == Some(&id) && a[..a.len() - 1] == *b)
        || (b.len() > 1 && b.last() == Some(&id) && b[..b.len() - 1] == *a)
}

fn name_agrees(a: &str, b: &str) -> bool {
    let (wa, wb) = (words(a), words(b));
    let (mut wa_s, mut wb_s) = (wa.clone(), wb.clone());
    singularize_last(&mut wa_s);
    singularize_last(&mut wb_s);
    words_agree(&wa, &wb)
        || words_agree(&wa_s, &wb)
        || words_agree(&wa, &wb_s)
        || words_agree(&wa_s, &wb_s)
}

fn effective_name(hint: &str, context: &Option<String>) -> String {
    if words(hint) == ["id"]
        && let Some(ctx) = context
    {
        return format!("{ctx}Id");
    }
    hint.to_string()
}

fn is_id_name(hint: &str) -> bool {
    let w = words(hint);
    !w.is_empty() && w.last().is_some_and(|word| word == "id")
}

fn id_context(hint: &str, context: &Option<String>) -> Option<String> {
    if let Some(ctx) = context {
        return Some(ctx.clone());
    }
    let w = words(hint);
    if w.len() > 1 && w.last().is_some_and(|word| word == "id") {
        Some(camel(&w[..w.len() - 1]))
    } else {
        None
    }
}

/// When a name is id-like on either side, the contexts must agree (both
/// absent counts as agreeing). This keeps a user id from feeding a pet id.
fn contexts_compatible(
    hint_a: &str,
    ctx_a: &Option<String>,
    hint_b: &str,
    ctx_b: &Option<String>,
) -> bool {
    if !is_id_name(hint_a) && !is_id_name(hint_b) {
        return true;
    }
    match (id_context(hint_a, ctx_a), id_context(hint_b, ctx_b)) {
        (Some(a), Some(b)) => a == b,
        (None, None) => true,
        _ => false,
    }
}

fn context_matches(
    hint_a: &str,
    ctx_a: &Option<String>,
    hint_b: &str,
    ctx_b: &Option<String>,
) -> bool {
    match (id_context(hint_a, ctx_a), id_context(hint_b, ctx_b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn names_match(a_hint: &str, a_ctx: &Option<String>, b_hint: &str, b_ctx: &Option<String>) -> bool {
    let (a, b) = (effective_name(a_hint, a_ctx), effective_name(b_hint, b_ctx));
    name_agrees(&a, &b) && contexts_compatible(a_hint, a_ctx, b_hint, b_ctx)
}

fn bare_id_context(hint: &str, fallback: &Option<String>) -> Option<String> {
    if words(hint) == ["id"] {
        fallback.clone()
    } else {
        None
    }
}

fn param_name_for(segments: &[String], i: usize, used: &mut HashSet<String>) -> String {
    let base = match i.checked_sub(1).map(|p| segments[p].as_str()) {
        Some(p) if !p.is_empty() && !looks_like_identifier(p) => {
            let mut w = words(p);
            singularize_last(&mut w);
            if w.is_empty() {
                "id".to_string()
            } else {
                format!("{}Id", camel(&w))
            }
        }
        _ => "id".to_string(),
    };
    let mut name = base.clone();
    let mut n = 2;
    while !used.insert(name.clone()) {
        name = format!("{base}{n}");
        n += 1;
    }
    name
}

fn json_pointer(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| format!("/{}", t.replace('~', "~0").replace('/', "~1")))
        .collect()
}

/// The type of a JSON:API resource object or resource identifier.
fn json_api_type(map: &serde_json::Map<String, Value>) -> Option<&str> {
    let known = |k: &String| {
        matches!(
            k.as_str(),
            "type" | "id" | "attributes" | "relationships" | "links" | "meta"
        )
    };
    (map.contains_key("id") && map.keys().all(known))
        .then(|| map.get("type")?.as_str())
        .flatten()
}

/// Walks a JSON value collecting scalar leaves. `secret` is inherited from
/// any secret-like ancestor key.
pub(crate) fn collect_leaves(value: &Value, hint: &str, out: &mut Vec<Leaf>) {
    fn walk(v: &Value, path: &mut Vec<String>, hint: &str, secret: bool, out: &mut Vec<Leaf>) {
        match v {
            Value::Object(map) => {
                let start = out.len();
                for (key, val) in map {
                    path.push(key.clone());
                    walk(val, path, key, secret || secret_name(key), out);
                    path.pop();
                }
                if let Some(t) = json_api_type(map) {
                    for leaf in &mut out[start..] {
                        leaf.resource_type.get_or_insert_with(|| t.to_string());
                    }
                }
            }
            Value::Array(items) => {
                for (i, val) in items.iter().enumerate() {
                    path.push(i.to_string());
                    walk(val, path, hint, secret, out);
                    path.pop();
                }
            }
            Value::String(s) if !s.is_empty() => out.push(Leaf {
                tokens: path.clone(),
                hint: hint.into(),
                value: s.clone(),
                kind: PKind::JsonString,
                secret,
                resource_type: None,
            }),
            Value::Number(n) => out.push(Leaf {
                tokens: path.clone(),
                hint: hint.into(),
                value: n.to_string(),
                kind: PKind::JsonNumber,
                secret,
                resource_type: None,
            }),
            _ => {}
        }
    }
    walk(value, &mut Vec::new(), hint, false, out);
}

fn set_json(root: &mut Value, tokens: &[String], value: Value) -> bool {
    if tokens.is_empty() {
        *root = value;
        return true;
    }
    let mut cur = root;
    for (i, token) in tokens.iter().enumerate() {
        let next = match cur {
            Value::Object(map) => map.get_mut(token),
            Value::Array(items) => token.parse::<usize>().ok().and_then(|n| items.get_mut(n)),
            _ => None,
        };
        let Some(next) = next else {
            return false;
        };
        if i + 1 == tokens.len() {
            *next = value;
            return true;
        }
        cur = next;
    }
    false
}

pub(crate) fn template_resource(template: &str) -> Option<String> {
    let segs = split_path(template);
    for (i, seg) in segs.iter().enumerate().rev() {
        let param = seg.starts_with('{') && seg.ends_with('}');
        if seg.is_empty() || param || is_item_name(&segs, i) {
            continue;
        }
        return context_key(&crate::encoding::percent_decode(seg, false));
    }
    None
}

fn request_resource(
    step: &RawStep,
    matched: Option<&Matched>,
    word_keys: &[Option<String>],
) -> Option<String> {
    if let Some(m) = matched {
        return template_resource(&m.path_template);
    }
    let segments = &step.decoded_segments;
    (0..segments.len())
        .rev()
        .find(|&i| {
            let named = matches!(word_keys.get(i), Some(Some(_))) || is_item_name(segments, i);
            !segments[i].is_empty() && !looks_like_identifier(&segments[i]) && !named
        })
        .and_then(|i| context_key(&segments[i]))
}

fn enclosing_key(tokens: &[String]) -> Option<String> {
    if tokens.len() < 2 {
        return None;
    }
    tokens[..tokens.len() - 1]
        .iter()
        .rev()
        .find(|t| {
            !t.is_empty()
                && !t.bytes().all(|b| b.is_ascii_digit())
                && !in_words(WRAPPERS, &t.to_ascii_lowercase())
        })
        .and_then(|k| context_key(k))
}

/// The kind of resource a JSON value belongs to: its JSON:API type, the
/// nearest key that names one, or the resource of the request.
fn leaf_owner(leaf: &Leaf, fallback: &Option<String>) -> Option<String> {
    (leaf.resource_type.as_deref().and_then(context_key))
        .or_else(|| enclosing_key(&leaf.tokens))
        .or_else(|| fallback.clone())
}

/// The name of one value of a list: `entry_ids: [5]` holds an entry's id.
fn item_hint(leaf: &Leaf) -> Option<String> {
    let digits = |t: &String| t.bytes().all(|b| b.is_ascii_digit());
    let mut name = words(&leaf.hint);
    if !leaf.tokens.last().is_some_and(digits) || name.last()? != "ids" {
        return None;
    }
    singularize_last(&mut name);
    Some(camel(&name))
}

fn leaf_context(leaf: &Leaf, fallback: &Option<String>) -> Option<String> {
    (words(&leaf.hint) == ["id"])
        .then(|| leaf_owner(leaf, fallback))
        .flatten()
}

fn atom(
    loc: Loc,
    hint: &str,
    context: Option<String>,
    value: &str,
    kind: Option<JsonKind>,
    secret: bool,
) -> Atom {
    Atom {
        loc,
        hint: hint.into(),
        context,
        value: value.into(),
        kind,
        secret,
        force_input: false,
        login: false,
        numbered: false,
    }
}

pub(crate) fn build_model(
    step: &RawStep,
    matched: Option<&Matched>,
    secrets: &HashSet<String>,
    word_keys: &[Option<String>],
    warn: &mut Vec<String>,
) -> (RequestModel, Vec<Atom>) {
    let mut atoms = Vec::new();
    let mut used_params = HashSet::new();
    let resource = request_resource(step, matched, word_keys);
    let mut path = Vec::new();
    for i in 0..step.raw_segments.len() {
        let decoded = step.decoded_segments.get(i).cloned().unwrap_or_default();
        let hint = match matched {
            Some(m) => m
                .path_param_at
                .get(i)
                .cloned()
                .flatten()
                .unwrap_or_default(),
            None if !decoded.is_empty()
                && (looks_like_identifier(&decoded) || secret_path_segment(&decoded, secrets)) =>
            {
                param_name_for(&step.decoded_segments, i, &mut used_params)
            }
            None => match word_keys.get(i) {
                Some(Some(name)) if used_params.insert(name.clone()) => name.clone(),
                _ => String::new(),
            },
        };
        if !hint.is_empty() && !decoded.is_empty() {
            let context = bare_id_context(&hint, &resource);
            atoms.push(atom(
                Loc::Path(i),
                &hint,
                context,
                &decoded,
                None,
                secret_path_segment(&decoded, secrets),
            ));
        }
        path.push(PathModel {
            raw: step.raw_segments[i].clone(),
            decoded: decoded.clone(),
            hint,
            slot: Slot::Literal(decoded),
        });
    }
    let mut query = Vec::new();
    for (name, value) in &step.query {
        let context = bare_id_context(name, &resource);
        query.push(QueryModel {
            name: name.clone(),
            value: Slot::Literal(value.clone()),
        });
        if !value.is_empty() {
            atoms.push(atom(
                Loc::Query(query.len() - 1),
                name,
                context,
                value,
                None,
                secret_name(name),
            ));
        }
    }
    let mut headers = Vec::new();
    for (name, value) in &step.headers {
        let idx = headers.len();
        if let Some((scheme, credential)) = auth_token(name, value) {
            headers.push(HeaderModel {
                name: name.clone(),
                prefix: format!("{scheme} "),
                value: Slot::Literal(credential.into()),
                from_cookie: None,
            });
            if !credential.is_empty() {
                atoms.push(atom(
                    Loc::Header(idx),
                    "token",
                    None,
                    credential,
                    None,
                    true,
                ));
            }
        } else {
            let context = bare_id_context(name, &resource);
            headers.push(HeaderModel {
                name: name.clone(),
                prefix: String::new(),
                value: Slot::Literal(value.clone()),
                from_cookie: None,
            });
            if !value.is_empty() {
                atoms.push(atom(
                    Loc::Header(idx),
                    name,
                    context,
                    value,
                    None,
                    secret_name(name),
                ));
            }
        }
    }
    let mut cookies = Vec::new();
    for (name, value) in &step.cookies {
        cookies.push(CookieModel {
            name: name.clone(),
            value: Slot::Literal(value.clone()),
        });
        if !value.is_empty() {
            atoms.push(atom(
                Loc::Cookie(cookies.len() - 1),
                name,
                None,
                value,
                None,
                true,
            ));
        }
    }
    let body = match &step.body {
        BodyKind::Json(value) => {
            let mut leaves = Vec::new();
            collect_leaves(value, "body", &mut leaves);
            // `/entries/delete` with `ids` is about entries.
            let segments = &step.decoded_segments;
            let collection = (1..=segments.len())
                .rev()
                .find_map(|i| collection_of(segments, i))
                .or_else(|| resource.clone());
            for mut leaf in leaves {
                // Directus calls the ids of a bulk request `keys`.
                let keys = matches!(&leaf.tokens[..], [key, _] if key == "keys");
                let hint = item_hint(&leaf).or(keys.then(|| "id".into()));
                let one_of_many = hint.is_some();
                leaf.hint = hint.unwrap_or(leaf.hint);
                let kind = Some(if leaf.kind == PKind::JsonString {
                    JsonKind::String
                } else {
                    JsonKind::Number
                });
                let context = if leaf.hint == "id" && one_of_many {
                    collection.clone()
                } else {
                    leaf_context(&leaf, &resource)
                };
                let secret_text =
                    leaf.kind == PKind::JsonString && mentions_secret_key(&leaf.value);
                let mut a = atom(
                    Loc::Json(leaf.tokens),
                    &leaf.hint,
                    context,
                    &leaf.value,
                    kind,
                    leaf.secret,
                );
                a.force_input = secret_text;
                atoms.push(a);
            }
            BodyModel::Json(value.clone())
        }
        BodyKind::Form(pairs) => {
            let (mut seen, mut fields) = (HashSet::new(), Vec::new());
            for (name, value) in pairs {
                if !seen.insert(name.clone()) {
                    warn.push(format!(
                        "repeated form field `{name}`; only the first value is kept"
                    ));
                    continue;
                }
                let context = bare_id_context(name, &resource);
                fields.push((name.clone(), Slot::Literal(value.clone())));
                if !value.is_empty() {
                    atoms.push(atom(
                        Loc::Form(fields.len() - 1),
                        name,
                        context,
                        value,
                        None,
                        secret_name(name),
                    ));
                }
            }
            BodyModel::Form(fields)
        }
        BodyKind::Text(text) => {
            if !text.is_empty() {
                let mut a = atom(Loc::Text, "body", None, text, None, false);
                if mentions_secret_key(text) {
                    a.force_input = true;
                    a.secret = true;
                }
                atoms.push(a);
            }
            BodyModel::Text(Slot::Literal(text.clone()))
        }
        BodyKind::Omitted(msg) => {
            warn.push(msg.clone());
            BodyModel::Omitted
        }
        BodyKind::None => BodyModel::None,
    };
    mark_logins(&mut atoms);
    // Any string value that embeds structured text mentioning a secret-like
    // key becomes an input as a whole, wherever it appears in the request.
    for a in &mut atoms {
        if a.kind != Some(JsonKind::Number) && mentions_secret_key(&a.value) {
            a.force_input = true;
            a.secret = true;
        }
    }
    (
        RequestModel {
            path,
            query,
            headers,
            cookies,
            body,
            content_type: step.content_type.clone(),
        },
        atoms,
    )
}

/// Marks the login names: fields of the same form or object as a password.
fn mark_logins(atoms: &mut [Atom]) {
    let group = |loc: &Loc| match loc {
        Loc::Form(_) => Some(Vec::new()),
        Loc::Json(at) => at.split_last().map(|(_, object)| object.to_vec()),
        _ => None,
    };
    let with_password: HashSet<_> = atoms
        .iter()
        .filter(|a| password_name(&a.hint))
        .filter_map(|a| group(&a.loc))
        .collect();
    for a in atoms {
        a.login = login_name(&a.hint) && group(&a.loc).is_some_and(|g| with_password.contains(&g));
    }
}

fn secret_path_segment(segment: &str, secrets: &HashSet<String>) -> bool {
    secrets.iter().any(|secret| {
        segment == secret || (secret.chars().count() >= 6 && segment.contains(secret))
    })
}

pub(crate) fn apply_slot(model: &mut RequestModel, loc: &Loc, expr: String) {
    match loc {
        Loc::Path(i) => {
            if let Some(p) = model.path.get_mut(*i) {
                p.slot = Slot::Expr(expr);
            }
        }
        Loc::Query(i) => {
            if let Some(q) = model.query.get_mut(*i) {
                q.value = Slot::Expr(expr);
            }
        }
        Loc::Header(i) => {
            if let Some(h) = model.headers.get_mut(*i) {
                h.value = Slot::Expr(expr);
            }
        }
        Loc::Cookie(i) => {
            if let Some(c) = model.cookies.get_mut(*i) {
                c.value = Slot::Expr(expr);
            }
        }
        Loc::Json(tokens) => {
            if let BodyModel::Json(v) = &mut model.body {
                set_json(v, tokens, Value::String(expr));
            }
        }
        Loc::Form(i) => {
            if let BodyModel::Form(f) = &mut model.body
                && let Some((_, s)) = f.get_mut(*i)
            {
                *s = Slot::Expr(expr);
            }
        }
        Loc::Text => {
            if let BodyModel::Text(s) = &mut model.body {
                *s = Slot::Expr(expr);
            }
        }
    }
}

fn kind_compatible(a: Option<JsonKind>, p: PKind) -> bool {
    match a {
        None => true,
        Some(JsonKind::String) => matches!(p, PKind::JsonString | PKind::JsonNumber | PKind::Text),
        Some(JsonKind::Number) => p == PKind::JsonNumber,
    }
}

fn input_type(a: &Atom) -> &'static str {
    match a.kind {
        Some(JsonKind::Number) => {
            if a.value.parse::<i64>().is_ok() || a.value.parse::<u64>().is_ok() {
                "integer"
            } else if a.value.parse::<f64>().is_ok() {
                "number"
            } else {
                "string"
            }
        }
        _ => "string",
    }
}

pub(crate) struct Builder {
    pub(crate) steps: Vec<crate::model::Step>,
    pub(crate) producer_order: usize,
    producers: Vec<Producer>,
    by_value: HashMap<String, Vec<usize>>,
    sent: HashMap<String, Vec<(String, Option<String>)>>,
    /// Words in request paths that no response had provided.
    path_words: HashSet<String>,
    /// Lower-case names of the resources in request paths.
    resources: HashSet<String>,
    pub(crate) secrets: HashSet<String>,
    jar: JarNames,
    /// Whether a later step relies on cookies set by earlier responses.
    pub(crate) cookie_jar: bool,
    input_by_value: HashMap<String, String>,
    /// Login names seen so far.
    logins: HashSet<String>,
    input_names: HashSet<String>,
    pub(crate) input_types: indexmap::IndexMap<String, String>,
    pub(crate) inputs: Vec<String>,
    pub(crate) dependencies: Vec<super::Dependency>,
    pub(crate) warnings: Vec<String>,
    pub(crate) step_ids: HashSet<String>,
    pub(crate) gen_docs: indexmap::IndexMap<String, GenDoc>,
    pub(crate) gen_by_origin: HashMap<String, (String, String)>,
}

impl Builder {
    pub(crate) fn new(secrets: HashSet<String>, steps: &[RawStep]) -> Self {
        let resources = (steps.iter().flat_map(|s| &s.decoded_segments))
            .filter(|s| !looks_like_identifier(s))
            .filter_map(|s| Some(context_key(s)?.to_ascii_lowercase()))
            .collect();
        Self {
            resources,
            steps: Vec::new(),
            producer_order: 0,
            producers: Vec::new(),
            by_value: HashMap::new(),
            sent: HashMap::new(),
            path_words: HashSet::new(),
            secrets,
            jar: JarNames::default(),
            cookie_jar: false,
            input_by_value: HashMap::new(),
            logins: HashSet::new(),
            input_names: HashSet::new(),
            input_types: indexmap::IndexMap::new(),
            inputs: Vec::new(),
            dependencies: Vec::new(),
            warnings: Vec::new(),
            step_ids: HashSet::new(),
            gen_docs: indexmap::IndexMap::new(),
            gen_by_origin: HashMap::new(),
        }
    }

    fn merge_input_type(&mut self, name: &str, typ: &str) {
        match self.input_types.get(name) {
            Some(existing) if existing == "string" && typ != "string" => {
                self.input_types.insert(name.to_string(), typ.to_string());
            }
            None => {
                self.input_types.insert(name.to_string(), typ.to_string());
            }
            _ => {}
        }
    }

    fn input(&mut self, hint: &str, value: &str, typ: &str) -> String {
        if let Some(name) = self.input_by_value.get(value).cloned() {
            self.merge_input_type(&name, typ);
            return name;
        }
        let base = sanitize(hint, "input");
        let mut name = base.clone();
        let mut k = 2;
        while self.input_names.contains(&name) {
            name = format!("{base}{k}");
            k += 1;
        }
        self.input_names.insert(name.clone());
        self.input_by_value.insert(value.to_string(), name.clone());
        self.inputs.push(name.clone());
        self.merge_input_type(&name, typ);
        name
    }

    fn output(&mut self, pi: usize) -> (String, String) {
        if let Some(n) = self.producers[pi].output_name.clone() {
            return (self.producers[pi].step_id.clone(), n);
        }
        let hint = sanitize_output(&self.producers[pi].hint);
        let (si, expr) = (
            self.producers[pi].step_index,
            self.producers[pi].expr.clone(),
        );
        let mut name = hint.clone();
        let mut k = 2;
        while self.steps[si].outputs.contains_key(&name) {
            name = format!("{hint}{k}");
            k += 1;
        }
        self.steps[si].outputs.insert(name.clone(), expr);
        self.producers[pi].output_name = Some(name.clone());
        (self.producers[pi].step_id.clone(), name)
    }

    /// `bookingid` as `bookingId` when the capture has a `/booking` path.
    fn split_id(&self, hint: String) -> String {
        let joined = words(&hint).concat();
        match joined.strip_suffix("id") {
            Some(stem) if !is_id_name(&hint) && self.resources.contains(stem) => {
                format!("{stem}Id")
            }
            _ => hint,
        }
    }

    /// Whether an earlier object goes by these two names together, as a
    /// repository does by its owner and name. People choose such names, so
    /// they stay as they are: a link could only say "the third of the list",
    /// which is another repository as soon as one is added.
    fn names_pair(&self, owner: &str, name: &str) -> bool {
        let with = |value: &str| {
            let found = self.by_value.get(value).into_iter().flatten();
            found.map(|&i| &self.producers[i])
        };
        with(name).any(|n| {
            words(&n.hint) == ["name"]
                && with(owner).any(|o| {
                    let object = &n.tokens[..n.tokens.len().saturating_sub(1)];
                    o.step_index == n.step_index
                        && o.tokens.len() == object.len() + 2
                        && o.tokens.starts_with(object)
                        && (is_user_name(&o.hint) || words(&o.hint) == ["name"])
                })
        })
    }

    /// Reads what single values cannot tell from the rest of the request: ids
    /// in one lower-case word, and bodies that name a resource of the path's
    /// kind by its repository and number.
    pub(crate) fn relate(&self, step: &RawStep, atoms: &mut Vec<Atom>) {
        for a in atoms.iter_mut() {
            a.hint = self.split_id(std::mem::take(&mut a.hint));
        }
        let segments = &step.decoded_segments;
        let item = (0..segments.len())
            .rev()
            .filter(|&i| looks_like_identifier(&segments[i]))
            .find_map(|i| collection_of(segments, i));
        let parents: Vec<(Vec<String>, String)> = atoms
            .iter()
            .filter(|a| matches!(a.hint.as_str(), "repo" | "repository" | "project"))
            .filter_map(|a| match &a.loc {
                Loc::Json(at) => Some((at[..at.len() - 1].to_vec(), a.value.clone())),
                _ => None,
            })
            .collect();
        for (object, name) in parents {
            let beside = |a: &Atom| match &a.loc {
                Loc::Json(t) => t.len() == object.len() + 1 && t.starts_with(&object),
                _ => false,
            };
            for a in atoms.iter_mut().filter(|a| beside(a)) {
                if matches!(a.hint.as_str(), "number" | "index" | "iid") && item.is_some() {
                    a.numbered = true;
                    a.context.clone_from(&item);
                }
            }
            // What must become an input still does.
            let input =
                |a: &Atom| a.secret || a.force_input || a.login || expression_like(&a.value);
            atoms.retain(|a| input(a) || !(beside(a) && self.names_pair(&a.value, &name)));
        }
    }

    /// Resolves a captured value to `(expression, producer)`. Producers are
    /// indexed by value; among producers holding the value, matching context
    /// and then agreeing names win, then capture order.
    pub(crate) fn resolve(
        &mut self,
        a: &Atom,
        path: &str,
        warn: &mut Vec<String>,
    ) -> Option<(String, Option<(String, String)>)> {
        if a.force_input {
            let n = self.input(&a.hint, &a.value, input_type(a));
            warn.push(format!(
                "captured text mentions a secret-like key; passed as input `{n}`"
            ));
            return Some((format!("$inputs.{n}"), None));
        }
        if expression_like(&a.value) {
            let n = self.input(&a.hint, &a.value, input_type(a));
            warn.push(format!(
                "a captured literal looks like a runtime expression; passed as input `{n}`"
            ));
            return Some((format!("$inputs.{n}"), None));
        }
        let low = low_info(&a.value);
        let candidates: Vec<usize> = self.by_value.get(&a.value).cloned().unwrap_or_default();
        let mut best = None;
        for pi in candidates {
            let p = &self.producers[pi];
            if !kind_compatible(a.kind, p.kind) {
                continue;
            }
            let own_key = if a.numbered {
                is_number_name(&p.hint) && p.owner == a.context
            } else {
                identifies(&a.hint, &a.context, &p.hint, &p.owner)
            };
            if a.numbered && !own_key {
                continue;
            }
            let agree = own_key || names_match(&a.hint, &a.context, &p.hint, &p.context);
            // Sent back to the resource it was read from, as optimistic
            // locking asks for.
            let version = words(&a.hint) == ["version"] && a.hint == p.hint && path == p.path;
            let identifiers =
                low_info_name_is_identifier(&a.hint) && low_info_name_is_identifier(&p.hint);
            let short_id =
                matches!(a.loc, Loc::Path(_)) && is_short_id(&a.value) && is_id_name(&p.hint);
            if low && !version && !own_key && !short_id && !(agree && identifiers) {
                continue;
            }
            // Long numbers are also amounts and counts.
            let number = a.value.bytes().all(|b| b.is_ascii_digit());
            if number && !agree && !low_info_name_is_identifier(&p.hint) {
                continue;
            }
            if !agree && is_timestamp(&a.value) {
                continue;
            }
            let ctx = own_key || context_matches(&a.hint, &a.context, &p.hint, &p.context);
            let numbered = matches!(a.loc, Loc::Path(_)) && is_number_name(&p.hint);
            let aside = is_aside(&p.tokens);
            let key = (!ctx, !agree, aside, p.step_index, !numbered, p.order);
            if best.is_none_or(|(_, best_key)| key < best_key) {
                best = Some((pi, key));
            }
        }
        if let Some((pi, _)) = best {
            let (sid, out) = self.output(pi);
            return Some((format!("$steps.{sid}.outputs.{out}"), Some((sid, out))));
        }
        let secret = a.secret
            || (self.secrets.contains(&a.value) && a.value.chars().count() >= 6)
            || self
                .secrets
                .iter()
                .any(|s| s.chars().count() >= 6 && a.value.contains(s.as_str()));
        if secret {
            let n = self.input(&a.hint, &a.value, input_type(a));
            return Some((format!("$inputs.{n}"), None));
        }
        // Another user's run must not name the recorded one later on.
        let again = self.logins.contains(&a.value) && (!low || login_name(&a.hint));
        if a.login || again {
            self.logins.insert(a.value.clone());
            let n = self.input(&a.hint, &a.value, input_type(a));
            return Some((format!("$inputs.{n}"), None));
        }
        None
    }

    pub(crate) fn record_sent(&mut self, a: &Atom) {
        self.sent
            .entry(a.value.clone())
            .or_default()
            .push((a.hint.clone(), a.context.clone()));
    }

    /// For each path segment that is a plain word: the parameter name to use
    /// when an earlier response gave the word as a slug, key or user name.
    pub(crate) fn word_keys(&mut self, step: &RawStep) -> Vec<Option<String>> {
        let segments = &step.decoded_segments;
        let mut out = vec![None; segments.len()];
        for (i, word) in segments.iter().enumerate().skip(1) {
            let named = segments
                .get(i + 1)
                .is_some_and(|n| self.names_pair(word, n));
            if looks_like_identifier(word) || self.path_words.contains(word) || named {
                continue;
            }
            let collection = context_key(&segments[i - 1]);
            let plural = collection != Some(camel(&words(&segments[i - 1])));
            let key = self
                .by_value
                .get(word)
                .into_iter()
                .flatten()
                .find_map(|&pi| {
                    let p = &self.producers[pi];
                    // A user appears under many names; other keys count only
                    // in the collection they belong to.
                    let fits = (plural && is_user_name(&p.hint))
                        || (is_short_id(word) && is_id_name(&p.hint))
                        || (p.owner == collection && low_info_name_is_identifier(&p.hint));
                    fits.then(|| words(&p.hint).pop()).flatten()
                });
            match (key, &collection) {
                (Some(key), Some(c)) => {
                    let mut name = words(c);
                    name.push(key);
                    out[i] = Some(camel(&name));
                }
                _ => {
                    self.path_words.insert(word.clone());
                }
            }
        }
        out
    }

    fn already_sent(
        &self,
        value: &str,
        hint: &str,
        context: &Option<String>,
        owner: &Option<String>,
    ) -> bool {
        let Some(previous) = self.sent.get(value) else {
            return false;
        };
        if !low_info(value) {
            return true;
        }
        previous
            .iter()
            .any(|(h, c)| names_match(h, c, hint, context) || identifies(h, c, hint, owner))
    }

    pub(crate) fn add_producers(
        &mut self,
        si: usize,
        step_id: &str,
        step: &RawStep,
        resource: Option<String>,
    ) {
        let path = step.raw_segments.join("/");
        let mut leaves = Vec::new();
        match &step.resp_body {
            RespBody::Json(v) => collect_leaves(v, "body", &mut leaves),
            RespBody::Text(t) if !t.is_empty() => leaves.push(Leaf {
                tokens: Vec::new(),
                hint: "body".into(),
                value: t.clone(),
                kind: PKind::Text,
                secret: false,
                resource_type: None,
            }),
            _ => {}
        }
        for mut l in leaves {
            l.hint = item_hint(&l).unwrap_or(l.hint);
            l.hint = self.split_id(l.hint);
            let (context, owner) = (leaf_context(&l, &resource), leaf_owner(&l, &resource));
            if self.already_sent(&l.value, &l.hint, &context, &owner) {
                continue;
            }
            let expr = if l.tokens.is_empty() {
                "$response.body".into()
            } else {
                let ptr = json_pointer(&l.tokens);
                if ptr.contains(['{', '}']) {
                    continue;
                }
                format!("$response.body#{ptr}")
            };
            self.push_producer(Producer {
                step_index: si,
                step_id: step_id.into(),
                expr: OutputValue::Expression(expr),
                hint: l.hint,
                context,
                owner,
                path: path.clone(),
                tokens: l.tokens,
                value: l.value,
                kind: l.kind,
                order: self.producer_order,
                output_name: None,
            });
        }
        for (name, value) in &step.resp_headers {
            if in_words(IGNORED_RESP_HEADERS, &name.to_ascii_lowercase()) || value.is_empty() {
                continue;
            }
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
            {
                continue;
            }
            let context = bare_id_context(name, &resource);
            if self.already_sent(value, name, &context, &None) {
                continue;
            }
            self.push_producer(Producer {
                step_index: si,
                step_id: step_id.into(),
                expr: OutputValue::Expression(format!("$response.header.{name}")),
                hint: name.clone(),
                context,
                owner: None,
                path: path.clone(),
                tokens: Vec::new(),
                value: value.clone(),
                kind: PKind::Text,
                order: self.producer_order,
                output_name: None,
            });
        }
        for f in &step.page_fields {
            if self.already_sent(&f.value, &f.name, &None, &None) {
                continue;
            }
            self.push_producer(Producer {
                step_index: si,
                step_id: step_id.into(),
                expr: OutputValue::Selector(Box::new(Selector {
                    context: "$response.body".into(),
                    selector: f.xpath.clone(),
                    selector_type: TypeSpec::Name("xpath".into()),
                    extensions: Default::default(),
                })),
                hint: f.name.clone(),
                context: None,
                owner: None,
                path: path.clone(),
                tokens: Vec::new(),
                value: f.value.clone(),
                kind: PKind::Text,
                order: self.producer_order,
                output_name: None,
            });
        }
        self.jar.apply(si, &step.set_cookies);
    }

    /// Reads a header from the cookie jar when it repeats a cookie of the same
    /// request and nothing else provides the value. Without cookies in the
    /// capture only the usual header names can tell.
    pub(crate) fn header_from_cookie(
        &mut self,
        model: &mut RequestModel,
        a: &Atom,
        step: &RawStep,
        no_cookies: bool,
    ) -> bool {
        let Loc::Header(i) = a.loc else { return false };
        let header = &mut model.headers[i];
        if !header.prefix.is_empty() || self.by_value.contains_key(&a.value) {
            return false;
        }
        let cookie = if no_cookies {
            usual_cookie(&header.name).map(str::to_string)
        } else {
            step.cookies
                .iter()
                .filter(|(_, v)| links_without_name(&a.value) && decode_cookie(v) == a.value)
                .find(|(name, _)| self.jar.provider(name, &step.host).is_some())
                .map(|(name, _)| name.clone())
        };
        self.cookie_jar |= cookie.is_some();
        header.from_cookie = cookie;
        header.from_cookie.is_some()
    }

    /// Leaves out the cookies the cookie jar will send by itself.
    pub(crate) fn without_jar_cookies(&mut self, step: &RawStep) -> RawStep {
        let mut step = step.clone();
        let before = step.cookies.len();
        step.cookies
            .retain(|(name, _)| self.jar.provider(name, &step.host).is_none());
        self.cookie_jar |= step.cookies.len() < before;
        step
    }

    fn push_producer(&mut self, producer: Producer) {
        let index = self.producers.len();
        self.producer_order += 1;
        self.by_value
            .entry(producer.value.clone())
            .or_default()
            .push(index);
        self.producers.push(producer);
    }
}
