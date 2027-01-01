//! Orchestrating the import: capture -> models -> Arazzo and OpenAPI.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::encoding::encode_form_component;
use crate::model::*;

use super::capture::{BodyKind, RawStep, RespBody, build_raw_steps, lacks_cookies, query_names};
use super::infer::{
    BodyModel, Builder, JsonKind, Loc, RequestModel, Slot, apply_slot, build_model,
    template_resource,
};
use super::naming::{kebab, origin_slug, sanitize};
use super::openapi::{ApiMatcher, CaptureInfo, GenDoc, Matched, schema_of, template_base};
use super::secrets::{collect_secret_values, collect_structural_names};
use super::{Dependency, GeneratedOpenApi, ImportOptions, ImportResult};

fn ext() -> Extensions {
    Extensions::new()
}

fn param(name: impl Into<String>, loc: ParameterLocation, value: Value) -> OrReusable<Parameter> {
    OrReusable::Inline(Parameter {
        name: name.into(),
        location: Some(loc),
        value,
        extensions: ext(),
    })
}

fn req_body(ct: impl Into<String>, payload: Value) -> RequestBody {
    RequestBody {
        content_type: Some(ct.into()),
        payload: Some(payload),
        replacements: Vec::new(),
        extensions: ext(),
    }
}

fn source_desc(name: String, url: String) -> SourceDescription {
    SourceDescription {
        name,
        url,
        source_type: Some(SourceType::Openapi),
        extensions: ext(),
    }
}

fn slot_value(s: &Slot) -> Value {
    Value::String(s.text())
}

fn body_schema(body: &BodyKind, ct: Option<&str>) -> Option<(String, Value)> {
    match body {
        BodyKind::Json(v) => Some((ct.unwrap_or("application/json").into(), schema_of(v))),
        BodyKind::Form(pairs) => {
            let props: Map<_, _> = pairs
                .iter()
                .map(|(n, _)| (n.clone(), json!({"type": "string"})))
                .collect();
            Some((
                ct.unwrap_or("application/x-www-form-urlencoded").into(),
                json!({"type": "object", "properties": props}),
            ))
        }
        BodyKind::Text(_) => Some((ct.unwrap_or("text/plain").into(), json!({"type": "string"}))),
        _ => None,
    }
}

fn response_schema(step: &RawStep) -> Option<(String, Value)> {
    match &step.resp_body {
        RespBody::Json(v) => Some((
            step.resp_content_type
                .clone()
                .unwrap_or_else(|| "application/json".into()),
            schema_of(v),
        )),
        RespBody::Text(_) => Some((
            step.resp_content_type
                .clone()
                .unwrap_or_else(|| "text/plain".into()),
            json!({"type": "string"}),
        )),
        RespBody::Binary => Some((
            step.resp_content_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".into()),
            json!({"type": "string", "format": "binary"}),
        )),
        RespBody::None => None,
    }
}

fn build_parameters(
    model: &RequestModel,
    path_params: Vec<(String, Slot)>,
) -> Vec<OrReusable<Parameter>> {
    let mut out: Vec<_> = path_params
        .into_iter()
        .map(|(n, s)| param(n, ParameterLocation::Path, slot_value(&s)))
        .collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for q in &model.query {
        *counts.entry(&q.name).or_default() += 1;
    }
    if counts.values().any(|&c| c > 1) {
        let parts: Vec<String> = model
            .query
            .iter()
            .map(|q| {
                let v = match &q.value {
                    Slot::Literal(v) => encode_form_component(v),
                    Slot::Expr(e) => format!("{{{e}}}"),
                };
                format!("{}={v}", encode_form_component(&q.name))
            })
            .collect();
        out.push(param(
            "queryString",
            ParameterLocation::Querystring,
            Value::String(parts.join("&")),
        ));
    } else {
        out.extend(model.query.iter().map(|q| {
            param(
                q.name.clone(),
                ParameterLocation::Query,
                slot_value(&q.value),
            )
        }));
    }
    out.extend(model.headers.iter().map(|h| {
        if let Some(cookie) = &h.from_cookie {
            return OrReusable::Inline(Parameter {
                name: h.name.clone(),
                location: Some(ParameterLocation::Header),
                value: json!(""),
                extensions: IndexMap::from([("x-from-cookie".into(), json!(cookie))]),
            });
        }
        let v = if h.prefix.is_empty() {
            h.value.text()
        } else {
            match &h.value {
                Slot::Literal(t) => format!("{}{t}", h.prefix),
                Slot::Expr(e) => format!("{}{{{e}}}", h.prefix),
            }
        };
        param(h.name.clone(), ParameterLocation::Header, Value::String(v))
    }));
    out.extend(model.cookies.iter().map(|c| {
        param(
            c.name.clone(),
            ParameterLocation::Cookie,
            slot_value(&c.value),
        )
    }));
    out
}

fn build_request_body(model: &RequestModel) -> Option<RequestBody> {
    match &model.body {
        BodyModel::Json(v) => Some(req_body(
            model
                .content_type
                .clone()
                .unwrap_or_else(|| "application/json".into()),
            v.clone(),
        )),
        BodyModel::Form(fields) => Some(req_body(
            model
                .content_type
                .as_deref()
                .unwrap_or("application/x-www-form-urlencoded"),
            Value::Object(
                fields
                    .iter()
                    .map(|(n, s)| (n.clone(), slot_value(s)))
                    .collect(),
            ),
        )),
        BodyModel::Text(s) => Some(req_body(
            model
                .content_type
                .clone()
                .unwrap_or_else(|| "text/plain".into()),
            slot_value(s),
        )),
        BodyModel::None | BodyModel::Omitted => None,
    }
}

/// Words the generated documents contain whatever was captured, for the
/// final secret scan in [`import_har`].
const DOCUMENT_WORDS: &str = "application array arazzo boolean components condition content contentType cookie description header imported Imported from HAR info inputs integer number object openapi operationId operationPath outputs parameters payload properties querystring queryString request requestBody required response responses schema servers sourceDescriptions statusCode stepId string successCriteria version workflowId workflows";

/// Imports a parsed HAR capture into an Arazzo workflow plus OpenAPI
/// documents for the traffic the supplied description does not cover.
pub fn import_har(har: &super::Har, opts: &ImportOptions) -> Result<ImportResult, &'static str> {
    let mut skipped = IndexMap::new();
    let raw_steps = build_raw_steps(har, opts, &mut skipped);
    let secrets = collect_secret_values(&raw_steps);
    let structural_names = collect_structural_names(&raw_steps);
    let stem = if opts.output_stem.trim().is_empty() {
        "workflow".to_string()
    } else {
        opts.output_stem.trim().to_string()
    };
    let (mut used_names, mut sources) = (HashSet::new(), Vec::new());
    let matcher = opts.openapi.as_ref().map(|o| {
        let name = sanitize(&o.name, "api");
        used_names.insert(name.clone());
        sources.push(source_desc(name.clone(), o.url.clone()));
        let mut matcher = ApiMatcher::new(&name, &o.doc);
        let captured: HashSet<String> = raw_steps.iter().map(|s| s.origin.clone()).collect();
        matcher.restrict_to_captured(&captured);
        matcher
    });
    let matches: Vec<Option<Matched>> = raw_steps
        .iter()
        .map(|s| {
            matcher
                .as_ref()
                .and_then(|m| m.find(&s.method, &s.decoded_segments, &s.origin))
        })
        .collect();
    let mut origins: Vec<String> = Vec::new();
    for (s, m) in raw_steps.iter().zip(&matches) {
        if m.is_none() && !origins.contains(&s.origin) {
            origins.push(s.origin.clone());
        }
    }
    let multiple = origins.len() > 1;
    let (mut used_files, mut gen_docs, mut gen_by_origin) =
        (HashSet::new(), IndexMap::new(), HashMap::new());
    for origin in &origins {
        let slug = origin_slug(origin);
        let base = if multiple {
            format!("{}_{slug}", sanitize(&stem, "imported"))
        } else {
            sanitize(&stem, "imported")
        };
        let mut name = base.clone();
        let mut n = 2;
        while used_names.contains(&name) {
            name = format!("{base}{n}");
            n += 1;
        }
        used_names.insert(name.clone());
        let fbase = if multiple {
            format!("{stem}.{slug}")
        } else {
            stem.clone()
        };
        let mut file = format!("{fbase}.openapi.yaml");
        let mut f = 2;
        while !used_files.insert(file.clone()) {
            file = format!("{fbase}_{f}.openapi.yaml");
            f += 1;
        }
        gen_by_origin.insert(origin.clone(), (name.clone(), file.clone()));
        gen_docs.insert(
            origin.clone(),
            GenDoc::new(name.clone(), origin.clone(), file.clone()),
        );
        sources.push(source_desc(name, file));
    }
    let no_cookies = raw_steps.iter().all(lacks_cookies);
    let mut b = Builder::new(secrets.clone(), &raw_steps);
    b.gen_docs = gen_docs;
    b.gen_by_origin = gen_by_origin;
    for (j, raw) in raw_steps.iter().enumerate() {
        let (captured, raw) = (raw, &b.without_jar_cookies(raw));
        let (mut warn, mut deps) = (Vec::new(), Vec::new());
        let matched = matches[j].clone();
        let word_keys = b.word_keys(raw);
        let (mut model, mut atoms) =
            build_model(raw, matched.as_ref(), &b.secrets, &word_keys, &mut warn);
        b.relate(raw, &mut atoms);
        let path = raw.raw_segments.join("/");
        for a in &atoms {
            if b.header_from_cookie(&mut model, a, captured, no_cookies) {
                continue;
            }
            if let Some((expr, dep)) = b.resolve(a, &path, &mut warn) {
                let inserted =
                    if matches!(&a.loc, Loc::Json(_)) && matches!(a.kind, Some(JsonKind::String)) {
                        format!("{{{expr}}}")
                    } else {
                        expr.clone()
                    };
                apply_slot(&mut model, &a.loc, inserted);
                if let Some((sid, out)) = dep {
                    deps.push((sid, out, expr));
                }
            }
        }
        for a in &atoms {
            b.record_sent(a);
        }
        let (operation_id, operation_path, template, path_params) = if let Some(m) = &matched {
            if let Some(server) = &m.server_origin_mismatch {
                warn.push(format!(
                    "captured origin {} does not match the OpenAPI server {server}; hornet will call the document's server unless --base-url is given",
                    raw.origin
                ));
            }
            let params = m
                .path_param_values
                .keys()
                .filter_map(|name| {
                    model
                        .path
                        .iter()
                        .find(|p| &p.hint == name)
                        .map(|p| (name.clone(), p.slot.clone()))
                })
                .collect();
            let op_id = m
                .operation_id
                .as_ref()
                .map(|id| format!("$sourceDescriptions.{}.{id}", m.source));
            (
                op_id.clone(),
                op_id.is_none().then(|| m.operation_path.clone()),
                m.path_template.clone(),
                params,
            )
        } else {
            let (mut parts, mut params) = (Vec::new(), Vec::new());
            for p in &model.path {
                if p.decoded.is_empty() {
                    parts.push(p.raw.clone());
                } else if !p.hint.is_empty() {
                    parts.push(format!("{{{}}}", p.hint));
                    params.push((p.hint.clone(), p.slot.clone()));
                } else {
                    parts.push(p.raw.clone());
                }
            }
            let template = if model.path.len() == 1 && model.path[0].raw.is_empty() {
                "/".into()
            } else {
                format!("/{}", parts.join("/"))
            };
            let info = CaptureInfo {
                query: query_names(raw),
                headers: model.headers.iter().map(|h| h.name.clone()).collect(),
                cookies: model.cookies.iter().map(|c| c.name.clone()).collect(),
                request_body: body_schema(&raw.body, raw.content_type.as_deref()),
                status: raw.status,
                response_content: response_schema(raw),
            };
            let op_id = b.gen_docs.get_mut(&raw.origin).expect("generated doc").add(
                &raw.method,
                &template,
                info,
            );
            let (source, _) = &b.gen_by_origin[&raw.origin];
            (
                Some(format!("$sourceDescriptions.{source}.{op_id}")),
                None,
                template,
                params,
            )
        };
        let base_id = match &operation_id {
            Some(id) => kebab(id.rsplit('.').next().unwrap_or(id)),
            None => template_base(&raw.method, &template),
        };
        let mut step_id = base_id.clone();
        let mut n = 2;
        while b.step_ids.contains(&step_id) {
            step_id = format!("{base_id}-{n}");
            n += 1;
        }
        b.step_ids.insert(step_id.clone());
        let step = Step {
            description: None,
            step_id: step_id.clone(),
            operation_id,
            operation_path,
            channel_path: None,
            workflow_id: None,
            parameters: build_parameters(&model, path_params),
            request_body: build_request_body(&model),
            success_criteria: vec![Criterion {
                context: None,
                condition: format!("$statusCode == {}", raw.status),
                criterion_type: None,
                extensions: ext(),
            }],
            on_success: Vec::new(),
            on_failure: Vec::new(),
            outputs: IndexMap::new(),
            timeout: None,
            correlation_id: None,
            action: None,
            depends_on: Vec::new(),
            extensions: ext(),
        };
        b.steps.push(step);
        let si = b.steps.len() - 1;
        for (psid, out, expr) in deps {
            if !b
                .dependencies
                .iter()
                .any(|d| d.consumer == step_id && d.producer == psid && d.output == out)
            {
                b.dependencies.push(Dependency {
                    consumer: step_id.clone(),
                    producer: psid,
                    output: out,
                    expression: expr,
                });
            }
        }
        for w in warn {
            b.warnings.push(format!("step {step_id}: {w}"));
        }
        if raw.unmatched_redirect {
            b.warnings.push(format!(
                "step {step_id}: a redirect response has no matching captured entry"
            ));
        }
        b.add_producers(si, &step_id, raw, template_resource(&template));
    }
    // Browsers can export HAR files without cookies. A page in the flow means
    // a browser session, so replay it as one and say what is unknown.
    let from_page = b.steps.iter().any(|s| {
        s.outputs
            .values()
            .any(|o| matches!(o, OutputValue::Selector(_)))
    });
    if (from_page || b.cookie_jar) && no_cookies {
        b.cookie_jar = true;
        b.warnings.push(
            "the capture has a page flow but no cookies (browsers can leave them out when exporting); the workflow keeps cookies with x-cookie-jar, and cookies set by a page that was skipped may be missing".into(),
        );
    }
    let mut workflow_ext = ext();
    if b.cookie_jar {
        workflow_ext.insert("x-cookie-jar".into(), json!(true));
        b.warnings.push(
            "the workflow relies on x-cookie-jar, a hornet extension; other Arazzo runners such as Redocly Respect do not keep cookies between steps".into(),
        );
    }
    let openapi: Vec<GeneratedOpenApi> = b
        .gen_docs
        .into_iter()
        .map(|(origin, d)| GeneratedOpenApi {
            name: d.source.clone(),
            origin,
            file_name: d.file.clone(),
            document: d.document(),
        })
        .collect();
    let inputs_schema = (!b.inputs.is_empty()).then(|| {
        let props: Map<_, _> = b
            .inputs
            .iter()
            .map(|n| {
                let ty = b.input_types.get(n).map(String::as_str).unwrap_or("string");
                (n.clone(), json!({"type": ty}))
            })
            .collect();
        json!({"type": "object", "properties": props, "required": b.inputs})
    });
    let workflow_id = opts
        .workflow_id
        .as_deref()
        .map(|id| sanitize(id, "imported"))
        .unwrap_or_else(|| "imported".into());
    let steps = b.steps.len();
    let arazzo = ArazzoDocument {
        arazzo: "1.1.0".into(),
        self_uri: None,
        info: Info {
            title: "Imported from HAR".into(),
            summary: None,
            description: None,
            version: "1.0.0".into(),
            extensions: ext(),
        },
        source_descriptions: sources,
        workflows: vec![Workflow {
            workflow_id,
            summary: None,
            description: None,
            inputs: inputs_schema,
            depends_on: Vec::new(),
            steps: b.steps,
            success_actions: Vec::new(),
            failure_actions: Vec::new(),
            outputs: IndexMap::new(),
            parameters: Vec::new(),
            extensions: workflow_ext,
        }],
        components: None,
        extensions: ext(),
    };
    // Exempt an exact structural token: a low-information secret can also be
    // a path or field name (for example, password="orders" on /orders).
    // Exempt text that does not come from captured values too: server
    // origins, file names the caller chose and the words both formats use (a
    // cookie `tenant=petstore` on https://petstore.test is not a leak).
    // Otherwise scan every serialized output so an unforeseen builder path
    // cannot write a captured credential.
    let arazzo_text = serde_yaml_ng::to_string(&arazzo)
        .map_err(|_| "generated documents could not be checked for captured secrets")?;
    let openapi_text: Vec<String> = openapi
        .iter()
        .map(|doc| serde_yaml_ng::to_string(&doc.document))
        .collect::<Result<_, _>>()
        .map_err(|_| "generated documents could not be checked for captured secrets")?;
    let mut not_captured: Vec<&str> = vec![&stem, DOCUMENT_WORDS];
    not_captured.extend(raw_steps.iter().map(|s| s.origin.as_str()));
    if let Some(o) = &opts.openapi {
        not_captured.extend([o.name.as_str(), o.url.as_str()]);
    }
    let output_contains_secret = secrets.iter().any(|secret| {
        secret.chars().count() >= 6
            && !structural_names.contains(secret)
            && !not_captured.iter().any(|text| text.contains(secret))
            && (arazzo_text.contains(secret)
                || openapi_text.iter().any(|text| text.contains(secret)))
    });
    if output_contains_secret {
        return Err("captured secret could not be safely removed from generated documents");
    }
    Ok(ImportResult {
        arazzo,
        openapi,
        dependencies: b.dependencies,
        inputs: b.inputs,
        input_types: b.input_types,
        warnings: b.warnings,
        skipped,
        steps,
        entries: har.entries.len() + har.invalid,
    })
}
