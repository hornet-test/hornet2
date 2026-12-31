//! Small naming helpers shared by the importer's models and generators.

use reqwest::Url;

/// Splits a name into lower-case ASCII words, also at camelCase boundaries.
pub(crate) fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in s.chars() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(c.to_ascii_lowercase());
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Turns the last word of a name into its singular form, best effort.
pub(crate) fn singularize_last(words: &mut [String]) {
    let Some(last) = words.last_mut() else {
        return;
    };
    let s = last.as_str();
    *last = if s.ends_with("ies") && s.len() > 3 {
        format!("{}y", &s[..s.len() - 3])
    } else if s.ends_with("sses")
        || s.ends_with("shes")
        || s.ends_with("ches")
        || s.ends_with("xes")
        || s.ends_with("zes")
        || s.ends_with("aliases")
        || (s.ends_with("uses") && !s.ends_with("ouses") && !s.ends_with("auses"))
    {
        s[..s.len() - 2].to_string()
    } else if s.ends_with('s')
        && !s.ends_with("ss")
        && !s.ends_with("us")
        && !s.ends_with("is")
        && s.len() > 1
    {
        s[..s.len() - 1].to_string()
    } else {
        s.to_string()
    };
}

pub(crate) fn camel(words: &[String]) -> String {
    let mut out = String::new();
    for (idx, word) in words.iter().enumerate() {
        if idx == 0 {
            out.push_str(word);
        } else if let Some(first) = word.chars().next() {
            out.push(first.to_ascii_uppercase());
            out.extend(word.chars().skip(1));
        }
    }
    out
}

/// Singularised camel-case context from a key or path segment, e.g. `pets`
/// and `pet_items` become `pet` and `petItem`.
pub(crate) fn context_key(key: &str) -> Option<String> {
    let mut parts = words(key);
    if parts.is_empty() {
        return None;
    }
    singularize_last(&mut parts);
    Some(camel(&parts))
}

pub(crate) fn sanitize(raw: &str, fallback: &str) -> String {
    let out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let out = out.trim_matches('_');
    if out.is_empty() {
        fallback.into()
    } else if out.starts_with(|c: char| c.is_ascii_digit()) {
        format!("{fallback}_{out}")
    } else {
        out.into()
    }
}

pub(crate) fn sanitize_output(raw: &str) -> String {
    let out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let out = out.trim_matches('_');
    if out.is_empty() {
        "value".into()
    } else {
        out.into()
    }
}

pub(crate) fn kebab(s: &str) -> String {
    let w = words(s);
    if w.is_empty() {
        "step".into()
    } else {
        w.join("-")
    }
}

pub(crate) fn origin_slug(origin: &str) -> String {
    let host = Url::parse(origin)
        .ok()
        .and_then(|u| {
            let h = u.host_str()?.to_string();
            Some(match u.port() {
                Some(p) => format!("{h}_{p}"),
                None => h,
            })
        })
        .unwrap_or_else(|| origin.to_string());
    let s: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_matches('_');
    if s.is_empty() { "api".into() } else { s.into() }
}
