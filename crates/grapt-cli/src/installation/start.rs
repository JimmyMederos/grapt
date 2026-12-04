//! Active-version selection while shared exclusion is held.

use grapt_service::installation::{prefix_of_binary, PrefixGuard};
use std::path::{Path, PathBuf};

use super::{inventory, io, transition};

#[derive(Debug)]
pub struct Start {
    pub guard: Option<PrefixGuard>,
    pub redirect: Option<PathBuf>,
}

pub fn prepare() -> Result<Start, String> {
    let binary = std::env::current_exe()
        .map_err(|error| format!("installation binary cannot be located: {:?}", error.kind()))?;
    let Some(prefix) = prefix_of_binary(&binary).map_err(|error| error.to_string())? else {
        return Ok(Start {
            guard: None,
            redirect: None,
        });
    };
    let guard = PrefixGuard::shared(&prefix).map_err(|error| error.to_string())?;
    let current = transition::pointer(&prefix)?.ok_or("installation has no active version")?;
    // The active version's own inventory names its CLI, so a retained
    // pre-rename version stays startable after a revert.
    let bin = prefix.join("versions").join(current).join("bin");
    let inventory = inventory::installed(&bin)?;
    io::regular(&bin.join(inventory.cli()))?;
    Ok(Start {
        guard: Some(guard),
        redirect: redirect(inventory, &bin, &binary),
    })
}

/// The active build to run in place of `binary`, or `None` when `binary` is
/// already it. A compatibility alias is a verified copy of the active CLI,
/// so running it is running the active build: no second process. An alias
/// keeps the name it was started under, from the active version when that
/// version has it, because a unified build serves under a server name. A
/// server name the active version lacks starts that version's server, so a
/// retained unified server alias still serves after a revert.
pub(super) fn redirect(
    inventory: inventory::Inventory,
    bin: &Path,
    binary: &Path,
) -> Option<PathBuf> {
    let cli = inventory.cli();
    let name = binary.file_name().and_then(|name| name.to_str());
    let alias = name
        .and_then(|name| inventory.alias_of(name, cli))
        .map(|alias| bin.join(alias))
        .filter(|alias| alias.is_file());
    let target = alias.unwrap_or_else(|| {
        if name.is_some_and(inventory::is_server_name) {
            bin.join(inventory.server())
        } else {
            bin.join(cli)
        }
    });
    (binary != target).then_some(target)
}
