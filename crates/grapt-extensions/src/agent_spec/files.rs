//! Bounded, deterministic capture. Missing roots are normal; unreadable inputs fail.
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::AgentSpecError;
use crate::authority_path::linked;

#[derive(Debug, Default)]
pub struct Capture {
    pub entries: usize,
    pub bytes: usize,
    pub aliases: Vec<PathBuf>,
}

/// Imported sources select one flat extension; native sources recurse through Markdown.
pub fn collect(
    root: &Path,
    entries: &mut usize,
    extension: Option<&str>,
    user_owned: bool,
    aliases: &mut Vec<PathBuf>,
) -> Result<Vec<PathBuf>, AgentSpecError> {
    let mut pending = vec![(root.to_path_buf(), 0)];
    let mut paths = Vec::new();
    while let Some((directory, depth)) = pending.pop() {
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if linked(&metadata) && user_owned => {
                aliases.push(fs::canonicalize(&directory).map_err(|source| {
                    AgentSpecError::LabeledIo {
                        label: "agent directory",
                        path: directory.clone(),
                        source,
                    }
                })?);
            }
            Ok(metadata) if linked(&metadata) => {
                return Err(AgentSpecError::PathReason {
                    path: directory,
                    reason: "linked agent directory is not loaded; place definitions in a regular directory",
                });
            }
            Ok(_) => {}
            Err(error) if depth == 0 && error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(AgentSpecError::LabeledIo {
                    label: "agent directory",
                    path: directory,
                    source,
                });
            }
        }
        let read = fs::read_dir(&directory).map_err(|source| AgentSpecError::LabeledIo {
            label: "agent directory",
            path: directory.clone(),
            source,
        })?;
        for entry in read {
            *entries += 1;
            if *entries > 2048 {
                return Err(AgentSpecError::PathReason {
                    path: directory,
                    reason: "agent discovery exceeds 2048 entries",
                });
            }
            let entry = entry.map_err(|source| AgentSpecError::LabeledIo {
                label: "agent directory",
                path: directory.clone(),
                source,
            })?;
            if crate::catalog_markdown::ignored_catalog_entry(&entry.file_name()) {
                continue;
            }
            collect_entry(
                &directory,
                entry.path(),
                depth,
                extension,
                user_owned,
                &mut pending,
                &mut paths,
            )?;
        }
    }
    paths.sort();
    Ok(paths)
}

fn collect_entry(
    directory: &Path,
    path: PathBuf,
    depth: usize,
    extension: Option<&str>,
    user_owned: bool,
    pending: &mut Vec<(PathBuf, usize)>,
    paths: &mut Vec<PathBuf>,
) -> Result<(), AgentSpecError> {
    if path.as_os_str().len() > 4096 {
        return Err(AgentSpecError::PathReason {
            path: directory.to_path_buf(),
            reason: "agent path exceeds 4096 bytes",
        });
    }
    // Documentation and unrelated links are not agent declarations.
    let documentation = extension.is_none()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("README.md"));
    let metadata = fs::symlink_metadata(&path).map_err(|source| AgentSpecError::LabeledIo {
        label: "agent source",
        path: path.clone(),
        source,
    })?;
    let candidate = !documentation
        && path.extension().is_some_and(|ext| match extension {
            Some(selected) => ext == selected,
            None => ext == "md" || (depth == 0 && ext == "toml"),
        });
    if linked(&metadata) {
        let directory_link = metadata.is_dir()
            || match fs::metadata(&path) {
                Ok(target) => target.is_dir(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(source) => {
                    return Err(AgentSpecError::LabeledIo {
                        label: "agent source",
                        path,
                        source,
                    });
                }
            };
        if user_owned && directory_link {
            if extension.is_none() {
                if depth == 16 {
                    return Err(AgentSpecError::PathReason {
                        path,
                        reason: "agent discovery exceeds 16 directory levels",
                    });
                }
                pending.push((path, depth + 1));
            }
            return Ok(());
        }
        if candidate || directory_link {
            return Err(AgentSpecError::PathReason {
                path,
                reason: "linked agent source is not loaded; place definitions in regular files and directories",
            });
        }
        return Ok(());
    }
    if metadata.is_dir() && extension.is_none() {
        if depth == 16 {
            return Err(AgentSpecError::PathReason {
                path,
                reason: "agent discovery exceeds 16 directory levels",
            });
        }
        pending.push((path, depth + 1));
    } else if candidate {
        if !metadata.is_file() {
            return Err(AgentSpecError::PathReason {
                path,
                reason: "agent definition must be a regular file",
            });
        }
        paths.push(path);
    }
    Ok(())
}

pub fn read_text(path: &Path, total: &mut usize) -> Result<String, AgentSpecError> {
    let file = open_regular(path).map_err(|source| AgentSpecError::CaptureIo {
        path: path.to_path_buf(),
        context: "cannot open",
        source,
    })?;
    let identity = same_file::Handle::from_file(file).map_err(|source| AgentSpecError::PathIo {
        path: path.to_path_buf(),
        source,
    })?;
    let mut text = String::new();
    identity
        .as_file()
        .take(64 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|source| AgentSpecError::CaptureIo {
            path: path.to_path_buf(),
            context: "cannot read UTF-8",
            source,
        })?;
    *total += text.len();
    if text.len() > 64 * 1024 || *total > 1024 * 1024 {
        return Err(AgentSpecError::PathReason {
            path: path.to_path_buf(),
            reason: "agent definitions exceed the 64 KiB file or 1 MiB aggregate bound",
        });
    }
    let reopened = open_regular(path).map_err(|source| AgentSpecError::PathIo {
        path: path.to_path_buf(),
        source,
    })?;
    let current =
        same_file::Handle::from_file(reopened).map_err(|source| AgentSpecError::PathIo {
            path: path.to_path_buf(),
            source,
        })?;
    if identity != current {
        return Err(AgentSpecError::PathReason {
            path: path.to_path_buf(),
            reason: "agent definition changed during capture",
        });
    }
    Ok(text)
}

pub fn read_markdown(
    path: &Path,
    total: &mut usize,
) -> Result<(yaml_rust2::Yaml, String), AgentSpecError> {
    let text = read_text(path, total)?;
    let markdown =
        crate::catalog_markdown::parse(&text).map_err(|source| AgentSpecError::Markdown {
            path: path.to_path_buf(),
            source,
        })?;
    Ok((markdown.metadata, markdown.content))
}

// The same no-follow, nonblocking capture used by coding/patch/staging.
// Check the opened object: discovery metadata cannot constrain a later open.
fn open_regular(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        // Retain the directory entry while capturing and checking its identity.
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(0x1 | 0x2);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || linked(&metadata) {
        return Err(std::io::Error::other(
            "agent definition must be a regular file",
        ));
    }
    Ok(file)
}
