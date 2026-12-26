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

fn find_file_scheme(bytes: &[u8], from: usize) -> Option<usize> {
    const NEEDLE: &[u8; 5] = b"file:";
    let mut cursor = from;
    while cursor + NEEDLE.len() <= bytes.len() {
        let rel = bytes[cursor + 4..].iter().position(|&b| b == b':')?;
        let pos = cursor + rel;
        if bytes[pos..pos + 5].eq_ignore_ascii_case(NEEDLE) {
            return Some(pos);
        }
        cursor = pos + 5;
    }
    None
}

fn next_standalone_file(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut cursor = from;
    while let Some(pos) = find_file_scheme(bytes, cursor) {
        let continues = text[..pos]
            .chars()
            .next_back()
            .is_some_and(|previous| previous.is_ascii_alphanumeric() || "+-.".contains(previous));
        if !continues {
            return Some(pos);
        }
        cursor = pos + FILE_SCHEME.len();
    }
    None
}

fn starts_with_uri_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    for ch in chars {
        if ch == ':' {
            return true;
        }
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')) {
            return false;
        }
    }
    false
}

/// Maximum number of space-separated prefixes probed against `Scope::contains`
/// per unenclosed `file:` reference, keeping filesystem checks strictly O(1).
const MAX_CONTAINS_PROBES: usize = 16;

fn hard_boundary_end(candidate: &str) -> usize {
    let mut paren_depth: usize = 0;
    for (index, ch) in candidate.char_indices() {
        if ch.is_control() || (ch.is_whitespace() && ch != ' ') || "[]<>\"'`|".contains(ch) {
            return index;
        }
        match ch {
            '(' => paren_depth += 1,
            ')' => {
                if paren_depth == 0 {
                    return index;
                }
                paren_depth -= 1;
            }
            ' ' if starts_with_uri_scheme(&candidate[index + 1..]) => return index,
            _ => {}
        }
    }
    candidate.len()
}

fn token_has_extension(token: &str) -> bool {
    let trimmed = token.trim_end_matches([',', ';', '.', ':', '!', '?']);
    let Some((stem, ext)) = trimmed.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && stem
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ')'))
        && (1..=16).contains(&ext.len())
        && ext.chars().all(|ch| ch.is_ascii_alphanumeric())
}

struct TokenSpan {
    end: usize,
    depth_after: usize,
    has_sep: bool,
    has_ext: bool,
}

fn tokenize_span(span: &str) -> Vec<TokenSpan> {
    let mut tokens = Vec::new();
    let mut token_start = 0;
    let mut paren_depth: usize = 0;
    let mut has_sep = false;

    for (index, ch) in span.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '/' | '\\' => has_sep = true,
            ' ' => {
                let slice = &span[token_start..index];
                tokens.push(TokenSpan {
                    end: index,
                    depth_after: paren_depth,
                    has_sep,
                    has_ext: token_has_extension(slice),
                });
                token_start = index + 1;
                has_sep = false;
            }
            _ => {}
        }
    }
    let tail = &span[token_start..];
    tokens.push(TokenSpan {
        end: span.len(),
        depth_after: paren_depth,
        has_sep,
        has_ext: token_has_extension(tail),
    });
    tokens
}

/// Find the end byte offset of an unenclosed outside-workspace `file:` span in
/// strictly O(N) time without truncating space-containing directory/file names
/// or swallowing trailing prose after a completed file path.
fn unenclosed_outside_end(tokens: &[TokenSpan]) -> usize {
    let Some(first) = tokens.first() else {
        return 0;
    };
    if first.has_ext && first.depth_after == 0 {
        return first.end;
    }

    let mut last_sep_idx = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        if idx > 0 && tok.has_sep {
            last_sep_idx = idx;
        }
        if idx >= last_sep_idx && tok.depth_after == 0 && tok.has_ext {
            return tok.end;
        }
    }

    if last_sep_idx > 0 {
        // The URI spanned spaces across a directory separator without a
        // trailing extension token: withhold through the hard boundary so
        // extensionless filenames (e.g. `My Secrets/my secret`) cannot leak
        // trailing words.
        return tokens.last().map_or(first.end, |tok| tok.end);
    }

    // Single-separator-token path (e.g. `file:///etc/passwd now`): only extend
    // across spaces if needed to close an open paren inside the first token.
    let mut end = first.end;
    if first.depth_after > 0 {
        for tok in tokens.iter().skip(1) {
            end = tok.end;
            if tok.depth_after == 0 {
                break;
            }
        }
    }
    end
}

/// Resolve the end byte offset and workspace-containment decision for a `file:`
/// URI starting at byte 0 of `candidate`, in strictly O(N) time.
fn resolve_file_uri<F: Fn(&Path) -> bool>(
    scope: &Scope<F>,
    candidate: &str,
    preceded_by: Option<char>,
) -> (usize, bool) {
    if let Some(closing) = match preceded_by {
        Some('"') => Some('"'),
        Some('\'') => Some('\''),
        Some('`') => Some('`'),
        Some('<') => Some('>'),
        _ => None,
    } {
        let end = candidate
            .find(|ch: char| ch == closing || ch.is_control())
            .unwrap_or(candidate.len());
        return (end, scope.contains(&candidate[..end]));
    }

    let hard_end = hard_boundary_end(candidate);
    let span = &candidate[..hard_end];
    let tokens = tokenize_span(span);

    // Check a bounded number of balanced token prefixes first so valid
    // in-workspace URIs (including paths with spaces) stay unredacted even when
    // followed by prose containing `/` (e.g. `and/or`, `in src/main.rs`).
    let mut inside_end: Option<usize> = None;
    let mut probes = 0usize;
    for tok in &tokens {
        if tok.depth_after != 0 {
            continue;
        }
        if probes >= MAX_CONTAINS_PROBES {
            break;
        }
        probes += 1;
        if scope.contains(&span[..tok.end]) {
            inside_end = Some(tok.end);
        }
    }
    if let Some(end) = inside_end {
        return (end, true);
    }

    (unenclosed_outside_end(&tokens), false)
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
    pub fn redact_text(&self, text: &mut String) -> usize {
        self.redact(text)
    }

    /// Withhold every `file:` reference in `text` outside the workspace.
    /// Returns how many were withheld.
    fn redact(&self, text: &mut String) -> usize {
        let mut next_bound = next_standalone_file(text, 0);
        if next_bound.is_none() {
            return 0;
        }
        let mut withheld = 0;
        let mut kept: Option<String> = None;
        let mut written = 0;
        let mut consumed = 0;
        while let Some(start) = next_bound {
            if start < consumed {
                next_bound = next_standalone_file(text, consumed);
                continue;
            }
            let preceded_by = text[..start].chars().next_back();
            let following = next_standalone_file(text, start + FILE_SCHEME.len());
            next_bound = following;
            // Bound unenclosed candidates at the next standalone `file:` so
            // repeated `href=file:///...` sequences stay strictly pairwise
            // disjoint and O(N) overall.
            let enclosed = matches!(preceded_by, Some('"' | '\'' | '`' | '<'));
            let limit = if enclosed {
                text.len()
            } else {
                following.unwrap_or(text.len())
            };
            let candidate = &text[start..limit];
            let (end, inside) = resolve_file_uri(self, candidate, preceded_by);
            let reference = &candidate[..end];
            if reference.len() != FILE_SCHEME.len() && !inside {
                let out = kept.get_or_insert_with(|| String::with_capacity(text.len()));
                out.push_str(&text[written..start]);
                out.push_str(WITHHELD);
                withheld += 1;
                written = start + end;
            }
            consumed = start + end;
        }
        if let Some(mut out) = kept {
            out.push_str(&text[written..]);
            *text = out;
        }
        withheld
    }

    /// Withhold outside references in every string `value` contains.
    pub fn redact_strings(&self, value: &mut Value) -> usize {
        match value {
            Value::String(text) => self.redact(text),
            Value::Array(items) => items.iter_mut().map(|item| self.redact_strings(item)).sum(),
            Value::Object(fields) => {
                if !fields
                    .keys()
                    .any(|key| find_file_scheme(key.as_bytes(), 0).is_some())
                {
                    return fields
                        .values_mut()
                        .map(|field| self.redact_strings(field))
                        .sum();
                }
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

    #[test]
    fn file_uris_with_spaces_quotes_and_parens_do_not_truncate_early() -> TestResult {
        let (_temp, root, _path) = secret()?;
        let space_dir = root.join("My Inside Dir");
        std::fs::create_dir(&space_dir)?;
        let inside_space = space_dir.join("inside.rs");
        std::fs::write(&inside_space, "fn inside() {}")?;
        let inside_space_str = inside_space.to_str().ok_or("inside space path")?;

        // Unenclosed path with spaces must withhold the entire path without leaking trailing segments.
        let mut plain = json!("file:///Users/alice/My Secrets/token.env");
        assert_eq!(scope(&root).redact_strings(&mut plain), 1);
        assert_eq!(plain, json!(WITHHELD));

        // Unenclosed path with spaces inside prose preserves trailing prose while redacting the whole path.
        let mut prose = json!("see file:///Users/alice/My Secrets/my token.env now");
        assert_eq!(scope(&root).redact_strings(&mut prose), 1);
        assert_eq!(prose, json!(format!("see {WITHHELD} now")));

        // Quoted paths (even without a file extension on the final segment) redact cleanly to the closing quote.
        for quote in ['"', '\'', '`'] {
            let mut quoted = json!(format!(
                "open {quote}file:///Users/alice/My Secrets/api key{quote} next"
            ));
            assert_eq!(scope(&root).redact_strings(&mut quoted), 1, "{quote}");
            assert_eq!(
                quoted,
                json!(format!("open {quote}{WITHHELD}{quote} next")),
                "{quote}"
            );
        }

        // Parenthesized path and path containing balanced parens do not truncate at inner parens or spaces.
        let mut paren_wrapped = json!("see (file:///Users/alice/My Secrets/token.env) ok");
        assert_eq!(scope(&root).redact_strings(&mut paren_wrapped), 1);
        assert_eq!(paren_wrapped, json!(format!("see ({WITHHELD}) ok")));

        let mut balanced_parens = json!(
            "see [secret](file:///Users/alice/Program Files (x86)/My Secrets/token.env) and more"
        );
        assert_eq!(scope(&root).redact_strings(&mut balanced_parens), 1);
        assert_eq!(
            balanced_parens,
            json!(format!("see [secret]({WITHHELD}) and more"))
        );

        // Two separate file: URIs in one line are redacted independently without merging.
        let mut two =
            json!("compare file:///Users/alice/My Secrets/a.env and file:///Users/alice/Other Secrets/b.env");
        assert_eq!(scope(&root).redact_strings(&mut two), 2);
        assert_eq!(two, json!(format!("compare {WITHHELD} and {WITHHELD}")));

        // An inside-workspace path containing spaces stays allowed, even before prose with `/`.
        let mut inside_val = json!(format!("see file://{inside_space_str} now"));
        assert_eq!(scope(&root).redact_strings(&mut inside_val), 0);
        assert_eq!(
            inside_val,
            json!(format!("see file://{inside_space_str} now"))
        );
        let mut inside_prose_slash =
            json!(format!("file://{inside_space_str} and/or in src/main.rs"));
        assert_eq!(scope(&root).redact_strings(&mut inside_prose_slash), 0);
        assert_eq!(
            inside_prose_slash,
            json!(format!("file://{inside_space_str} and/or in src/main.rs"))
        );

        // Extensionless space-containing filenames under space-containing dirs must not leak trailing words.
        let mut extensionless = json!("file:///Users/alice/My Secrets/my secret file");
        assert_eq!(scope(&root).redact_strings(&mut extensionless), 1);
        assert_eq!(extensionless, json!(WITHHELD));

        Ok(())
    }

    #[test]
    fn file_uri_redaction_stays_linear_on_adversarial_inputs() -> TestResult {
        let (_temp, root, _path) = secret()?;
        let space_dir = root.join("My Inside Dir");
        std::fs::create_dir(&space_dir)?;
        let inside_space = space_dir.join("inside.rs");
        std::fs::write(&inside_space, "fn inside() {}")?;
        let inside_space_str = inside_space.to_str().ok_or("inside space path")?;

        // Linear-time O(N) guard against adversarial space-flooded file: URIs,
        // with strictly bounded `contains` probes.
        let mut dos = String::from("file:///a");
        for _ in 0..30_000 {
            dos.push_str(" b");
        }
        dos.push_str("/secret.env");
        let probes = std::cell::Cell::new(0usize);
        let counted_scope = Scope::new(|path: &Path| {
            probes.set(probes.get() + 1);
            path.canonicalize()
                .is_ok_and(|path| path.starts_with(&root) && path.is_file())
        });
        let mut dos_val = json!(dos);
        assert_eq!(counted_scope.redact_strings(&mut dos_val), 1);
        assert_eq!(dos_val, json!(WITHHELD));
        assert!(
            probes.get() <= MAX_CONTAINS_PROBES,
            "expected bounded contains probes, got {}",
            probes.get()
        );

        // Repeated non-space-delimited `href=file:` and `_file:` occurrences must
        // stay pairwise disjoint and linear-time without corrupting valid URIs.
        let mut repeated_outside = String::from("file:///x.rs");
        for _ in 0..2_000 {
            repeated_outside.push_str(" href=file:///x.rs");
        }
        let mut repeated_outside_val = json!(repeated_outside);
        assert_eq!(
            scope(&root).redact_strings(&mut repeated_outside_val),
            2_001
        );

        let mut repeated_inside = format!("file://{inside_space_str}");
        for _ in 0..200 {
            repeated_inside.push_str(&format!(" _file://{inside_space_str}"));
        }
        let expected_inside = repeated_inside.clone();
        let mut repeated_inside_val = json!(repeated_inside);
        assert_eq!(scope(&root).redact_strings(&mut repeated_inside_val), 0);
        assert_eq!(repeated_inside_val, json!(expected_inside));

        // Zero-copy fast path: strings with no withheld references keep their
        // original heap allocation untouched, and mixed inside+outside strings
        // preserve the inside reference while redacting only the outside one.
        let mut plain = String::from("no file uri here at all");
        let plain_ptr = plain.as_ptr();
        assert_eq!(scope(&root).redact_text(&mut plain), 0);
        assert_eq!(plain.as_ptr(), plain_ptr);

        let mut inside_only = format!("see file://{inside_space_str} ok");
        let inside_ptr = inside_only.as_ptr();
        assert_eq!(scope(&root).redact_text(&mut inside_only), 0);
        assert_eq!(inside_only.as_ptr(), inside_ptr);

        let mut mixed = format!("ok file://{inside_space_str} and file:///etc/passwd end");
        assert_eq!(scope(&root).redact_text(&mut mixed), 1);
        assert_eq!(
            mixed,
            format!("ok file://{inside_space_str} and {WITHHELD} end")
        );
        Ok(())
    }
}
