//! Loading Arazzo descriptions from YAML or JSON.

use std::path::Path;

use crate::model::ArazzoDocument;

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{message}")]
    Parse {
        message: String,
        /// 1-based line, when the parser reports one.
        line: Option<usize>,
        /// 1-based column, when the parser reports one.
        column: Option<usize>,
    },
}

/// Parses an Arazzo description from YAML or JSON text.
pub fn parse_str(src: &str) -> Result<ArazzoDocument, LoadError> {
    serde_yaml_ng::from_str(src).map_err(|e| {
        let location = e.location();
        LoadError::Parse {
            message: e.to_string(),
            line: location.as_ref().map(|l| l.line()),
            column: location.as_ref().map(|l| l.column()),
        }
    })
}

/// Reads and parses an Arazzo description file.
pub fn load_file(path: impl AsRef<Path>) -> Result<ArazzoDocument, LoadError> {
    let path = path.as_ref();
    let src = std::fs::read_to_string(path).map_err(|source| LoadError::Io {
        path: path.display().to_string(),
        source,
    })?;
    parse_str(&src)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{OrReusable, OutputValue, SourceType};

    const MINIMAL: &str = r#"
arazzo: 1.1.0
info:
  title: Pets
  version: 1.0.0
sourceDescriptions:
  - name: petStore
    url: ./openapi.yaml
    type: openapi
workflows:
  - workflowId: find-pet
    steps:
      - stepId: search
        operationId: findPets
        parameters:
          - name: status
            in: query
            value: available
          - reference: $components.parameters.page
            value: 2
        outputs:
          first: $response.body#/0/id
          firstName:
            context: $response.body
            selector: $[0].name
            type: jsonpath
x-owner: team-pets
"#;

    #[test]
    fn parses_minimal_document() {
        let doc = parse_str(MINIMAL).unwrap();
        assert_eq!(doc.arazzo, "1.1.0");
        assert_eq!(
            doc.source_descriptions[0].source_type,
            Some(SourceType::Openapi)
        );
        let step = &doc.workflows[0].steps[0];
        assert!(matches!(step.parameters[0], OrReusable::Inline(_)));
        assert!(matches!(step.parameters[1], OrReusable::Reusable(_)));
        assert!(matches!(step.outputs["first"], OutputValue::Expression(_)));
        assert!(matches!(
            step.outputs["firstName"],
            OutputValue::Selector(_)
        ));
        assert!(doc.extensions.contains_key("x-owner"));
    }

    #[test]
    fn reports_location_of_syntax_errors() {
        let err = parse_str("arazzo: 1.1.0\ninfo: [unclosed\n").unwrap_err();
        match err {
            LoadError::Parse { line, .. } => assert!(line.is_some()),
            other => panic!("unexpected {other:?}"),
        }
    }
}
