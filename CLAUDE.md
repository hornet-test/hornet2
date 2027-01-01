# CLAUDE.md

hornet2 is being rebuilt (2027 plan) as a single-binary Rust runner for
[Arazzo](https://spec.openapis.org/arazzo/latest.html) workflows: run them as
API tests in CI, generate them from captured traffic, and reuse them for load
tests. The pre-rebuild code (web UI, editor, k6 converter, LSP) is frozen in
git history and the `v0.1-legacy` tag; do not port it back.

## Layout

```
crates/hornet-core/   library: model, loader, validate, expr (runtime expressions), pointer,
                      schema (responses against OpenAPI schemas),
                      runtime (evaluating expressions), criteria (successCriteria),
                      import (HAR -> Arazzo/OpenAPI, dependency inference),
                      har (writing HAR, masking), record (recording proxy),
                      load (repeated runs), profile (stages), mix (captured ratios),
                      threshold, trace (traceparent), timing (phases of a request), otlp (runs as OpenTelemetry spans)
crates/hornet-cli/    the `hornet` binary (clap): validate, run, load, import har, record
conformance/          spec cases shared by tests; see conformance/README.md
                      (import/ holds labelled HAR captures, accuracy/
                      flows that measure dependency inference)
```

## Commands

```bash
cargo build
cargo test --workspace                      # unit, CLI and conformance tests
cargo test -p hornet-core --test conformance
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo run -- validate conformance/validate/valid-petstore.yaml
```

## Rules

- Spec first: add or change a case in `conformance/` before the code that makes
  it pass. Cite the Arazzo 1.1.0 section in the case's comment when it helps.
- Keep PRs under about 500 changed lines; split larger work.
- Validation findings use a stable `Code` (kebab-case). Add a conformance case
  for every new code.
- Runtime expressions follow the spec ABNF exactly; be helpful in error messages
  (for example, suggest `$response.body#/id` for `$response.body.id`) but do not
  accept non-spec syntax.
- Stay compatible with files written for Redocly Respect: `x-` extensions such
  as `x-security` and `x-operation` must not produce findings.
- Track plans in GitHub Issues and milestones, not in files in this repository.
- Commit messages use Conventional Commits (`feat:`, `fix:`, `docs:` ...).
