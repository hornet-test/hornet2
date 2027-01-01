//! OpenAPI source descriptions and resolution of step targets to operations.
//!
//! A step names its operation by `operationId` (optionally qualified as
//! `$sourceDescriptions.<name>.<operationId>`) or by `operationPath`, a
//! source URL expression plus a JSON Pointer into that document. This module
//! turns either form into the HTTP method, path template and server URL the
//! executor needs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::Value;

use crate::model::{ArazzoDocument, SourceType, StepTarget};
use crate::pointer::JsonPointer;

/// The fixed fields of a Path Item Object that hold operations (`query` since
/// OpenAPI 3.2.0).
const METHODS: [&str; 9] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace", "query",
];

/// An operation that a step target resolved to.
#[derive(Debug, Clone, PartialEq)]
pub struct Operation {
    /// Name of the source description that holds the operation.
    pub source: String,
    /// Upper-case HTTP method.
    pub method: String,
    /// Path template as written in the OpenAPI document, e.g. `/pets/{petId}`.
    pub path: String,
    /// The first applicable server URL with variables set to their defaults.
    /// `None` when the document declares no servers.
    pub server: Option<String>,
    /// The Operation Object itself.
    pub object: Value,
    /// Parameters declared on the Path Item Object.
    pub path_parameters: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("no source description named `{0}` is loaded")]
    UnknownSource(String),
    #[error("operation `{0}` was not found")]
    NotFound(String),
    #[error("operationId `{id}` is defined in more than one source: {}", sources.join(", "))]
    Ambiguous { id: String, sources: Vec<String> },
    #[error("`{0}` does not point to an Operation Object under /paths")]
    NotOperation(String),
    #[error(
        "invalid operationPath `{0}`: expected `{{$sourceDescriptions.<name>.url}}#/paths/...`"
    )]
    Invalid(String),
    #[error("step does not target an OpenAPI operation")]
    NotHttp,
}

impl ResolveError {
    /// A short stable name for the kind of error.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnknownSource(_) => "unknown-source",
            Self::NotFound(_) => "not-found",
            Self::Ambiguous { .. } => "ambiguous",
            Self::NotOperation(_) => "not-operation",
            Self::Invalid(_) => "invalid",
            Self::NotHttp => "not-http",
        }
    }
}

/// A source description that could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("source description `{name}` ({url}): {message}")]
pub struct SourceError {
    pub name: String,
    pub url: String,
    pub message: String,
}

/// Loaded OpenAPI documents by source description name.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    docs: IndexMap<String, Value>,
    /// Path and method of each operationId, by source description name.
    operation_ids: HashMap<String, HashMap<String, (String, &'static str)>>,
    /// Where the documents that are local files were read from.
    files: HashMap<String, PathBuf>,
    /// What responses are checked against, prepared when first needed.
    pub(crate) checks: crate::schema::Checks,
}

impl Sources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an already parsed OpenAPI document. References from it to other
    /// files are not followed; [`load_files`](Self::load_files) does that.
    pub fn insert(&mut self, name: impl Into<String>, mut doc: Value) {
        crate::refs::inline(&mut doc, None);
        let name = name.into();
        self.files.remove(&name);
        self.add(name, doc);
    }

    fn add(&mut self, name: String, doc: Value) {
        self.checks = Default::default();
        self.operation_ids.insert(name.clone(), operation_ids(&doc));
        self.docs.insert(name, doc);
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.docs.get(name)
    }

    /// The file a document was read from, if it is a local file.
    pub(crate) fn file(&self, name: &str) -> Option<&Path> {
        self.files.get(name).map(PathBuf::as_path)
    }

    /// The loaded documents by source description name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.docs.iter().map(|(name, doc)| (name.as_str(), doc))
    }

    /// Loads the OpenAPI source descriptions of `doc` that are local files,
    /// relative to `base_dir`. Remote URLs and Arazzo or AsyncAPI sources are
    /// skipped; the caller may [`insert`](Self::insert) them itself.
    pub fn load_files(doc: &ArazzoDocument, base_dir: &Path) -> (Self, Vec<SourceError>) {
        let mut sources = Self::new();
        let mut errors = Vec::new();
        for sd in &doc.source_descriptions {
            let is_openapi = matches!(sd.source_type, None | Some(SourceType::Openapi));
            if !is_openapi || sd.url.contains("://") {
                continue;
            }
            let path = base_dir.join(sd.url.strip_prefix("file:").unwrap_or(&sd.url));
            let loaded = std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|s| serde_yaml_ng::from_str::<Value>(&s).map_err(|e| e.to_string()));
            match loaded {
                Ok(mut v) => {
                    crate::refs::inline(&mut v, Some(&path));
                    sources.add(sd.name.clone(), v);
                    sources.files.insert(sd.name.clone(), path);
                }
                Err(message) => errors.push(SourceError {
                    name: sd.name.clone(),
                    url: sd.url.clone(),
                    message,
                }),
            }
        }
        (sources, errors)
    }

    /// Resolves a step target to an operation.
    pub fn resolve(&self, target: StepTarget<'_>) -> Result<Operation, ResolveError> {
        match target {
            StepTarget::OperationId(id) => self.by_operation_id(id),
            StepTarget::OperationPath(p) => self.by_operation_path(p),
            StepTarget::ChannelPath(_) | StepTarget::WorkflowId(_) => Err(ResolveError::NotHttp),
        }
    }

    fn by_operation_id(&self, id: &str) -> Result<Operation, ResolveError> {
        if let Some(rest) = id.strip_prefix("$sourceDescriptions.") {
            let (name, op_id) = rest
                .split_once('.')
                .ok_or_else(|| ResolveError::NotFound(id.to_string()))?;
            let doc = self
                .docs
                .get(name)
                .ok_or_else(|| ResolveError::UnknownSource(name.to_string()))?;
            return self
                .find_operation_id(name, doc, op_id)
                .ok_or_else(|| ResolveError::NotFound(id.to_string()));
        }
        let mut found: Vec<Operation> = self
            .docs
            .iter()
            .filter_map(|(name, doc)| self.find_operation_id(name, doc, id))
            .collect();
        match found.len() {
            0 => Err(ResolveError::NotFound(id.to_string())),
            1 => Ok(found.remove(0)),
            _ => Err(ResolveError::Ambiguous {
                id: id.to_string(),
                sources: found.into_iter().map(|o| o.source).collect(),
            }),
        }
    }

    fn find_operation_id(&self, source: &str, doc: &Value, id: &str) -> Option<Operation> {
        let (api_path, method) = self.operation_ids.get(source)?.get(id)?;
        operation(source, doc, api_path, method)
    }

    fn by_operation_path(&self, path: &str) -> Result<Operation, ResolveError> {
        let invalid = || ResolveError::Invalid(path.to_string());
        let (source_expr, fragment) = path.split_once('#').ok_or_else(invalid)?;
        let name = source_expr
            .strip_prefix("{$sourceDescriptions.")
            .and_then(|s| s.strip_suffix(".url}"))
            .ok_or_else(invalid)?;
        let doc = self
            .docs
            .get(name)
            .ok_or_else(|| ResolveError::UnknownSource(name.to_string()))?;
        let pointer = JsonPointer::parse(fragment).map_err(|_| invalid())?;
        let not_operation = || ResolveError::NotOperation(path.to_string());
        let [paths, api_path, method] = pointer.tokens() else {
            return Err(not_operation());
        };
        if paths != "paths" || !METHODS.contains(&method.as_str()) {
            return Err(not_operation());
        }
        operation(name, doc, api_path, method).ok_or_else(|| ResolveError::NotFound(path.into()))
    }
}

/// Indexes a document's operations; the first one wins when an operationId
/// is repeated.
fn operation_ids(doc: &Value) -> HashMap<String, (String, &'static str)> {
    let mut ids = HashMap::new();
    let paths = doc.get("paths").and_then(Value::as_object);
    for (api_path, item) in paths.into_iter().flatten() {
        for m in METHODS {
            if let Some(id) = item.get(m).and_then(|op| op.get("operationId")?.as_str()) {
                ids.entry(id.to_string())
                    .or_insert_with(|| (api_path.clone(), m));
            }
        }
    }
    ids
}

fn operation(source: &str, doc: &Value, api_path: &str, method: &str) -> Option<Operation> {
    let item = doc.get("paths")?.get(api_path)?;
    let object = item.get(method)?.clone();
    let server = [
        object.get("servers"),
        item.get("servers"),
        doc.get("servers"),
    ]
    .into_iter()
    .flatten()
    .find_map(|s| s.get(0))
    .and_then(server_url);
    let path_parameters = item
        .get("parameters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some(Operation {
        source: source.to_string(),
        method: method.to_ascii_uppercase(),
        path: api_path.to_string(),
        server,
        object,
        path_parameters,
    })
}

/// The URL of a Server Object with each `{variable}` replaced by its default.
fn server_url(server: &Value) -> Option<String> {
    let mut url = server.get("url")?.as_str()?.to_string();
    if let Some(vars) = server.get("variables").and_then(Value::as_object) {
        for (name, var) in vars {
            if let Some(default) = var.get("default").and_then(Value::as_str) {
                url = url.replace(&format!("{{{name}}}"), default);
            }
        }
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sources() -> Sources {
        let mut s = Sources::new();
        s.insert(
            "api",
            json!({"paths": {"/a": {"get": {"operationId": "a"}, "summary": "x"}}}),
        );
        s
    }

    #[test]
    fn rejects_non_http_targets_and_bad_pointers() {
        let s = sources();
        let err = s.resolve(StepTarget::WorkflowId("w")).unwrap_err();
        assert_eq!(err.kind(), "not-http");
        let err = s
            .resolve(StepTarget::OperationPath(
                "{$sourceDescriptions.api.url}#paths",
            ))
            .unwrap_err();
        assert_eq!(err.kind(), "invalid");
        let err = s
            .resolve(StepTarget::OperationPath(
                "{$sourceDescriptions.api.url}#/paths/~1a/summary",
            ))
            .unwrap_err();
        assert_eq!(err.kind(), "not-operation");
        let err = s
            .resolve(StepTarget::OperationId("$sourceDescriptions.api"))
            .unwrap_err();
        assert_eq!(err.kind(), "not-found");
        assert!(err.to_string().contains("$sourceDescriptions.api"));
    }

    #[test]
    fn loads_local_files_and_reports_failures() {
        let doc = crate::parse_str(
            "arazzo: 1.1.0\ninfo: {title: t, version: '1'}\nsourceDescriptions:\n  - {name: ok, url: petstore.openapi.yaml}\n  - {name: missing, url: nope.yaml}\n  - {name: remote, url: 'https://example.com/x.yaml'}\n  - {name: flow, url: x.arazzo.yaml, type: arazzo}\nworkflows: []\n",
        )
        .unwrap();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/resolve");
        let (s, errors) = Sources::load_files(&doc, &dir);
        assert!(s.get("ok").is_some());
        assert!(s.get("remote").is_none() && s.get("flow").is_none());
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].name, "missing");
        assert!(
            errors[0]
                .to_string()
                .starts_with("source description `missing`")
        );
    }
}
