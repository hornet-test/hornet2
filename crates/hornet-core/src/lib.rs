//! Core library of hornet: the Arazzo model, loading, validation and
//! runtime expressions. Execution and reporting build on top of this crate.

pub mod expr;
pub mod loader;
pub mod model;
pub mod pointer;
pub mod validate;

pub use loader::{LoadError, load_file, parse_str};
pub use model::ArazzoDocument;
pub use validate::{Code, Diagnostic, Severity, has_errors, validate};
