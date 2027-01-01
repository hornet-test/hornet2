//! `$ref` in OpenAPI documents, for the objects hornet reads while running:
//! Path Items, Security Schemes, and Responses with their schemas. A reference
//! may point inside its own document or, when the document is a local file,
//! into another local file.

use std::collections::HashMap;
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
    let mut refs = Refs::new(doc, file);
    let (mut value, holder) = refs.follow(value, &None).ok()?;
    if let Some(file) = &holder {
        rebase(&mut value, file);
    }
    value.is_object().then_some(value)
}

/// Makes the references in `value`, taken from `file`, work elsewhere.
fn rebase(value: &mut Value, file: &Path) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                match v {
                    Value::String(r) if key == "$ref" && !r.contains("://") => {
                        let (target, fragment) = r.split_once('#').unwrap_or((r, ""));
                        let path = match target {
                            "" => file.to_path_buf(),
                            t => match file.parent() {
                                Some(dir) => dir.join(percent_decode(t, false)),
                                None => continue,
                            },
                        };
                        let path = path.to_string_lossy().replace('%', "%25");
                        *r = format!("{}#{fragment}", path.replace('#', "%23"));
                    }
                    v => rebase(v, file),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| rebase(v, file)),
        _ => {}
    }
}

/// The file that holds a value, or `None` for the document itself.
pub(crate) type Holder = Option<PathBuf>;

/// Follows the references of one document, reading each file it needs once.
pub(crate) struct Refs<'a> {
    doc: &'a Value,
    file: Option<PathBuf>,
    others: HashMap<PathBuf, Value>,
}

impl<'a> Refs<'a> {
    pub(crate) fn new(doc: &'a Value, file: Option<&Path>) -> Self {
        Refs {
            doc,
            file: file.map(|f| f.canonicalize().unwrap_or_else(|_| f.into())),
            others: HashMap::new(),
        }
    }

    /// Where `reference`, found in `holder`, points: a document and a JSON
    /// Pointer into it. The same place always gives the same result.
    pub(crate) fn locate(
        &mut self,
        reference: &str,
        holder: &Holder,
    ) -> Result<(Holder, String), String> {
        let fail = |why: &str| format!("cannot follow $ref `{reference}`: {why}");
        let (target, fragment) = reference.split_once('#').unwrap_or((reference, ""));
        let fragment = percent_decode(fragment, false);
        if target.is_empty() {
            return Ok((holder.clone(), fragment));
        }
        if target.contains("://") {
            return Err(fail("only local files are read"));
        }
        let dir = holder.as_ref().or(self.file.as_ref());
        let path = dir
            .and_then(|f| f.parent())
            .ok_or_else(|| fail("its document is not a local file"))?
            .join(percent_decode(target, false));
        let path = path.canonicalize().map_err(|e| fail(&e.to_string()))?;
        if self.file.as_ref() == Some(&path) {
            return Ok((None, fragment));
        }
        if !self.others.contains_key(&path) {
            let text = std::fs::read_to_string(&path).map_err(|e| fail(&e.to_string()))?;
            let value = serde_yaml_ng::from_str(&text).map_err(|e| fail(&e.to_string()))?;
            self.others.insert(path.clone(), value);
        }
        Ok((Some(path), fragment))
    }

    /// The value at a place [`locate`](Self::locate) returned.
    pub(crate) fn get(&self, holder: &Holder, pointer: &str) -> Option<&Value> {
        let doc = match holder {
            Some(path) => self.others.get(path)?,
            None => self.doc,
        };
        JsonPointer::parse(pointer).ok()?.resolve(doc)
    }

    /// `value` or, when it is a reference, what the chain it starts ends at.
    pub(crate) fn follow(
        &mut self,
        value: &Value,
        holder: &Holder,
    ) -> Result<(Value, Holder), String> {
        let (mut value, mut holder) = (value.clone(), holder.clone());
        for _ in 0..MAX_CHAIN {
            let Some(reference) = value.get("$ref").and_then(Value::as_str) else {
                return Ok((value, holder));
            };
            let (next, pointer) = self.locate(reference, &holder)?;
            value = self
                .get(&next, &pointer)
                .ok_or_else(|| format!("cannot follow $ref `{reference}`: nothing is there"))?
                .clone();
            holder = next;
        }
        Err("cannot follow $ref: the references form a cycle".into())
    }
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
