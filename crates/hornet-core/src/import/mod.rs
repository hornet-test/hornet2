//! Importing a HAR capture as an Arazzo workflow and OpenAPI description.
//! [`parse_har`] reads the capture; [`import_har`] is pure and does no I/O.

mod build;
mod capture;
mod har;
mod infer;
mod naming;
mod openapi;
mod secrets;

pub use build::import_har;
pub(crate) use capture::{binary_mime, split_path};
pub use har::{Har, HarError, parse_har};
pub(crate) use openapi::ApiMatcher;
pub(crate) use secrets::{mentions_secret_key, secret_name};

use indexmap::IndexMap;
use serde_json::Value;

#[derive(Clone)]
pub struct OpenApiSource {
    pub name: String,
    pub url: String,
    pub doc: Value,
}

#[derive(Default, Clone)]
pub struct ImportOptions {
    pub origins: Vec<String>,
    pub workflow_id: Option<String>,
    pub openapi: Option<OpenApiSource>,
    /// Keeps every HTML page view as a step, not only those that a later
    /// request depends on.
    pub keep_pages: bool,
    pub output_stem: String,
}

pub struct GeneratedOpenApi {
    pub name: String,
    pub origin: String,
    pub file_name: String,
    pub document: Value,
}

pub struct Dependency {
    pub consumer: String,
    pub producer: String,
    pub output: String,
    pub expression: String,
}

pub struct ImportResult {
    pub arazzo: crate::model::ArazzoDocument,
    pub openapi: Vec<GeneratedOpenApi>,
    pub dependencies: Vec<Dependency>,
    pub inputs: Vec<String>,
    /// JSON Schema type captured for each input (`string`, `integer`, ...).
    pub input_types: IndexMap<String, String>,
    pub warnings: Vec<String>,
    pub skipped: IndexMap<String, usize>,
    pub steps: usize,
    pub entries: usize,
}
