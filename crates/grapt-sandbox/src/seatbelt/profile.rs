// Copyright 2025 OpenAI. Apache-2.0.
// . Modified: globally intersect
// writable grants with protected paths, bounded arguments and authority anchors.
use crate::{NetworkAccess, Policy, SandboxError};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
const MAX_PARAMETERS: usize = 512;
const BASE: &str = include_str!("base.sbpl");
const NETWORK: &str = include_str!("network.sbpl");

pub(super) struct Profile {
    pub text: String,
    pub parameters: Vec<(String, PathBuf)>,
}

impl Profile {
    #[cfg(target_os = "macos")]
    pub(super) fn passthrough_stderr(&mut self, descriptor: i32) -> Result<(), SandboxError> {
        let parameter = self.parameter(format!("/dev/fd/{descriptor}").into())?;
        self.text.push_str(&format!(
            "(allow file-read* file-write* (literal {parameter}))\n"
        ));
        self.check_bound()
    }

    fn check_bound(&self) -> Result<(), SandboxError> {
        // Include "-p", its terminator, the profile terminator and each "-Dkey=value\0".
        let bytes = self.text.len()
            + 4
            + self
                .parameters
                .iter()
                .map(|(key, path)| key.len() + path.as_os_str().len() + 4)
                .sum::<usize>();
        if bytes > MAX_ARGUMENT_BYTES {
            return Err(SandboxError::Preparation(
                "Seatbelt profile exceeds 128 KiB".into(),
            ));
        }
        Ok(())
    }

    fn parameter(&mut self, path: PathBuf) -> Result<String, SandboxError> {
        if path.to_str().is_none_or(|value| value.len() > 32 * 1024) {
            return Err(SandboxError::Preparation(
                "Seatbelt resolved path is not bounded Unicode".into(),
            ));
        }
        if let Some((key, _)) = self
            .parameters
            .iter()
            .find(|(_, value)| value.as_os_str() == path.as_os_str())
        {
            return Ok(format!("(param \"{key}\")"));
        }
        if self.parameters.len() >= MAX_PARAMETERS {
            return Err(SandboxError::Preparation(
                "Seatbelt policy exceeds 512 path parameters".into(),
            ));
        }
        let key = format!("PATH_{}", self.parameters.len());
        self.parameters.push((key.clone(), path));
        Ok(format!("(param \"{key}\")"))
    }

    fn grant_reads(
        &mut self,
        policy: &Policy,
        piped_executable: Option<&Path>,
        denied: &[PathBuf],
    ) -> Result<(), SandboxError> {
        let mut reads = policy
            .readable_roots
            .iter()
            .chain(&policy.writable_roots)
            .map(|path| resolved(path))
            .collect::<Result<BTreeSet<_>, _>>()?;
        let mut libraries = BTreeSet::new();
        let mut images = BTreeSet::new();
        if let Some(executable) = piped_executable {
            // Only these images and system libraries may supply native code.
            // In particular, neither plugin sources nor scratch space qualify.
            for image in [executable, Path::new("/usr/bin/env")] {
                images.insert(std::fs::canonicalize(image).map_err(|error| {
                    SandboxError::Preparation(format!("Seatbelt image is unavailable: {error}"))
                })?);
            }
            for path in [
                "/System/Library",
                "/System/Cryptexes",
                "/System/Volumes/Preboot/Cryptexes",
                "/usr/lib",
            ]
            .map(Path::new)
            {
                if path.is_dir() {
                    libraries.insert(resolved(path)?);
                }
            }
            reads.extend(libraries.iter().cloned());
            reads.extend(images.iter().cloned());
            for path in [
                "/private/var/db/dyld",
                "/private/var/db/timezone",
                "/usr/share/icu",
                "/usr/share/zoneinfo",
                "/usr/share/locale",
            ]
            .map(Path::new)
            {
                if path.is_dir() {
                    reads.insert(resolved(path)?);
                }
            }
        }

        let mut parents = BTreeSet::new();
        let mut read = String::new();
        let mut map = String::new();
        for path in &reads {
            if denied.iter().any(|root| path.starts_with(root)) {
                continue;
            }
            let parameter = self.parameter(path.clone())?;
            let kind = if images.contains(path) {
                "literal"
            } else {
                "subpath"
            };
            let filter = format!(" ({kind} {parameter})");
            read.push_str(&filter);
            if piped_executable.is_none() || images.contains(path) || libraries.contains(path) {
                map.push_str(&filter);
            }
            parents.extend(ancestors(path)?.into_iter().skip(1));
        }
        if !read.is_empty() {
            self.text.push_str(&format!("\n(allow file-read*{read})\n"));
        }
        if !map.is_empty() {
            self.text
                .push_str(&format!("(allow file-map-executable{map})\n"));
        }
        // Parents get metadata reads only; `/` alone also has a data read from the base policy, for dyld.
        for parent in parents {
            if !reads.contains(parent) {
                let parameter = self.parameter(parent.to_path_buf())?;
                self.text.push_str(&format!(
                    "(allow file-read-metadata (literal {parameter}))\n"
                ));
            }
        }
        self.grant_system_symlink_aliases(&reads)?;
        Ok(())
    }

    fn grant_system_symlink_aliases(
        &mut self,
        reads: &BTreeSet<PathBuf>,
    ) -> Result<(), SandboxError> {
        // On macOS, `/var` and `/tmp` are system symlinks to `/private/{var,tmp}`.
        // Allow traversing only those exact symlink nodes when a granted root lives beneath them
        // so tools like Node `--permission` can stat/open admitted paths via either alias.
        for (canonical, alias) in [("/private/var", "/var"), ("/private/tmp", "/tmp")] {
            if reads.iter().any(|path| path.starts_with(canonical))
                && std::fs::symlink_metadata(alias).is_ok_and(|meta| meta.is_symlink())
                && std::fs::canonicalize(alias).is_ok_and(|target| target == Path::new(canonical))
            {
                let parameter = self.parameter(PathBuf::from(alias))?;
                self.text.push_str(&format!(
                    "(allow file-read-metadata file-read-data (require-all (literal {parameter}) (vnode-type SYMLINK)))\n"
                ));
            }
        }
        Ok(())
    }

    fn absent_name_filter(&mut self, path: &Path) -> Result<String, SandboxError> {
        let parent = path.parent().ok_or_else(|| {
            SandboxError::Preparation("Seatbelt absent path has no parent".into())
        })?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                SandboxError::Preparation("Seatbelt absent path has no Unicode name".into())
            })?;
        let mut pattern = String::new();
        for ch in name.chars() {
            if ch.is_ascii_alphabetic() {
                pattern.push('[');
                pattern.push(ch.to_ascii_lowercase());
                pattern.push(ch.to_ascii_uppercase());
                pattern.push(']');
            } else {
                if ".\\+*?[^]$(){}|".contains(ch) {
                    pattern.push('\\');
                }
                pattern.push(ch);
            }
        }
        // The kernel has no existing vnode to canonicalize at creation time.
        // Keep the existing parent exact and apply the name filter to the slot.
        let parent = self.parameter(parent.to_path_buf())?;
        let pattern = self.parameter(PathBuf::from(format!("/{pattern}(/|$)")))?;
        Ok(format!(
            "(regex (string-append \"^\" (regex-quote {parent}) {pattern}))"
        ))
    }
}

/// Resolve missing names from their nearest existing parent without creating
/// anything. Both logical paths and resolved targets are retained as exclusions.
fn resolved(path: &Path) -> Result<PathBuf, SandboxError> {
    let mut suffix = Vec::new();
    let mut current = path;
    for _ in 0..64 {
        match std::fs::canonicalize(current) {
            Ok(mut root) => {
                for component in suffix.into_iter().rev() {
                    root.push(component);
                }
                return Ok(root);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(current).is_ok() {
                    return Err(SandboxError::Preparation(
                        "Seatbelt protected path contains a dangling symlink".into(),
                    ));
                }
                suffix.push(current.file_name().ok_or_else(|| {
                    SandboxError::Preparation("Seatbelt path has no existing parent".into())
                })?);
                current = current.parent().ok_or_else(|| {
                    SandboxError::Preparation("Seatbelt path has no parent".into())
                })?;
            }
            Err(error) => {
                return Err(SandboxError::Preparation(format!(
                    "Seatbelt path cannot be resolved: {error}"
                )))
            }
        }
    }
    Err(SandboxError::Preparation(
        "Seatbelt path exceeds 64 ancestors".into(),
    ))
}

fn ancestors(path: &Path) -> Result<Vec<&Path>, SandboxError> {
    let ancestors = path.ancestors().take(65).collect::<Vec<_>>();
    if ancestors.len() > 64 {
        return Err(SandboxError::Preparation(
            "Seatbelt path exceeds 64 ancestors".into(),
        ));
    }
    Ok(ancestors)
}

fn roots(paths: &[PathBuf]) -> Result<BTreeMap<PathBuf, bool>, SandboxError> {
    paths
        .iter()
        .map(|path| {
            let root = std::fs::canonicalize(path).map_err(|error| {
                SandboxError::Preparation(format!("Seatbelt grant is unavailable: {error}"))
            })?;
            // Top-level aliases are OS-owned on macOS. Refuse mutable symlinks
            // below them instead of silently granting a different subtree.
            for ancestor in ancestors(path)? {
                let metadata = std::fs::symlink_metadata(ancestor).map_err(|error| {
                    SandboxError::Preparation(format!(
                        "Seatbelt grant cannot be inspected: {error}"
                    ))
                })?;
                if metadata.is_symlink() && ancestor.parent().and_then(Path::parent).is_some() {
                    return Err(SandboxError::Preparation(
                        "Seatbelt writable grant contains a mutable symlink".into(),
                    ));
                }
            }
            let directory = std::fs::metadata(&root)
                .map_err(|error| {
                    SandboxError::Preparation(format!(
                        "Seatbelt grant cannot be inspected: {error}"
                    ))
                })?
                .is_dir();
            Ok((root, directory))
        })
        .collect()
}

pub(super) fn prepare(
    policy: &Policy,
    piped_executable: Option<&Path>,
) -> Result<Profile, SandboxError> {
    let writable = roots(&policy.writable_roots)?;
    let denied = policy
        .denied_paths
        .iter()
        .map(|path| resolved(path))
        .collect::<Result<Vec<_>, _>>()?;
    let carveouts = policy
        .protected_paths
        .iter()
        .chain(&policy.denied_paths)
        .cloned()
        .collect::<Vec<_>>();
    #[cfg(unix)]
    {
        crate::aliases::check_denied(&denied)?;
        let ordinary = policy
            .protected_paths
            .iter()
            .filter(|path| !denied.iter().any(|root| path.starts_with(root)))
            .cloned()
            .collect::<Vec<_>>();
        crate::aliases::check(
            &ordinary,
            &writable.keys().cloned().collect::<Vec<_>>(),
            None,
        )?;
    }
    let Protected {
        paths: protected,
        absent,
    } = protected_paths(&carveouts, &writable, &policy.writable_roots)?;
    let mut result = Profile {
        text: BASE.into(),
        parameters: Vec::new(),
    };
    result.grant_reads(policy, piped_executable, &denied)?;
    let mut grant = String::new();
    for (path, directory) in &writable {
        let parameter = result.parameter(path.clone())?;
        let filter = if *directory { "subpath" } else { "literal" };
        grant.push_str(&format!(" ({filter} {parameter})"));
    }
    if !grant.is_empty() {
        result.text.push_str(&format!(
            "(allow file-write* (require-all (require-any{grant})"
        ));
        for path in &protected {
            let parameter = result.parameter(path.clone())?;
            result.text.push_str(&format!(
                " (require-not (literal {parameter})) (require-not (subpath {parameter}))"
            ));
        }
        for path in absent {
            if writable.keys().any(|root| path.starts_with(root)) {
                let filter = result.absent_name_filter(&path)?;
                result.text.push_str(&format!(" (require-not {filter})"));
            }
        }
        result.text.push_str("))\n");
    }
    for path in denied {
        let parameter = result.parameter(path)?;
        result.text.push_str(&format!(
            "(deny file-read* file-map-executable (literal {parameter}) (subpath {parameter}))\n"
        ));
    }
    let mut anchors = writable.keys().cloned().collect::<BTreeSet<_>>();
    for path in &protected {
        for ancestor in ancestors(path)?.into_iter().skip(1) {
            if writable.keys().any(|root| ancestor.starts_with(root)) {
                anchors.insert(ancestor.to_path_buf());
            }
        }
    }
    for anchor in anchors {
        let parameter = result.parameter(anchor)?;
        result.text.push_str(&format!(
            "(deny file-write-unlink (require-all (literal {parameter}) (vnode-type DIRECTORY)))\n"
        ));
    }
    result
        .text
        .push_str("(deny system-fcntl (fcntl-command 80 110))\n");
    if policy.network == NetworkAccess::On {
        result.text.push_str(NETWORK);
    } else {
        result.text.push_str("(deny network*)\n");
    }
    result.check_bound()?;
    Ok(result)
}

struct Protected {
    paths: BTreeSet<PathBuf>,
    absent: BTreeSet<PathBuf>,
}

fn protected_paths(
    carveouts: &[PathBuf],
    writable: &BTreeMap<PathBuf, bool>,
    requested_writable: &[PathBuf],
) -> Result<Protected, SandboxError> {
    let mut protected = BTreeSet::new();
    let mut absent = BTreeSet::new();
    for path in carveouts {
        protected.insert(path.clone());
        protected.insert(resolved(path)?);
        // Missing config parents must remain absent, and existing mutable
        // symlinks must not be retargetable after their target was resolved.
        for ancestor in ancestors(path)?.into_iter().rev() {
            match std::fs::symlink_metadata(ancestor) {
                Ok(metadata) if metadata.is_symlink() => {
                    // Resolve the parent, not the link: `..` and immutable
                    // aliases can hide the writable entry's lexical prefix.
                    let parent = ancestor.parent().ok_or_else(|| {
                        SandboxError::Preparation("Seatbelt link has no parent".into())
                    })?;
                    let entry = std::fs::canonicalize(parent)
                        .map_err(|error| {
                            SandboxError::Preparation(format!(
                                "Seatbelt link parent is unavailable: {error}"
                            ))
                        })?
                        .join(ancestor.file_name().ok_or_else(|| {
                            SandboxError::Preparation("Seatbelt link has no name".into())
                        })?);
                    if writable
                        .keys()
                        .chain(requested_writable)
                        .any(|root| ancestor.starts_with(root) || entry.starts_with(root))
                    {
                        return Err(SandboxError::Preparation(format!(
                            "Seatbelt protected path crosses a writable symlink: {}; replace it with the file or directory it names",
                            ancestor.display()
                        )));
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    protected.insert(ancestor.to_path_buf());
                    let canonical = resolved(ancestor)?;
                    protected.insert(canonical.clone());
                    absent.insert(canonical);
                    break;
                }
                Err(error) => {
                    return Err(SandboxError::Preparation(format!(
                        "Seatbelt protected path is unavailable: {error}"
                    )))
                }
            }
        }
    }
    Ok(Protected {
        paths: protected,
        absent,
    })
}

#[cfg(all(test, unix))]
#[path = "profile_tests.rs"]
mod tests;
