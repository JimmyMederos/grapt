//! Prepare the stable launcher before activation, under the staging writer.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::installation::{
    error::LauncherError, inventory::Inventory, io, package, snapshot::Stamp, stage, transition,
    InstallationError,
};

const BYTES: u64 = 100 * 1024 * 1024;
const RECORD_BYTES: u64 = 16 * 1024;
const SCHEMA: &str = "secode.install.bootstrap.v1";
const PRE_RENAME: &str = "a pre-rename build cannot provide the fixed launcher; install or update from a current package";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: String,
    source_commit: String,
    sha256: String,
    bytes: u64,
}

pub(in crate::installation) struct Prepared {
    path: PathBuf,
    stamp: Stamp,
    /// The launcher's own build, when it differs from the package's.
    differs: Option<String>,
}

impl Prepared {
    pub(in crate::installation) fn recheck(&self) -> Result<(), InstallationError> {
        self.stamp.recheck(&self.path)
    }
}

fn verify(path: &Path, receipt: &Receipt) -> Result<Stamp, InstallationError> {
    let (sha, bytes, _executable, stamp) =
        crate::installation::fingerprint::fingerprint(path, BYTES)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = stamp
            .file
            .metadata()
            .map_err(LauncherError::InspectLauncherPath)?
            .permissions()
            .mode();
        if !_executable || mode & 0o022 != 0 {
            return Err(LauncherError::UnsafeFixedBundledLauncherMode.into());
        }
    }
    if receipt.schema != SCHEMA
        || !package::commit(&receipt.source_commit)
        || receipt.bytes > BYTES
        || receipt.bytes != bytes
        || receipt.sha256 != sha
    {
        return Err(LauncherError::FixedLauncherDiffersReceipt.into());
    }
    Ok(stamp)
}

fn prepare_named(
    prefix: &Path,
    package: &package::Package,
    name: &str,
    record: &str,
) -> Result<Prepared, InstallationError> {
    let bin = prefix.join("bin");
    stage::directory(&bin)?;
    let path = bin.join(name);
    let temporary = bin.join(format!("{name}.new"));
    let receipt_path = prefix.join(record);
    let receipt = match std::fs::symlink_metadata(&receipt_path) {
        Ok(_) => Some(
            serde_json::from_slice::<Receipt>(&io::read(&receipt_path, RECORD_BYTES)?)
                .map_err(LauncherError::BootstrapReceiptMalformed)?,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(LauncherError::BootstrapUnreadable(error).into()),
    };
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            let receipt = receipt.ok_or(LauncherError::MissingFixedLauncherReceipt)?;
            return verify_existing_launcher(
                package,
                name,
                path,
                receipt,
                #[cfg(target_os = "linux")]
                &receipt_path,
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(LauncherError::FixedLauncherUnreadable(error).into()),
    }
    if name == "grapt.exe" && transition::pointer(prefix)?.is_some() {
        return Err(LauncherError::ActiveMissingFixedLauncher.into());
    }
    let receipt = match receipt {
        Some(receipt) => receipt,
        None => {
            // No launcher receipt exists. Discard only this owned partial
            // and copy from the already verified inactive package.
            match std::fs::symlink_metadata(&temporary) {
                Ok(_) => {
                    drop(io::regular(&temporary)?);
                    std::fs::remove_file(&temporary)
                        .map_err(LauncherError::RemoveLauncherPartial)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(LauncherError::LauncherPartialUnreadable(error).into()),
            }
            package.recheck(&package.root)?;
            let input =
                launcher_input(package, name)?.ok_or(LauncherError::PreRename(PRE_RENAME))?;
            stage::copy(&package.root.join(&input.relative), &temporary, input)?;
            io::sync_directory(&bin)?;
            let receipt = Receipt {
                schema: SCHEMA.to_owned(),
                source_commit: package.commit.clone(),
                sha256: input.sha256.clone(),
                bytes: input.bytes,
            };
            verify(&temporary, &receipt)?;
            io::replace(
                &receipt_path,
                &serde_json::to_vec(&receipt).map_err(LauncherError::EncodeBootstrapReceipt)?,
            )?;
            receipt
        }
    };
    // Receipt-before-file ordering makes a killed first install recover only
    // its previously verified partial. A missing/corrupt partial refuses.
    let stamp = verify(&temporary, &receipt)?;
    let differs = launcher_input(package, name)?
        .is_some_and(|input| receipt.sha256 != input.sha256 || receipt.bytes != input.bytes)
        .then(|| receipt.source_commit.clone());
    std::fs::rename(&temporary, &path).map_err(LauncherError::PublishFixedLauncher)?;
    io::sync_directory(&bin)?;
    #[cfg(target_os = "linux")]
    let stamp = stamp.after_rename(&path)?;
    stamp.recheck(&path)?;
    Ok(Prepared {
        path,
        stamp,
        differs,
    })
}

/// The verified input the launcher `name` copies. The bundled `se` launcher
/// is the package's own CLI under either inventory, as before the rename.
/// The fixed CLI launcher is recognised by its current name, so only a
/// package whose CLI carries that name (four-binary or unified) can provide
/// it; a pre-rename package (a retained revert target) keeps the existing
/// launcher and yields none.
fn launcher_input<'a>(
    package: &'a package::Package,
    name: &str,
) -> Result<Option<&'a package::Input>, InstallationError> {
    if name == Inventory::Current.cli() && !package.inventory.has_current_cli() {
        return Ok(None);
    }
    let cli = package.inventory.cli();
    package
        .inputs
        .iter()
        .find(|input| input.relative == Path::new(cli))
        .map(Some)
        .ok_or(InstallationError::Launcher(
            LauncherError::MissingVerifiedCliLauncher,
        ))
}

pub(in crate::installation) enum Update {
    Retain(Box<Prepared>),
    Refresh(Box<Refresh>),
}

pub(in crate::installation) struct Refresh {
    path: PathBuf,
    temporary: PathBuf,
    stamp: Stamp,
    previous: Option<Stamp>,
    receipt: Receipt,
    receipt_path: PathBuf,
}

impl Update {
    /// Publish or recheck the launcher. The result names the launcher's own
    /// build when it was retained and differs from the activated one.
    pub(in crate::installation) fn finish(&self) -> Result<Option<String>, InstallationError> {
        match self {
            Self::Retain(prepared) => {
                prepared.recheck()?;
                Ok(prepared.differs.clone())
            }
            Self::Refresh(prepared) => {
                prepared.publish(|| Ok(()))?;
                Ok(None)
            }
        }
    }

    #[cfg(test)]
    pub(in crate::installation) fn interrupt_after_launcher(
        &self,
    ) -> Result<(), InstallationError> {
        match self {
            Self::Refresh(prepared) => prepared.publish(|| {
                Err(InstallationError::Interrupted(std::io::Error::other(
                    "named launcher publication interruption",
                )))
            }),
            Self::Retain(_) => Err(InstallationError::Interrupted(std::io::Error::other(
                "fixture requires explicit launcher refresh",
            ))),
        }
    }
}

impl Refresh {
    // Only the installation command, holding prefix EX, calls this. The
    // closure is the same test-only boundary technique as transition.rs.
    fn publish(
        &self,
        after_file: impl FnOnce() -> Result<(), InstallationError>,
    ) -> Result<(), InstallationError> {
        self.stamp.recheck(&self.temporary)?;
        match &self.previous {
            Some(previous) => previous.recheck(&self.path)?,
            None => match std::fs::symlink_metadata(&self.path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(LauncherError::LauncherAppeared.into()),
            },
        }
        std::fs::rename(&self.temporary, &self.path).map_err(|error| {
            let remedy = if cfg!(windows) {
                "quit installed Grapt apps and run the extracted package's grapt.exe with --refresh-launcher"
            } else {
                "retry installation from the extracted package"
            };
            InstallationError::Launcher(LauncherError::Publish { remedy, source: error })
        })?;
        io::sync_directory(
            self.path
                .parent()
                .ok_or(LauncherError::MissingFixedLauncherDirectory)?,
        )?;
        #[cfg(target_os = "linux")]
        let stamp = self.stamp.after_rename(&self.path)?;
        #[cfg(windows)]
        let stamp = &self.stamp;
        after_file()?;
        io::replace(
            &self.receipt_path,
            &serde_json::to_vec(&self.receipt).map_err(LauncherError::EncodeBootstrapReceipt)?,
        )?;
        stamp.recheck(&self.path)
    }
}

pub(in crate::installation) fn prepare_update_named(
    prefix: &Path,
    package: &package::Package,
    refresh: bool,
    name: &str,
    record: &str,
) -> Result<Update, InstallationError> {
    if !refresh {
        return prepare_named(prefix, package, name, record)
            .map(Box::new)
            .map(Update::Retain);
    }
    package.recheck(&package.root)?;
    let bin = prefix.join("bin");
    stage::directory(&bin)?;
    let path = bin.join(name);
    let temporary = bin.join(format!("{name}.new"));
    let previous = match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            #[cfg(windows)]
            {
                let file = io::snapshot_regular(&path)?;
                Some(Stamp::capture(&path, &file)?)
            }
            #[cfg(target_os = "linux")]
            {
                Some(Stamp::capture(io::regular(&path)?)?)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(LauncherError::FixedLauncherPathUnreadable(error).into()),
    };
    match std::fs::symlink_metadata(prefix.join(record)) {
        Ok(_) => {
            io::read(&prefix.join(record), RECORD_BYTES)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(LauncherError::BootstrapUnreadable(error).into()),
    }
    match std::fs::symlink_metadata(&temporary) {
        Ok(_) => {
            drop(io::regular(&temporary)?);
            std::fs::remove_file(&temporary).map_err(LauncherError::RemoveLauncherPartial)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(LauncherError::LauncherPartialUnreadable(error).into()),
    }
    let input = launcher_input(package, name)?.ok_or(LauncherError::PreRename(PRE_RENAME))?;
    stage::copy(&package.root.join(&input.relative), &temporary, input)?;
    io::sync_directory(&bin)?;
    let receipt = Receipt {
        schema: SCHEMA.to_owned(),
        source_commit: package.commit.clone(),
        sha256: input.sha256.clone(),
        bytes: input.bytes,
    };
    let stamp = verify(&temporary, &receipt)?;
    Ok(Update::Refresh(Box::new(Refresh {
        path,
        temporary,
        stamp,
        previous,
        receipt_path: prefix.join(record),
        receipt,
    })))
}

#[cfg(all(test, windows))]
pub(in crate::installation) fn prepare(
    prefix: &Path,
    package: &package::Package,
) -> Result<Prepared, InstallationError> {
    prepare_named(prefix, package, "grapt.exe", "bootstrap.json")
}

#[cfg(windows)]
pub(in crate::installation) fn prepare_update(
    prefix: &Path,
    package: &package::Package,
    refresh: bool,
) -> Result<Update, InstallationError> {
    prepare_update_named(prefix, package, refresh, "grapt.exe", "bootstrap.json")
}

fn verify_existing_launcher(
    package: &package::Package,
    name: &str,
    path: PathBuf,
    receipt: Receipt,
    #[cfg(target_os = "linux")] receipt_path: &Path,
) -> Result<Prepared, InstallationError> {
    let input = launcher_input(package, name)?;
    let differs =
        input.is_some_and(|input| receipt.sha256 != input.sha256 || receipt.bytes != input.bytes);
    let stamp = match (verify(&path, &receipt), input) {
        (Ok(stamp), _) => stamp,
        #[cfg(target_os = "linux")]
        (Err(reason), Some(input))
            if receipt.schema == SCHEMA
                && package::commit(&receipt.source_commit)
                && receipt.bytes <= BYTES
                && receipt.sha256.len() == 64
                && receipt
                    .sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) =>
        {
            // Linux automatically refreshes this owned se launcher. A
            // crash after its rename can leave the previous receipt.
            // Repair only when the file is exactly the requested,
            // verified CLI; an unknown replacement is never overwritten.
            let replacement = Receipt {
                schema: SCHEMA.into(),
                source_commit: package.commit.clone(),
                sha256: input.sha256.clone(),
                bytes: input.bytes,
            };
            let stamp = verify(&path, &replacement).map_err(|verification| {
                LauncherError::RecoverReceipt {
                    original: Box::new(reason),
                    verification: Box::new(verification),
                }
            })?;
            io::replace(
                receipt_path,
                &serde_json::to_vec(&replacement)
                    .map_err(LauncherError::EncodeLauncherRecoveryReceipt)?,
            )?;
            stamp.recheck(&path)?;
            return Ok(Prepared {
                path,
                stamp,
                differs: None,
            });
        }
        (Err(reason), _) => return Err(reason),
    };
    Ok(Prepared {
        stamp,
        path,
        differs: differs.then_some(receipt.source_commit),
    })
}
