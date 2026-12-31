# conformance

Spec cases that hornet must pass. Each case is plain data, so a case can be
written before the code that makes it pass, and the same files can be run
against other Arazzo tools.

## validate/

One Arazzo description per file. Lines `# expect: <code>` at the top list the
findings `hornet validate` must report, one line per finding (codes repeat
when a finding repeats). A file with no `expect` line must produce no
findings at all, warnings included.

File name prefixes are for people: `valid-`, `invalid-` (errors) and
`warn-` (warnings only).

## expressions.yaml

Runtime expressions that must parse (and print back unchanged), expressions
that must be rejected, and strings with embedded `{$...}` expressions.

## criteria.yaml

Criterion Objects evaluated against one set of runtime data (status code,
inputs, step outputs, response headers and body). Each case says whether it
must pass and whether it must report an evaluation error. Covers `simple`,
`regex` and `jsonpath`; `xpath` must fail with an error until it is supported.

## resolve/

How step targets (`operationId`, qualified `$sourceDescriptions.<name>.<id>`
and `operationPath`) resolve to an operation in the OpenAPI sources next to
`cases.yaml`. Each case gives the expected source, method, path template and
server URL, or the kind of error resolution must fail with.

## run/

One workflow run per file: an Arazzo description (`arazzo`), the workflow
and inputs to run, the HTTP exchanges a mock server answers (`exchanges`,
each request must arrive exactly once) and the expected result: whether the
workflow passed, which steps passed (their last run), optionally the order
in which steps ran (`attempts`, to check retries and jumps), and the
workflow outputs. Exchanges with the same request are answered in order. An input whose
value is `MOCK` is replaced by the mock server's URL.
Sources resolve relative to the case file; every server URL is replaced by
the mock server's.

## import/

One labelled HAR case per `*.yaml`; the capture is named by `har` (fixtures
live in `captures/`). Optional fields are `origins`, `openapi` (relative to
`conformance/import/`) and `workflowId`. `expect` gives the exact `steps`
count, `dependencies` as `{consumer, producer, output}`, the ordered `inputs`,
and `forbidden` strings that must not appear in any output (Arazzo, generated
OpenAPI, warnings). Optional checks are `warnings_contain`, `skipped` reason
counts, `steps` and `cookieJar` (the workflow declares `x-cookie-jar: true`;
false when left out) and `headersFromCookies` (parameters with `x-from-cookie`). The test reports dependency precision and recall over the
whole set and fails unless every case matches exactly, `validate` reports zero
findings and the output is deterministic:
`cargo test -p hornet-core --test import`.
Use `expect.error` for cases that must fail safely before producing documents.

## Running

```bash
cargo test -p hornet-core --test conformance
```
