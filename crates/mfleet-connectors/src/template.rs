//! Connector values with references such as `${secret:github.token}`.
//!
//! A reference is `${<namespace>:<key>}`. The namespace says where the value
//! comes from; only `secret` exists so far. `$$` stands for a literal `$`, so
//! `$${` writes a literal `${`. Any other `$` is kept as is.

use std::fmt;

use anyhow::{Result, bail, ensure};

/// A parsed value. It displays as the text written in the file, so printing it
/// never shows a resolved secret.
#[derive(Debug)]
pub struct Template {
    raw: String,
    parts: Vec<Part>,
}

#[derive(Debug, PartialEq)]
enum Part {
    Text(String),
    Secret(String),
}

impl Template {
    pub fn parse(raw: &str) -> Result<Self> {
        let mut parts = Vec::new();
        let mut text = String::new();
        let mut rest = raw;
        while let Some(index) = rest.find('$') {
            text.push_str(&rest[..index]);
            rest = &rest[index..];
            if let Some(after) = rest.strip_prefix("$$") {
                text.push('$');
                rest = after;
            } else if let Some(after) = rest.strip_prefix("${") {
                let Some((reference, after)) = after.split_once('}') else {
                    bail!("unclosed reference; write $${{ for a literal ${{");
                };
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                parts.push(parse_reference(reference)?);
                rest = after;
            } else {
                text.push('$');
                rest = &rest[1..];
            }
        }
        text.push_str(rest);
        if !text.is_empty() {
            parts.push(Part::Text(text));
        }
        Ok(Self {
            raw: raw.to_owned(),
            parts,
        })
    }

    /// Returns the text before the first reference.
    pub fn literal_prefix(&self) -> &str {
        match self.parts.first() {
            Some(Part::Text(text)) => text,
            _ => "",
        }
    }

    /// Returns the value when it contains no references.
    pub fn as_literal(&self) -> Option<String> {
        let mut value = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) => value.push_str(text),
                Part::Secret(_) => return None,
            }
        }
        Some(value)
    }

    /// Returns the key when the value is exactly one `${secret:...}` reference.
    pub fn as_secret(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [Part::Secret(key)] => Some(key),
            _ => None,
        }
    }

    /// Builds the value, calling `secret` for each `${secret:...}` key.
    pub fn render(&self, secret: &mut impl FnMut(&str) -> Result<String>) -> Result<String> {
        let mut value = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) => value.push_str(text),
                Part::Secret(key) => value.push_str(&secret(key)?),
            }
        }
        Ok(value)
    }
}

impl fmt::Display for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

fn parse_reference(reference: &str) -> Result<Part> {
    let Some((namespace, key)) = reference.split_once(':') else {
        bail!("reference ${{{reference}}} needs a namespace, as in ${{secret:{reference}}}");
    };
    match namespace {
        "secret" => {
            ensure!(
                key.split('.').all(|segment| !segment.is_empty()),
                "invalid secret key {key:?} in ${{{reference}}}"
            );
            Ok(Part::Secret(key.to_owned()))
        }
        _ => bail!(
            "unknown reference namespace {namespace:?} in ${{{reference}}}; supported: secret"
        ),
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;

    fn render(raw: &str) -> Result<String> {
        Template::parse(raw)?.render(&mut |key| match key {
            "github.token" => Ok("ghp_x".into()),
            "a" => Ok("A".into()),
            _ => Err(anyhow!("secret {key:?} not found")),
        })
    }

    #[test]
    fn literal_text_needs_no_secrets() {
        let template = Template::parse("https://example.com/$path").unwrap();
        assert_eq!(template.as_literal().unwrap(), "https://example.com/$path");
        assert_eq!(
            template
                .render(&mut |_| -> Result<String> { unreachable!() })
                .unwrap(),
            "https://example.com/$path"
        );
    }

    #[test]
    fn replaces_secret_references() {
        assert_eq!(
            render("Bearer ${secret:github.token}").unwrap(),
            "Bearer ghp_x"
        );
        assert_eq!(
            render("${secret:a}-${secret:a}${secret:a}").unwrap(),
            "A-AA"
        );
        assert!(
            Template::parse("x${secret:a}")
                .unwrap()
                .as_literal()
                .is_none()
        );
    }

    #[test]
    fn as_secret_needs_exactly_one_reference() {
        let key = |raw| Template::parse(raw).unwrap().as_secret().map(str::to_owned);
        assert_eq!(key("${secret:a.b}").as_deref(), Some("a.b"));
        for raw in [
            "",
            "x",
            "x${secret:a}",
            "${secret:a} ",
            "${secret:a}${secret:a}",
        ] {
            assert_eq!(key(raw), None, "{raw}");
        }
    }

    #[test]
    fn display_keeps_the_written_text() {
        let raw = "Bearer ${secret:github.token} $${x}";
        assert_eq!(Template::parse(raw).unwrap().to_string(), raw);
    }

    #[test]
    fn double_dollar_is_a_literal_dollar() {
        assert_eq!(render("$${secret:a}").unwrap(), "${secret:a}");
        assert_eq!(render("$$$${secret:a}").unwrap(), "$${secret:a}");
        assert_eq!(render("$$${secret:a}").unwrap(), "$A");
        assert_eq!(render("a$$b$").unwrap(), "a$b$");
    }

    #[test]
    fn missing_secret_errors_pass_through() {
        assert_eq!(
            render("${secret:nope}").unwrap_err().to_string(),
            "secret \"nope\" not found"
        );
    }

    #[test]
    fn rejects_unknown_namespaces_and_bad_references() {
        for (raw, expected) in [
            (
                "https://foo.${var:domain}",
                "unknown reference namespace \"var\"",
            ),
            ("${env:HOME}", "unknown reference namespace \"env\""),
            ("${github.token}", "needs a namespace"),
            ("${secret:}", "invalid secret key"),
            ("${secret:a..b}", "invalid secret key"),
            ("${secret:a.}", "invalid secret key"),
            ("Bearer ${secret:a", "unclosed reference"),
        ] {
            let error = Template::parse(raw).unwrap_err().to_string();
            assert!(error.contains(expected), "{raw}: {error}");
        }
    }

    #[test]
    fn literal_prefix_stops_at_the_first_reference() {
        assert_eq!(
            Template::parse("https://${secret:a}/x")
                .unwrap()
                .literal_prefix(),
            "https://"
        );
        assert_eq!(
            Template::parse("${secret:a}://").unwrap().literal_prefix(),
            ""
        );
        assert_eq!(Template::parse("").unwrap().literal_prefix(), "");
    }

    #[test]
    fn splits_text_and_references() {
        assert_eq!(
            Template::parse("a${secret:b}c").unwrap().parts,
            [
                Part::Text("a".into()),
                Part::Secret("b".into()),
                Part::Text("c".into())
            ]
        );
    }
}
