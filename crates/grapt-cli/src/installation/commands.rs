//! Prepare under writer exclusion; activate under the prefix guard.

use crate::installation::{error::InstallCommandError, InstallationError};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use grapt_service::installation::PrefixGuard;

#[cfg(target_os = "linux")]
use super::release_signature::Trust;
use super::{
    io,
    package::{Package, PublisherPolicy},
    progress, stage, transition, InstallExecution, HELP,
};

fn default_prefix() -> Result<PathBuf, InstallationError> {
    let executable =
        std::env::current_exe().map_err(InstallationError::LocateInstallationBinary)?;
    if let Some(prefix) = grapt_service::installation::prefix_of_binary(&executable)? {
        return Ok(prefix);
    }
    #[cfg(windows)]
    if let Some(prefix) = super::windows_bootstrap::installed_prefix(&executable)? {
        return Ok(prefix.to_path_buf());
    }
    user_prefix()
}

#[cfg(windows)]
fn user_prefix() -> Result<PathBuf, InstallationError> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|local| local.join("grapt"))
        .ok_or(InstallationError::InstallCommand(
            InstallCommandError::MissingUserDirectoryForLocalAppData,
        ))
}

#[cfg(target_os = "linux")]
fn user_prefix() -> Result<PathBuf, InstallationError> {
    let absolute = |key| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    absolute("XDG_DATA_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".local/share")))
        .map(|directory| directory.join("grapt"))
        .ok_or(InstallationError::InstallCommand(
            InstallCommandError::MissingUserDirectoryForPrefix,
        ))
}

/// One line when an installation from before the rename sits beside this one.
/// It is never touched; upgrades across the rename install a fresh prefix.
fn legacy_prefix_notice(prefix: &Path) -> Option<String> {
    let legacy = super::launchers::legacy_prefix(prefix)?;
    Some(format!(
        "The installation from before the rename at {} was left untouched; point launchers and seat configs at {} when ready.",
        super::display_path(&legacy),
        super::display_path(prefix)
    ))
}

#[cfg(windows)]
fn parse_windows_flag<'a>(
    option: &str,
    command: &str,
    values: &mut std::slice::Iter<'a, String>,
    refresh_launcher: &mut bool,
    no_path: &mut bool,
    publisher: &mut Option<String>,
    allow_unsigned: &mut bool,
) -> Result<bool, InstallationError> {
    if option == "--no-path" && !*no_path {
        *no_path = true;
        return Ok(true);
    }
    if option == "--refresh-launcher" && command == "update" && !*refresh_launcher {
        *refresh_launcher = true;
        return Ok(true);
    }
    if option == "--allow-unsigned"
        && (command == "update" || command == "revert")
        && !*allow_unsigned
    {
        *allow_unsigned = true;
        return Ok(true);
    }
    if option == "--publisher"
        && (command == "update" || command == "revert")
        && publisher.is_none()
    {
        let value = values
            .next()
            .filter(|value| !value.starts_with('-'))
            .ok_or(InstallCommandError::Usage(HELP))?;
        *publisher = Some(value.clone());
        return Ok(true);
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
fn parse_trust_flag(
    option: &str,
    values: &mut std::slice::Iter<'_, String>,
    release_key: &mut Option<String>,
    allow_unsigned: &mut bool,
) -> Result<bool, InstallationError> {
    match option {
        "--allow-unsigned" if !*allow_unsigned => *allow_unsigned = true,
        "--release-key" if release_key.is_none() => {
            let value = values
                .next()
                .filter(|value| !value.starts_with('-'))
                .ok_or(InstallCommandError::Usage(HELP))?;
            *release_key = Some(value.clone());
        }
        _ => return Ok(false),
    }
    Ok(true)
}

struct InstallOptions<'a> {
    command: &'a str,
    prefix: Option<PathBuf>,
    source: Option<PathBuf>,
    profile: Option<PathBuf>,
    prune: bool,
    #[cfg(windows)]
    refresh_launcher: bool,
    #[cfg(windows)]
    no_path: bool,
    #[cfg(windows)]
    publisher: Option<String>,
    #[cfg(target_os = "linux")]
    release_key: Option<String>,
    allow_unsigned: bool,
}

impl<'a> InstallOptions<'a> {
    fn parse(arguments: &'a [String]) -> Result<Self, InstallationError> {
        #[cfg(windows)]
        let max_args = 10;
        #[cfg(not(windows))]
        let max_args = 7;
        if arguments.len() > max_args
            || arguments.iter().any(|value| {
                value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control)
            })
        {
            return Err(InstallCommandError::Usage(HELP).into());
        }
        let command = arguments
            .first()
            .ok_or(InstallCommandError::Usage(HELP))?
            .as_str();
        let mut values = arguments[1..].iter();
        let (mut prefix, mut source, mut profile) = (None, None, None);
        let mut prune = false;
        #[cfg(windows)]
        let mut refresh_launcher = false;
        #[cfg(windows)]
        let mut no_path = false;
        #[cfg(windows)]
        let mut publisher = None;
        #[cfg(target_os = "linux")]
        let mut release_key = None;
        let mut allow_unsigned = false;
        while let Some(option) = values.next() {
            if option == "--prune" && command == "update" && !prune {
                prune = true;
                continue;
            }
            #[cfg(windows)]
            if parse_windows_flag(
                option,
                command,
                &mut values,
                &mut refresh_launcher,
                &mut no_path,
                &mut publisher,
                &mut allow_unsigned,
            )? {
                continue;
            }
            #[cfg(target_os = "linux")]
            if command == "update"
                && parse_trust_flag(option, &mut values, &mut release_key, &mut allow_unsigned)?
            {
                continue;
            }
            let slot = match option.as_str() {
                "--prefix" if prefix.is_none() => &mut prefix,
                "--from" if command == "update" && source.is_none() => &mut source,
                "--profile" if command == "revert" && profile.is_none() => &mut profile,
                _ => return Err(InstallCommandError::Usage(HELP).into()),
            };
            *slot = Some(PathBuf::from(
                values
                    .next()
                    .filter(|value| !value.starts_with('-'))
                    .ok_or(InstallCommandError::Usage(HELP))?,
            ));
        }
        if command != "update" && command != "revert" && command != "uninstall" {
            return Err(InstallCommandError::Usage(HELP).into());
        }
        if command == "update" && source.is_some() == prune {
            return Err(InstallCommandError::Usage(HELP).into());
        }
        #[cfg(windows)]
        if prune && (refresh_launcher || no_path || publisher.is_some() || allow_unsigned) {
            return Err(InstallCommandError::Usage(HELP).into());
        }
        #[cfg(windows)]
        if publisher.is_some() && allow_unsigned {
            return Err(InstallCommandError::Usage(HELP).into());
        }
        #[cfg(target_os = "linux")]
        if (prune && (release_key.is_some() || allow_unsigned))
            || (release_key.is_some() && allow_unsigned)
        {
            return Err(InstallCommandError::Usage(HELP).into());
        }
        Ok(Self {
            command,
            prefix,
            source,
            profile,
            prune,
            #[cfg(windows)]
            refresh_launcher,
            #[cfg(windows)]
            no_path,
            #[cfg(windows)]
            publisher,
            #[cfg(target_os = "linux")]
            release_key,
            allow_unsigned,
        })
    }
}

#[cfg(test)]
pub(super) async fn run(arguments: &[String]) -> Result<String, InstallationError> {
    dispatch(arguments).resolve().await
}

pub(super) fn dispatch(arguments: &[String]) -> InstallExecution {
    match prepare(arguments) {
        Ok(work) => work,
        Err(error) => InstallExecution::Ready(Err(error)),
    }
}

/// Parse and resolve paths before starting Tokio. Pruning and removing
/// local aliases finish here without a child process.
fn prepare(arguments: &[String]) -> Result<InstallExecution, InstallationError> {
    let InstallOptions {
        command,
        prefix,
        source,
        profile,
        prune,
        #[cfg(windows)]
        refresh_launcher,
        #[cfg(windows)]
        no_path,
        #[cfg(windows)]
        publisher,
        #[cfg(target_os = "linux")]
        release_key,
        allow_unsigned,
    } = InstallOptions::parse(arguments)?;
    let current =
        std::env::current_dir().map_err(InstallCommandError::CurrentDirectoryUnreadable)?;
    let prefix = match prefix {
        Some(prefix) => prefix,
        None => default_prefix()?,
    };
    let prefix = if prefix.is_absolute() {
        prefix
    } else {
        current.join(prefix)
    };
    #[cfg(windows)]
    let prefix = {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or(InstallCommandError::LocalAppDataUnknown)?;
        super::windows_bootstrap::creation_prefix(&prefix, &local)?
    };
    let source = source.map(|path| {
        if path.is_absolute() {
            path
        } else {
            current.join(path)
        }
    });
    if prune {
        return Ok(InstallExecution::Ready(super::prune::run(&prefix)));
    }
    if command == "uninstall" {
        io::directory(&prefix)?;
        let (prefix, writer) = lock_prefix(prefix)?;
        let guard = PrefixGuard::exclusive(&prefix)?;
        #[cfg(target_os = "linux")]
        {
            let result = super::launchers::uninstall(&prefix);
            drop((guard, writer));
            return Ok(InstallExecution::Ready(result));
        }
        #[cfg(windows)]
        {
            if no_path {
                return Ok(InstallExecution::Ready(Ok(
                    "Installation retained. USER Path was not changed (--no-path).".into(),
                )));
            }
            return Ok(InstallExecution::deferred(async move {
                let result = super::launchers::uninstall(&prefix).await;
                drop((guard, writer));
                result
            }));
        }
    }
    let command = command.to_owned();
    Ok(InstallExecution::deferred(async move {
        let (prefix, _writer) = lock_prefix(prefix)?;
        apply_change(
            &prefix,
            current,
            ApplyRequest {
                command: &command,
                source,
                profile,
                #[cfg(windows)]
                refresh_launcher,
                #[cfg(windows)]
                no_path,
                #[cfg(windows)]
                publisher,
                #[cfg(target_os = "linux")]
                release_key,
                allow_unsigned,
            },
        )
        .await
    }))
}

fn lock_prefix(prefix: PathBuf) -> Result<(PathBuf, PrefixGuard), InstallationError> {
    super::prefix_directory(&prefix)?;
    #[cfg(target_os = "linux")]
    let prefix =
        std::fs::canonicalize(&prefix).map_err(InstallationError::ResolveInstallationPrefix)?;
    // Writer -> activation is the only mutation lock order. Preparation can
    // copy/hash inactive versions while normal starts use the active version.
    let writer = stage::writer(&prefix)?;
    Ok((prefix, writer))
}

struct ApplyRequest<'a> {
    command: &'a str,
    source: Option<PathBuf>,
    profile: Option<PathBuf>,
    #[cfg(windows)]
    refresh_launcher: bool,
    #[cfg(windows)]
    no_path: bool,
    #[cfg(windows)]
    publisher: Option<String>,
    #[cfg(target_os = "linux")]
    release_key: Option<String>,
    allow_unsigned: bool,
}

fn target_policy(
    verified_current: Option<&Package>,
    request: &ApplyRequest<'_>,
) -> Result<PublisherPolicy, InstallationError> {
    #[cfg(windows)]
    {
        super::publisher_policy::resolve_target_policy(
            PublisherPolicy::compile_time_pinned().as_deref(),
            verified_current.and_then(|installed| installed.publisher.as_deref()),
            request.publisher.as_deref(),
            request.allow_unsigned,
            request.source.is_none(),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (verified_current, request);
        Ok(PublisherPolicy::default_for_platform())
    }
}

async fn apply_change(
    prefix: &Path,
    current: PathBuf,
    request: ApplyRequest<'_>,
) -> Result<String, InstallationError> {
    let verified_current = progress::during(true, "Verifying current installation", |reporter| {
        transition::verified_current_reporting(prefix, Some(reporter))
    })?;
    let policy = target_policy(verified_current.as_ref(), &request)?;
    #[cfg(windows)]
    let (refresh_launcher, no_path, source_for_notice) = (
        request.refresh_launcher,
        request.no_path,
        request.source.clone(),
    );
    let command = request.command;
    let (target, selected_profile) =
        prepare_target(prefix, current, request, verified_current.as_ref(), &policy)?;
    // Compatibility aliases join the target version before its permission
    // check and activation. Each is a copy re-hashed against its signed target.
    if let Some(target) = &target {
        stage::materialize(target)?;
    }
    // Before the launcher is published or anything is activated: another
    // account that can write the prefix could swap what the launcher runs.
    #[cfg(windows)]
    if let Some(target) = &target {
        super::windows_acl::verify(prefix, &target.commit)?;
    }
    #[cfg(windows)]
    let bootstrap = target
        .as_ref()
        .map(|target| super::windows_bootstrap::prepare_update(prefix, target, refresh_launcher))
        .transpose()?;
    #[cfg(windows)]
    let se_bootstrap = target
        .as_ref()
        .filter(|target| target.stateengine_entry.is_some())
        .map(|target| {
            super::windows_bootstrap::prepare_update_named(
                prefix,
                target,
                refresh_launcher,
                "se.exe",
                "se-bootstrap.json",
            )
        })
        .transpose()?;
    // Size enumeration belongs to preparation, too; no content hashing or
    // broad tree walk is added while starts wait on the activation guard.
    let inventory_hint = if command == "update" {
        Some(super::prune::hint_inventory(prefix))
    } else {
        None
    };
    let _guard = PrefixGuard::exclusive(prefix)?;
    transition::recover_verified(prefix, verified_current.as_ref())?;
    let target = target.ok_or_else(|| {
        if verified_current.is_some() {
            InstallCommandError::MissingPredecessor.into()
        } else {
            InstallationError::MissingCurrentBuild { operation: "" }
        }
    })?;
    if let Some(profile) = selected_profile {
        let state = transition::state(prefix)?
            .ok_or(InstallationError::MissingCurrentBuild { operation: "" })?;
        if state.previous.as_deref() != Some(target.commit.as_str()) {
            return Err(InstallCommandError::RevertPredecessorChangedDuringVerification.into());
        }
        compatible(prefix, &target.commit, target.inventory.server(), &profile).await?;
    }
    #[cfg(windows)]
    let launcher_differs = bootstrap
        .as_ref()
        .ok_or(InstallCommandError::MissingVerifiedLauncher)?
        .finish()?;
    #[cfg(windows)]
    if let Some(bootstrap) = se_bootstrap {
        bootstrap.finish()?;
    }
    #[cfg(target_os = "linux")]
    if target.stateengine_entry.is_some() {
        super::launchers::prepare_bundled(prefix, &target)?;
    }
    #[cfg(target_os = "linux")]
    let path_notice = super::launchers::install(prefix, target.stateengine_entry.is_some())?;
    #[cfg(windows)]
    let path_notice = if no_path {
        "USER Path was not changed (--no-path).".to_owned()
    } else {
        super::launchers::install(prefix, target.stateengine_entry.is_some()).await?
    };
    transition::activate_verified(prefix, &target)?;
    #[cfg(target_os = "linux")]
    let mut message = activation_message(prefix, &target, &path_notice);
    #[cfg(windows)]
    let mut message = activation_message(
        prefix,
        &target,
        &path_notice,
        launcher_differs,
        source_for_notice,
        no_path,
    );
    if let Some(inventory) = inventory_hint {
        append_inventory_hint(prefix, inventory, &mut message);
    }
    Ok(message)
}

#[cfg(target_os = "linux")]
fn activation_message(prefix: &Path, target: &Package, path_notice: &str) -> String {
    // Refresh links to the active version's CLI name after every activation.
    let cli = target.inventory.cli();
    let refreshed = super::launchers::refresh(prefix, cli);
    let launcher = Path::new("current/bin").join(cli);
    let mut message = format!(
        "active build {}\nStart {} code (or add {} to PATH).\n{path_notice}",
        target.commit,
        super::display_path(&prefix.join(launcher)),
        super::display_path(&prefix.join("current/bin"))
    );
    message.extend(legacy_prefix_notice(prefix).map(|notice| format!("\n{notice}")));
    if let Err(reason) = refreshed {
        message.push_str(&format!(
            "\nCommand links were not refreshed to this build's {cli}: {reason}"
        ));
    }
    message
}

#[cfg(windows)]
fn activation_message(
    prefix: &Path,
    target: &Package,
    path_notice: &str,
    launcher_differs: Option<String>,
    source_for_notice: Option<PathBuf>,
    no_path: bool,
) -> String {
    let mut message = format!(
        "active build {}\n{}",
        target.commit,
        crate::operator_text::windows_start_notice(prefix)
    );
    // Unavailable activation history leaves the launcher's age unknown.
    if let Some(launcher) = launcher_differs {
        let launcher_source = source_for_notice.as_deref().unwrap_or(&target.root);
        let activations = transition::activations(prefix).unwrap_or_default();
        let age = crate::operator_text::launcher_age(&activations, &launcher, &target.commit);
        if let Some(notice) =
            super::windows_bootstrap::refresh_notice(prefix, launcher_source, age, no_path)
        {
            message.push('\n');
            message.push_str(&notice);
            if target.publisher.is_none() {
                message.push_str(" --allow-unsigned");
            }
        }
    }
    message.push('\n');
    message.push_str(path_notice);
    message.extend(legacy_prefix_notice(prefix).map(|notice| format!("\n{notice}")));
    message
}

fn prepare_target(
    prefix: &Path,
    current: PathBuf,
    request: ApplyRequest<'_>,
    installed: Option<&Package>,
    policy: &PublisherPolicy,
) -> Result<(Option<Package>, Option<PathBuf>), InstallationError> {
    #[cfg(windows)]
    let _ = installed;
    Ok(if let Some(source) = request.source {
        #[cfg(target_os = "linux")]
        let trust = Trust::resolve(
            Trust::embedded(),
            request.release_key.as_deref(),
            request.allow_unsigned,
        )?;
        #[cfg(target_os = "linux")]
        let vouch = |manifest: &[u8]| trust.vouch(&source, manifest);
        #[cfg(windows)]
        let vouch = |_: &[u8]| Ok(());
        let package = Package::verify_incoming(&source, policy, vouch)?;
        #[cfg(target_os = "linux")]
        trust.admit(&package, installed)?;
        (
            Some(stage::install_reporting(prefix, &package, true)?),
            None,
        )
    } else {
        let previous = transition::revert_predecessor(prefix)?;
        let target = previous
            .map(|previous| {
                Package::verify_reporting_with_policy(
                    &prefix.join("versions").join(previous).join("bin"),
                    true,
                    "Verifying previous build",
                    policy,
                )
            })
            .transpose()?;
        let arguments = request
            .profile
            .map(|profile| {
                vec![
                    "--profile".to_owned(),
                    profile.to_string_lossy().into_owned(),
                ]
            })
            .unwrap_or_default();
        let selected = crate::command::terminal::TerminalCommand::parse(
            &arguments,
            current,
            crate::command::terminal::user_profile(|name| std::env::var_os(name)),
        )?;
        (target, Some(selected.profile))
    })
}

fn append_inventory_hint(
    prefix: &Path,
    inventory: Result<Vec<(String, u64)>, InstallationError>,
    message: &mut String,
) {
    match inventory.and_then(|inventory| super::prune::hint(prefix, &inventory)) {
        Ok(Some(hint)) => {
            message.push('\n');
            message.push_str(&hint);
        }
        Ok(None) => {}
        Err(reason) => message.push_str(&format!(
            "\nUpdate completed; old-version inspection is unavailable: {reason}"
        )),
    }
}

/// Run that version's own server, named by its recorded inventory, so a
/// retained pre-rename build checks the profile with its own server binary.
async fn compatible(
    prefix: &Path,
    version: &str,
    server: &str,
    profile: &Path,
) -> Result<(), InstallationError> {
    let binary = prefix
        .join("versions")
        .join(version)
        .join("bin")
        .join(server);
    let mut child =
        tokio::process::Command::from(grapt_service::launcher_environment::command(binary))
            .arg("check-profile")
            .arg("--service")
            .arg(profile)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(InstallCommandError::StartOlderBuildReadOnlyCheck)?;
    let result = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
    match result {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(_)) => Err(InstallCommandError::OlderBuildRefusedReadOnly.into()),
        Ok(Err(error)) => Err(InstallCommandError::OlderBuildCheck(error).into()),
        Err(timeout) => {
            child
                .start_kill()
                .map_err(InstallCommandError::StopOlderBuildCheck)?;
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .map_err(InstallCommandError::OlderBuildCheckReapTimedOut)?
                .map_err(InstallCommandError::OlderBuildCheckReap)?;
            Err(InstallCommandError::OlderBuildCheckTimedOut(timeout).into())
        }
    }
}
