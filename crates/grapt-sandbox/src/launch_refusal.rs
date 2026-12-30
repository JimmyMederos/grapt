//! What a native launch the backend refused means to the person who asked for
//! the command: whether it can have run, and what to do about it.
use crate::SpawnFailure;
use std::path::{Path, PathBuf};

/// How the pinned SDK starts its message when Windows refuses the security
/// environment. That environment is made before any process is, so nothing ran.
const ENVIRONMENT_REFUSED: &str = "failed to create the process security environment";
/// `HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED)`, as the SDK spells it.
const ACCESS_DENIED: &str = "0x80070005";

/// The refusal for the SDK's `reason`, given the folders the command could
/// have written and the Windows folder.
pub(crate) fn from_backend(
    reason: String,
    writable: &[PathBuf],
    windows: Option<&Path>,
) -> SpawnFailure {
    if !reason.starts_with(ENVIRONMENT_REFUSED) {
        return SpawnFailure::refused(reason, true);
    }
    if !reason.contains(ACCESS_DENIED) {
        return SpawnFailure::refused(reason, false);
    }
    let system = windows.and_then(|windows| writable.iter().find(|root| inside(root, windows)));
    let advice = match system {
        Some(root) => format!(
            "This Session works in {}, a Windows system folder. Open your project's own folder \
             and start Grapt there.",
            shown(root)
        ),
        None => format!(
            "Check that your account owns the folders this command may write ({}), and that \
             Grapt was not started from inside another sandboxed app. Then try again, or start \
             Grapt in another folder.",
            writable
                .iter()
                .map(|root| shown(root))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    SpawnFailure::refused(
        format!(
            "Windows denied access while Grapt was preparing the command sandbox. No command ran. \
             {advice} (Details: {reason})"
        ),
        false,
    )
}

fn inside(path: &Path, folder: &Path) -> bool {
    let key = |path: &Path| grapt_types::path::directory_key(&path.to_string_lossy());
    let (path, folder) = (key(path), key(folder));
    path.strip_prefix(&folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A path as people write it, without the verbatim prefix resolving adds.
fn shown(path: &Path) -> String {
    let path = path.to_string_lossy();
    path.strip_prefix(r"\\?\")
        .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
        .unwrap_or(&path)
        .to_owned()
}
