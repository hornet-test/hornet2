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
must pass, whether it must report an evaluation error and, for some failures,
which values the failure must show (`actual`). Covers `simple`,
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
in which steps ran (`attempts`, to check retries and jumps), the `traces` whose ids steps must
report, text that a failed
step must report (`reasons`), and the workflow outputs. Responses are checked
against the OpenAPI schemas; with `noAdditionalProperties: true` they may have no
undeclared properties. Exchanges with the same request are answered in order. An input whose
value is `MOCK` is replaced by the mock server's URL.
Sources resolve relative to the case file; every server URL is replaced by
the mock server's.

## import/

One labelled HAR case per `*.yaml`; the capture is named by `har` (fixtures
live in `captures/`). Optional fields are `origins`, `openapi` (relative to
`conformance/import/`), `workflowId` and `keepPages`. `expect` gives the exact `steps`
count, `dependencies` as `{consumer, producer, output}`, the ordered `inputs`,
and `forbidden` strings that must not appear in any output (Arazzo, generated
OpenAPI, warnings). Optional checks are `warnings_contain`, `skipped` reason
counts, `steps` and `cookieJar` (the workflow declares `x-cookie-jar: true`;
false when left out) and `headersFromCookies` (parameters with `x-from-cookie`). The test reports dependency precision and recall over the
whole set and fails unless every case matches exactly, `validate` reports zero
findings and the output is deterministic:
`cargo test -p hornet-core --test import`.
Use `expect.error` for cases that must fail safely before producing documents.

## accuracy/

Realistic API flows for measuring how well `import har` finds which request
values came from earlier responses. Unlike `import/`, a flow may contain links
the importer misses: the test counts them and fails only when precision or
recall over all flows falls below the floors in
`crates/hornet-core/tests/accuracy.rs`.

Each file is a list of exchanges. A request value written `${1#/items/0/id}`
came from that place in the response of exchange 1 (counted from 0),
`${0 header ETag}` from a response header; `|` separates sources that are
equally right. Every other value was the client's own, so linking it is an
error, even when an earlier response happens to contain it. A name a person
chose, such as a repository's owner and name, is the client's own even when a
list showed it: its position there changes. Label what the client did, not what the importer can do. Leave out values that are only part
of a longer string (an id inside a `Location` URL), because runtime
expressions cannot cut strings.

Write a new flow and measure it before changing a rule: flows a rule was tuned
on say little about traffic nobody has seen.

```bash
cargo test -p hornet-core --test accuracy -- --nocapture   # lists misses
```

## Running

```bash
cargo test -p hornet-core --test conformance
```
