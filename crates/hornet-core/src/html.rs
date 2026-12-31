//! Reading attribute values out of HTML pages, such as the CSRF token a
//! login form carries. [`select`] evaluates the small part of XPath that
//! addresses attributes; anything else is an error, never a wrong answer.

use std::sync::LazyLock;

use regex::Regex;

pub(crate) struct Tag {
    pub name: String,
    pub attrs: Vec<(String, String)>,
}

impl Tag {
    pub(crate) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The start tags of an HTML document in document order, with names in lower
/// case. Comments and the text of `script` and `style` are skipped.
pub(crate) fn tags(src: &str) -> Vec<Tag> {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s)<!--.*?-->|<([A-Za-z][^\s/>]*)((?:[^>"']|"[^"]*"|'[^']*')*)>"#).unwrap()
    });
    static ATTR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"([^\s"'<>/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'<>]+)))?"#).unwrap()
    });
    static RAW_END: LazyLock<[Regex; 2]> =
        LazyLock::new(|| ["(?i)</script", "(?i)</style"].map(|re| Regex::new(re).unwrap()));
    let (mut out, mut at) = (Vec::new(), 0);
    while let Some(c) = TOKEN.captures_at(src, at) {
        at = c.get(0).unwrap().end();
        let Some(name) = c.get(1) else { continue };
        let name = name.as_str().to_ascii_lowercase();
        let mut attrs: Vec<(String, String)> = Vec::new();
        for a in ATTR.captures_iter(&c[2]) {
            let key = a[1].to_ascii_lowercase();
            let value = a.get(2).or(a.get(3)).or(a.get(4));
            if !attrs.iter().any(|(k, _)| *k == key) {
                attrs.push((key, value.map(|v| unescape(v.as_str())).unwrap_or_default()));
            }
        }
        let raw = match name.as_str() {
            "script" => Some(&RAW_END[0]),
            "style" => Some(&RAW_END[1]),
            _ => None,
        };
        if let Some(end) = raw {
            at = end.find_at(src, at).map_or(src.len(), |m| m.start());
        }
        out.push(Tag { name, attrs });
    }
    out
}

fn unescape(s: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&(?:#(\d+)|#[xX]([0-9A-Fa-f]+)|(\w+));").unwrap());
    ENTITY
        .replace_all(s, |c: &regex::Captures| {
            let code = match (c.get(1), c.get(2)) {
                (Some(d), _) => d.as_str().parse().ok(),
                (_, Some(h)) => u32::from_str_radix(h.as_str(), 16).ok(),
                _ => match &c[3] {
                    "amp" => Some('&' as u32),
                    "lt" => Some('<' as u32),
                    "gt" => Some('>' as u32),
                    "quot" => Some('"' as u32),
                    "apos" => Some('\'' as u32),
                    _ => None,
                },
            };
            code.and_then(char::from_u32)
                .map_or_else(|| c[0].to_string(), String::from)
        })
        .into_owned()
}

/// Evaluates `//tag[@name='value']/@attribute` (any number of attribute
/// predicates, `*` for any tag), or the same in `(...)[n]`, on an HTML page.
pub(crate) fn select(src: &str, xpath: &str) -> Result<Vec<String>, String> {
    static NTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\((.*)\)\s*\[\s*([1-9]\d*)\s*\]$").unwrap());
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"^//(\*|[A-Za-z][\w-]*)((?:\[@[\w:-]+\s*=\s*(?:'[^']*'|"[^"]*")\])*)/@([\w:-]+)$"#,
        )
        .unwrap()
    });
    static PREDICATE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\[@([\w:-]+)\s*=\s*(?:'([^']*)'|"([^"]*)")\]"#).unwrap());
    let xpath = xpath.trim();
    let (path, nth) = match NTH.captures(xpath) {
        Some(c) => (
            c.get(1).unwrap().as_str().trim(),
            Some(c[2].parse::<usize>().map_err(|e| e.to_string())?),
        ),
        None => (xpath, None),
    };
    let c = PATH.captures(path).ok_or_else(|| {
        format!(
            "XPath `{xpath}` is not supported yet; only attribute paths such as `//input[@name='csrf']/@value` are"
        )
    })?;
    let predicates: Vec<(&str, &str)> = PREDICATE
        .captures_iter(c.get(2).unwrap().as_str())
        .map(|p| {
            let value = p.get(2).or(p.get(3)).unwrap().as_str();
            (p.get(1).unwrap().as_str(), value)
        })
        .collect();
    let found = tags(src)
        .into_iter()
        .filter(|t| &c[1] == "*" || t.name == c[1])
        .filter(|t| predicates.iter().all(|(n, v)| t.attr(n) == Some(v)))
        .filter_map(|t| t.attr(&c[3]).map(str::to_string));
    Ok(match nth {
        Some(n) => found.skip(n - 1).take(1).collect(),
        None => found.collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<!DOCTYPE html><!-- <input name="t" value="comment"> -->
<META content='m&amp;1' name=csrf-token><script>"<input name='t' value='js'>"</script>
<form title="a > b"><INPUT type=hidden name="t" value="one&#x2B;&#61;"/><input name=t value=two disabled></form>"#;

    #[test]
    fn selects_attributes() {
        let get = |x: &str| select(PAGE, x).unwrap();
        assert_eq!(get("//meta[@name='csrf-token']/@content"), ["m&1"]);
        assert_eq!(get("//input[@name=\"t\"]/@value"), ["one+=", "two"]);
        assert_eq!(get("(//input[@name='t']/@value)[2]"), ["two"]);
        assert_eq!(get("//*[@name='t'][@type='hidden']/@value"), ["one+="]);
        assert_eq!(get("//form/@title"), ["a > b"]);
        assert!(get("(//input/@value)[3]").is_empty());
    }

    #[test]
    fn rejects_other_xpath() {
        for x in [
            "/html",
            "//a",
            "//a/text()",
            "//a[1]/@href",
            "//a[@x='1' or @y='2']/@href",
        ] {
            assert!(
                select(PAGE, x).unwrap_err().contains("not supported"),
                "{x}"
            );
        }
    }
}
