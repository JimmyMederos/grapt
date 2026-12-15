//! Instruction bytes and their immutable acquisition provenance.
//! Never reopen a checked pathname through the shared source cache.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use grapt_config::{ConfigSourcePath, MaxPathBytes};

use super::{InstructionsError, MAX_FILE_BYTES};
use crate::source_file::{is_symlink_refusal, open_contained, open_contained_nofollow};

pub(super) struct InstructionFile {
    pub(super) path: PathBuf,
    pub(super) scope: PathBuf,
    pub(super) text: String,
}

fn normalize_within_scope(scope: &Path, relative: &Path) -> Option<PathBuf> {
    let mut normalized = scope.to_path_buf();
    let mut depth = 0usize;
    for component in relative.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(segment) => {
                normalized.push(segment);
                depth += 1;
            }
            std::path::Component::ParentDir => {
                if depth == 0 {
                    return None;
                }
                normalized.pop();
                depth -= 1;
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    Some(normalized)
}

/// Read a scoped instruction file from its uncollapsed `unfollowed` path
/// relative to `supplied_scope`, without joining onto a verbatim prefix or
/// pre-canonicalizing intermediate segments before the link-refusing walk.
pub(super) fn read_scoped_relative(
    supplied_scope: &Path,
    unfollowed: &Path,
) -> Result<Option<InstructionFile>, InstructionsError> {
    let joined = supplied_scope.join(unfollowed);
    ConfigSourcePath::new(&joined, MaxPathBytes::try_new(4096)?)?;
    let target = normalize_within_scope(supplied_scope, unfollowed)
        .ok_or(InstructionsError::OutsideScope)?;
    ConfigSourcePath::new(&target, MaxPathBytes::try_new(4096)?)?;
    #[cfg(feature = "testkit")]
    testing::observe(testing::Phase::Opening, &target);
    let opened = match open_contained_nofollow(supplied_scope, unfollowed) {
        Ok(opened) => opened,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if is_symlink_refusal(&error) => {
            if std::fs::canonicalize(&joined)
                .is_ok_and(|resolved| resolved.strip_prefix(supplied_scope).is_err())
            {
                return Err(InstructionsError::OutsideScope);
            }
            return Err(InstructionsError::Symlink);
        }
        Err(error) => return Err(InstructionsError::Unreadable(error)),
    };
    finish_read(target, supplied_scope.to_path_buf(), opened)
}

pub(super) fn read_file(
    raw_path: &Path,
    scope: Option<&Path>,
) -> Result<Option<InstructionFile>, InstructionsError> {
    if let Some(supplied_scope) = scope {
        let unfollowed = raw_path
            .strip_prefix(supplied_scope)
            .map_err(|_| InstructionsError::OutsideScope)?;
        return read_scoped_relative(supplied_scope, unfollowed);
    }
    let path = ConfigSourcePath::new(raw_path, MaxPathBytes::try_new(4096)?)?;
    // Global instruction links retain their existing resolved-parent exception.
    let target = match std::fs::canonicalize(path.as_path()) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstructionsError::Resolve(error)),
    };
    ConfigSourcePath::new(&target, MaxPathBytes::try_new(4096)?)?;
    let scope = target.parent().unwrap_or(&target).to_owned();
    let relative = target
        .strip_prefix(&scope)
        .map_err(|_| InstructionsError::OutsideScope)?;
    #[cfg(feature = "testkit")]
    testing::observe(testing::Phase::Opening, &target);
    let opened = open_contained(&scope, relative).map_err(InstructionsError::Unreadable)?;
    finish_read(target, scope, opened)
}

fn finish_read(
    target: PathBuf,
    scope: PathBuf,
    opened: crate::source_file::OpenedResource,
) -> Result<Option<InstructionFile>, InstructionsError> {
    #[cfg(feature = "testkit")]
    testing::observe(testing::Phase::Opened, &target);
    let metadata = opened
        .file
        .metadata()
        .map_err(InstructionsError::Unreadable)?;
    if !metadata.is_file() {
        return Err(InstructionsError::NotRegularFile);
    }
    if !opened
        .inside(&scope)
        .map_err(InstructionsError::Unreadable)?
    {
        return Err(InstructionsError::OutsideScope);
    }
    if metadata.len() > MAX_FILE_BYTES as u64 {
        return Err(InstructionsError::FileBound);
    }
    #[cfg(feature = "testkit")]
    testing::observe(testing::Phase::Reading, &target);
    let mut bytes = Vec::new();
    // Keep the handle and its Windows directory pins alive through this read.
    (&opened.file)
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(InstructionsError::Unreadable)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(InstructionsError::FileBound);
    }
    let text = String::from_utf8(bytes).map_err(|_| InstructionsError::NotUtf8)?;
    Ok(Some(InstructionFile {
        path: target,
        scope,
        text,
    }))
}

#[cfg(feature = "testkit")]
pub mod testing {
    use std::cell::RefCell;
    use std::path::Path;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Phase {
        Opening,
        Opened,
        Reading,
    }
    type Observer = Box<dyn FnMut(Phase, &Path)>;
    thread_local! {
        static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
    }
    #[derive(Debug)]
    pub struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OBSERVER.with(|slot| *slot.borrow_mut() = None);
        }
    }
    pub fn install(observer: Observer) -> Reset {
        OBSERVER.with(|slot| *slot.borrow_mut() = Some(observer));
        Reset
    }
    pub(super) fn observe(phase: Phase, path: &Path) {
        OBSERVER.with(|slot| {
            if let Some(observer) = slot.borrow_mut().as_mut() {
                observer(phase, path);
            }
        });
    }
}
