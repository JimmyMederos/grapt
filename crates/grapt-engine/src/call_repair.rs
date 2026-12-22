//! Deterministic repair of a builtin call's parameter names and scalar types,
//! and bounded recovery hints when a call still does not fit its tool.
//!
//! Repairs run before plugin hooks, preparation and permission planning, so
//! every later check, authorization and sandbox decision sees the repaired
//! call. Only a builtin's own closed schema drives them: a key is renamed only
//! from a fixed alias to a declared parameter the call did not supply, and only
//! a string holding exactly an unsigned integer or `true`/`false` becomes that
//! integer or boolean where the schema asks for one. String values (paths,
//! commands, edit anchors) are never changed, published MCP or plugin tools
//! are never touched, and a builtin call that repeats a JSON key is refused
//! before anything reads it as a value, which would keep one repeat. Hints name
//! only schema-owned parameters and builtin tools, never a key or value the
//! model chose.

use std::collections::{HashMap, HashSet};

use grapt_runtime::BoundedToolInput;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// A parameter alias rule. `tools: None` applies to any builtin that declares
/// `declared` and not `alias`; `tools: Some(list)` restricts the rename to
/// tools whose parameter semantics match (for example, line numbers never
/// become byte offsets, and message IDs never become agent instructions).
struct AliasRule {
    tools: Option<&'static [&'static str]>,
    alias: &'static str,
    declared: &'static str,
}

impl AliasRule {
    const fn any(alias: &'static str, declared: &'static str) -> Self {
        Self {
            tools: None,
            alias,
            declared,
        }
    }

    const fn only(
        tools: &'static [&'static str],
        alias: &'static str,
        declared: &'static str,
    ) -> Self {
        Self {
            tools: Some(tools),
            alias,
            declared,
        }
    }

    fn applies_to(&self, tool: &str) -> bool {
        self.tools.is_none_or(|tools| tools.contains(&tool))
    }
}

const FILE_TOOLS: &[&str] = &[
    "read",
    "edit",
    "write",
    "read_lines",
    "view_image",
    "read_pdf",
    "read_notebook",
    "edit_notebook",
];
const DIR_TOOLS: &[&str] = &["list", "glob", "grep"];

/// Parameter names models often send in place of a declared one.
const ALIASES: &[AliasRule] = &[
    AliasRule::any("command", "cmd"),
    AliasRule::any("cmd", "command"),
    AliasRule::any("cwd", "workdir"),
    AliasRule::any("workdir", "cwd"),
    AliasRule::any("file_path", "path"),
    AliasRule::any("filePath", "path"),
    AliasRule::any("filepath", "path"),
    AliasRule::any("old_string", "old_text"),
    AliasRule::any("oldText", "old_text"),
    AliasRule::any("new_string", "new_text"),
    AliasRule::any("newText", "new_text"),
    AliasRule::any("replaceAll", "replace_all"),
    AliasRule::any("caseSensitive", "case_sensitive"),
    AliasRule::any("includeIgnored", "include_ignored"),
    AliasRule::any("timeoutMs", "timeout_ms"),
    AliasRule::any("yieldTimeMs", "yield_time_ms"),
    AliasRule::any("maxOutputTokens", "max_output_tokens"),
    AliasRule::only(FILE_TOOLS, "file", "path"),
    AliasRule::only(DIR_TOOLS, "dir", "path"),
    AliasRule::only(DIR_TOOLS, "directory", "path"),
    AliasRule::only(&["read"], "start_line", "offset"),
    AliasRule::only(&["read"], "startLine", "offset"),
    AliasRule::only(&["read"], "num_lines", "limit"),
    AliasRule::only(&["read"], "max_lines", "limit"),
    AliasRule::only(&["read"], "line_count", "limit"),
    AliasRule::only(&["grep"], "query", "pattern"),
    AliasRule::only(&["grep"], "search", "pattern"),
    AliasRule::only(&["write"], "text", "content"),
    AliasRule::only(&["web_fetch"], "uri", "url"),
    AliasRule::only(&["read_history"], "message_id", "message"),
    AliasRule::only(&["read_history"], "messageId", "message"),
    AliasRule::only(&["update_plan"], "steps", "plan"),
    AliasRule::only(&["update_plan"], "todos", "plan"),
];
/// Cross-harness tool names, mapped to the builtin names a hint may suggest.
/// Keys match case-insensitively; values are suggested only when present in
/// the builtin names, and never dispatch a call.
const TOOL_NAME_ALIASES: &[(&str, &[&str])] = &[
    ("bash", &["shell", "exec_command"]),
    ("run_shell_command", &["shell", "exec_command"]),
    ("execute_command", &["shell", "exec_command"]),
    ("terminal", &["shell", "exec_command"]),
    ("ls", &["list"]),
    ("list_dir", &["list"]),
    ("list_directory", &["list"]),
    ("todowrite", &["update_plan"]),
    ("todo_write", &["update_plan"]),
    ("plan", &["update_plan"]),
    ("webfetch", &["web_fetch"]),
    ("fetch", &["web_fetch"]),
    ("notebookread", &["read_notebook"]),
    ("notebookedit", &["edit_notebook"]),
    ("agent", &["spawn_agent"]),
    ("task", &["spawn_agent"]),
    ("multiedit", &["patch", "apply_patch"]),
    ("multi_edit", &["patch", "apply_patch"]),
    ("read_file", &["read"]),
    ("view_file", &["read"]),
    ("cat", &["read"]),
    ("edit_file", &["edit"]),
    ("str_replace", &["edit"]),
    ("write_file", &["write"]),
    ("create_file", &["write"]),
    ("find_files", &["glob"]),
    ("find_by_name", &["glob"]),
    ("grep_search", &["grep"]),
    ("search_files", &["grep"]),
    ("ripgrep", &["grep"]),
];

/// Reduced-lens recovery aliases, consulted ONLY when a closed lens omits the
/// canonical tool (never on open `canonical@1`/`canonical@2`, so case-variant
/// calls like `Read` or `Edit` keep zero drift).
const REDUCED_LENS_ALIASES: &[(&str, &[&str])] = &[
    ("edit", &["apply_patch", "patch"]),
    ("edit_file", &["apply_patch", "patch"]),
    ("str_replace", &["apply_patch", "patch"]),
    ("write", &["apply_patch", "patch"]),
    ("write_file", &["apply_patch", "patch"]),
    ("create_file", &["apply_patch", "patch"]),
    ("apply_patch", &["edit", "write"]),
    ("patch", &["edit", "write"]),
    ("shell", &["exec_command"]),
    ("exec_command", &["shell"]),
    ("write_stdin", &["shell"]),
    ("view_image", &["read"]),
    ("read", &["exec_command", "shell"]),
    ("glob", &["exec_command", "shell"]),
    ("grep", &["exec_command", "shell"]),
    ("list", &["exec_command", "shell"]),
    ("spawn_agent", &["subagent"]),
    ("wait_agent", &["subagent"]),
    ("send_message", &["subagent"]),
    ("followup_task", &["subagent"]),
    ("interrupt_agent", &["subagent"]),
    ("list_agents", &["subagent"]),
    ("agent", &["subagent"]),
    ("task", &["subagent"]),
    ("multiedit", &["edit", "patch", "apply_patch"]),
    ("multi_edit", &["edit", "patch", "apply_patch"]),
];
/// The most suggestions one hint names.
const MAX_LISTED: usize = 4;
/// The longest name a suggestion is computed for.
const MAX_NAME_CHARS: usize = 64;
/// The furthest edit distance a suggestion may be from what was asked.
const MAX_DISTANCE: usize = 2;
/// The most unknown keys compared against the schema for a suggestion.
const MAX_EXAMINED: usize = 16;

/// What a repair changed, in closed terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    Alias,
    Coercion,
    AliasAndCoercion,
}

impl Repair {
    pub fn label(self) -> &'static str {
        match self {
            Self::Alias => "alias",
            Self::Coercion => "coercion",
            Self::AliasAndCoercion => "alias_and_coercion",
        }
    }
}

/// Why a call did not fit, in closed terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    UnknownTool,
    UnknownParameter,
    MissingParameter,
    RepeatedParameter,
}

impl Hint {
    pub fn label(self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown_tool",
            Self::UnknownParameter => "unknown_parameter",
            Self::MissingParameter => "missing_parameter",
            Self::RepeatedParameter => "repeated_parameter",
        }
    }
}

/// A call refused before preparation, and the hint its refusal shows.
#[derive(Debug)]
pub struct Refusal {
    pub hint: Hint,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Integer,
    Boolean,
    Other,
}

/// A builtin's closed top-level parameters, read from its published schema.
#[derive(Debug)]
struct Fields {
    kinds: HashMap<String, Kind>,
    required: Vec<String>,
}

/// Closed top-level schemas for builtin tools (repaired, screened, and checked
/// for repeated keys) and auxiliary closed tools (checked for repeated keys
/// only, such as `execute`).
#[derive(Debug)]
pub struct ToolSchemas {
    builtin_names: Vec<String>,
    builtins: HashMap<String, Fields>,
    repeat_only: HashMap<String, Fields>,
}

impl ToolSchemas {
    pub fn new<'a>(
        builtin_names: impl IntoIterator<Item = &'a str>,
        builtin_definitions: impl IntoIterator<Item = (String, String)>,
        repeat_only_definitions: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let builtin_names: Vec<String> = builtin_names.into_iter().map(str::to_owned).collect();
        let allowed: HashSet<&str> = builtin_names.iter().map(String::as_str).collect();
        let builtins = builtin_definitions
            .into_iter()
            .filter(|(name, _)| allowed.contains(name.as_str()))
            .filter_map(|(name, schema)| fields(&schema).map(|fields| (name, fields)))
            .collect();
        let repeat_only = repeat_only_definitions
            .into_iter()
            .filter_map(|(name, schema)| fields(&schema).map(|fields| (name, fields)))
            .collect();
        Self {
            builtin_names,
            builtins,
            repeat_only,
        }
    }

    fn builtin(&self, tool: &str) -> Option<&Fields> {
        self.builtins.get(tool)
    }

    fn repeat_only(&self, tool: &str) -> Option<&Fields> {
        self.repeat_only.get(tool)
    }

    /// The call with any safe repair applied, and what changed. A call that is not
    /// a builtin's JSON object, or that needs no repair, comes back as it was.
    pub fn repair(
        &self,
        tool: &str,
        input: BoundedToolInput,
    ) -> (BoundedToolInput, Option<Repair>) {
        let Some(fields) = self.builtin(tool) else {
            return (input, None);
        };
        let Some(Value::Object(mut object)) = unique_value(input.as_bytes()) else {
            return (input, None);
        };
        if has_competing_aliases(&object, tool, fields) {
            return (input, None);
        }
        let repair = match (
            rename(&mut object, tool, fields),
            coerce(&mut object, fields),
        ) {
            (true, true) => Repair::AliasAndCoercion,
            (true, false) => Repair::Alias,
            (false, true) => Repair::Coercion,
            (false, false) => return (input, None),
        };
        match serde_json::to_vec(&Value::Object(object))
            .ok()
            .and_then(|bytes| BoundedToolInput::new(bytes).ok())
        {
            Some(repaired) => (repaired, Some(repair)),
            None => (input, None),
        }
    }

    /// Refuse a builtin or auxiliary closed tool call that repeats a JSON key
    /// anywhere, naming only the tool's own parameters.
    #[cfg(test)]
    pub fn repeated(&self, tool: &str, input: &BoundedToolInput) -> Option<Refusal> {
        self.repeated_with_vocabulary(tool, input, &crate::tool_lens::LensVocabulary::canonical())
    }

    /// Lens-scoped repeated-key refusal without caller policy filtering.
    #[cfg(test)]
    pub fn repeated_with_vocabulary(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        vocabulary: &crate::tool_lens::LensVocabulary,
    ) -> Option<Refusal> {
        self.repeated_with_policy(tool, input, vocabulary, || true, |_| true)
    }

    /// Permission- and closed-vocabulary-checked repeated-key refusal.
    ///
    /// Runs before plugin callbacks so repeated JSON keys are never silently
    /// collapsed, while never leaking schemas for withheld, excluded, or
    /// unadvertised tools. On closed lenses, unadvertised tools receive a
    /// guided `Hint::UnknownTool` refusal naming only permitted offered tools.
    pub fn repeated_with_policy(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        vocabulary: &crate::tool_lens::LensVocabulary,
        served: impl FnOnce() -> bool,
        permitted: impl Fn(&str) -> bool,
    ) -> Option<Refusal> {
        let canonical = vocabulary.canonical_for(tool).unwrap_or(tool);
        let fields = self
            .builtin(canonical)
            .or_else(|| self.repeat_only(canonical))?;
        if !repeats_key(input.as_bytes()) {
            return None;
        }
        if !served() {
            return self
                .unknown_tool_refusal(tool, vocabulary, &permitted)
                .or_else(|| {
                    Some(Refusal {
                        hint: Hint::RepeatedParameter,
                        detail: "tool input is invalid: a parameter is repeated".to_owned(),
                    })
                });
        }
        if !permitted(canonical) {
            return Some(Refusal {
                hint: Hint::RepeatedParameter,
                detail: "tool input is invalid: a parameter is repeated".to_owned(),
            });
        }
        let display_tool = vocabulary.name_for(canonical);
        let wire_fields: Vec<&str> = declared_for_lens(fields, canonical, vocabulary)
            .into_iter()
            .map(|field| vocabulary.wire_param_for(canonical, field))
            .collect();
        Some(Refusal {
            hint: Hint::RepeatedParameter,
            detail: format!(
                "tool input is invalid: a parameter is repeated; {display_tool} takes: {}",
                wire_fields.join(", ")
            ),
        })
    }

    /// Refuse, before preparation, a call that does not fit: a tool nothing
    /// serves, when a builtin name is close enough to suggest, or a builtin call
    /// whose parameters are unknown or missing. `None` leaves the call to the
    /// ordinary path, which refuses any other unknown tool without a hint.
    #[cfg(test)]
    pub fn screen(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        served: impl FnOnce() -> bool,
    ) -> Option<Refusal> {
        self.screen_with_vocabulary(
            tool,
            input,
            &crate::tool_lens::LensVocabulary::canonical(),
            served,
        )
    }

    /// Lens-scoped variant of [`Self::screen`] without caller policy filtering.
    #[cfg(test)]
    pub fn screen_with_vocabulary(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        vocabulary: &crate::tool_lens::LensVocabulary,
        served: impl FnOnce() -> bool,
    ) -> Option<Refusal> {
        self.screen_with_policy(tool, input, vocabulary, served, |_| true)
    }

    /// Permission-checked Tier 2 guided recovery. Unknown or unadvertised tools
    /// suggest only capabilities both offered by `vocabulary` and allowed by
    /// `permitted`, rendered in wire names; closed lenses always refuse loudly.
    pub fn screen_with_policy(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        vocabulary: &crate::tool_lens::LensVocabulary,
        served: impl FnOnce() -> bool,
        permitted: impl Fn(&str) -> bool,
    ) -> Option<Refusal> {
        if !served() {
            return self.unknown_tool_refusal(tool, vocabulary, &permitted);
        }
        let canonical = vocabulary.canonical_for(tool).unwrap_or(tool);
        if !permitted(canonical) {
            return None;
        }
        let display_tool = vocabulary.name_for(canonical);
        self.parameter_refusal(canonical, display_tool, vocabulary, input)
    }

    fn unknown_tool_refusal(
        &self,
        tool: &str,
        vocabulary: &crate::tool_lens::LensVocabulary,
        permitted: &impl Fn(&str) -> bool,
    ) -> Option<Refusal> {
        let wanted_lower = tool.to_ascii_lowercase();
        let use_reduced = vocabulary.is_closed() && !vocabulary.offers_canonical(&wanted_lower);
        let mut names: Vec<String> = self
            .close_tools_unbounded(tool, use_reduced)
            .into_iter()
            .filter(|candidate| {
                (vocabulary.is_empty() || vocabulary.offers_canonical(candidate))
                    && permitted(candidate)
            })
            .map(|candidate| vocabulary.name_for(candidate).to_owned())
            .collect();
        names.sort();
        names.dedup();
        names.truncate(MAX_LISTED);
        if !names.is_empty() {
            return Some(Refusal {
                hint: Hint::UnknownTool,
                detail: format!(
                    "provider requested an unknown tool (did you mean `{}`?)",
                    names.join("`, `")
                ),
            });
        }
        if vocabulary.is_closed() {
            let mut advertised: Vec<String> = vocabulary
                .offered_wire_names()
                .filter(|(canonical, _)| permitted(canonical))
                .map(|(_, wire)| wire.to_owned())
                .collect();
            advertised.sort();
            advertised.dedup();
            advertised.truncate(16);
            let detail = if advertised.is_empty() {
                "requested tool is not available in this tool surface".to_owned()
            } else {
                format!(
                    "requested tool is not available in this tool surface; advertised tools: `{}`",
                    advertised.join("`, `")
                )
            };
            return Some(Refusal {
                hint: Hint::UnknownTool,
                detail,
            });
        }
        None
    }

    /// Why a builtin call does not fit its parameters, naming the fix with
    /// schema-owned names and counts only; `None` when it fits, is not a builtin
    /// JSON object, or repeats a key ([`Self::repeated`] refuses that).
    fn parameter_refusal(
        &self,
        tool: &str,
        display_tool: &str,
        vocabulary: &crate::tool_lens::LensVocabulary,
        input: &BoundedToolInput,
    ) -> Option<Refusal> {
        let fields = self.builtin(tool)?;
        let Some(Value::Object(object)) = unique_value(input.as_bytes()) else {
            return None;
        };
        let unknown: Vec<&String> = object
            .keys()
            .filter(|k| {
                !fields.kinds.contains_key(*k) && !vocabulary.allows_mapped_canonical_param(tool, k)
            })
            .collect();
        let missing: Vec<&String> = fields
            .required
            .iter()
            .filter(|name| !object.contains_key(*name))
            .collect();
        if unknown.is_empty() && missing.is_empty() {
            return None;
        }
        let expected = declared_for_lens(fields, tool, vocabulary);
        let mut parts = Vec::new();
        if !unknown.is_empty() {
            let mut suggested: Vec<&str> = unknown
                .iter()
                .take(MAX_EXAMINED)
                .filter_map(|key| suggest_parameter(tool, key, &expected))
                .filter(|name| !object.contains_key(*name))
                .map(|name| vocabulary.wire_param_for(tool, name))
                .collect();
            suggested.sort_unstable();
            suggested.dedup();
            suggested.truncate(MAX_LISTED);
            let plural = if unknown.len() == 1 { "" } else { "s" };
            let mut part = format!("{} unknown parameter{plural}", unknown.len());
            if !suggested.is_empty() {
                part.push_str(&format!(" (did you mean `{}`?)", suggested.join("`, `")));
            }
            parts.push(part);
        }
        parts.extend(missing.iter().map(|name| {
            format!(
                "missing required parameter `{}`",
                vocabulary.wire_param_for(tool, name)
            )
        }));
        let wire_expected: Vec<&str> = expected
            .iter()
            .map(|name| vocabulary.wire_param_for(tool, name))
            .collect();
        let hint = if unknown.is_empty() {
            Hint::MissingParameter
        } else {
            Hint::UnknownParameter
        };
        Some(Refusal {
            hint,
            detail: format!(
                "tool input is invalid: {}; {display_tool} takes: {}",
                parts.join("; "),
                wire_expected.join(", ")
            ),
        })
    }

    /// The builtin names closest to an unknown tool name, capped at `MAX_LISTED`.
    #[cfg(test)]
    fn close_tools(&self, tool: &str) -> Vec<&str> {
        let mut names = self.close_tools_unbounded(tool, false);
        names.truncate(MAX_LISTED);
        names
    }

    /// All builtin names within alias or edit-distance match, truncated only
    /// after vocabulary and policy filtering so denied tools never crowd out
    /// permitted suggestions.
    fn close_tools_unbounded(&self, tool: &str, use_reduced_aliases: bool) -> Vec<&str> {
        let wanted = tool.to_ascii_lowercase();
        let mut aliased: Vec<&str> = Vec::new();
        if let Some((_, suggestions)) = TOOL_NAME_ALIASES.iter().find(|(alias, _)| *alias == wanted)
        {
            aliased.extend(
                suggestions
                    .iter()
                    .copied()
                    .filter(|name| self.builtin_names.iter().any(|builtin| builtin == *name)),
            );
        }
        if use_reduced_aliases {
            if let Some((_, suggestions)) = REDUCED_LENS_ALIASES
                .iter()
                .find(|(alias, _)| *alias == wanted)
            {
                aliased.extend(
                    suggestions
                        .iter()
                        .copied()
                        .filter(|name| self.builtin_names.iter().any(|builtin| builtin == *name)),
                );
            }
        }
        aliased.sort_unstable();
        aliased.dedup();
        let mut nearby: Vec<&str> = self
            .builtin_names
            .iter()
            .map(String::as_str)
            .filter(|name| {
                !aliased.contains(name)
                    && distance(&wanted, name).is_some_and(|d| d <= MAX_DISTANCE)
            })
            .collect();
        nearby.sort_unstable();
        nearby.dedup();
        aliased.extend(nearby);
        aliased
    }
}

/// Only an object schema that refuses unknown properties is used.
fn fields(schema: &str) -> Option<Fields> {
    let schema: Value = serde_json::from_str(schema).ok()?;
    if schema.get("additionalProperties") != Some(&Value::Bool(false)) {
        return None;
    }
    let kinds = schema
        .get("properties")?
        .as_object()?
        .iter()
        .map(|(name, property)| (name.clone(), property_kind(property)))
        .collect();
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(Fields { kinds, required })
}

/// The scalar kind a property declares, including a nullable union array
/// with exactly one non-null type (`["integer", "null"]` and the like).
fn property_kind(property: &Value) -> Kind {
    match property.get("type") {
        Some(Value::String(kind)) => match kind.as_str() {
            "integer" => Kind::Integer,
            "boolean" => Kind::Boolean,
            _ => Kind::Other,
        },
        Some(Value::Array(types)) => {
            let mut non_null: Vec<&str> = Vec::new();
            let mut nullable = false;
            for entry in types {
                match entry.as_str() {
                    Some("null") => nullable = true,
                    Some(kind) if !non_null.contains(&kind) => non_null.push(kind),
                    Some(_) => {}
                    None => return Kind::Other,
                }
            }
            if nullable && non_null.len() == 1 {
                match non_null[0] {
                    "integer" => Kind::Integer,
                    "boolean" => Kind::Boolean,
                    _ => Kind::Other,
                }
            } else {
                Kind::Other
            }
        }
        _ => Kind::Other,
    }
}

/// True when two or more distinct supplied aliases for `tool` map to the same
/// declared parameter. Ambiguous calls stay completely untouched (no renames
/// and no coercions) so they refuse cleanly without partial mutation.
fn has_competing_aliases(object: &Map<String, Value>, tool: &str, fields: &Fields) -> bool {
    let mut competing: HashMap<&str, usize> = HashMap::new();
    for rule in ALIASES.iter().filter(|r| {
        r.applies_to(tool)
            && fields.kinds.contains_key(r.declared)
            && !fields.kinds.contains_key(r.alias)
            && object.contains_key(r.alias)
    }) {
        if object.contains_key(rule.declared) || {
            let c = competing.entry(rule.declared).or_default();
            *c += 1;
            *c > 1
        } {
            return true;
        }
    }
    false
}

/// Rename an alias to its declared parameter when only the alias was sent.
fn rename(object: &mut Map<String, Value>, tool: &str, fields: &Fields) -> bool {
    let mut renamed = false;
    for rule in ALIASES {
        if rule.applies_to(tool)
            && fields.kinds.contains_key(rule.declared)
            && !fields.kinds.contains_key(rule.alias)
            && !object.contains_key(rule.declared)
        {
            if let Some(value) = object.remove(rule.alias) {
                object.insert(rule.declared.to_owned(), value);
                renamed = true;
            }
        }
    }
    renamed
}

/// Turn exact textual integers and booleans into the type the schema declares.
fn coerce(object: &mut Map<String, Value>, fields: &Fields) -> bool {
    let mut coerced = false;
    for (name, value) in object.iter_mut() {
        let Value::String(text) = value else {
            continue;
        };
        let replacement = match fields.kinds.get(name) {
            Some(Kind::Integer)
                if (1..=19).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit()) =>
            {
                text.parse::<u64>().ok().map(Value::from)
            }
            Some(Kind::Boolean) if text == "true" => Some(Value::Bool(true)),
            Some(Kind::Boolean) if text == "false" => Some(Value::Bool(false)),
            _ => None,
        };
        if let Some(replacement) = replacement {
            *value = replacement;
            coerced = true;
        }
    }
    coerced
}

/// A builtin's declared parameter names, sorted.
fn declared(fields: &Fields) -> Vec<&str> {
    let mut names: Vec<&str> = fields.kinds.keys().map(String::as_str).collect();
    names.sort_unstable();
    names
}

fn suggest_parameter<'a>(tool: &str, key: &str, expected: &[&'a str]) -> Option<&'a str> {
    if let Some(rule) = ALIASES
        .iter()
        .find(|rule| rule.applies_to(tool) && rule.alias == key)
    {
        return expected.iter().copied().find(|name| *name == rule.declared);
    }
    let wanted = key.to_ascii_lowercase();
    expected
        .iter()
        .copied()
        .filter_map(|name| distance(&wanted, name).map(|d| (d, name)))
        .filter(|(d, _)| *d <= MAX_DISTANCE)
        .min()
        .map(|(_, name)| name)
}

/// Levenshtein distance between two short names; `None` past the name bound.
fn distance(left: &str, right: &str) -> Option<usize> {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    if left.len() > MAX_NAME_CHARS || right.len() > MAX_NAME_CHARS {
        return None;
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (i, l) in left.iter().enumerate() {
        let mut current = vec![i + 1];
        for (j, r) in right.iter().enumerate() {
            let substitute = previous[j] + usize::from(l != r);
            current.push(substitute.min(previous[j + 1] + 1).min(current[j] + 1));
        }
        previous = current;
    }
    previous.last().copied()
}

/// Whether some object in valid JSON repeats a key, found by the key scan
/// alone: no value is built.
fn repeats_key(bytes: &[u8]) -> bool {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    // Valid JSON fails the walk only on its repeated-key refusal.
    matches!(UniqueKeys.deserialize(&mut deserializer), Err(error) if error.is_data())
}

/// The JSON value of `bytes`, or `None` when it is not JSON or any object
/// in it repeats a key: a value read from it would keep only one repeat.
fn unique_value(bytes: &[u8]) -> Option<Value> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    UniqueKeys.deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    serde_json::from_slice(bytes).ok()
}

/// Walks a JSON document and refuses the first object that repeats a key.
struct UniqueKeys;

impl<'de> DeserializeSeed<'de> for UniqueKeys {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON without repeated object keys")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(UniqueKeys)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom("an object repeats a key"));
            }
            map.next_value_seed(UniqueKeys)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

fn declared_for_lens<'a>(
    fields: &'a Fields,
    tool: &str,
    vocab: &'a crate::tool_lens::LensVocabulary,
) -> Vec<&'a str> {
    let mut names = declared(fields);
    for k in vocab.mapped_canonical_params(tool) {
        if !names.contains(&k) {
            names.push(k);
        }
    }
    names
}
