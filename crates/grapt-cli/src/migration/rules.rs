//! Check the native directory as it will exist, including retained declarations.
use super::{files, graph, metadata};
use crate::migration::MigrationError;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

pub(super) fn markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

pub(super) fn validate(
    roots: &[(PathBuf, PathBuf, bool)],
    writes: &[(PathBuf, Vec<u8>)],
) -> Result<(), MigrationError> {
    let mut directories = BTreeSet::new();
    for (path, scope, rule) in roots {
        if *rule {
            directories.insert((
                path.parent()
                    .ok_or(MigrationError::Rule("has no directory"))?
                    .to_path_buf(),
                scope.clone(),
            ));
        }
    }
    let mut total_files = 0usize;
    let mut total_input = 0usize;
    let mut total_expanded = 0usize;
    let mut total_entries = 0usize;
    for (directory, scope) in directories {
        let mut entries = BTreeSet::new();
        if files::exists(&directory)? {
            for entry in std::fs::read_dir(&directory)
                .map_err(MigrationError::io("native rule directory is unreadable"))?
            {
                entries.insert(
                    entry
                        .map_err(MigrationError::io(
                            "native rule directory entry is unreadable",
                        ))?
                        .path(),
                );
                if entries.len() > 256 {
                    return Err(MigrationError::PostImport(
                        "native rules exceed 256 directory entries",
                    ));
                }
            }
        }
        for (path, _) in writes {
            if path.parent() == Some(directory.as_path()) {
                entries.insert(path.clone());
            }
        }
        total_entries = total_entries.saturating_add(entries.len());
        if total_entries > 256 {
            return Err(MigrationError::PostImport(
                "native rules exceed 256 directory entries",
            ));
        }
        for path in entries.into_iter().filter(|path| markdown(path)) {
            total_files += 1;
            if total_files > 64 {
                return Err(MigrationError::PostImport(
                    "native rules exceed 64 Markdown files",
                ));
            }
            let bytes = if let Some((_, bytes)) = writes.iter().find(|(target, _)| *target == path)
            {
                bytes.clone()
            } else {
                let resolved = std::fs::canonicalize(&path)
                    .map_err(MigrationError::io("existing native rule is unresolved"))?;
                if !resolved.starts_with(&scope) {
                    return Err(MigrationError::ExistingNativeRule("escapes its scope"));
                }
                files::read(&resolved)?.ok_or(MigrationError::ExistingNativeRule("disappeared"))?
            };
            total_input = total_input.saturating_add(bytes.len());
            if total_input > 1024 * 1024 {
                return Err(MigrationError::PostImport(
                    "native rule source input exceeds 1 MiB",
                ));
            }
            if !metadata::scoped(
                std::str::from_utf8(&bytes).map_err(MigrationError::not_utf8("native rule"))?,
            )? {
                return Err(MigrationError::Native(
                    "scoped rule requires paths or globs frontmatter",
                ));
            }
            total_expanded =
                total_expanded.saturating_add(graph::validate(&path, &scope, true, writes)?);
            if total_expanded > 65_536 {
                return Err(MigrationError::PostImportScopedRulesTooLarge);
            }
        }
    }
    Ok(())
}
