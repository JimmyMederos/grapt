//! Scheduling keys for the paths the model requested. They never grant
//! authority: hooks, permission checks and publication still resolve targets.
use crate::tools::{
    catalog::documents::{EditNotebookArguments, EDIT_NOTEBOOK_TOOL},
    coding::{patch, WriteArguments},
    decode_tool_input, paths, EditArguments, APPLY_PATCH_TOOL, EDIT_TOOL, PATCH_TOOL, WRITE_TOOL,
};
use grapt_runtime::BoundedToolInput;
use grapt_types::path::{comparison_key, FOLDS_ASCII_CASE};
use std::path::{Component, Path, PathBuf};

pub(super) fn keys(root: &Path, tool: &str, input: &BoundedToolInput) -> Option<Vec<PathBuf>> {
    let requested = match tool {
        EDIT_TOOL => vec![decode_tool_input::<EditArguments>(input).ok()?.path.into()],
        WRITE_TOOL => vec![decode_tool_input::<WriteArguments>(input)
            .ok()?
            .path
            .as_str()
            .into()],
        EDIT_NOTEBOOK_TOOL => vec![decode_tool_input::<EditNotebookArguments>(input)
            .ok()?
            .path
            .as_str()
            .into()],
        PATCH_TOOL => decode_tool_input::<patch::PatchArguments>(input)
            .ok()?
            .operations
            .into_paths(),
        APPLY_PATCH_TOOL => patch::apply_patch::requested_paths(input)?,
        _ => return None,
    };
    requested.iter().map(|path| key(root, path)).collect()
}

fn key(root: &Path, path: &Path) -> Option<PathBuf> {
    paths::validate_spelling(path).ok()?;
    let text = path.to_str()?;
    // Neither short names nor non-ASCII case aliases can be resolved here.
    if path.file_name().is_none()
        || text.contains('\0')
        || (FOLDS_ASCII_CASE && !text.is_ascii())
        || (cfg!(windows) && text.contains('~'))
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || (!path.is_absolute()
            && (path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_)))))
    {
        return None;
    }
    let absolute = root.join(path);
    let spelling = comparison_key(absolute.to_str()?);
    Some(Path::new(&spelling).components().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lexical_keys_match_across_spellings_and_both_patch_formats(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::current_dir()?;
        let targets = |tool, value: serde_json::Value| {
            let input = BoundedToolInput::new(value.to_string().into_bytes()).ok()?;
            keys(&root, tool, &input)
        };
        let write = |path: &Path| targets("write", json!({"path":path,"content":"x"}));
        let source = write(Path::new("./src//a")).ok_or("source")?;
        assert_eq!(write(&root.join("src/a")), Some(source.clone()));
        assert_eq!(
            write(Path::new("src/A")) == Some(source.clone()),
            FOLDS_ASCII_CASE
        );
        assert!(write(Path::new("src/../a")).is_none());
        let text = "*** Begin Patch\n*** Update File: src/a\n*** Move to: src/b\n@@\n-x\n+y\n*** End Patch";
        let rename =
            json!({"op":"rename","from":"src/a","to":"src/b","before_sha256":"0".repeat(64)});
        let mut both = source;
        both.extend(write(Path::new("src/b")).ok_or("destination")?);
        assert_eq!(
            targets("apply_patch", json!({"input":text})),
            Some(both.clone())
        );
        assert_eq!(targets("patch", json!({"operations":[rename]})), Some(both));
        assert!(targets("apply_patch", json!({"input":text.replace("src/b","../b")})).is_none());
        assert!(targets("apply_patch", json!({"input":"bad patch"})).is_none());
        Ok(())
    }
}
