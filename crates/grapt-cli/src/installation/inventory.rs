//! The complete binary inventories: the pre-rename set, the four-binary set
//! and the unified set, whose one `grapt` binary also serves as the server.
//!
//! A package declares exactly one of them and never a mix. Code that operates
//! on a specific version asks that version's recorded inventory for names
//! instead of assuming the current spelling.

use crate::installation::{CompatibilityAliasError, InstallationError, PackageError};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::io;

pub(super) const MANIFEST_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Inventory {
    /// The four `grapt*` binaries.
    Current,
    /// The five pre-rename `secode*` binaries. Only this inventory ever
    /// shipped the retired terminal frontend in place of the native one.
    Legacy,
    /// `grapt` and `grapt-migrate`. The server names are install-time copies
    /// of `grapt`, which serves when started under one of them.
    Unified,
}

// Order: server, command-line client, migration operator, terminal frontend.
#[cfg(target_os = "linux")]
const CURRENT: [&str; 4] = ["grapt-server", "grapt", "grapt-migrate", "grapt-tui"];
#[cfg(windows)]
const CURRENT: [&str; 4] = [
    "grapt-server.exe",
    "grapt.exe",
    "grapt-migrate.exe",
    "grapt-tui.exe",
];
// Order: command-line client and server, migration operator.
#[cfg(target_os = "linux")]
const UNIFIED: [&str; 2] = ["grapt", "grapt-migrate"];
#[cfg(windows)]
const UNIFIED: [&str; 2] = ["grapt.exe", "grapt-migrate.exe"];
#[cfg(target_os = "linux")]
const LEGACY: [&str; 5] = [
    "secode-server",
    "secode",
    "secode-engined",
    "secode-migrate",
    "secode-tui",
];
#[cfg(windows)]
const LEGACY: [&str; 5] = [
    "secode-server.exe",
    "secode.exe",
    "secode-engined.exe",
    "secode-migrate.exe",
    "secode-tui.exe",
];
#[cfg(target_os = "linux")]
const RETIRED_TUI: &str = "secode-tui-r";
#[cfg(windows)]
const RETIRED_TUI: &str = "secode-tui-r.exe";
#[cfg(target_os = "linux")]
const RETIRED_ENGINED: &str = "grapt-engined";
#[cfg(windows)]
const RETIRED_ENGINED: &str = "grapt-engined.exe";

/// The only compatibility aliases a package may declare, alias -> target,
/// per inventory: the names StateEngine launches today, and for the unified
/// set the server name it replaced. They are not signed inventory entries;
/// installation copies each from its verified target.
#[cfg(target_os = "linux")]
const ALIASES: [(&str, &str); 2] = [("secode", "grapt"), ("secode-server", "grapt-server")];
#[cfg(windows)]
const ALIASES: [(&str, &str); 2] = [
    ("secode.exe", "grapt.exe"),
    ("secode-server.exe", "grapt-server.exe"),
];
// The server alias comes first: it is the unified inventory's server.
#[cfg(target_os = "linux")]
const UNIFIED_ALIASES: [(&str, &str); 3] = [
    ("grapt-server", "grapt"),
    ("secode-server", "grapt"),
    ("secode", "grapt"),
];
#[cfg(windows)]
const UNIFIED_ALIASES: [(&str, &str); 3] = [
    ("grapt-server.exe", "grapt.exe"),
    ("secode-server.exe", "grapt.exe"),
    ("secode.exe", "grapt.exe"),
];
const REMOVAL_BYTES: usize = 1024;

impl Inventory {
    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Current => &CURRENT,
            Self::Legacy => &LEGACY,
            Self::Unified => &UNIFIED,
        }
    }

    /// The compatibility aliases this inventory's packages may declare.
    fn aliases(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Current => &ALIASES,
            Self::Legacy => &[],
            Self::Unified => &UNIFIED_ALIASES,
        }
    }

    /// The installed name that runs this version's server. The unified
    /// inventory has no server binary: its server alias is a verified copy
    /// of `grapt`, present in every installed version.
    pub(super) fn server(self) -> &'static str {
        match self {
            Self::Current | Self::Legacy => self.names()[0],
            Self::Unified => UNIFIED_ALIASES[0].0,
        }
    }

    pub(super) fn cli(self) -> &'static str {
        match self {
            Self::Current | Self::Legacy => self.names()[1],
            Self::Unified => self.names()[0],
        }
    }

    /// Whether this inventory's CLI carries the current name, so its package
    /// can provide the fixed `grapt` launcher.
    pub(super) fn has_current_cli(self) -> bool {
        self.cli() == Self::Current.cli()
    }

    /// This inventory's alias of `target` that `name` spells, matched as the
    /// platform matches file names.
    pub(super) fn alias_of(self, name: &str, target: &str) -> Option<&'static str> {
        self.aliases()
            .iter()
            .find(|(alias, aliased)| *aliased == target && same_file_name(alias, name))
            .map(|(alias, _)| *alias)
    }

    fn expected(self, retired_tui: bool, retired_engined: bool) -> BTreeSet<&'static str> {
        let mut names: BTreeSet<_> = self.names().iter().copied().collect();
        if self == Self::Legacy && retired_tui {
            names.remove(LEGACY[4]);
            names.insert(RETIRED_TUI);
        }
        if self == Self::Current && retired_engined {
            names.insert(RETIRED_ENGINED);
        }
        names
    }
}

/// Whether `name` starts a server under any inventory. The unified server
/// aliases reuse the four-binary and pre-rename server names.
pub(super) fn is_server_name(name: &str) -> bool {
    [Inventory::Current, Inventory::Legacy]
        .iter()
        .any(|inventory| same_file_name(inventory.server(), name))
}

#[cfg(windows)]
fn same_file_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

#[cfg(not(windows))]
fn same_file_name(left: &str, right: &str) -> bool {
    left == right
}

/// The one inventory whose binary set equals every declared name set (the
/// manifest's `binaries` keys, `entry_points` and `signing` keys). Anything
/// else, including a mix of both spellings, has no inventory.
pub(super) fn declared(sets: &[BTreeSet<&str>]) -> Option<Inventory> {
    let first = sets.first()?;
    let retired_tui = first.contains(RETIRED_TUI);
    let retired_engined = first.contains(RETIRED_ENGINED);
    [Inventory::Current, Inventory::Legacy, Inventory::Unified]
        .into_iter()
        .find(|inventory| {
            let expected = inventory.expected(retired_tui, retired_engined);
            sets.iter().all(|set| *set == expected)
        })
}

/// The inventory a manifest declares in its `binaries` keys, its
/// `entry_points` and its `signing` keys, when all three agree on one.
pub(super) fn complete<'a>(
    binaries: impl Iterator<Item = &'a String>,
    entry_points: &[String],
    signing: impl Iterator<Item = &'a String>,
) -> Option<Inventory> {
    let entry_set: BTreeSet<&str> = entry_points.iter().map(String::as_str).collect();
    if entry_set.len() != entry_points.len() {
        return None;
    }
    declared(&[
        binaries.map(String::as_str).collect(),
        entry_set,
        signing.map(String::as_str).collect(),
    ])
}

/// A name no package input other than a binary may take.
pub(super) fn reserved(name: &str) -> bool {
    CURRENT.contains(&name)
        || LEGACY.contains(&name)
        || name == RETIRED_TUI
        || name == RETIRED_ENGINED
        || ALIASES.iter().any(|(alias, _)| *alias == name)
}

/// Accept exactly the inventory's compatibility aliases, with a removal note.
/// A Current package may declare none (packages built before the aliases
/// existed); a pre-rename package never declares any; a unified package
/// must declare all of them, because its server exists only as an alias.
pub(super) fn compat_aliases(
    inventory: Inventory,
    aliases: &Value,
    removal: &Value,
) -> Result<&'static [(&'static str, &'static str)], CompatibilityAliasError> {
    let allowed = inventory.aliases();
    match (aliases, removal) {
        (Value::Null, Value::Null) if inventory != Inventory::Unified => Ok(&[]),
        (Value::Object(map), Value::String(note))
            if !allowed.is_empty()
                && !note.trim().is_empty()
                && note.len() <= REMOVAL_BYTES
                && map.len() == allowed.len()
                && allowed.iter().all(|(alias, target)| {
                    map.get(*alias).and_then(Value::as_str) == Some(*target)
                }) =>
        {
            Ok(allowed)
        }
        _ => Err(CompatibilityAliasError),
    }
}

#[derive(Deserialize)]
struct Declared {
    binaries: BTreeMap<String, Value>,
    entry_points: Vec<String>,
    signing: BTreeMap<String, Value>,
}

/// The recorded inventory of an installed version, read from its manifest.
/// Activation verified the content; this only selects that version's names.
pub(super) fn installed(bin: &Path) -> Result<Inventory, InstallationError> {
    let bytes = io::read(&bin.join("release-manifest.json"), MANIFEST_BYTES)?;
    let manifest: Declared = serde_json::from_slice(&bytes)
        .map_err(PackageError::decode("installed package manifest"))?;
    complete(
        manifest.binaries.keys(),
        &manifest.entry_points,
        manifest.signing.keys(),
    )
    .ok_or(InstallationError::Package(
        PackageError::UnknownInstalledBinaryInventory,
    ))
}
