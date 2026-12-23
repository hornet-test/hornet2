//! Static validation of Arazzo descriptions.
//!
//! The validator checks what the Arazzo Specification requires of a single
//! document without fetching its source descriptions: required lists,
//! unique ids, step targets, action targets, Reusable Objects and every
//! runtime expression together with the step, input and workflow it refers
//! to. Each finding carries a stable [`Code`] so tests and tools can match
//! on it.

use std::collections::HashSet;
use std::fmt;

use serde::Serialize;
use serde_json::Value;

use crate::expr::{self, ComponentKind, Expression, WorkflowField};
use crate::model::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

/// Stable identifiers for validation findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Code {
    UnsupportedVersion,
    MissingSourceDescriptions,
    MissingWorkflows,
    MissingSteps,
    DuplicateSourceName,
    DuplicateWorkflowId,
    DuplicateStepId,
    NonConformingId,
    StepTarget,
    AmbiguousOperationId,
    InvalidOperationPath,
    UnknownSourceDescription,
    UnknownWorkflow,
    UnknownStep,
    InvalidAction,
    RetryFieldsOnNonRetry,
    InvalidExpression,
    UnknownStepReference,
    UnknownStepOutput,
    UnknownWorkflowOutput,
    UnknownInput,
    UnknownComponent,
    WrongComponentType,
    InvalidOutputName,
    DuplicateParameter,
    MissingParameterLocation,
    InvalidCriterion,
    InvalidCondition,
    AsyncFieldOnHttpStep,
    UnknownField,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::UnsupportedVersion => "unsupported-version",
            Code::MissingSourceDescriptions => "missing-source-descriptions",
            Code::MissingWorkflows => "missing-workflows",
            Code::MissingSteps => "missing-steps",
            Code::DuplicateSourceName => "duplicate-source-name",
            Code::DuplicateWorkflowId => "duplicate-workflow-id",
            Code::DuplicateStepId => "duplicate-step-id",
            Code::NonConformingId => "non-conforming-id",
            Code::StepTarget => "step-target",
            Code::AmbiguousOperationId => "ambiguous-operation-id",
            Code::InvalidOperationPath => "invalid-operation-path",
            Code::UnknownSourceDescription => "unknown-source-description",
            Code::UnknownWorkflow => "unknown-workflow",
            Code::UnknownStep => "unknown-step",
            Code::InvalidAction => "invalid-action",
            Code::RetryFieldsOnNonRetry => "retry-fields-on-non-retry",
            Code::InvalidExpression => "invalid-expression",
            Code::UnknownStepReference => "unknown-step-reference",
            Code::UnknownStepOutput => "unknown-step-output",
            Code::UnknownWorkflowOutput => "unknown-workflow-output",
            Code::UnknownInput => "unknown-input",
            Code::UnknownComponent => "unknown-component",
            Code::WrongComponentType => "wrong-component-type",
            Code::InvalidOutputName => "invalid-output-name",
            Code::DuplicateParameter => "duplicate-parameter",
            Code::MissingParameterLocation => "missing-parameter-location",
            Code::InvalidCriterion => "invalid-criterion",
            Code::InvalidCondition => "invalid-condition",
            Code::AsyncFieldOnHttpStep => "async-field-on-http-step",
            Code::UnknownField => "unknown-field",
        }
    }

    pub fn severity(self) -> Severity {
        match self {
            Code::NonConformingId
            | Code::RetryFieldsOnNonRetry
            | Code::UnknownInput
            | Code::MissingParameterLocation
            | Code::AsyncFieldOnHttpStep
            | Code::UnknownField => Severity::Warning,
            _ => Severity::Error,
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Code {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

/// One validation finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: Code,
    /// JSON Pointer to the offending node, e.g. `/workflows/0/steps/1`.
    pub path: String,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let level = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        write!(
            f,
            "{level}[{}] {}: {}",
            self.code,
            if self.path.is_empty() {
                "/"
            } else {
                &self.path
            },
            self.message
        )
    }
}

/// Validates a parsed document. Findings come back in document order.
pub fn validate(doc: &ArazzoDocument) -> Vec<Diagnostic> {
    let mut v = Validator {
        doc,
        workflow: None,
        diags: Vec::new(),
    };
    v.document();
    v.diags
}

/// Whether any finding is an error.
pub fn has_errors(diags: &[Diagnostic]) -> bool {
    diags.iter().any(|d| d.severity == Severity::Error)
}

struct Validator<'a> {
    doc: &'a ArazzoDocument,
    workflow: Option<&'a Workflow>,
    diags: Vec<Diagnostic>,
}

fn is_output_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn version_supported(v: &str) -> bool {
    let mut parts = v.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    major == "1"
        && matches!(minor, "0" | "1")
        && !patch.is_empty()
        && patch.bytes().all(|b| b.is_ascii_digit())
}

impl<'a> Validator<'a> {
    fn push(&mut self, code: Code, path: impl Into<String>, message: impl Into<String>) {
        self.diags.push(Diagnostic {
            severity: code.severity(),
            code,
            path: path.into(),
            message: message.into(),
        });
    }

    fn unknown_fields(&mut self, ext: &Extensions, path: &str) {
        for key in ext.keys() {
            if !key.starts_with("x-") {
                self.push(
                    Code::UnknownField,
                    format!("{path}/{key}"),
                    format!("`{key}` is not an Arazzo field; prefix extensions with `x-`"),
                );
            }
        }
    }

    fn id(&mut self, id: &str, path: &str, what: &str) {
        if !expr::is_strict_identifier(id) {
            self.push(
                Code::NonConformingId,
                path,
                format!("{what} `{id}` should match [A-Za-z0-9_-]+"),
            );
        }
    }

    fn document(&mut self) {
        let doc = self.doc;
        if !version_supported(&doc.arazzo) {
            self.push(
                Code::UnsupportedVersion,
                "/arazzo",
                format!(
                    "Arazzo version `{}` is not supported (expected 1.0.x or 1.1.x)",
                    doc.arazzo
                ),
            );
        }
        self.unknown_fields(&doc.extensions, "");
        self.unknown_fields(&doc.info.extensions, "/info");

        if doc.source_descriptions.is_empty() {
            self.push(
                Code::MissingSourceDescriptions,
                "/sourceDescriptions",
                "at least one source description is required",
            );
        }
        let mut names = HashSet::new();
        for (i, sd) in doc.source_descriptions.iter().enumerate() {
            let path = format!("/sourceDescriptions/{i}");
            self.id(&sd.name, &format!("{path}/name"), "source description name");
            if !names.insert(sd.name.as_str()) {
                self.push(
                    Code::DuplicateSourceName,
                    format!("{path}/name"),
                    format!(
                        "source description name `{}` is used more than once",
                        sd.name
                    ),
                );
            }
            self.unknown_fields(&sd.extensions, &path);
        }

        if doc.workflows.is_empty() {
            self.push(
                Code::MissingWorkflows,
                "/workflows",
                "at least one workflow is required",
            );
        }
        let mut ids = HashSet::new();
        for (i, wf) in doc.workflows.iter().enumerate() {
            if !ids.insert(wf.workflow_id.as_str()) {
                self.push(
                    Code::DuplicateWorkflowId,
                    format!("/workflows/{i}/workflowId"),
                    format!("workflowId `{}` is used more than once", wf.workflow_id),
                );
            }
        }
        for (i, wf) in doc.workflows.iter().enumerate() {
            self.workflow = Some(wf);
            self.workflow_body(wf, &format!("/workflows/{i}"));
        }
        self.workflow = None;

        if let Some(components) = &doc.components {
            self.components(components);
        }
    }

    fn workflow_body(&mut self, wf: &'a Workflow, path: &str) {
        self.id(&wf.workflow_id, &format!("{path}/workflowId"), "workflowId");
        self.unknown_fields(&wf.extensions, path);

        for (i, dep) in wf.depends_on.iter().enumerate() {
            self.workflow_ref(dep, &format!("{path}/dependsOn/{i}"));
        }

        if wf.steps.is_empty() {
            self.push(
                Code::MissingSteps,
                format!("{path}/steps"),
                "at least one step is required",
            );
        }
        let mut step_ids = HashSet::new();
        for (i, step) in wf.steps.iter().enumerate() {
            if !step_ids.insert(step.step_id.as_str()) {
                self.push(
                    Code::DuplicateStepId,
                    format!("{path}/steps/{i}/stepId"),
                    format!(
                        "stepId `{}` is used more than once in this workflow",
                        step.step_id
                    ),
                );
            }
        }
        for (i, step) in wf.steps.iter().enumerate() {
            self.step(step, &format!("{path}/steps/{i}"));
        }

        self.parameters(&wf.parameters, &format!("{path}/parameters"), false);
        for (i, a) in wf.success_actions.iter().enumerate() {
            self.success_action_or_ref(a, &format!("{path}/successActions/{i}"));
        }
        for (i, a) in wf.failure_actions.iter().enumerate() {
            self.failure_action_or_ref(a, &format!("{path}/failureActions/{i}"));
        }
        self.outputs(&wf.outputs, &format!("{path}/outputs"));
    }

    fn step(&mut self, step: &'a Step, path: &str) {
        self.id(&step.step_id, &format!("{path}/stepId"), "stepId");
        self.unknown_fields(&step.extensions, path);

        let targets = step.targets();
        // Redocly Respect's x-operation is a target of its own; Respect
        // uses it in place of any other target the step declares.
        let x_operation = step.extensions.contains_key("x-operation");
        if targets.len() != 1 && !(x_operation && targets.len() <= 1) {
            self.push(
                Code::StepTarget,
                path,
                format!(
                    "a step must have exactly one of operationId, operationPath, channelPath or workflowId (found {})",
                    targets.len()
                ),
            );
        }
        let mut calls_operation = x_operation;
        let mut is_async = false;
        for target in targets {
            match target {
                StepTarget::OperationId(id) => {
                    calls_operation = true;
                    self.operation_id(id, &format!("{path}/operationId"));
                }
                StepTarget::OperationPath(p) => {
                    calls_operation = true;
                    self.source_path(p, &format!("{path}/operationPath"));
                }
                StepTarget::ChannelPath(p) => {
                    is_async = true;
                    self.source_path(p, &format!("{path}/channelPath"));
                }
                StepTarget::WorkflowId(id) => {
                    self.workflow_ref(id, &format!("{path}/workflowId"));
                }
            }
        }
        if !is_async {
            if step.correlation_id.is_some() {
                self.push(
                    Code::AsyncFieldOnHttpStep,
                    format!("{path}/correlationId"),
                    "correlationId only applies to AsyncAPI steps",
                );
            }
            if step.action.is_some() {
                self.push(
                    Code::AsyncFieldOnHttpStep,
                    format!("{path}/action"),
                    "action only applies to AsyncAPI steps",
                );
            }
        }

        if let Some(wf) = self.workflow {
            for (i, dep) in step.depends_on.iter().enumerate() {
                if wf.step(dep).is_none() {
                    self.push(
                        Code::UnknownStep,
                        format!("{path}/dependsOn/{i}"),
                        format!("step `{dep}` does not exist in this workflow"),
                    );
                }
            }
        }

        self.parameters(
            &step.parameters,
            &format!("{path}/parameters"),
            calls_operation,
        );
        if let Some(body) = &step.request_body {
            let body_path = format!("{path}/requestBody");
            self.unknown_fields(&body.extensions, &body_path);
            if let Some(payload) = &body.payload {
                self.value(payload, &format!("{body_path}/payload"));
            }
            for (i, r) in body.replacements.iter().enumerate() {
                let rp = format!("{body_path}/replacements/{i}");
                self.unknown_fields(&r.extensions, &rp);
                self.value(&r.value, &format!("{rp}/value"));
            }
        }
        self.criteria(&step.success_criteria, &format!("{path}/successCriteria"));
        for (i, a) in step.on_success.iter().enumerate() {
            self.success_action_or_ref(a, &format!("{path}/onSuccess/{i}"));
        }
        for (i, a) in step.on_failure.iter().enumerate() {
            self.failure_action_or_ref(a, &format!("{path}/onFailure/{i}"));
        }
        self.outputs(&step.outputs, &format!("{path}/outputs"));
    }

    fn operation_id(&mut self, id: &str, path: &str) {
        if expr::looks_like_expression(id) {
            match expr::parse(id) {
                Ok(Expression::SourceDescriptions { name, .. }) => self.source_name(&name, path),
                Ok(other) => self.push(
                    Code::InvalidExpression,
                    path,
                    format!("operationId must use `$sourceDescriptions.<name>.<operationId>`, not `{other}`"),
                ),
                Err(e) => self.push(Code::InvalidExpression, path, e.to_string()),
            }
            return;
        }
        let candidates = self
            .doc
            .source_descriptions
            .iter()
            .filter(|s| s.source_type != Some(SourceType::Arazzo))
            .count();
        if candidates > 1 {
            self.push(
                Code::AmbiguousOperationId,
                path,
                format!(
                    "several source descriptions are defined; write `$sourceDescriptions.<name>.{id}`"
                ),
            );
        }
    }

    /// operationPath / channelPath: `{$sourceDescriptions.<name>.url}#/json/pointer`.
    fn source_path(&mut self, value: &str, path: &str) {
        match expr::parse_template(value) {
            Ok(segments) => match segments.first() {
                Some(expr::Segment::Expression(Expression::SourceDescriptions { name, .. })) => {
                    self.source_name(name, path);
                }
                _ => self.push(
                    Code::InvalidOperationPath,
                    path,
                    "must start with `{$sourceDescriptions.<name>.url}` followed by `#` and a JSON Pointer",
                ),
            },
            Err(e) => self.push(Code::InvalidExpression, path, e.to_string()),
        }
    }

    fn source_name(&mut self, name: &str, path: &str) {
        if !self.doc.source_descriptions.iter().any(|s| s.name == name) {
            self.push(
                Code::UnknownSourceDescription,
                path,
                format!("source description `{name}` is not defined"),
            );
        }
    }

    fn workflow_ref(&mut self, id: &str, path: &str) {
        if expr::looks_like_expression(id) {
            match expr::parse(id) {
                Ok(Expression::SourceDescriptions { name, .. }) => self.source_name(&name, path),
                Ok(other) => self.push(
                    Code::InvalidExpression,
                    path,
                    format!("expected a workflowId or `$sourceDescriptions.<name>.<workflowId>`, not `{other}`"),
                ),
                Err(e) => self.push(Code::InvalidExpression, path, e.to_string()),
            }
        } else if self.doc.workflow(id).is_none() {
            self.push(
                Code::UnknownWorkflow,
                path,
                format!("workflow `{id}` is not defined in this document"),
            );
        }
    }

    fn parameters(&mut self, params: &[OrReusable<Parameter>], path: &str, operation: bool) {
        let mut seen = HashSet::new();
        for (i, p) in params.iter().enumerate() {
            let ppath = format!("{path}/{i}");
            let resolved = match p {
                OrReusable::Inline(param) => {
                    self.unknown_fields(&param.extensions, &ppath);
                    self.value(&param.value, &format!("{ppath}/value"));
                    Some(param)
                }
                OrReusable::Reusable(r) => {
                    if let Some(v) = &r.value {
                        self.value(v, &format!("{ppath}/value"));
                    }
                    self.reusable(r, ComponentKind::Parameters, &ppath)
                        .and_then(|name| {
                            self.doc
                                .components
                                .as_ref()
                                .and_then(|c| c.parameters.get(&name))
                        })
                }
            };
            let Some(param) = resolved else { continue };
            if operation && param.location.is_none() {
                self.push(
                    Code::MissingParameterLocation,
                    &ppath,
                    format!(
                        "parameter `{}` calls an operation but has no `in`",
                        param.name
                    ),
                );
            }
            if !seen.insert((param.name.clone(), param.location)) {
                self.push(
                    Code::DuplicateParameter,
                    ppath,
                    format!("parameter `{}` is listed more than once", param.name),
                );
            }
        }
    }

    /// Checks a Reusable Object and returns the component name it points to.
    fn reusable(&mut self, r: &Reusable, expected: ComponentKind, path: &str) -> Option<String> {
        self.unknown_fields(&r.extensions, path);
        let rpath = format!("{path}/reference");
        match expr::parse(&r.reference) {
            Ok(Expression::Components { kind, name }) => {
                if kind != expected {
                    self.push(
                        Code::WrongComponentType,
                        rpath,
                        format!(
                            "expected a reference to components/{}, found components/{}",
                            expected.as_str(),
                            kind.as_str()
                        ),
                    );
                    return None;
                }
                let exists = self.doc.components.as_ref().is_some_and(|c| match kind {
                    ComponentKind::Parameters => c.parameters.contains_key(&name),
                    ComponentKind::SuccessActions => c.success_actions.contains_key(&name),
                    ComponentKind::FailureActions => c.failure_actions.contains_key(&name),
                });
                if exists {
                    Some(name)
                } else {
                    self.push(
                        Code::UnknownComponent,
                        rpath,
                        format!("components/{}/{name} is not defined", kind.as_str()),
                    );
                    None
                }
            }
            Ok(other) => {
                self.push(
                    Code::WrongComponentType,
                    rpath,
                    format!("a reference must point into components, found `{other}`"),
                );
                None
            }
            Err(e) => {
                self.push(Code::InvalidExpression, rpath, e.to_string());
                None
            }
        }
    }

    fn success_action_or_ref(&mut self, a: &OrReusable<SuccessAction>, path: &str) {
        match a {
            OrReusable::Inline(action) => self.success_action(action, path),
            OrReusable::Reusable(r) => {
                self.reusable(r, ComponentKind::SuccessActions, path);
            }
        }
    }

    fn failure_action_or_ref(&mut self, a: &OrReusable<FailureAction>, path: &str) {
        match a {
            OrReusable::Inline(action) => self.failure_action(action, path),
            OrReusable::Reusable(r) => {
                self.reusable(r, ComponentKind::FailureActions, path);
            }
        }
    }

    fn success_action(&mut self, a: &SuccessAction, path: &str) {
        self.unknown_fields(&a.extensions, path);
        let is_goto = a.action_type == SuccessActionType::Goto;
        self.action_target(
            is_goto,
            "goto",
            a.step_id.as_deref(),
            a.workflow_id.as_deref(),
            path,
        );
        self.parameters(&a.parameters, &format!("{path}/parameters"), false);
        self.criteria(&a.criteria, &format!("{path}/criteria"));
    }

    fn failure_action(&mut self, a: &FailureAction, path: &str) {
        self.unknown_fields(&a.extensions, path);
        match a.action_type {
            FailureActionType::Goto => self.action_target(
                true,
                "goto",
                a.step_id.as_deref(),
                a.workflow_id.as_deref(),
                path,
            ),
            FailureActionType::End => self.action_target(
                false,
                "end",
                a.step_id.as_deref(),
                a.workflow_id.as_deref(),
                path,
            ),
            FailureActionType::Retry => {
                // retry may optionally name a step or workflow to run before retrying.
                if a.step_id.is_some() && a.workflow_id.is_some() {
                    self.push(
                        Code::InvalidAction,
                        path,
                        "stepId and workflowId are mutually exclusive",
                    );
                }
                self.target_exists(a.step_id.as_deref(), a.workflow_id.as_deref(), path);
            }
        }
        if a.action_type != FailureActionType::Retry {
            if a.retry_after.is_some() {
                self.push(
                    Code::RetryFieldsOnNonRetry,
                    format!("{path}/retryAfter"),
                    "retryAfter only applies to retry actions",
                );
            }
            if a.retry_limit.is_some() {
                self.push(
                    Code::RetryFieldsOnNonRetry,
                    format!("{path}/retryLimit"),
                    "retryLimit only applies to retry actions",
                );
            }
        }
        if a.retry_after.is_some_and(|s| s < 0.0 || !s.is_finite()) {
            self.push(
                Code::InvalidAction,
                format!("{path}/retryAfter"),
                "retryAfter must be a non-negative number",
            );
        }
        self.parameters(&a.parameters, &format!("{path}/parameters"), false);
        self.criteria(&a.criteria, &format!("{path}/criteria"));
    }

    fn action_target(
        &mut self,
        is_goto: bool,
        kind: &str,
        step_id: Option<&str>,
        workflow_id: Option<&str>,
        path: &str,
    ) {
        let count = usize::from(step_id.is_some()) + usize::from(workflow_id.is_some());
        if is_goto && count != 1 {
            self.push(
                Code::InvalidAction,
                path,
                "a goto action needs exactly one of stepId or workflowId",
            );
        } else if !is_goto && count != 0 {
            self.push(
                Code::InvalidAction,
                path,
                format!("an {kind} action must not have stepId or workflowId"),
            );
        }
        self.target_exists(step_id, workflow_id, path);
    }

    fn target_exists(&mut self, step_id: Option<&str>, workflow_id: Option<&str>, path: &str) {
        if let Some(step_id) = step_id {
            // Actions in components are checked without a workflow.
            if let Some(wf) = self.workflow
                && wf.step(step_id).is_none()
            {
                self.push(
                    Code::UnknownStep,
                    format!("{path}/stepId"),
                    format!("step `{step_id}` does not exist in this workflow"),
                );
            }
        }
        if let Some(workflow_id) = workflow_id {
            self.workflow_ref(workflow_id, &format!("{path}/workflowId"));
        }
    }

    fn criteria(&mut self, criteria: &[Criterion], path: &str) {
        for (i, c) in criteria.iter().enumerate() {
            let cpath = format!("{path}/{i}");
            self.unknown_fields(&c.extensions, &cpath);
            if let Some(ctx) = &c.context {
                self.expression(ctx, &format!("{cpath}/context"));
            }
            let is_simple = c
                .criterion_type
                .as_ref()
                .is_none_or(|t| t.name() == "simple");
            if is_simple {
                match crate::criteria::parse_simple(&c.condition) {
                    Ok(node) => self.condition_refs(&node, &format!("{cpath}/condition")),
                    Err(e) => self.push(
                        Code::InvalidCondition,
                        format!("{cpath}/condition"),
                        format!("cannot parse condition `{}`: {e}", c.condition),
                    ),
                }
            } else if let Err(e) = expr::parse_template(&c.condition) {
                self.push(
                    Code::InvalidExpression,
                    format!("{cpath}/condition"),
                    e.to_string(),
                );
            }
            if let Some(t) = &c.criterion_type {
                let name = t.name();
                if !matches!(name, "simple" | "regex" | "jsonpath" | "xpath") {
                    self.push(
                        Code::InvalidCriterion,
                        format!("{cpath}/type"),
                        format!("unknown criterion type `{name}`"),
                    );
                } else if name != "simple" && c.context.is_none() {
                    self.push(
                        Code::InvalidCriterion,
                        &cpath,
                        format!("a `{name}` criterion needs a context"),
                    );
                }
            }
        }
    }

    fn condition_refs(&mut self, node: &crate::criteria::Node, path: &str) {
        use crate::criteria::Node;
        match node {
            Node::Expr(e) => self.check_reference(e, path),
            Node::Lit(_) => {}
            Node::Prop(n, _) | Node::Index(n, _) | Node::Not(n) => self.condition_refs(n, path),
            Node::And(a, b) | Node::Or(a, b) | Node::Cmp(a, _, b) => {
                self.condition_refs(a, path);
                self.condition_refs(b, path);
            }
        }
    }

    fn outputs(&mut self, outputs: &indexmap::IndexMap<String, OutputValue>, path: &str) {
        for (name, value) in outputs {
            let opath = format!("{path}/{name}");
            if !is_output_name(name) {
                self.push(
                    Code::InvalidOutputName,
                    &opath,
                    format!("output name `{name}` must match ^[a-zA-Z0-9.\\-_]+$"),
                );
            }
            match value {
                OutputValue::Expression(e) => self.expression(e, &opath),
                OutputValue::Selector(s) => {
                    self.unknown_fields(&s.extensions, &opath);
                    self.expression(&s.context, &format!("{opath}/context"));
                }
            }
        }
    }

    /// A field that must hold a single runtime expression.
    fn expression(&mut self, s: &str, path: &str) {
        match expr::parse(s) {
            Ok(e) => self.check_reference(&e, path),
            Err(e) => self.push(Code::InvalidExpression, path, e.to_string()),
        }
    }

    /// Any value that may contain expressions in its strings.
    fn value(&mut self, value: &Value, path: &str) {
        match value {
            Value::String(s) => match expr::expressions_in(s) {
                Ok(list) => {
                    for e in &list {
                        self.check_reference(e, path);
                    }
                }
                Err(e) => self.push(Code::InvalidExpression, path, e.to_string()),
            },
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    self.value(item, &format!("{path}/{i}"));
                }
            }
            Value::Object(map) => {
                for (k, v) in map {
                    let key = k.replace('~', "~0").replace('/', "~1");
                    self.value(v, &format!("{path}/{key}"));
                }
            }
            _ => {}
        }
    }

    fn check_reference(&mut self, e: &Expression, path: &str) {
        match e {
            Expression::Steps {
                step_id, output, ..
            } => {
                let Some(wf) = self.workflow else { return };
                match wf.step(step_id) {
                    None => self.push(
                        Code::UnknownStepReference,
                        path,
                        format!(
                            "step `{step_id}` does not exist in workflow `{}`",
                            wf.workflow_id
                        ),
                    ),
                    Some(step) if !step.outputs.contains_key(output) => self.push(
                        Code::UnknownStepOutput,
                        path,
                        format!("step `{step_id}` has no output named `{output}`"),
                    ),
                    Some(_) => {}
                }
            }
            Expression::Inputs { name, .. } => {
                let Some(wf) = self.workflow else { return };
                let declared = wf
                    .inputs
                    .as_ref()
                    .and_then(|schema| schema.get("properties"))
                    .and_then(Value::as_object);
                if let Some(props) = declared
                    && !props.contains_key(name)
                {
                    self.push(
                        Code::UnknownInput,
                        path,
                        format!(
                            "input `{name}` is not declared in the inputs of workflow `{}`",
                            wf.workflow_id
                        ),
                    );
                }
            }
            Expression::Workflows {
                workflow_id,
                field,
                name,
                ..
            } => match self.doc.workflow(workflow_id) {
                None => self.push(
                    Code::UnknownWorkflow,
                    path,
                    format!("workflow `{workflow_id}` is not defined in this document"),
                ),
                Some(wf) if *field == WorkflowField::Outputs && !wf.outputs.contains_key(name) => {
                    self.push(
                        Code::UnknownWorkflowOutput,
                        path,
                        format!("workflow `{workflow_id}` has no output named `{name}`"),
                    )
                }
                Some(_) => {}
            },
            Expression::SourceDescriptions { name, .. } => self.source_name(name, path),
            _ => {}
        }
    }

    fn components(&mut self, c: &'a Components) {
        self.unknown_fields(&c.extensions, "/components");
        for (name, p) in &c.parameters {
            let path = format!("/components/parameters/{name}");
            self.unknown_fields(&p.extensions, &path);
            self.value(&p.value, &format!("{path}/value"));
        }
        for (name, a) in &c.success_actions {
            self.success_action(a, &format!("/components/successActions/{name}"));
        }
        for (name, a) in &c.failure_actions {
            self.failure_action(a, &format!("/components/failureActions/{name}"));
        }
    }
}
