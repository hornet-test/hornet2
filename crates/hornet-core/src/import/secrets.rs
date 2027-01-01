//! Recognising secret-like names and values in captured traffic.
//!
//! One predicate ([`secret_name`]) is shared by headers, query parameters
//! and body fields so that a name such as `passphrase` or `X-Session` is
//! treated the same wherever it appears.

use std::collections::HashSet;

use serde_json::Value;

use super::capture::{BodyKind, RawStep};

fn normalize_name(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whether `name` looks like it holds a credential, used for headers, query
/// parameters, form fields and JSON property names alike.
pub(crate) fn secret_name(name: &str) -> bool {
    let n = normalize_name(name);
    if n.is_empty() {
        return false;
    }
    if matches!(
        n.as_str(),
        "key"
            | "sig"
            | "auth"
            | "authorization"
            | "cookie"
            | "pwd"
            | "otp"
            | "jwt"
            | "secret"
            | "session"
            | "sessionid"
            | "xsession"
            | "passphrase"
            | "privatekey"
            | "accesskey"
    ) {
        return true;
    }
    if n.ends_with("auth") {
        return true;
    }
    [
        "apikey",
        "token",
        "secret",
        "password",
        "passwd",
        "passphrase",
        "privatekey",
        "accesskey",
        "credential",
        "session",
        "signature",
        "csrf",
        "xsrf",
        "otp",
        "jwt",
    ]
    .iter()
    .any(|word| n.contains(word))
}

/// Whether `name` holds a password, as opposed to another credential.
pub(crate) fn password_name(name: &str) -> bool {
    let n = normalize_name(name);
    n == "pwd"
        || ["password", "passwd", "passphrase"]
            .iter()
            .any(|w| n.contains(w))
}

/// Whether `name`, sent next to a password, says who logs in.
pub(crate) fn login_name(name: &str) -> bool {
    let n = normalize_name(name);
    matches!(
        n.as_str(),
        "user" | "account" | "accountname" | "identifier" | "identity" | "mail"
    ) || [
        "username",
        "userid",
        "login",
        "loginid",
        "loginname",
        "email",
        "emailaddress",
    ]
    .iter()
    .any(|w| n.ends_with(w))
}

/// Splits an `Authorization` value into its scheme text and credential for
/// any `<scheme> <credential>` pair except `Basic`. The scheme itself is
/// kept in the generated header, so `Token abc` stays `Token {$steps...}`.
pub(crate) fn auth_token<'a>(name: &'a str, value: &'a str) -> Option<(&'a str, &'a str)> {
    if !name.eq_ignore_ascii_case("authorization") {
        return None;
    }
    let value = value.trim();
    let (scheme, rest) = value.split_once(|c: char| c.is_whitespace())?;
    let credential = rest.trim();
    if scheme.is_empty()
        || credential.is_empty()
        || scheme.eq_ignore_ascii_case("basic")
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    Some((scheme, credential))
}

fn json_mentions_secret_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(name, child)| secret_name(name) || json_mentions_secret_key(child)),
        Value::Array(items) => items.iter().any(json_mentions_secret_key),
        Value::String(text) => mentions_secret_key(text),
        _ => false,
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// Looks for key-like names in structured text (JSON, XML tags or
/// attributes, form/query pairs, `key: value` lines) and reports whether any
/// of them is secret-like.
pub(crate) fn mentions_secret_key(text: &str) -> bool {
    let trimmed = text.trim();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && matches!(value, Value::Object(_) | Value::Array(_))
    {
        return json_mentions_secret_key(&value);
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        let token = &trimmed[start..i];
        if !secret_name(token) {
            continue;
        }
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        // A tag name: `<password>` or `</password>`.
        let is_tag = (start > 0 && bytes[start - 1] == b'<')
            || (start > 1 && bytes[start - 2] == b'<' && bytes[start - 1] == b'/');
        // A field name: `password=x` or `"password": x` (possibly quoted).
        let mut k = j;
        if matches!(bytes.get(k), Some(b'"') | Some(b'\'')) {
            k += 1;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
        }
        let is_field = matches!(bytes.get(k), Some(b'=') | Some(b':'));
        if is_tag || is_field {
            return true;
        }
    }
    false
}

fn walk_json_secret_values(value: &Value, inherited: bool, out: &mut HashSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                walk_json_secret_values(child, inherited || secret_name(key), out);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_json_secret_values(item, inherited, out);
            }
        }
        Value::String(text) if inherited && !text.is_empty() => {
            out.insert(text.clone());
        }
        Value::Number(number) if inherited => {
            out.insert(number.to_string());
        }
        _ => {}
    }
}

/// Every captured value that must never be written to the output files.
pub(crate) fn collect_secret_values(steps: &[RawStep]) -> HashSet<String> {
    let mut values = HashSet::new();
    for step in steps {
        for (name, value) in &step.query {
            if secret_name(name) && !value.is_empty() {
                values.insert(value.clone());
            }
        }
        for (name, value) in &step.headers {
            if let Some((_, credential)) = auth_token(name, value) {
                if !credential.is_empty() {
                    values.insert(credential.to_string());
                }
            } else if secret_name(name) && !value.is_empty() {
                values.insert(value.clone());
            }
        }
        for (_, value) in &step.cookies {
            if !value.is_empty() {
                values.insert(value.clone());
            }
        }
        match &step.body {
            BodyKind::Json(value) => walk_json_secret_values(value, false, &mut values),
            BodyKind::Form(pairs) => {
                for (name, value) in pairs {
                    if secret_name(name) && !value.is_empty() {
                        values.insert(value.clone());
                    }
                }
            }
            BodyKind::Text(text) if mentions_secret_key(text) => {
                values.insert(text.clone());
            }
            _ => {}
        }
    }
    values
}

fn collect_json_field_names(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::Object(map) => {
            for (name, child) in map {
                out.insert(name.clone());
                collect_json_field_names(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_json_field_names(item, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn collect_structural_names(steps: &[RawStep]) -> HashSet<String> {
    let mut names = HashSet::new();
    for step in steps {
        names.extend(
            step.decoded_segments
                .iter()
                .filter(|s| !s.is_empty())
                .cloned(),
        );
        names.extend(step.query.iter().map(|(name, _)| name.clone()));
        names.extend(step.headers.iter().map(|(name, _)| name.clone()));
        names.extend(step.cookies.iter().map(|(name, _)| name.clone()));
        match &step.body {
            BodyKind::Json(value) => collect_json_field_names(value, &mut names),
            BodyKind::Form(fields) => names.extend(fields.iter().map(|(name, _)| name.clone())),
            _ => {}
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names_cover_the_shared_list() {
        for name in [
            "Authorization",
            "X-API-Key",
            "X-Session",
            "passphrase",
            "private_key",
            "accessKey",
            "otp",
            "jwt",
            "password",
            "confirm_password",
            "_csrf",
            "X-XSRF-TOKEN",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in ["username", "page", "content-type", "accept"] {
            assert!(!secret_name(name), "{name}");
        }
    }

    #[test]
    fn login_names_cover_common_forms() {
        for name in [
            "user_name",
            "j_username",
            "user[email]",
            "loginId",
            "identity",
            "user",
        ] {
            assert!(login_name(name), "{name}");
        }
        for name in [
            "name",
            "id",
            "first_name",
            "last_login_at",
            "email_verified",
            "user_type",
        ] {
            assert!(!login_name(name), "{name}");
        }
        assert!(password_name("new_password") && !password_name("client_secret"));
    }

    #[test]
    fn splits_authorization_schemes_except_basic() {
        assert_eq!(
            auth_token("Authorization", "Bearer abc"),
            Some(("Bearer", "abc"))
        );
        assert_eq!(
            auth_token("Authorization", "Token xyz"),
            Some(("Token", "xyz"))
        );
        assert_eq!(
            auth_token("Authorization", "ApiKey 123"),
            Some(("ApiKey", "123"))
        );
        assert_eq!(auth_token("Authorization", "Basic YWJj"), None);
        assert_eq!(auth_token("Authorization", "Bearer"), None);
    }

    #[test]
    fn detects_secret_keys_in_structured_text() {
        assert!(mentions_secret_key(r#"{"user":"al","password":"x"}"#));
        assert!(mentions_secret_key("<user><password>x</password></user>"));
        assert!(mentions_secret_key("<user password=\"x\"/>"));
        assert!(mentions_secret_key("user=al&password=x"));
        assert!(!mentions_secret_key("<user><name>al</name></user>"));
        assert!(!mentions_secret_key("a plain sentence"));
    }
}
