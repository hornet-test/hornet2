//! Measures how well `import har` finds which request values came from
//! earlier responses, over the labelled flows in `/conformance/accuracy`.
//!
//! `cargo test -p hornet-core --test accuracy -- --nocapture` prints the
//! misses and wrong links.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use hornet_core::import::{ImportOptions, ImportResult, import_har, parse_har};
use hornet_core::model::{OrReusable, OutputValue, ParameterLocation};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

/// The accuracy the importer must keep, over all flows. Raise these when it
/// improves; do not lower them to make a change pass.
const MIN_PRECISION: f64 = 0.97;
const MIN_RECALL: f64 = 0.68;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Exchange {
    send: String,
    #[serde(default)]
    headers: IndexMap<String, String>,
    json: Option<Value>,
    form: Option<IndexMap<String, String>>,
    status: Option<u16>,
    receive: Option<Value>,
    #[serde(default)]
    receive_headers: IndexMap<String, String>,
}

/// Request place (`3 path 2`, `3 body /productId`) -> sources that are right.
type Links = BTreeMap<String, BTreeSet<String>>;

/// Replaces `${source|source}` by the value the first source has, and notes
/// all of them as right answers for `place`.
fn fill(text: &str, place: String, done: &[Exchange], links: &mut Links) -> Value {
    let Some((before, rest)) = text.split_once("${") else {
        return text.into();
    };
    let (label, after) = rest.split_once('}').expect("`}` closes a label");
    let sources: Vec<&str> = label.split('|').collect();
    let values: Vec<Value> = sources
        .iter()
        .map(|s| match s.split_once(" header ") {
            Some((i, name)) => {
                json!(done[i.parse::<usize>().unwrap()].receive_headers[name])
            }
            None => {
                let (i, pointer) = s.split_once('#').expect("source is `N#/pointer`");
                let body = done[i.parse::<usize>().unwrap()].receive.as_ref().unwrap();
                body.pointer(pointer)
                    .unwrap_or_else(|| panic!("no {s}"))
                    .clone()
            }
        })
        .collect();
    let plain = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let same = values.iter().all(|v| plain(v) == plain(&values[0]));
    assert!(same, "sources of {label} differ");
    links.insert(place, sources.iter().map(|s| s.to_string()).collect());
    if before.is_empty() && after.is_empty() {
        return values[0].clone();
    }
    format!("{before}{}{after}", plain(&values[0])).into()
}

fn fill_json(v: &mut Value, at: &str, done: &[Exchange], links: &mut Links) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                fill_json(v, &format!("{at}/{k}"), done, links);
            }
        }
        Value::Array(a) => {
            for (i, v) in a.iter_mut().enumerate() {
                fill_json(v, &format!("{at}/{i}"), done, links);
            }
        }
        Value::String(s) => *v = fill(s, at.into(), done, links),
        _ => {}
    }
}

/// Builds the HAR of a flow and the links its labels ask for.
fn capture(flow: Vec<Exchange>) -> (String, Links) {
    let (mut done, mut links, mut entries) = (Vec::new(), Links::new(), Vec::new());
    for (n, mut ex) in flow.into_iter().enumerate() {
        let (method, target) = ex.send.split_once(' ').expect("`METHOD /path`");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let text = |v: Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
        // Labels contain `/`, so split only outside them.
        let (mut parts, mut depth) = (vec![String::new()], 0);
        for c in path.chars().skip(1) {
            depth += (c == '{') as i32 - (c == '}') as i32;
            if c == '/' && depth == 0 {
                parts.push(String::new());
            } else {
                parts.last_mut().unwrap().push(c);
            }
        }
        let mut url = "https://api.test".to_string();
        for (i, part) in parts.iter().enumerate() {
            url += "/";
            url += &text(fill(part, format!("{n} path {i}"), &done, &mut links));
        }
        for (i, pair) in query.split('&').filter(|p| !p.is_empty()).enumerate() {
            let (k, v) = pair.split_once('=').unwrap();
            let v = text(fill(v, format!("{n} query {k}"), &done, &mut links));
            url += &format!("{}{k}={v}", if i == 0 { '?' } else { '&' });
        }
        let mut headers = Vec::new();
        for (k, v) in &ex.headers {
            let v = text(fill(v, format!("{n} header {k}"), &done, &mut links));
            headers.push(json!({"name": k, "value": v}));
        }
        let mut post = Value::Null;
        if let Some(body) = &mut ex.json {
            fill_json(body, &format!("{n} body "), &done, &mut links);
            post = json!({"mimeType": "application/json", "text": body.to_string()});
        } else if let Some(form) = &ex.form {
            let mut params = Vec::new();
            for (k, v) in form {
                let v = text(fill(v, format!("{n} body /{k}"), &done, &mut links));
                params.push(json!({"name": k, "value": v}));
            }
            post = json!({"mimeType": "application/x-www-form-urlencoded", "params": params});
        }
        let received: Vec<Value> = (ex.receive_headers.iter())
            .map(|(k, v)| json!({"name": k, "value": v}))
            .collect();
        let content = ex.receive.as_ref().map_or(
            json!({}),
            |b| json!({"mimeType": "application/json", "text": b.to_string()}),
        );
        entries.push(json!({
            "startedDateTime": format!("2027-01-04T00:00:{n:02}Z"),
            "request": {"method": method, "url": url, "headers": headers, "postData": post},
            "response": {"status": ex.status.unwrap_or(200), "headers": received, "content": content},
        }));
        done.push(ex);
    }
    (json!({"log": {"entries": entries}}).to_string(), links)
}

/// The source `$steps.<id>.outputs.<name>` stands for, as labels write it.
fn source(r: &ImportResult, text: &str) -> Option<String> {
    let steps = &r.arazzo.workflows[0].steps;
    let reference = text.split_once("$steps.")?.1.trim_end_matches('}');
    let (id, output) = reference.split_once(".outputs.")?;
    let i = steps.iter().position(|s| s.step_id == id)?;
    let OutputValue::Expression(e) = &steps[i].outputs[output] else {
        panic!("no flow has pages");
    };
    Some(match e.strip_prefix("$response.header.") {
        Some(name) => format!("{i} header {name}"),
        None => format!("{i}{}", e.strip_prefix("$response.body").unwrap()),
    })
}

/// The links the importer made, keyed like the labels.
fn inferred(r: &ImportResult) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (n, step) in r.arazzo.workflows[0].steps.iter().enumerate() {
        let id = step.operation_id.as_deref().unwrap();
        let id = id.rsplit('.').next().unwrap();
        let paths = r.openapi[0].document["paths"].as_object().unwrap();
        let template = paths
            .iter()
            .find(|(_, item)| {
                let mut operations = item.as_object().unwrap().values();
                operations.any(|op| op["operationId"] == id)
            })
            .map(|(p, _)| p)
            .unwrap();
        for p in &step.parameters {
            let OrReusable::Inline(p) = p else { continue };
            let Some(from) = source(r, p.value.as_str().unwrap()) else {
                continue;
            };
            let place = match p.location.unwrap() {
                ParameterLocation::Path => {
                    let segment = format!("{{{}}}", p.name);
                    let i = template[1..].split('/').position(|s| s == segment);
                    format!("{n} path {}", i.unwrap())
                }
                ParameterLocation::Query => format!("{n} query {}", p.name),
                ParameterLocation::Header => format!("{n} header {}", p.name),
                other => panic!("no flow has {other:?} parameters"),
            };
            out.insert(place, from);
        }
        let payload = step.request_body.as_ref().and_then(|b| b.payload.clone());
        let mut stack = vec![(format!("{n} body "), payload.unwrap_or_default())];
        while let Some((at, v)) = stack.pop() {
            match v {
                Value::Object(m) => {
                    stack.extend(m.into_iter().map(|(k, v)| (format!("{at}/{k}"), v)));
                }
                Value::Array(a) => {
                    let items = a.into_iter().enumerate();
                    stack.extend(items.map(|(i, v)| (format!("{at}/{i}"), v)));
                }
                Value::String(s) => out.extend(source(r, &s).map(|from| (at, from))),
                _ => {}
            }
        }
    }
    out
}

#[test]
fn links_are_accurate() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/accuracy");
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    let (mut right, mut made, mut wanted) = (0, 0, 0);
    for file in &files {
        let name = file.file_stem().unwrap().to_string_lossy();
        let flow: Vec<Exchange> = serde_yaml_ng::from_str(&fs::read_to_string(file).unwrap())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let count = flow.len();
        let (har, want) = capture(flow);
        let r = import_har(&parse_har(&har).unwrap(), &ImportOptions::default()).unwrap();
        assert_eq!(r.steps, count, "{name}: every exchange becomes a step");
        let got = inferred(&r);
        let ok =
            |(place, from): (&String, &String)| want.get(place).is_some_and(|w| w.contains(from));
        let hits = got.iter().filter(|(p, f)| ok((p, f))).count();
        println!(
            "{name}: {hits} right, {} made, {} wanted",
            got.len(),
            want.len()
        );
        for (place, from) in &got {
            if !ok((place, from)) {
                println!("  wrong: {place} <- {from}");
            }
        }
        for (place, from) in &want {
            if !got.contains_key(place) {
                println!("  missed: {place} <- {from:?}");
            }
        }
        right += hits;
        made += got.len();
        wanted += want.len();
    }
    let precision = right as f64 / made as f64;
    let recall = right as f64 / wanted as f64;
    println!("precision {precision:.3} ({right}/{made}), recall {recall:.3} ({right}/{wanted})");
    assert!(
        precision >= MIN_PRECISION,
        "precision fell to {precision:.3}"
    );
    assert!(recall >= MIN_RECALL, "recall fell to {recall:.3}");
}
