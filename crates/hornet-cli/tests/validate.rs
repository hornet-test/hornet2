use std::path::Path;
use std::process::Command;

fn case(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance/validate")
        .join(name)
        .display()
        .to_string()
}

fn hornet(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_hornet"))
        .args(args)
        .output()
        .expect("run hornet")
}

#[test]
fn valid_file_exits_zero() {
    let out = hornet(&["validate", &case("valid-petstore.yaml")]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains(": ok"));
}

#[test]
fn errors_exit_non_zero() {
    let out = hornet(&["validate", &case("invalid-duplicate-step-id.yaml")]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("duplicate-step-id"));
}

#[test]
fn warnings_pass_unless_strict() {
    let file = case("warn-unknown-field.yaml");
    assert!(hornet(&["validate", &file]).status.success());
    assert_eq!(
        hornet(&["validate", "--strict", &file]).status.code(),
        Some(1)
    );
}

#[test]
fn json_output_is_machine_readable() {
    let out = hornet(&[
        "validate",
        "--format",
        "json",
        &case("invalid-dotted-body-expression.yaml"),
    ]);
    let reports: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reports[0]["diagnostics"][0]["code"], "invalid-expression");
}

#[test]
fn missing_file_is_an_error() {
    let out = hornet(&["validate", "does-not-exist.yaml"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("cannot read"));
}
