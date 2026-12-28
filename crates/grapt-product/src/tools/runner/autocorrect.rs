//! Correction of a model's call that has one possible meaning, before hooks,
//! preparation and permissions, so each of them judges the call that runs.
//!
//! A guess is told to the model in the call's result. Only a read follows a
//! corrected path, and only to a file this Session may already read and list
//! without asking, so a guess never reveals a name the model could not see.

use grapt_engine::call_repair::{self, Repair};
use grapt_engine::tool_lens::{LensVocabulary, WireDecodeResult};
use grapt_permission::PermissionCreateEffect;
use grapt_runtime::BoundedToolInput;

use crate::tools::{
    catalog, coding, documents, edit_miss, image, near_path, shadow, EffectTarget,
    PermissionToolRunner, EDIT_TOOL, EXECUTE_TOOL, GLOB_TOOL, GREP_TOOL, LIST_TOOL,
    READ_LINES_TOOL, READ_TOOL,
};

/// Tools that only read what `path` names.
const PATH_READERS: &[&str] = &[
    READ_TOOL,
    READ_LINES_TOOL,
    LIST_TOOL,
    GLOB_TOOL,
    GREP_TOOL,
    image::TOOL,
    documents::READ_PDF_TOOL,
    documents::READ_NOTEBOOK_TOOL,
];

/// The most files one hint names.
const MAX_NAMESAKES: u64 = 3;

/// A model call on its way to dispatch, and what was corrected in it.
pub(super) struct Correcting {
    pub(super) input: BoundedToolInput,
    /// A write that asked to make a new file and never to replace one.
    pub(super) create_only: bool,
    pub(super) notes: Vec<String>,
    /// What it may have meant, when that is not certain enough to correct.
    pub(super) hint: Option<String>,
}

/// The tool that a name this surface does not answer to can only have meant.
pub(crate) fn intended_tool(
    published: &grapt_extensions::mcp::PublishedTools,
    vocabulary: &LensVocabulary,
    tool: &str,
) -> Option<String> {
    if tool == EXECUTE_TOOL {
        return None;
    }
    let routes = published.routes.keys().map(String::as_str);
    let defined = published.definitions.iter().map(|tool| tool.name.as_str());
    let names: Vec<&str> = routes.chain(defined).collect();
    catalog::repair_schemas()
        .intended_tool(tool, vocabulary, &names)
        .map(str::to_owned)
}

impl PermissionToolRunner {
    /// A direct call's input with its parameter names corrected and decoded,
    /// its scalars repaired and its path resolved; a nested call's with only
    /// the repairs that are never guesses, because a script reads its result
    /// as data with no place for a note.
    pub(super) async fn corrected(
        &self,
        tool: &str,
        input: BoundedToolInput,
        renamed: bool,
        nested_call: bool,
        vocabulary: &LensVocabulary,
        observation: Option<&shadow::Dispatch>,
    ) -> Result<Correcting, &'static str> {
        let mut call = Correcting {
            input,
            create_only: false,
            notes: Vec::new(),
            hint: None,
        };
        if renamed {
            let name = vocabulary.name_for(tool);
            call.notes.push(format!("tool name to `{name}`"));
        }
        if !nested_call {
            // While each value still has the meaning its advertised name gives
            // it: decoding turns an inclusive last line into a count of lines.
            call = self.correct_parameters(tool, call, vocabulary, observation);
        }
        // Decode active lens wire parameter names (e.g. `file_path` -> `path`,
        // `old_string` -> `old_text`, `Bash` `timeout` -> `timeout_ms`) on direct
        // model calls before Tier 1 repair, hooks, preparation, and permissions.
        (call.input, call.create_only) =
            decode_direct_input(nested_call, vocabulary, tool, call.input)?;
        let (input, repair) = catalog::repair_schemas().repair(tool, call.input);
        if let (Some(repair), Some(observation)) = (repair, observation) {
            observation.repaired(repair);
        }
        call.input = input;
        if !nested_call {
            call = self.correct_path(tool, call, observation).await;
        }
        Ok(call)
    }

    /// Correct the parameter names of a call as its model sent it.
    fn correct_parameters(
        &self,
        tool: &str,
        call: Correcting,
        vocabulary: &LensVocabulary,
        observation: Option<&shadow::Dispatch>,
    ) -> Correcting {
        let schemas = catalog::repair_schemas();
        let Some((input, names)) = schemas.correct_parameters(tool, &call.input, vocabulary) else {
            return call;
        };
        if let Some(observation) = observation {
            observation.repaired(Repair::Spelling);
        }
        let mut call = Correcting { input, ..call };
        call.notes.extend(
            names
                .into_iter()
                .map(|name| format!("parameter name to `{name}`")),
        );
        call
    }

    /// Point a read of a path that does not exist at the one it can only have
    /// meant, or name the files it may have meant beside the read's refusal.
    async fn correct_path(
        &self,
        tool: &str,
        call: Correcting,
        observation: Option<&shadow::Dispatch>,
    ) -> Correcting {
        if !PATH_READERS.contains(&tool) {
            return call;
        }
        let Some(mut arguments) = arguments(&call.input) else {
            return call;
        };
        let Some(path) = self.near_path(&arguments).await else {
            let mut call = call;
            if !matches!(tool, LIST_TOOL | GLOB_TOOL | GREP_TOOL) {
                call.hint = self.namesakes(&arguments).await;
            }
            return call;
        };
        arguments.insert("path".to_owned(), path.clone().into());
        let Some(input) = encoded(arguments) else {
            return call;
        };
        if !self.already_allowed(tool, &input).await {
            return call;
        }
        if let Some(observation) = observation {
            observation.repaired(Repair::Spelling);
        }
        let mut call = Correcting { input, ..call };
        call.notes.push(format!(
            "path to `{path}`; the one you asked for does not exist"
        ));
        call
    }

    /// What a failed edit's path may have meant, to suggest and never to
    /// follow: an edit reaches only the file its model named.
    pub(super) async fn suggested_edit_path(
        &self,
        tool: &str,
        input: &BoundedToolInput,
    ) -> Option<String> {
        if tool != EDIT_TOOL {
            return None;
        }
        let arguments = arguments(input)?;
        let Some(path) = self.near_path(&arguments).await else {
            return self.namesakes(&arguments).await;
        };
        self.already_allowed(READ_TOOL, &path_input(&path)?)
            .await
            .then(|| format!("did you mean `{path}`?"))
    }

    /// Files elsewhere in the workspace with a missing path's file name, found
    /// by a search this Session may already run.
    async fn namesakes(
        &self,
        arguments: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<String> {
        let requested = arguments.get("path")?.as_str()?;
        let root = self.workspace.root.clone();
        let name = near_path::missing_name(&root, requested)?;
        let input = encoded(serde_json::Map::from_iter([
            ("pattern".to_owned(), format!("**/{name}").into()),
            ("limit".to_owned(), MAX_NAMESAKES.into()),
        ]))?;
        if !self.already_allowed(GLOB_TOOL, &input).await {
            return None;
        }
        let (prepared, access) = self
            .prepare_tool_effect(GLOB_TOOL, &input, None, false)
            .await
            .ok()?;
        let (EffectTarget::Coding(target), Some(private)) = (prepared.target, access.paths) else {
            return None;
        };
        let found =
            tokio::task::spawn_blocking(move || coding::run(&root, &private, &target, &input))
                .await
                .ok()?
                .ok()?;
        let found: serde_json::Value = serde_json::from_slice(&found).ok()?;
        let mut paths = Vec::new();
        for path in found["paths"]
            .as_array()?
            .iter()
            .filter_map(|path| path.as_str())
        {
            // A search may name a file that this Session may not read.
            if self.already_allowed(READ_TOOL, &path_input(path)?).await {
                paths.push(path);
            }
        }
        (!paths.is_empty()).then(|| format!("did you mean `{}`?", paths.join("`, `")))
    }

    /// The lines nearest an edit's `old_text` when the file does not hold it
    /// and this Session may read that file.
    pub(super) async fn nearest_lines(
        &self,
        target: &EffectTarget,
        input: &BoundedToolInput,
    ) -> Option<String> {
        let EffectTarget::Edit(path) = target else {
            return None;
        };
        let (root, path, edit) = (self.workspace.root.clone(), path.clone(), input.clone());
        let nearest = tokio::task::spawn_blocking(move || edit_miss::nearest(&root, &path, &edit))
            .await
            .ok()??;
        let path = arguments(input)?.get("path")?.as_str()?.to_owned();
        self.already_allowed(READ_TOOL, &path_input(&path)?)
            .await
            .then_some(nearest)
    }

    /// A near path whose directory this Session may list.
    async fn near_path(
        &self,
        arguments: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<String> {
        let requested = arguments.get("path")?.as_str()?.to_owned();
        let root = self.workspace.root.clone();
        let near = tokio::task::spawn_blocking(move || near_path::find(&root, &requested))
            .await
            .ok()??;
        self.already_allowed(LIST_TOOL, &path_input(&near.parent)?)
            .await
            .then_some(near.path)
    }

    /// Whether this Session's policy runs the call without asking anyone.
    async fn already_allowed(&self, tool: &str, input: &BoundedToolInput) -> bool {
        if !self.permits_hint_candidate(tool) {
            return false;
        }
        let Ok((prepared, private)) = self.prepare_tool_effect(tool, input, None, false).await
        else {
            return false;
        };
        if matches!(
            prepared.target,
            EffectTarget::Coding(coding::CodingTarget::MissingRead { .. })
        ) {
            return false;
        }
        let decision = crate::hooks::PermissionDecision::Default;
        let Ok(plan) = self.permission_plan(&prepared, &private, input, decision, false) else {
            return false;
        };
        matches!(
            self.preview_effect(&plan, &prepared).await,
            Ok(PermissionCreateEffect::Allow)
        )
    }
}

fn decode_direct_input(
    nested_call: bool,
    vocabulary: &LensVocabulary,
    canonical_tool: &str,
    input: BoundedToolInput,
) -> Result<(BoundedToolInput, bool), &'static str> {
    if nested_call {
        return Ok((input, false));
    }
    match vocabulary.decode_wire_input_checked(canonical_tool, input) {
        WireDecodeResult::Unchanged(decoded)
        | WireDecodeResult::Decoded(decoded) => Ok((decoded, false)),
        WireDecodeResult::CreateOnly(decoded) => Ok((decoded, true)),
        WireDecodeResult::Invalid(reason) => Err(reason),
        WireDecodeResult::Ambiguous(_) => Err(
            "tool input is invalid: conflicting alias and canonical parameters; pass only the advertised parameter name",
        ),
        WireDecodeResult::BoundExceeded(_) => {
            Err("tool input exceeds the product size bound after decoding")
        }
    }
}

/// The call's input as JSON when it is a slip away from it.
pub(super) fn well_formed(
    input: BoundedToolInput,
    observation: Option<&shadow::Dispatch>,
) -> BoundedToolInput {
    let Some(repaired) = call_repair::well_formed(&input) else {
        return input;
    };
    if let Some(observation) = observation {
        observation.repaired(Repair::Syntax);
    }
    repaired
}

fn arguments(input: &BoundedToolInput) -> Option<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_slice(input.as_bytes()) {
        Ok(serde_json::Value::Object(arguments)) => Some(arguments),
        _ => None,
    }
}

fn encoded(arguments: serde_json::Map<String, serde_json::Value>) -> Option<BoundedToolInput> {
    let bytes = serde_json::to_vec(&serde_json::Value::Object(arguments)).ok()?;
    BoundedToolInput::new(bytes).ok()
}

fn path_input(path: &str) -> Option<BoundedToolInput> {
    encoded(serde_json::Map::from_iter([(
        "path".to_owned(),
        path.into(),
    )]))
}
