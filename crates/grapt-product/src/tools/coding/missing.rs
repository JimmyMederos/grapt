//! Missing reads may suggest directory entries only through an authorized list.
use super::*;

fn parent(root: &Path, requested: &str) -> Result<Option<(String, PathBuf)>, MissingReadError> {
    let relative = relative_path(root, requested)?;
    let requested = relative
        .to_str()
        .ok_or(MissingReadError::PathNotUtf8)?
        // Only where it separates: elsewhere it is part of the name.
        .replace(std::path::MAIN_SEPARATOR, "/");
    let mut current = root.to_path_buf();
    for (depth, part) in relative.components().enumerate() {
        if depth >= 32 {
            return Ok(None);
        }
        let Component::Normal(name) = part else {
            continue;
        };
        if name.to_str().is_some_and(discovery::excluded) {
            return Ok(None);
        }
        let next = current.join(name);
        match std::fs::symlink_metadata(&next) {
            Ok(metadata) if metadata.is_dir() && !is_link(&metadata) => current = next,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some((requested, current)));
            }
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

pub(super) fn prepare(
    root: &Path,
    requested: &str,
) -> Result<Option<PreparedEffect>, MissingReadError> {
    let Some((requested, parent)) = parent(root, requested)? else {
        return Ok(None);
    };
    let resource = path_text(&parent);
    Ok(Some(PreparedEffect {
        capability: filesystem_capability(EffectClass::FilesystemRead, &resource, false),
        target: EffectTarget::Coding(CodingTarget::MissingRead { requested, parent }),
        action: LIST_TOOL.to_owned(),
        resource,
    }))
}

pub(super) fn run(
    root: &Path,
    private: &PrivatePaths,
    requested: &str,
    expected: &Path,
) -> Result<Vec<u8>, MissingReadError> {
    let Some((_, parent)) = parent(root, requested)? else {
        return Err(MissingReadError::ReadChanged(requested.into()));
    };
    if parent != expected {
        return Err(MissingReadError::ParentChanged(requested.into()));
    }
    let relative = parent
        .strip_prefix(root)
        .map_err(|_| MissingReadError::ParentEscapes)?;
    let label = if relative.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        path_text(relative)
    };
    let listing = walk(root, private, &parent, None, |scope| {
        discovery::list(scope, 16)
    })
    .map_err(|error| MissingReadError::ListingUnavailable {
        requested: requested.into(),
        label: label.clone(),
        reason: error,
    })?;
    let mut listing: serde_json::Value = serde_json::from_slice(&listing)?;
    loop {
        let text = serde_json::to_string(&listing)?;
        if text.len() <= 8192 {
            return Err(MissingReadError::Listing {
                requested: requested.into(),
                label,
                text,
            });
        }
        let entries = listing["entries"]
            .as_array_mut()
            .ok_or(MissingReadError::EntriesAbsentOrInvalid)?;
        if entries.pop().is_none() {
            return Err(MissingReadError::ListingBound {
                requested: requested.into(),
                label,
            });
        }
        listing["truncated"] = true.into();
        listing["complete"] = false.into();
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum MissingReadError {
    #[error("read path is not UTF-8")]
    PathNotUtf8,
    #[error("read parent escaped workspace")]
    ParentEscapes,
    #[error("parent listing has no entries")]
    EntriesAbsentOrInvalid,
    #[error("{0}")]
    RelativePath(#[from] RelativePathError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0} changed after preparation; retry the read")]
    ReadChanged(String),
    #[error("{0} parent changed after preparation; retry the read")]
    ParentChanged(String),
    #[error(
        "{requested} not found; nearest existing parent: {label}; entries unavailable: {reason}"
    )]
    ListingUnavailable {
        requested: String,
        label: String,
        #[source]
        reason: discovery::SearchError,
    },
    #[error("{requested} not found; nearest existing parent: {label}; entries: {text}")]
    Listing {
        requested: String,
        label: String,
        text: String,
    },
    #[error("{requested} not found; nearest existing parent: {label}; entries unavailable: diagnostic byte bound")]
    ListingBound { requested: String, label: String },
}
