//! What a language server may show an agent: locations inside its workspace.
//! A server follows imports, includes and links on its own, so any reply can
//! name a file outside it. Locations outside are dropped and `file:` links in
//! text are withheld; a reply only reports how many were.
//!
//! The caller owns containment: a [`Scope`] asks it whether a local path
//! names an existing file inside the workspace once links resolve.
use serde_json::Value;
use std::path::Path;

/// The scheme, matched without regard to case and with any number of slashes
/// after it (`file:/x`, `FILE:///x`): URL parsing accepts every spelling.
const FILE_SCHEME: &str = "file:";
/// What replaces a withheld reference.
const WITHHELD: &str = "<outside workspace>";

fn names_file_scheme(reference: &str) -> bool {
    reference
        .get(..FILE_SCHEME.len())
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(FILE_SCHEME))
}

/// An LSP range: exactly `start` and `end`, each exactly a non-negative
/// `line` and `character`.
fn range_shape(range: &Value) -> bool {
    let position = |value: Option<&Value>| {
        value.and_then(Value::as_object).is_some_and(|position| {
            position.len() == 2
                && ["line", "character"]
                    .iter()
                    .all(|key| position.get(*key).is_some_and(Value::is_u64))
        })
    };
    range.as_object().is_some_and(|range| {
        range.len() == 2 && position(range.get("start")) && position(range.get("end"))
    })
}

/// One workspace's view of language-server replies.
pub struct Scope<F> {
    inside: F,
}

impl<F> std::fmt::Debug for Scope<F> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Scope").finish_non_exhaustive()
    }
}

impl<F: Fn(&Path) -> bool> Scope<F> {
    /// `inside` answers whether a local path names an existing file inside
    /// the workspace once links resolve.
    pub fn new(inside: F) -> Self {
        Self { inside }
    }

    /// Whether `uri` names a local file the workspace contains.
    pub fn contains(&self, uri: &str) -> bool {
        url::Url::parse(uri)
            .ok()
            .and_then(|uri| uri.to_file_path().ok())
            .is_some_and(|path| (self.inside)(&path))
    }

    /// Withhold every `file:` reference in `text` outside the workspace.
    /// Returns how many were withheld.
    fn redact(&self, text: &mut String) -> usize {
        // ASCII lowering keeps every byte offset, so matches index `text` too.
        let lowered = text.to_ascii_lowercase();
        if !lowered.contains(FILE_SCHEME) {
            return 0;
        }
        let mut withheld = 0;
        let mut kept = String::with_capacity(text.len());
        let mut consumed = 0;
        while let Some(found) = lowered[consumed..].find(FILE_SCHEME) {
            let start = consumed + found;
            kept.push_str(&text[consumed..start]);
            let candidate = &text[start..];
            let end = candidate
                .find(|c: char| c.is_whitespace() || "()[]<>\"'`|".contains(c))
                .unwrap_or(candidate.len());
            let reference = &candidate[..end];
            // `profile:` continues another scheme; a bare `file:` names nothing.
            let scheme_continues = kept.chars().next_back().is_some_and(|previous| {
                previous.is_ascii_alphanumeric() || "+-.".contains(previous)
            });
            if scheme_continues || reference.len() == FILE_SCHEME.len() || self.contains(reference)
            {
                kept.push_str(reference);
            } else {
                kept.push_str(WITHHELD);
                withheld += 1;
            }
            consumed = start + end;
        }
        kept.push_str(&text[consumed..]);
        *text = kept;
        withheld
    }

    /// Withhold outside references in every string `value` contains.
    pub fn redact_strings(&self, value: &mut Value) -> usize {
        match value {
            Value::String(text) => self.redact(text),
            Value::Array(items) => items.iter_mut().map(|item| self.redact_strings(item)).sum(),
            Value::Object(fields) => {
                let mut withheld = 0;
                let mut rewritten = serde_json::Map::with_capacity(fields.len());
                for (mut key, mut field) in std::mem::take(fields) {
                    withheld += self.redact(&mut key);
                    withheld += self.redact_strings(&mut field);
                    rewritten.insert(key, field);
                }
                *fields = rewritten;
                withheld
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        }
    }

    /// A hover result: its markup is free text the server composed, often from
    /// another file's documentation, so each `file:` reference is checked. Only
    /// `contents` and a well-formed `range` are kept; any other field a server
    /// adds never reaches the agent. Returns how many references were withheld.
    pub fn hover(&self, result: &mut Value) -> usize {
        let Value::Object(fields) = result else {
            let shown = !result.is_null();
            // Hover is an object or null; anything else is not shown.
            *result = Value::Null;
            return usize::from(shown);
        };
        let Some(mut contents) = fields.remove("contents") else {
            *result = Value::Null;
            return 1;
        };
        let withheld = self.redact_strings(&mut contents);
        let mut kept = serde_json::Map::new();
        kept.insert("contents".into(), contents);
        if let Some(range) = fields.remove("range").filter(range_shape) {
            kept.insert("range".into(), range);
        }
        *result = Value::Object(kept);
        withheld
    }

    /// One published diagnostics observation: related locations outside the
    /// workspace are dropped, `file:` links in text withheld, and
    /// server-private `data` never reaches the agent.
    pub fn observation(&self, result: &mut Value) {
        let Some(items) = result.get_mut("items").and_then(Value::as_array_mut) else {
            return;
        };
        let withheld: usize = items.iter_mut().map(|item| self.diagnostic(item)).sum();
        if withheld != 0 {
            result["omittedLocations"] = withheld.into();
        }
    }

    fn diagnostic(&self, item: &mut Value) -> usize {
        let Some(fields) = item.as_object_mut() else {
            return 0;
        };
        fields.remove("data");
        let mut withheld = 0;
        if fields
            .get("codeDescription")
            .and_then(|description| description.get("href"))
            .and_then(Value::as_str)
            .is_some_and(|href| names_file_scheme(href) && !self.contains(href))
        {
            fields.remove("codeDescription");
            withheld += 1;
        }
        if let Some(Value::Array(related)) = fields.get_mut("relatedInformation") {
            related.retain(|entry| {
                let inside = entry
                    .pointer("/location/uri")
                    .and_then(Value::as_str)
                    .is_some_and(|uri| self.contains(uri));
                withheld += usize::from(!inside);
                inside
            });
        }
        withheld + self.redact_strings(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Containment as a caller supplies it: an existing file under `root`
    /// once links resolve.
    pub(super) fn scope(root: &Path) -> Scope<impl Fn(&Path) -> bool + '_> {
        Scope::new(move |path: &Path| {
            path.canonicalize()
                .is_ok_and(|path| path.starts_with(root) && path.is_file())
        })
    }

    fn uri(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
        Ok(url::Url::from_file_path(path)
            .map_err(|()| "file URI")?
            .to_string())
    }

    /// The workspace holds `inside.rs` and a link to a secret beside it.
    fn workspace() -> Result<
        (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf),
        Box<dyn std::error::Error>,
    > {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("workspace");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("inside.rs"), "fn inside() {}")?;
        let secret = base.join("secret.env");
        std::fs::write(&secret, "TOKEN=fixture-secret")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, root.join("linked.env"))?;
        Ok((temp, root, secret))
    }

    #[test]
    fn hover_withholds_links_outside_even_through_a_workspace_symlink() -> TestResult {
        let (_temp, root, secret) = workspace()?;
        let inside = uri(&root.join("inside.rs"))?;
        let outside = uri(&secret)?;
        let mut result = json!({"contents":{"kind":"markdown","value":format!(
            "see [secret]({outside}#L1) and [code]({inside})"
        )},"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}}});
        #[cfg(unix)]
        {
            let linked = uri(&root.join("linked.env"))?;
            result["contents"]["value"] = json!(format!(
                "{} {linked}",
                result["contents"]["value"].as_str().ok_or("hover text")?
            ));
        }
        let links = if cfg!(unix) { 2 } else { 1 };
        assert_eq!(scope(&root).hover(&mut result), links);
        let text = result["contents"]["value"].as_str().ok_or("hover text")?;
        assert!(
            !text.contains(secret.to_str().ok_or("secret path")?),
            "{text}"
        );
        assert!(!text.contains("linked.env"), "{text}");
        assert!(text.contains(&inside), "{text}");
        let mut legacy = json!({"contents":[{"language":"rust","value":outside}, "plain"]});
        assert_eq!(scope(&root).hover(&mut legacy), 1);
        assert_eq!(legacy["contents"][0]["value"], WITHHELD);
        Ok(())
    }

    #[test]
    fn diagnostics_drop_outside_related_locations_and_server_data() -> TestResult {
        let (_temp, root, secret) = workspace()?;
        let inside = uri(&root.join("inside.rs"))?;
        let outside = uri(&secret)?;
        let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
        let mut result = json!({"path":"inside.rs","status":"reported","items":[{
            "range":range,"message":format!("included from {outside}"),
            "codeDescription":{"href":outside},
            "data":{"contents":"TOKEN=fixture-secret"},
            "relatedInformation":[
                {"location":{"uri":outside,"range":range},"message":"TOKEN=fixture-secret"},
                {"location":{"uri":inside,"range":range},"message":"defined here"}
            ]
        }]});
        scope(&root).observation(&mut result);
        let encoded = result.to_string();
        assert!(!encoded.contains("fixture-secret"), "{encoded}");
        assert!(!encoded.contains("secret.env"), "{encoded}");
        assert_eq!(result["omittedLocations"], 3);
        let item = &result["items"][0];
        assert_eq!(item["relatedInformation"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            item["relatedInformation"][0]["location"]["uri"],
            inside.as_str()
        );
        assert_eq!(item["message"], format!("included from {WITHHELD}"));
        Ok(())
    }
}

#[cfg(test)]
mod bypass_tests {
    use super::tests::scope;
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn secret(
    ) -> Result<(tempfile::TempDir, std::path::PathBuf, String), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("workspace");
        std::fs::create_dir(&root)?;
        let secret = base.join("secret.env");
        std::fs::write(&secret, "TOKEN=fixture-secret")?;
        let path = secret.to_str().ok_or("secret path")?.to_owned();
        Ok((temp, root, path))
    }

    #[test]
    fn hover_keeps_only_contents_and_a_well_formed_range() -> TestResult {
        let (_temp, root, path) = secret()?;
        let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":2}});
        let mut result = json!({"contents":"ok","range":range,"note":format!("see file://{path}")});
        scope(&root).hover(&mut result);
        assert_eq!(result, json!({"contents":"ok","range":range}));
        let mut malformed = json!({"contents":"ok","range":{"start":format!("file://{path}")}});
        scope(&root).hover(&mut malformed);
        assert_eq!(malformed, json!({"contents":"ok"}));
        Ok(())
    }

    #[test]
    fn hover_withholds_any_case_and_any_slash_count() -> TestResult {
        let (_temp, root, path) = secret()?;
        for link in [
            format!("FILE://{path}"),
            format!("File://{path}"),
            format!("file:{path}"),
            format!("FILE:{path}"),
        ] {
            let mut result =
                json!({"contents":{"kind":"markdown","value":format!("see {link} now")}});
            assert_eq!(scope(&root).hover(&mut result), 1, "{link}");
            assert_eq!(
                result["contents"]["value"],
                format!("see {WITHHELD} now"),
                "{link}"
            );
        }
        Ok(())
    }

    #[test]
    fn diagnostics_drop_an_uppercase_outside_code_description() -> TestResult {
        let (_temp, root, path) = secret()?;
        let mut result =
            json!({"items":[{"message":"m","codeDescription":{"href":format!("FILE://{path}")}}]});
        scope(&root).observation(&mut result);
        assert!(
            result["items"][0].get("codeDescription").is_none(),
            "{result}"
        );
        assert_eq!(result["omittedLocations"], 1);
        Ok(())
    }

    #[test]
    fn redact_strings_withholds_outside_file_uris_in_object_keys() -> TestResult {
        let (_temp, root, path) = secret()?;
        let mut value = json!({ format!("file://{path}"): 1, "safe": "ok" });
        assert_eq!(scope(&root).redact_strings(&mut value), 1);
        assert_eq!(value, json!({ WITHHELD: 1, "safe": "ok" }));
        Ok(())
    }
}
