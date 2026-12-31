//! Finding how often to run each workflow so that a load run sends requests
//! in the proportions of captured traffic.

use std::collections::HashSet;

use indexmap::IndexMap;
use reqwest::Url;

use crate::encoding::percent_decode;
use crate::import::{ApiMatcher, Har, split_path};
use crate::model::ArazzoDocument;
use crate::openapi::Sources;

/// How a captured mix of operations maps to workflows.
#[derive(Debug, Clone)]
pub struct CapturedMix {
    /// Workflow ids and how often each ran in the captured traffic, by the
    /// best estimate. Workflows that hardly contribute are left out.
    pub weights: Vec<(String, f64)>,
    /// Operations in the traffic or in the chosen workflows.
    pub operations: Vec<OperationShare>,
    /// Captured requests that belong to no operation of the OpenAPI sources.
    pub unmatched: usize,
}

/// Percentages of the requests to known operations.
#[derive(Debug, Clone)]
pub struct OperationShare {
    /// For example `GET /pets/{petId}`.
    pub operation: String,
    pub captured: f64,
    pub planned: f64,
}

/// Source description name, upper-case method and path template.
type Operation = (String, String, String);

/// Deepest nesting of workflows to count steps in, as when running them.
const MAX_DEPTH: usize = 16;
/// Workflows below this share of all runs are left out.
const MIN_SHARE: f64 = 0.001;

/// Estimates the weights of `workflow_ids` from the requests in `har`. Steps
/// are counted as if each ran once; `goto` and `retry` actions are ignored.
pub fn captured_mix(
    doc: &ArazzoDocument,
    sources: &Sources,
    workflow_ids: &[&str],
    har: &Har,
) -> Result<CapturedMix, String> {
    let (captured, unmatched) = count_requests(sources, har);
    if captured.is_empty() {
        return Err("no captured request belongs to an operation of the OpenAPI sources".into());
    }
    let steps: Vec<IndexMap<Operation, f64>> = workflow_ids
        .iter()
        .map(|id| {
            let mut counts = IndexMap::new();
            count_steps(doc, sources, id, 0, &mut counts);
            counts
        })
        .collect();
    let operations: Vec<&Operation> = captured
        .keys()
        .chain(steps.iter().flat_map(IndexMap::keys))
        .collect::<indexmap::IndexSet<_>>()
        .into_iter()
        .collect();
    let of = |counts: &IndexMap<Operation, f64>| -> Vec<f64> {
        let count = |o: &&Operation| counts.get(*o).copied().unwrap_or(0.0);
        operations.iter().map(count).collect()
    };
    let target = of(&captured);
    let columns: Vec<Vec<f64>> = steps.iter().map(of).collect();
    let mut weights = fit(&columns, &target);
    let total: f64 = weights.iter().sum();
    if total <= 0.0 {
        return Err("no captured request matches a step of the workflows".into());
    }
    for w in &mut weights {
        if *w < total * MIN_SHARE {
            *w = 0.0;
        }
    }
    let planned = product(&columns, &weights);
    let percent = |part: f64, all: &[f64]| part * 100.0 / all.iter().sum::<f64>();
    Ok(CapturedMix {
        operations: operations
            .iter()
            .enumerate()
            .map(|(i, (_, method, path))| OperationShare {
                operation: format!("{method} {path}"),
                captured: percent(target[i], &target),
                planned: percent(planned[i], &planned),
            })
            .filter(|o| o.captured > 0.0 || o.planned > 0.0)
            .collect(),
        weights: workflow_ids
            .iter()
            .zip(weights)
            .filter(|(_, w)| *w > 0.0)
            .map(|(id, w)| (id.to_string(), w))
            .collect(),
        unmatched,
    })
}

fn count_requests(sources: &Sources, har: &Har) -> (IndexMap<Operation, f64>, usize) {
    let requests: Vec<(&str, Url)> = har
        .entries
        .iter()
        .filter_map(|e| e.request.as_ref())
        .filter_map(|r| Some((r.method.as_str(), Url::parse(r.url.trim()).ok()?)))
        .collect();
    let origin = |url: &Url| url.origin().ascii_serialization();
    let origins: HashSet<String> = requests.iter().map(|(_, url)| origin(url)).collect();
    let matchers: Vec<ApiMatcher> = sources
        .iter()
        .map(|(name, doc)| {
            let mut m = ApiMatcher::new(name, doc);
            m.restrict_to_captured(&origins);
            m
        })
        .collect();
    let (mut counts, mut unmatched) = (IndexMap::new(), 0);
    for (method, url) in &requests {
        let path: Vec<String> = split_path(url.path())
            .iter()
            .map(|s| percent_decode(s, false))
            .collect();
        let found = matchers
            .iter()
            .filter_map(|m| m.find(method, &path, &origin(url)))
            .min_by_key(|m| m.server_origin_mismatch.is_some());
        match found {
            Some(m) => {
                let operation = (m.source, method.to_ascii_uppercase(), m.path_template);
                *counts.entry(operation).or_insert(0.0) += 1.0;
            }
            None => unmatched += 1,
        }
    }
    (counts, unmatched)
}

fn count_steps(
    doc: &ArazzoDocument,
    sources: &Sources,
    workflow_id: &str,
    depth: usize,
    counts: &mut IndexMap<Operation, f64>,
) {
    let Some(workflow) = doc.workflow(workflow_id).filter(|_| depth <= MAX_DEPTH) else {
        return;
    };
    for step in &workflow.steps {
        if let Some(id) = &step.workflow_id {
            count_steps(doc, sources, id, depth + 1, counts);
        } else if let [target] = step.targets().as_slice()
            && let Ok(op) = sources.resolve(*target)
        {
            *counts.entry((op.source, op.method, op.path)).or_insert(0.0) += 1.0;
        }
    }
}

/// Non-negative weights for which the weighted sum of `columns` is closest to
/// `target` (least squares, by multiplicative updates). Starting from equal
/// weights splits traffic evenly between workflows that look the same.
fn fit(columns: &[Vec<f64>], target: &[f64]) -> Vec<f64> {
    let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();
    let wanted: Vec<f64> = columns.iter().map(|c| dot(c, target)).collect();
    let mut weights = vec![1.0; columns.len()];
    for _ in 0..5000 {
        let now = product(columns, &weights);
        for ((w, column), wanted) in weights.iter_mut().zip(columns).zip(&wanted) {
            let have = dot(column, &now);
            *w = if have > 0.0 { *w * wanted / have } else { 0.0 };
        }
    }
    weights
}

fn product(columns: &[Vec<f64>], weights: &[f64]) -> Vec<f64> {
    let mut out = vec![0.0; columns.first().map_or(0, Vec::len)];
    for (column, w) in columns.iter().zip(weights) {
        for (o, c) in out.iter_mut().zip(column) {
            *o += c * w;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DOC: &str = "
arazzo: 1.0.1
info: {title: t, version: '1'}
sourceDescriptions: [{name: api, url: a.yaml}]
workflows:
  - workflowId: login
    steps: [{stepId: login, operationId: login}]
  - workflowId: browse
    steps: [{stepId: list, operationId: list}, {stepId: get, operationId: get}]
  - workflowId: buy
    steps:
      - {stepId: login, workflowId: login}
      - {stepId: get, operationId: get}
      - {stepId: order, operationId: order}
";

    fn mix(ids: &[&str], requests: &[(&str, &str, usize)]) -> Result<CapturedMix, String> {
        let mut sources = Sources::new();
        sources.insert(
            "api",
            json!({"servers": [{"url": "https://staging.test/v1"}], "paths": {
                "/login": {"post": {"operationId": "login"}},
                "/items": {"get": {"operationId": "list"}},
                "/items/{id}": {"get": {"operationId": "get"}},
                "/orders": {"post": {"operationId": "order"}},
                "/health": {"get": {"operationId": "health"}},
            }}),
        );
        let entries: Vec<_> = requests
            .iter()
            .flat_map(|(method, url, n)| {
                let entry = json!({"request": {"method": method, "url": url}});
                std::iter::repeat_n(entry, *n)
            })
            .collect();
        let har = json!({"log": {"entries": entries}}).to_string();
        let doc = crate::parse_str(DOC).unwrap();
        captured_mix(
            &doc,
            &sources,
            ids,
            &crate::import::parse_har(&har).unwrap(),
        )
    }

    #[test]
    fn finds_how_often_each_workflow_ran() {
        // 90 x browse and 10 x buy, captured in production.
        let m = mix(
            &["browse", "buy"],
            &[
                ("GET", "https://prod.test/v1/items?page=2", 90),
                ("GET", "https://prod.test/v1/items/7", 100),
                ("POST", "https://prod.test/v1/login", 10),
                ("post", "https://prod.test/v1/orders", 10),
                ("GET", "https://cdn.test/app.js", 3),
            ],
        )
        .unwrap();
        let [(a, browse), (b, buy)] = m.weights.as_slice() else {
            panic!("{m:?}")
        };
        assert_eq!((a.as_str(), b.as_str()), ("browse", "buy"));
        assert!(
            (browse - 90.0).abs() < 0.01 && (buy - 10.0).abs() < 0.01,
            "{m:?}"
        );
        assert_eq!(m.unmatched, 3);
        for o in &m.operations {
            assert!((o.captured - o.planned).abs() < 0.01, "{o:?}");
        }
    }

    #[test]
    fn leaves_out_workflows_the_traffic_does_not_show() {
        let traffic = [
            ("GET", "https://staging.test/v1/items", 5),
            ("GET", "https://staging.test/v1/items/7", 5),
            ("GET", "https://staging.test/v1/health", 10),
            // Another origin than the one the description names.
            ("POST", "https://other.test/v1/orders", 9),
        ];
        let m = mix(&["browse", "buy"], &traffic).unwrap();
        let ids: Vec<&str> = m.weights.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!((ids, m.unmatched), (vec!["browse"], 9));
        assert_eq!(m.operations.len(), 3, "nothing about buy: {m:?}");
        let health = m.operations.iter().find(|o| o.operation == "GET /health");
        let health = health.unwrap();
        assert_eq!((health.captured, health.planned), (50.0, 0.0));
    }

    #[test]
    fn explains_traffic_it_cannot_use() {
        let other = [("GET", "https://staging.test/nothing", 1)];
        assert!(mix(&["buy"], &other).unwrap_err().contains("OpenAPI"));
        let health = [("GET", "https://staging.test/v1/health", 1)];
        assert!(mix(&["buy"], &health).unwrap_err().contains("step"));
    }
}
