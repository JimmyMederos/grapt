/// Ordinary drafts do not need the workspace command catalog. Request it
/// once each time slash input opens, including paste and recall. This
/// also rescans files when native filesystem watching is unavailable.
pub fn request_catalog(
    completion: &mut crate::slash::Completion,
    text: &str,
    backend: &crate::backend::Backend,
) -> Result<(), crate::backend::SendError> {
    let text = text.trim_start();
    let opening = text.starts_with('/')
        && !text.starts_with("//")
        && completion.dismissed.as_deref() != text.strip_prefix('/');
    if !opening {
        completion.requested = false;
    }
    if !completion.requested && opening {
        crate::backend::send(backend, crate::backend::Command::Commands)?;
        completion.requested = true;
    }
    Ok(())
}
