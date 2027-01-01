//! Input data for load runs: one row of workflow inputs per user.

use std::path::Path;

use hornet_core::ArazzoDocument;
use serde_json::{Map, Value};

/// Rows of a data file.
pub enum Rows {
    /// Column names and the cells of each row.
    Csv(Vec<Vec<(String, String)>>),
    Json(Vec<Map<String, Value>>),
}

/// Reads a CSV file with a header line, or a JSON array of objects.
pub fn read(file: &Path) -> Result<Rows, String> {
    let fail = |e: String| format!("{}: {e}", file.display());
    let text = std::fs::read_to_string(file).map_err(|e| fail(e.to_string()))?;
    // Spreadsheets put a byte order mark at the start of CSV files.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let is = |extension| {
        let actual = file.extension().and_then(|e| e.to_str());
        actual.is_some_and(|e| e.eq_ignore_ascii_case(extension))
    };
    let (rows, count) = if is("json") {
        let rows: Vec<Map<String, Value>> = serde_json::from_str(text)
            .map_err(|e| fail(format!("expected a JSON array of objects: {e}")))?;
        let count = rows.len();
        (Rows::Json(rows), count)
    } else if is("csv") {
        let rows = csv_rows(text).map_err(fail)?;
        let count = rows.len();
        (Rows::Csv(rows), count)
    } else {
        return Err(fail("expected a .csv or .json file".into()));
    };
    if count == 0 {
        return Err(fail("has no data rows".into()));
    }
    Ok(rows)
}

fn csv_rows(text: &str) -> Result<Vec<Vec<(String, String)>>, String> {
    let mut reader = csv::Reader::from_reader(text.as_bytes());
    let names = reader.headers().map_err(|e| e.to_string())?.clone();
    for (i, name) in names.iter().enumerate() {
        if name.is_empty() {
            return Err(format!("column {} has no name", i + 1));
        }
        if names.iter().take(i).any(|n| n == name) {
            return Err(format!("column `{name}` is there twice"));
        }
    }
    let rows = reader.records().map(|row| {
        let row = row.map_err(|e| e.to_string())?;
        let cells = names.iter().zip(row.iter());
        Ok(cells.map(|(n, v)| (n.into(), v.into())).collect())
    });
    rows.collect()
}

impl Rows {
    fn names(&self) -> Vec<&str> {
        match self {
            Rows::Csv(rows) => rows[0].iter().map(|(n, _)| n.as_str()).collect(),
            Rows::Json(rows) => rows[0].keys().map(String::as_str).collect(),
        }
    }

    /// The inputs of a workflow for every row, on top of those in `common`.
    /// Cells of a CSV file are read like `--input` values.
    pub fn inputs(
        &self,
        doc: &ArazzoDocument,
        workflow_id: &str,
        common: &Map<String, Value>,
    ) -> Vec<Value> {
        let merged = |row: Map<String, Value>| {
            let mut all = common.clone();
            all.extend(row);
            Value::Object(all)
        };
        match self {
            Rows::Csv(rows) => {
                let rows = rows.iter();
                rows.map(|row| merged(crate::coerce_inputs(doc, workflow_id, row)))
                    .collect()
            }
            Rows::Json(rows) => rows.iter().cloned().map(merged).collect(),
        }
    }
}

/// Of the names of `rows` and `unique`, those no workflow declares as an input
/// although all workflows say which inputs they take.
pub fn undeclared<'a>(
    doc: &ArazzoDocument,
    workflows: &[&str],
    rows: Option<&'a Rows>,
    unique: &'a [(String, String)],
) -> Vec<&'a str> {
    let mut names = rows.map(Rows::names).unwrap_or_default();
    names.extend(unique.iter().map(|(n, _)| n.as_str()));
    for id in workflows {
        let declared = doc
            .workflow(id)
            .and_then(|w| w.inputs.as_ref())
            .and_then(|i| i.get("properties"));
        match declared {
            Some(properties) => names.retain(|n| properties.get(n).is_none()),
            None => return Vec::new(),
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_inputs_no_workflow_declares() {
        let steps = "steps: [{stepId: s, operationId: o}]";
        let doc = |second: &str| {
            let text = format!(
                "arazzo: 1.0.1\ninfo: {{title: t, version: '1'}}\nsourceDescriptions: []\n\
                 workflows:\n  - workflowId: a\n    inputs: {{properties: {{user: {{type: string}}}}}}\n    \
                 {steps}\n  - workflowId: b\n    {second}\n    {steps}\n"
            );
            hornet_core::parse_str(&text).unwrap()
        };
        let cell = |n: &str| (n.to_string(), "007".to_string());
        let rows = Rows::Csv(vec![vec![cell("user"), cell("usr"), cell("mail")]]);
        let unique = [cell("nick")];
        let names = |doc: &ArazzoDocument| {
            let names = undeclared(doc, &["a", "b"], Some(&rows), &unique);
            names.join(" ")
        };
        assert_eq!(names(&doc("inputs: {properties: {mail: {}}}")), "usr nick");
        // `b` does not say what it takes, so nothing is known to be wrong.
        assert_eq!(names(&doc("summary: no inputs")), "");
        let inputs = rows.inputs(&doc("summary: t"), "a", &Map::new());
        assert_eq!(inputs[0]["user"], "007");
    }
}
