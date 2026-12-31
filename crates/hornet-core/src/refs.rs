//! `$ref` in OpenAPI documents, for the objects hornet reads while running:
//! Path Items and Security Schemes. A reference may point inside its own
//! document or, when the document is a local file, into another local file.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::encoding::percent_decode;
use crate::pointer::JsonPointer;

/// Longest chain of references to follow; anything longer is a cycle.
const MAX_CHAIN: usize = 32;

/// Replaces each Path Item and Security Scheme of `doc` that is a reference
/// with what it points to. `file` is where the document was read from, if
/// it is a local file. A reference that cannot be followed stays as it is,
/// so it is reported only by a step that needs it.
pub(crate) fn inline(doc: &mut Value, file: Option<&Path>) {
    for section in ["/paths", "/components/securitySchemes"] {
        let Some(entries) = doc.pointer(section).and_then(Value::as_object) else {
            continue;
        };
        let found: Vec<(String, Value)> = entries
            .iter()
            .filter(|(_, v)| v.get("$ref").is_some())
            .filter_map(|(k, v)| Some((k.clone(), follow(v, doc, file)?)))
            .collect();
        let Some(entries) = doc.pointer_mut(section).and_then(Value::as_object_mut) else {
            continue;
        };
        for (key, target) in found {
            entries.insert(key, target);
        }
    }
}

/// The object `value` refers to, following chains of references.
fn follow(value: &Value, doc: &Value, file: Option<&Path>) -> Option<Value> {
    let mut value = value.clone();
    // The document that holds `value`, once that is no longer `doc`.
    let mut other: Option<Value> = None;
    let mut file: Option<PathBuf> = file.map(Path::to_path_buf);
    for _ in 0..MAX_CHAIN {
        let Some(reference) = value.get("$ref") else {
            return value.is_object().then_some(value);
        };
        let (target, fragment) = {
            let r = reference.as_str()?;
            r.split_once('#').unwrap_or((r, ""))
        };
        if !target.is_empty() {
            if target.contains("://") {
                return None;
            }
            let path = file?.parent()?.join(percent_decode(target, false));
            let text = std::fs::read_to_string(&path).ok()?;
            other = Some(serde_yaml_ng::from_str(&text).ok()?);
            file = Some(path);
        }
        let pointer = JsonPointer::parse(&percent_decode(fragment, false)).ok()?;
        value = pointer.resolve(other.as_ref().unwrap_or(doc))?.clone();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_references_it_cannot_follow() {
        let mut doc = json!({"components": {"securitySchemes": {
            "a": {"$ref": "#/components/securitySchemes/b"},
            "b": {"$ref": "#/components/securitySchemes/a"},
            "missing": {"$ref": "#/nope"},
            // Without a file of its own, a document cannot reach local files.
            "file": {"$ref": "Cargo.toml"},
            "url": {"$ref": "https://example.com/s.yaml#/s"},
        }}});
        let before = doc.clone();
        inline(&mut doc, None);
        assert_eq!(doc, before);
    }

    #[test]
    fn decodes_the_fragment() {
        let mut doc = json!({
            "paths": {"/a": {"$ref": "#/components/pathItems/a%20b"}},
            "components": {"pathItems": {"a b": {"get": {}}}},
        });
        inline(&mut doc, None);
        assert_eq!(doc["paths"]["/a"], json!({"get": {}}));
    }
}
