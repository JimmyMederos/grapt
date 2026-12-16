//! USER Path ownership. Only an isolated, time-bounded worker writes HKCU.
//! Path comparison reuses the bounded Path-Contains check.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
//! Modified: preserve original segments and registry type; remove only our entry.
use super::io;
use crate::installation::{error::UserPathError, InstallationError};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[path = "user_path_resolution.rs"]
mod resolution;

const CAP: usize = 65_534;
const RECORD: &str = "user-path.json";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    // None means the registry value was absent, not an empty REG_SZ.
    kind: Option<bool>, // true: REG_EXPAND_SZ; false: REG_SZ.
    bytes: Vec<u8>,
}

impl Snapshot {
    fn text(&self) -> Result<String, InstallationError> {
        if self.bytes.len() > CAP || !self.bytes.len().is_multiple_of(2) {
            return Err(UserPathError::OutsideUtf16ByteBound.into());
        }
        if self.kind.is_none() {
            return if self.bytes.is_empty() {
                Ok(String::new())
            } else {
                Err(UserPathError::AbsentCarriesBytes.into())
            };
        }
        let units: Vec<u16> = self
            .bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let units = units
            .strip_suffix(&[0])
            .ok_or(UserPathError::UnterminatedUtf16)?;
        if units.contains(&0) {
            return Err(UserPathError::EmbeddedNul.into());
        }
        String::from_utf16(units)
            .map_err(|source| InstallationError::UserPath(UserPathError::InvalidUtf16(source)))
    }
    fn with_text(&self, text: &str) -> Result<Self, InstallationError> {
        let value = Self {
            kind: Some(self.kind.unwrap_or(false)),
            bytes: text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect(),
        };
        value.text()?;
        Ok(value)
    }
}

fn normalize(entry: &str) -> String {
    entry
        .trim()
        .trim_matches('"')
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_lowercase()
}
/// Expand one REG_EXPAND_SZ segment the way the shell will see it. An unknown
/// or unterminated reference stays literal, matching Windows expansion.
fn expand_segment(
    segment: &str,
    resolve: &mut impl FnMut(&str) -> Result<Option<String>, InstallationError>,
) -> Result<String, InstallationError> {
    let mut output = String::new();
    let mut rest = segment;
    while let Some((literal, tail)) = rest.split_once('%') {
        output.push_str(literal);
        let Some((name, after)) = tail.split_once('%') else {
            output.push('%');
            rest = tail;
            break;
        };
        match resolve(name)? {
            Some(value) if !name.is_empty() => output.push_str(&value),
            _ => {
                output.push('%');
                output.push_str(name);
                output.push('%');
            }
        }
        if output.len() > CAP {
            return Err(UserPathError::ExpandedSegmentExceedsBound.into());
        }
        rest = after;
    }
    output.push_str(rest);
    Ok(output)
}

/// Index of the first USER Path segment naming `entry`. An expandable value is
/// compared after expansion, so `%LOCALAPPDATA%\grapt\bin` is recognized.
fn position(
    current: &Snapshot,
    entry: &str,
    resolve: &mut impl FnMut(&str) -> Result<Option<String>, InstallationError>,
) -> Result<Option<usize>, InstallationError> {
    let text = current.text()?;
    let entry = normalize(entry);
    for (index, part) in text.split(';').enumerate() {
        if part.is_empty() {
            continue;
        }
        let part = if current.kind == Some(true) && part.contains('%') {
            expand_segment(part, resolve)?
        } else {
            part.to_owned()
        };
        if normalize(&part) == entry {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

fn literal(_: &str) -> Result<Option<String>, InstallationError> {
    Ok(None)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ownership {
    schema: String,
    entry: String,
    before: Snapshot,
    after: Snapshot,
    committed: bool,
}

#[cfg(not(test))]
fn read() -> Result<Snapshot, InstallationError> {
    use winreg::{
        enums::{HKEY_CURRENT_USER, KEY_READ},
        RegKey,
    };
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Environment", KEY_READ)
        .map_err(UserPathError::OpenUserEnvironment)?;
    read_value(key, "USER", "Path")
}

#[cfg(not(test))]
fn machine() -> Result<Snapshot, InstallationError> {
    use winreg::{
        enums::{HKEY_LOCAL_MACHINE, KEY_READ},
        RegKey,
    };
    let key = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            KEY_READ,
        )
        .map_err(UserPathError::OpenSystemEnvironment)?;
    read_value(key, "System", "Path")
}

#[cfg(not(test))]
fn read_value(key: winreg::RegKey, scope: &str, name: &str) -> Result<Snapshot, InstallationError> {
    use winreg::enums::{REG_EXPAND_SZ, REG_SZ};
    if key
        .query_info()
        .map_err(UserPathError::WorkerIo)?
        .max_value_len as usize
        > CAP
    {
        return Err(UserPathError::RegistryValueTooLarge(scope.to_string()).into());
    }
    let value = match key.get_raw_value(name) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Snapshot {
                kind: None,
                bytes: Vec::new(),
            })
        }
        Err(error) => {
            return Err(UserPathError::Unreadable {
                scope: scope.to_string(),
                name: name.to_string(),
                source: error,
            }
            .into())
        }
    };
    let kind = if value.vtype == REG_EXPAND_SZ {
        true
    } else if value.vtype == REG_SZ {
        false
    } else {
        return Err(UserPathError::InvalidRegistryStringType {
            scope: scope.to_string(),
            name: name.to_string(),
        }
        .into());
    };
    let snapshot = Snapshot {
        kind: Some(kind),
        bytes: value.bytes.into_owned(),
    };
    snapshot.text()?;
    Ok(snapshot)
}

/// Resolve one System environment variable from explicit registry readers.
/// Standard Windows defines `HKLM\...\Environment\windir` as
/// `REG_EXPAND_SZ("%SystemRoot%")`; allow that single well-known alias
/// (case-insensitive) to resolve `SystemRoot` once while still rejecting
/// arbitrary nested expandable System variables and expansion cycles.
fn resolve_system_value(
    name: &str,
    read_system: &mut impl FnMut(&str) -> Result<Snapshot, InstallationError>,
    read_windows_root: &mut impl FnMut() -> Result<Snapshot, InstallationError>,
) -> Result<Option<String>, InstallationError> {
    if name.is_empty() || name.len() > 256 || name.contains(['\\', '/', '=', '\0']) {
        return Err(UserPathError::SystemContainsInvalidVariableName.into());
    }
    let mut value = read_system(name)?;
    if value.kind.is_none()
        && (name.eq_ignore_ascii_case("SystemRoot") || name.eq_ignore_ascii_case("windir"))
    {
        value = read_windows_root()?;
    }
    if value.kind.is_none() {
        return Ok(None);
    }
    let text = value.text()?;
    if value.kind == Some(true) && text.contains('%') {
        if name.eq_ignore_ascii_case("windir") && text.eq_ignore_ascii_case("%SystemRoot%") {
            let mut root = read_system("SystemRoot")?;
            if root.kind.is_none() {
                root = read_windows_root()?;
            }
            if root.kind.is_none() {
                return Ok(None);
            }
            let root_text = root.text()?;
            if root.kind == Some(true) && root_text.contains('%') {
                return Err(UserPathError::NestedExpandableSystemVariable.into());
            }
            return Ok(Some(root_text));
        }
        return Err(UserPathError::NestedExpandableSystemVariable.into());
    }
    Ok(Some(text))
}

/// Resolve before USER environment merging. Never consult inherited process
/// values: a USER override may already have replaced the System value there.
#[cfg(not(test))]
fn system_value(name: &str) -> Result<Option<String>, InstallationError> {
    use winreg::{
        enums::{HKEY_LOCAL_MACHINE, KEY_READ},
        RegKey,
    };
    let open_system = || {
        RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(
                r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
                KEY_READ,
            )
            .map_err(UserPathError::SystemEnvironmentUnreadable)
    };
    resolve_system_value(
        name,
        &mut |key| read_value(open_system()?, "System", key),
        &mut || {
            let windows = RegKey::predef(HKEY_LOCAL_MACHINE)
                .open_subkey_with_flags(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", KEY_READ)
                .map_err(UserPathError::SystemWindowsDirectoryUnreadable)?;
            read_value(windows, "System", "SystemRoot")
        },
    )
}

/// Resolve a USER Path reference as the merged environment will: a USER
/// variable wins over the System one of the same name.
#[cfg(not(test))]
fn user_value(name: &str) -> Result<Option<String>, InstallationError> {
    use winreg::{
        enums::{HKEY_CURRENT_USER, KEY_READ},
        RegKey,
    };
    if name.is_empty() || name.len() > 256 || name.contains(['\\', '/', '=', '\0']) {
        return Ok(None);
    }
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Environment", KEY_READ)
        .map_err(UserPathError::OpenUserEnvironment)?;
    let value = read_value(key, "USER", name)?;
    if value.kind.is_some() {
        return value.text().map(Some);
    }
    user_value_fallback(name, system_value(name)?, || {
        std::env::var_os("LOCALAPPDATA")
    })
}

/// Windows constructs LOCALAPPDATA from the signed-in profile. Its process
/// value is also the authority for the installer's prefix when no registry
/// environment value overrides it.
fn user_value_fallback(
    name: &str,
    system: Option<String>,
    local_app_data: impl FnOnce() -> Option<std::ffi::OsString>,
) -> Result<Option<String>, InstallationError> {
    if system.is_some() || !name.eq_ignore_ascii_case("LOCALAPPDATA") {
        return Ok(system);
    }
    let Some(path) = local_app_data() else {
        return Ok(None);
    };
    if !Path::new(&path).is_absolute() {
        return Err(UserPathError::InvalidLocalAppDataPath.into());
    }
    path.into_string()
        .map(Some)
        .map_err(|_| InstallationError::UserPath(UserPathError::NonUnicodeLocalAppData))
}

#[cfg(not(test))]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    before: Snapshot,
    after: Snapshot,
    entry: String,
    installing: bool,
}

/// Internal CLI worker; the parent bounds the third-party registry mutex and
/// the WM_SETTINGCHANGE broadcast. No payload or user-supplied code executes.
#[cfg(windows)]
pub fn worker() -> i32 {
    #[cfg(not(test))]
    let result = (|| -> Result<(), InstallationError> {
        use std::io::Read;
        let mut raw = Vec::new();
        std::io::stdin()
            .take((8 * CAP + 16 * 1024 + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(UserPathError::WorkerIo)?;
        if raw.len() > 8 * CAP + 16 * 1024 {
            return Err(UserPathError::WorkerInputTooLarge.into());
        }
        let local = std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or(InstallationError::MissingLocalAppData)?;
        io::directory(&local)?;
        let lock = local.join("secode-path-writer");
        crate::installation::prefix_directory(&lock)?;
        let _guard = grapt_service::installation::PrefixGuard::exclusive(&lock)
            .map_err(UserPathError::WorkerLock)?;
        let change: Change = serde_json::from_slice(&raw).map_err(UserPathError::WorkerDecode)?;
        let text = change.after.text()?;
        change.before.text()?;
        if read()? != change.before {
            return Err(UserPathError::ConcurrentChange.into());
        }
        if !Path::new(&change.entry).is_absolute() || change.entry.len() > 4096 {
            return Err(UserPathError::WorkerDirectory.into());
        }
        if change.installing {
            let system = machine()?;
            let bundled = match std::fs::symlink_metadata(Path::new(&change.entry).join("se.exe")) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(UserPathError::LauncherInspection(error).into()),
            };
            resolution::verify(
                &system.text()?,
                system.kind == Some(true),
                &change.entry,
                bundled,
            )?;
        }
        if change.before == change.after {
            return Ok(());
        }
        match change.after.kind {
            Some(true) => windows_env::set_expand_string("Path", text),
            Some(false) => windows_env::set("Path", text),
            None => windows_env::remove("Path"),
        }
        .map_err(UserPathError::WriteRegistry)?;
        if read()? != change.after {
            return Err(UserPathError::WriteMismatch.into());
        }
        Ok(())
    })();
    #[cfg(test)]
    let result: Result<(), InstallationError> = Err(UserPathError::WorkerTestOnly.into());
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("grapt: {error}");
            2
        }
    }
}

#[cfg(not(test))]
async fn write(change: Change) -> Result<(), InstallationError> {
    use std::{process::Stdio, time::Duration};
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::from(grapt_service::launcher_environment::command(
        std::env::current_exe().map_err(UserPathError::WorkerIo)?,
    ))
    .arg("--installation-user-path")
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::inherit())
    .kill_on_drop(true)
    .spawn()
    .map_err(UserPathError::WorkerStart)?;
    let mut input = child
        .stdin
        .take()
        .ok_or(UserPathError::MissingWorkerInputPipe)?;
    let raw = serde_json::to_vec(&change).map_err(UserPathError::EncodeWorkerInput)?;
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        input
            .write_all(&raw)
            .await
            .map_err(UserPathError::WorkerIo)?;
        drop(input);
        child
            .wait()
            .await
            .map_err(|error| InstallationError::UserPath(UserPathError::WorkerIo(error)))
    })
    .await;
    match result {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(_)) => Err(UserPathError::WorkerRefusedChange.into()),
        Ok(Err(error)) => Err(error),
        Err(timeout) => {
            child.start_kill().map_err(UserPathError::WorkerIo)?;
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .map_err(UserPathError::WorkerReapTimedOut)?
                .map_err(UserPathError::WorkerIo)?;
            Err(UserPathError::WorkerTimedOut(timeout).into())
        }
    }
}

fn ownership(prefix: &Path, entry: &str) -> Result<Option<Ownership>, InstallationError> {
    let path = prefix.join(RECORD);
    let record: Ownership = match std::fs::symlink_metadata(&path) {
        Ok(_) => serde_json::from_slice(&io::read(&path, (16 * CAP) as u64)?)
            .map_err(UserPathError::OwnershipRecordMalformed)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(UserPathError::OwnershipUnreadable(error).into()),
    };
    if record.schema != "secode.install.user-path.v1" || record.entry != entry {
        return Err(UserPathError::OwnershipMismatch.into());
    }
    record.before.text()?;
    record.after.text()?;
    let expected = plan_install(&record.before, entry, None)?;
    if expected.is_none_or(|expected| expected.after != record.after) {
        return Err(UserPathError::UnattestedCommandDirectory.into());
    }
    Ok(Some(record))
}

/// Plan against literal segments only: an ownership record is attested
/// structurally, independent of the environment at verification time.
fn plan_install(
    current: &Snapshot,
    entry: &str,
    previous: Option<&Ownership>,
) -> Result<Option<Ownership>, InstallationError> {
    plan_install_resolved(current, entry, previous, &mut literal)
}

fn plan_install_resolved(
    current: &Snapshot,
    entry: &str,
    previous: Option<&Ownership>,
    resolve: &mut impl FnMut(&str) -> Result<Option<String>, InstallationError>,
) -> Result<Option<Ownership>, InstallationError> {
    if entry.is_empty()
        || entry.len() > 4096
        || entry.contains([';', '\0', '"'])
        || entry.chars().any(char::is_control)
    {
        return Err(UserPathError::UnrepresentableLauncherDirectory.into());
    }
    let text = current.text()?;
    if current.kind == Some(true) && entry.contains('%') {
        return Err(UserPathError::LauncherDirectoryContainsPercentSign.into());
    }
    if let Some(record) = previous.filter(|record| !record.committed) {
        if *current == record.after {
            return Ok(Some(Ownership {
                schema: record.schema.clone(),
                entry: record.entry.clone(),
                before: record.before.clone(),
                after: record.after.clone(),
                committed: true,
            }));
        }
        if *current != record.before {
            return Err(UserPathError::ChangedSinceInterruptedInstallation.into());
        }
    }
    if let Some(index) = position(current, entry, resolve)? {
        // Preserve an entry we did not add. Refuse ambiguous precedence rather
        // than silently moving it or accepting an earlier shadowing command.
        if index != 0 {
            return Err(UserPathError::CommandDirectoryAlreadyOccursBehind.into());
        }
        return Ok(None);
    }
    let after = current.with_text(&format!(
        "{entry}{}{text}",
        if text.is_empty() { "" } else { ";" }
    ))?;
    Ok(Some(Ownership {
        schema: "secode.install.user-path.v1".into(),
        entry: entry.into(),
        before: current.clone(),
        after,
        committed: false,
    }))
}

fn plan_remove(current: &Snapshot, record: &Ownership) -> Result<Snapshot, InstallationError> {
    if *current == record.after {
        return Ok(record.before.clone());
    }
    if !record.committed && *current != record.before {
        return Err(UserPathError::ChangedBeforeRemoval.into());
    }
    let text = current.text()?;
    let parts: Vec<_> = text.split(';').collect();
    let matches = parts.iter().filter(|part| **part == record.entry).count();
    if matches > 1 {
        return Err(UserPathError::DuplicateOwnedEntries.into());
    }
    if matches == 0 {
        return Ok(current.clone());
    }
    current.with_text(
        &parts
            .into_iter()
            .filter(|part| *part != record.entry)
            .collect::<Vec<_>>()
            .join(";"),
    )
}

#[cfg(not(test))]
pub(super) async fn install(prefix: &Path) -> Result<String, InstallationError> {
    let entry = super::display_path(&prefix.join("bin"));
    let current = read()?;
    let previous = ownership(prefix, &entry)?;
    if let Some(mut record) =
        plan_install_resolved(&current, &entry, previous.as_ref(), &mut user_value)?
    {
        let save = |record: &Ownership| {
            io::replace(
                &prefix.join(RECORD),
                &serde_json::to_vec(record).map_err(UserPathError::EncodeOwnership)?,
            )
        };
        save(&record)?;
        write(Change {
            before: current,
            after: record.after.clone(),
            entry: entry.clone(),
            installing: true,
        })
        .await?;
        record.committed = true;
        save(&record)?;
    } else {
        // A no-op still needs effective resolution: System Path precedes USER.
        write(Change {
            before: current.clone(),
            after: current,
            entry,
            installing: true,
        })
        .await?;
    }
    Ok("Commands are on USER Path. Open a new terminal to use them.".into())
}

#[cfg(not(test))]
pub(super) async fn uninstall(prefix: &Path) -> Result<String, InstallationError> {
    let entry = super::display_path(&prefix.join("bin"));
    if let Some(record) = ownership(prefix, &entry)? {
        let current = read()?;
        let after = plan_remove(&current, &record)?;
        if current != after {
            write(Change {
                before: current,
                after,
                entry: entry.clone(),
                installing: false,
            })
            .await?;
        }
    }
    Ok(
        "Removed this installation's owned USER Path entry. Versions and profiles were retained."
            .into(),
    )
}

// Unit tests never write the account's real registry. The executable walk uses
// the production adapter, with a raw registry snapshot restored in finally.
#[cfg(all(test, windows))]
pub(super) async fn install(_prefix: &Path) -> Result<String, InstallationError> {
    Ok("Native USER Path changes are covered by the snapshot/restore executable walk.".into())
}
#[cfg(all(test, windows))]
pub(super) async fn uninstall(_prefix: &Path) -> Result<String, InstallationError> {
    Ok("Native USER Path removal is covered by the snapshot/restore executable walk.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expand_strings_and_empty_segments_round_trip_without_expansion() -> Result<(), String> {
        let snapshot = Snapshot {
            kind: Some(true),
            bytes: Vec::new(),
        }
        .with_text(r"%TOOLS%\bin;;C:\Other;")?;
        assert_eq!(snapshot.text()?, r"%TOOLS%\bin;;C:\Other;");
        assert_eq!(snapshot.kind, Some(true));
        let literal_path = |text: &str| {
            Snapshot {
                kind: Some(false),
                bytes: Vec::new(),
            }
            .with_text(text)
        };
        assert_eq!(
            position(
                &literal_path(r#"C:\Other;"c:/users/example/bin/";"#)?,
                r"C:\Users\example\bin",
                &mut literal
            )?,
            Some(1)
        );
        assert_eq!(
            position(
                &literal_path(r"C:\Users\example\bin-extra")?,
                r"C:\Users\example\bin",
                &mut literal
            )?,
            None
        );
        Ok(())
    }
    #[test]
    fn malformed_or_oversized_registry_values_refuse() {
        for bytes in [
            vec![0],
            vec![65, 0],
            vec![0, 0, 0, 0],
            vec![0, 216, 0, 0],
            vec![0; CAP + 2],
        ] {
            assert!(Snapshot {
                kind: Some(false),
                bytes
            }
            .text()
            .is_err());
        }
        assert!(Snapshot {
            kind: None,
            bytes: vec![0, 0]
        }
        .text()
        .is_err());
    }
    #[test]
    fn windir_expand_sz_resolves_system_root_and_refuses_other_nesting() -> Result<(), String> {
        let reg = |expand: bool, text: &str| {
            Snapshot {
                kind: Some(expand),
                bytes: Vec::new(),
            }
            .with_text(text)
        };
        let absent = Snapshot {
            kind: None,
            bytes: Vec::new(),
        };
        let resolved = resolve_system_value(
            "WINDIR",
            &mut |k| {
                if k.eq_ignore_ascii_case("windir") {
                    reg(true, "%systemroot%")
                } else {
                    Ok(absent.clone())
                }
            },
            &mut || reg(false, r"C:\Other"),
        )?;
        assert_eq!(resolved.as_deref(), Some(r"C:\Other"));
        let env_root = resolve_system_value(
            "windir",
            &mut |k| match k.to_ascii_lowercase().as_str() {
                "windir" => reg(true, "%SystemRoot%"),
                "systemroot" => reg(false, r"C:\Later"),
                _ => Ok(absent.clone()),
            },
            &mut || reg(false, r"C:\Other"),
        )?;
        assert_eq!(env_root.as_deref(), Some(r"C:\Later"));
        for (name, val, root_val) in [
            ("windir", "%SystemRoot%", Some("%windir%")),
            ("windir", "%FOO%", None),
            ("FOO", "%SystemRoot%", None),
            ("SystemRoot", "%SystemRoot%", None),
        ] {
            let err = resolve_system_value(
                name,
                &mut |k| {
                    if k.eq_ignore_ascii_case(name) {
                        reg(true, val)
                    } else if let Some(rv) =
                        root_val.filter(|_| k.eq_ignore_ascii_case("SystemRoot"))
                    {
                        reg(true, rv)
                    } else {
                        Ok(absent.clone())
                    }
                },
                &mut || reg(false, r"C:\Other"),
            );
            assert!(
                matches!(
                    err,
                    Err(InstallationError::UserPath(
                        UserPathError::NestedExpandableSystemVariable
                    ))
                ),
                "expected NestedExpandableSystemVariable for {name}={val}: {err:?}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    fn snapshot(text: &str) -> Result<Snapshot, InstallationError> {
        Snapshot {
            kind: Some(true),
            bytes: Vec::new(),
        }
        .with_text(text)
    }
    #[test]
    fn existing_entries_are_never_claimed_and_empty_segments_survive() -> Result<(), String> {
        let current = snapshot(r#""C:/My Tool/bin/";%TOOLS%;;"#)?;
        assert!(plan_install(&current, r"c:\my tool\bin", None)?.is_none());
        let plan = plan_install(&current, r"C:\New\bin", None)?.ok_or("missing addition")?;
        assert_eq!(
            plan.after.text()?,
            r#"C:\New\bin;"C:/My Tool/bin/";%TOOLS%;;"#
        );
        assert_eq!(plan.after.kind, Some(true));
        assert_eq!(plan_remove(&plan.after, &plan)?, current);
        Ok(())
    }
    #[test]
    fn a_preexisting_command_directory_must_have_unambiguous_precedence() -> Result<(), String> {
        let entry = r"C:\Owned\bin";
        let before = snapshot(r"C:\Shadow;C:\Owned\bin;C:\Other")?;
        assert!(
            plan_install(&before, entry, None)
                .is_err_and(|reason| reason.to_string().contains("may shadow")),
            "shadowed command directory was accepted"
        );
        assert!(plan_install(&snapshot(r"C:\Owned\bin;C:\Shadow")?, entry, None)?.is_none());
        assert_eq!(before.text()?, r"C:\Shadow;C:\Owned\bin;C:\Other");
        Ok(())
    }
    #[test]
    fn expandable_user_entries_are_recognized_after_expansion() -> Result<(), String> {
        let profile = std::env::temp_dir().join("grapt-profile-fixture");
        let profile = profile
            .to_str()
            .ok_or("fixture profile path is not Unicode")?;
        let mut environment = |name: &str| user_value_fallback(name, None, || Some(profile.into()));
        let entry = format!(r"{profile}\grapt\bin");
        let entry = entry.as_str();
        let front = snapshot(r"%LOCALAPPDATA%\grapt\bin;C:\Other")?;
        assert!(
            plan_install_resolved(&front, entry, None, &mut environment)?.is_none(),
            "an expandable entry naming this directory must not gain a literal duplicate"
        );
        let behind = snapshot(r"C:\Shadow;%LOCALAPPDATA%\grapt\bin")?;
        assert!(
            plan_install_resolved(&behind, entry, None, &mut environment)
                .is_err_and(|reason| reason.to_string().contains("may shadow")),
            "an expandable entry behind other directories must report its precedence"
        );
        let unknown = snapshot(r"%UNSET%\grapt\bin;%;C:\Other")?;
        let plan = plan_install_resolved(&unknown, entry, None, &mut environment)?
            .ok_or("unknown reference must stay literal and not match")?;
        assert_eq!(
            plan.after.text()?,
            format!(r"{entry};%UNSET%\grapt\bin;%;C:\Other")
        );
        Ok(())
    }
    #[test]
    fn percent_directories_cannot_change_meaning_in_an_expandable_path() -> Result<(), String> {
        let entry = r"C:\%OTHER%\bin";
        assert!(
            plan_install(&snapshot(r"C:\Other")?, entry, None)
                .is_err_and(|reason| reason.to_string().contains("REG_EXPAND_SZ")),
            "expandable Path accepted a literal percent directory"
        );
        let literal = Snapshot {
            kind: Some(false),
            bytes: Vec::new(),
        }
        .with_text(r"C:\Other")?;
        let plan = plan_install(&literal, entry, None)?.ok_or("literal REG_SZ addition absent")?;
        assert_eq!(plan.after.kind, Some(false));
        assert_eq!(plan.after.text()?, r"C:\%OTHER%\bin;C:\Other");
        Ok(())
    }
    #[test]
    fn committed_removal_preserves_foreign_edits_and_modified_entries() -> Result<(), String> {
        let before = snapshot(r"%TOOLS%;;C:\Other")?;
        let mut plan = plan_install(&before, r"C:\New\bin", None)?.ok_or("missing addition")?;
        plan.committed = true;
        let edited = snapshot(&format!("{};C:\\Later", plan.after.text()?))?;
        assert_eq!(
            plan_remove(&edited, &plan)?.text()?,
            r"%TOOLS%;;C:\Other;C:\Later"
        );
        let edited = snapshot(r"%TOOLS%;c:\new\BIN;C:\Other")?;
        assert_eq!(plan_remove(&edited, &plan)?, edited);
        let duplicate = snapshot(&format!("{};{}", plan.after.text()?, plan.entry))?;
        assert!(plan_remove(&duplicate, &plan).is_err());
        Ok(())
    }
    #[test]
    fn interrupted_writes_reconcile_only_exact_before_or_after() -> Result<(), String> {
        let before = Snapshot {
            kind: None,
            bytes: Vec::new(),
        };
        let plan = plan_install(&before, r"C:\New\bin", None)?.ok_or("missing addition")?;
        assert!(
            !plan_install(&before, &plan.entry, Some(&plan))?
                .ok_or("missing retry")?
                .committed
        );
        assert!(
            plan_install(&plan.after, &plan.entry, Some(&plan))?
                .ok_or("missing reconciliation")?
                .committed
        );
        assert_eq!(plan_remove(&plan.after, &plan)?, before);
        let foreign = snapshot(r"C:\Foreign;C:\New\bin")?;
        assert!(plan_install(&foreign, &plan.entry, Some(&plan)).is_err());
        assert!(plan_remove(&foreign, &plan).is_err());
        Ok(())
    }
    #[test]
    fn ownership_record_is_bounded_and_prefix_bound() -> Result<(), String> {
        let root =
            crate::testfs::ScratchDir::new("path-record").map_err(|error| error.to_string())?;
        let before = snapshot(r"%TOOLS%")?;
        let mut plan = plan_install(&before, r"C:\New\bin", None)?.ok_or("missing addition")?;
        io::replace(
            &root.join(RECORD),
            &serde_json::to_vec(&plan).map_err(|error| error.to_string())?,
        )?;
        assert!(ownership(&root, &plan.entry)?.is_some());
        assert!(ownership(&root, r"C:\Another\bin").is_err());
        plan.before = Snapshot {
            kind: None,
            bytes: Vec::new(),
        };
        io::replace(
            &root.join(RECORD),
            &serde_json::to_vec(&plan).map_err(|error| error.to_string())?,
        )?;
        assert!(
            ownership(&root, &plan.entry).is_err(),
            "forged before snapshot must not authorize removing foreign Path segments"
        );
        Ok(())
    }
}
