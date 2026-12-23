//! Read-only base, writable roots, then protected and denied carveouts.
//! Copyright 2025 OpenAI.
//! Apache-2.0. Synthetic targets are owned by inode and removed only if empty
//! or, for placeholder files, unchanged.
use super::targets::{self, Placeholder, Target};
use crate::policy::Policy;
use crate::SandboxError;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const PRIVATE_TMP_BYTES: &str = "536870912"; // 512 MiB

/// How one path is carved out of the writable mounts.
#[derive(Clone, Copy)]
enum Carveout<'a> {
    /// Readable but not writable; `file` holds a missing file's placeholder.
    Protected { file: Option<&'a [u8]> },
    /// Neither readable nor writable; `file` holds a missing file's placeholder.
    Denied {
        helper: Option<&'a Path>,
        file: Option<&'a [u8]>,
    },
}

pub(super) struct Mounts {
    pub arguments: Vec<OsString>,
    targets: Vec<Target>,
    registry: PathBuf,
    helper_mount: Option<File>,
}

fn resolved_carveout(path: &Path, writable: &[PathBuf]) -> Result<PathBuf, SandboxError> {
    targets::resolved(path, |link| {
        if writable.iter().any(|root| link.starts_with(root)) {
            return Err(SandboxError::Preparation(format!(
                "sandbox protected path crosses a writable symlink: {}; replace it with the file or directory it names",
                link.display()
            )));
        }
        Ok(())
    })
}

fn canonical(path: &Path) -> Result<PathBuf, SandboxError> {
    fs::canonicalize(path).map_err(|e| {
        SandboxError::Preparation(format!(
            "sandbox root {} is unavailable: {e}",
            path.display()
        ))
    })
}

/// Whether `directory` can be covered in place: bubblewrap cannot mount
/// through a link anywhere in the path, and would refuse the whole command.
fn coverable(directory: &Path, writable: &[PathBuf]) -> bool {
    directory.is_dir()
        && fs::canonicalize(directory).is_ok_and(|real| real == directory)
        && !writable
            .iter()
            .any(|root| directory.starts_with(root) || root.starts_with(directory))
}

impl Mounts {
    pub fn native_leases(&self) -> impl Iterator<Item = &Path> {
        self.targets.iter().map(Target::lease_path)
    }

    pub fn helper_fd(&self) -> Option<BorrowedFd<'_>> {
        self.helper_mount.as_ref().map(AsFd::as_fd)
    }

    pub fn prepare(
        policy: &Policy,
        grants: &[crate::WriteTarget],
        helper: &Path,
    ) -> Result<Self, SandboxError> {
        Self::prepare_with_aliases(policy, grants, &[], Some(helper))
    }

    /// Platform aliases point at canonical read roots already in the policy.
    /// Create them before writable mounts and carveouts, so a library alias
    /// cannot restore access beneath a protected or denied path.
    pub fn prepare_with_aliases(
        policy: &Policy,
        grants: &[crate::WriteTarget],
        aliases: &[(PathBuf, PathBuf)],
        shell_helper: Option<&Path>,
    ) -> Result<Self, SandboxError> {
        let mut mounts = Self {
            arguments: Vec::new(),
            targets: Vec::new(),
            registry: targets::registry()?,
            helper_mount: None,
        };
        let mut readable = policy
            .readable_roots
            .iter()
            .map(|p| canonical(p))
            .collect::<Result<Vec<_>, _>>()?;
        let mut writable = policy
            .writable_roots
            .iter()
            .map(|p| {
                if grants.iter().any(|grant| grant.path() == p) {
                    Ok(p.clone())
                } else {
                    canonical(p)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        readable.sort_by_key(|p| p.components().count());
        writable.sort_by_key(|p| p.components().count());
        let private_tmp = shell_helper.is_some();
        let host_root = readable.iter().any(|p| p == Path::new("/"));
        if host_root {
            mounts.bind("--ro-bind", Path::new("/"), Path::new("/"));
        } else {
            mounts.arguments.extend(["--tmpfs".into(), "/".into()]);
        }
        if private_tmp {
            mounts
                .arguments
                .extend(["--size", PRIVATE_TMP_BYTES, "--tmpfs", "/tmp"].map(OsString::from));
        }
        for path in &readable {
            if !host_root || (private_tmp && path.starts_with("/tmp")) {
                mounts.bind("--ro-bind", path, path);
            }
        }
        for (canonical, alias) in aliases {
            if !readable.iter().any(|root| alias.starts_with(root)) {
                mounts.arguments.extend([
                    "--symlink".into(),
                    canonical.as_os_str().into(),
                    alias.as_os_str().into(),
                ]);
            }
        }
        mounts.arguments.extend([
            "--proc".into(),
            "/proc".into(),
            "--dev".into(),
            "/dev".into(),
        ]);
        if private_tmp && host_root {
            mounts.hide_ssh_drop_ins(&writable);
        }
        mounts.bind_writable(&writable, grants)?;
        if let Some(helper) = shell_helper.filter(|helper| helper.starts_with("/tmp")) {
            if readable
                .iter()
                .chain(&writable)
                .any(|root| helper.starts_with(root))
            {
                // Private temp hides the host image. Restore only that file.
                mounts.bind("--ro-bind", helper, helper);
            }
        }
        mounts.bind_carveouts(policy, &writable, shell_helper, host_root)?;
        mounts.hide_registry();
        Ok(mounts)
    }

    /// Root's files belong to nobody inside the user namespace, and OpenSSH
    /// exits on an included file with such an owner. Without the distribution's
    /// drop-ins it starts and reads its main configuration, which it accepts.
    fn hide_ssh_drop_ins(&mut self, writable: &[PathBuf]) {
        let drop_ins = Path::new("/etc/ssh/ssh_config.d");
        if coverable(drop_ins, writable) {
            for flag in ["--tmpfs", "--remount-ro"] {
                self.arguments
                    .extend([flag.into(), drop_ins.as_os_str().into()]);
            }
        }
    }

    /// The registry is shared by every profile of this user: target records
    /// name their host paths and each profile's live policy sockets sit
    /// beneath it. A command sees only an empty read-only directory there,
    /// holding just the leases its own helper locks, so it can neither read a
    /// sibling's records, reach a sibling's socket, nor forge or unlink a lease.
    fn hide_registry(&mut self) {
        let registry = self.registry.clone();
        self.arguments
            .extend(["--tmpfs".into(), registry.as_os_str().into()]);
        let leases: Vec<PathBuf> = self.native_leases().map(Path::to_path_buf).collect();
        for lease in &leases {
            self.bind("--ro-bind", lease, lease);
        }
        self.arguments
            .extend(["--remount-ro".into(), registry.into_os_string()]);
    }

    fn bind_carveouts(
        &mut self,
        policy: &Policy,
        writable: &[PathBuf],
        helper: Option<&Path>,
        read_only_host: bool,
    ) -> Result<(), SandboxError> {
        let mut denied = policy
            .denied_paths
            .iter()
            .map(|p| resolved_carveout(p, writable))
            .collect::<Result<Vec<_>, _>>()?;
        denied.sort();
        denied.dedup();
        // Count denied links separately: a read-only bind can still expose data.
        crate::aliases::check_denied(&denied)?;
        // Inspect the slots before resolving their ancestors so a protected
        // leaf symlink still goes through the link checks.
        let slots = policy
            .protected_paths
            .iter()
            .filter(|path| !denied.iter().any(|root| path.starts_with(root)))
            .cloned()
            .collect::<Vec<_>>();
        let install = helper.map(|helper| crate::aliases::Install {
            helper,
            read_only_host,
        });
        crate::aliases::check(&slots, writable, install)?;
        let mut protected = slots
            .iter()
            .map(|path| resolved_carveout(path, writable))
            .collect::<Result<Vec<_>, _>>()?;
        protected.retain(|path| !denied.iter().any(|root| path.starts_with(root)));
        let files = policy
            .file_placeholders
            .iter()
            .map(|file| {
                Ok((
                    resolved_carveout(&file.path, writable)?,
                    file.contents.as_slice(),
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.pin_parents(protected.iter().chain(&denied), writable)?;
        protected.sort_by_key(|p| p.components().count());
        let mut covered = Vec::<PathBuf>::new();
        for path in protected {
            if covered.iter().any(|ancestor| path.starts_with(ancestor)) {
                continue;
            }
            let file = files
                .iter()
                .find(|(file, _)| *file == path)
                .map(|(_, contents)| *contents);
            self.mask(&path, writable, Carveout::Protected { file })?;
            covered.push(path);
        }
        // A rule that denies the image itself still takes precedence.
        let helper = helper.filter(|helper| !denied.iter().any(|path| path == helper));
        let mut hidden = Vec::<PathBuf>::new();
        for path in denied {
            if !hidden.iter().any(|ancestor| path.starts_with(ancestor)) {
                let file = files
                    .iter()
                    .find(|(file, _)| *file == path)
                    .map(|(_, contents)| *contents);
                self.mask(&path, writable, Carveout::Denied { helper, file })?;
                hidden.push(path);
            }
        }
        Ok(())
    }

    fn bind_writable(
        &mut self,
        writable: &[PathBuf],
        grants: &[crate::WriteTarget],
    ) -> Result<(), SandboxError> {
        // System device nodes are mounted by the launcher after these binds.
        // A grant must never expose host /proc, /sys or device trees writable.
        for path in writable {
            if ["/proc", "/sys", "/dev"]
                .iter()
                .any(|system| Path::new(system).starts_with(path) || path.starts_with(system))
            {
                return Err(SandboxError::Preparation(format!(
                    "sandbox writable root overlaps a kernel filesystem: {}",
                    path.display()
                )));
            }
            match grants.iter().find(|grant| grant.path() == path) {
                Some(grant) => {
                    use std::os::fd::AsRawFd;
                    self.arguments.extend([
                        "--bind-fd".into(),
                        grant.native_descriptor().as_raw_fd().to_string().into(),
                        path.as_os_str().into(),
                    ]);
                }
                None => self.bind("--bind", path, path),
            }
        }
        Ok(())
    }

    fn bind(&mut self, flag: &str, source: &Path, target: &Path) {
        self.arguments.extend([
            flag.into(),
            source.as_os_str().into(),
            target.as_os_str().into(),
        ]);
    }

    fn bind_helper(&mut self, path: &Path) -> Result<(), SandboxError> {
        let image = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
            .map_err(|error| {
                SandboxError::Preparation(format!("sandbox helper cannot be pinned: {error}"))
            })?;
        if !image
            .metadata()
            .map_err(|error| SandboxError::Preparation(error.to_string()))?
            .is_file()
            || image.as_raw_fd() < 3
        {
            return Err(SandboxError::Preparation(
                "sandbox helper pin is not an ordinary executable file descriptor".into(),
            ));
        }
        self.arguments.extend([
            "--ro-bind-fd".into(),
            image.as_raw_fd().to_string().into(),
            path.as_os_str().into(),
        ]);
        self.helper_mount = Some(image);
        Ok(())
    }

    fn pin_parents<'a>(
        &mut self,
        protected: impl Iterator<Item = &'a PathBuf>,
        writable: &[PathBuf],
    ) -> Result<(), SandboxError> {
        let mut parents = Vec::new();
        for path in protected {
            for parent in path.ancestors().skip(1) {
                if writable.iter().any(|root| root == parent) {
                    // This root is already a mount point. A broader grant
                    // can still make its parents mutable, so keep walking.
                    continue;
                }
                if !writable.iter().any(|root| parent.starts_with(root)) {
                    continue;
                }
                match fs::symlink_metadata(parent) {
                    Ok(metadata) if metadata.is_dir() => parents.push(parent.to_path_buf()),
                    Ok(_) => {
                        return Err(SandboxError::Preparation(
                            "sandbox protected parent is not an ordinary directory".into(),
                        ))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(SandboxError::Preparation(format!(
                            "sandbox protected parent unavailable: {error}"
                        )))
                    }
                }
            }
        }
        parents.sort();
        parents.dedup();
        parents.sort_by_key(|path| path.components().count());
        for path in parents {
            // Pin the name of every mutable ancestor before applying masks.
            // Otherwise renaming .git could expose a fresh writable config at
            // its old name while the read-only mount moves with the old .git.
            self.bind("--bind", &path, &path);
        }
        Ok(())
    }

    fn mask(
        &mut self,
        path: &Path,
        writable: &[PathBuf],
        carveout: Carveout<'_>,
    ) -> Result<(), SandboxError> {
        let denied = matches!(carveout, Carveout::Denied { .. });
        if ["/proc", "/sys", "/dev"]
            .iter()
            .any(|system| path.starts_with(system) || Path::new(system).starts_with(path))
        {
            return Err(SandboxError::Preparation(format!(
                "sandbox carveout overlaps a kernel filesystem: {}",
                path.display()
            )));
        }
        if !denied
            && !writable
                .iter()
                .any(|root| path.starts_with(root) || root.starts_with(path))
        {
            return Ok(());
        }
        let mut current = PathBuf::from("/");
        for part in path.components().skip(1) {
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.is_symlink() => {
                    // A mutable link can be retargeted after policy resolution.
                    if writable.iter().any(|root| current.starts_with(root)) {
                        return Err(SandboxError::Preparation(format!(
                            "sandbox protected path crosses a writable symlink: {}; a read-only mount cannot hold a link in place, so replace it with the file or directory it names",
                            current.display()
                        )));
                    }
                }
                Ok(_) => {
                    if let Some(target) = Target::acquire(&self.registry, &current, None)? {
                        self.bind("--ro-bind", &current, &current);
                        self.targets.push(target);
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if !writable.iter().any(|root| current.starts_with(root)) {
                        return Ok(());
                    }
                    // A shared lease keeps the synthetic target present until
                    // the last namespace using its read-only mount has exited.
                    let placeholder = match carveout {
                        Carveout::Protected {
                            file: Some(contents),
                        }
                        | Carveout::Denied {
                            file: Some(contents),
                            ..
                        } if current == path => Placeholder::File(contents),
                        // A denied file below a missing directory holds
                        // nothing to hide, and an empty host directory named
                        // like `.docker` would stand in for the real one.
                        Carveout::Denied { file: Some(_), .. } => return Ok(()),
                        Carveout::Protected { .. } | Carveout::Denied { .. } => {
                            Placeholder::Directory
                        }
                    };
                    let target = Target::acquire(&self.registry, &current, Some(placeholder))?
                        .ok_or_else(|| {
                            SandboxError::Preparation("sandbox target lease is absent".into())
                        })?;
                    self.targets.push(target);
                    self.bind("--ro-bind", &current, &current);
                    return Ok(());
                }
                Err(error) => {
                    return Err(SandboxError::Preparation(format!(
                        "sandbox protected path {} is unavailable: {error}",
                        current.display()
                    )))
                }
            }
        }
        let actual = canonical(path)?;
        if let Carveout::Denied { helper, .. } = carveout {
            if actual.is_dir() {
                self.arguments
                    .extend(["--tmpfs".into(), actual.as_os_str().into()]);
                if let Some(helper) = helper.filter(|helper| helper.starts_with(&actual)) {
                    // Install a single pinned executable into the empty mask.
                    // Seal its new parent along with the rest of the overlay.
                    self.bind_helper(helper)?;
                }
                self.arguments
                    .extend(["--remount-ro".into(), actual.as_os_str().into()]);
            } else {
                self.bind("--ro-bind", Path::new("/dev/null"), &actual);
            }
        } else {
            self.bind("--ro-bind", &actual, &actual);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_behind_a_link_is_never_covered() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let real = root.join("real/ssh_config.d");
        fs::create_dir_all(&real)?;
        std::os::unix::fs::symlink(root.join("real"), root.join("ssh"))?;
        assert!(coverable(&real, &[]));
        assert!(!coverable(&root.join("ssh/ssh_config.d"), &[]));
        assert!(!coverable(&root.join("absent"), &[]));
        assert!(!coverable(&real, &[root]));
        Ok(())
    }
}
