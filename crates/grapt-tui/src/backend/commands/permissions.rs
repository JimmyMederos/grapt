//! Apache-2.0, Copyright 2025 OpenAI.
//! Modified by Grapt: existing server preset selection and effective-policy readback.
use super::{Client, Completion, Connection, Effect, View};
use grapt_client::preset::Preset;

const USAGE: &str = "Use /permissions [inspect|author|maintainer]; draft kept.";

pub(super) fn refuse(done: &mut Completion, message: impl Into<String>) {
    done.notice = message.into();
    done.view = Some(View::Notice(done.notice.clone()));
}

/// The preset `/permissions` selects, or none to read the effective policy.
/// Invalid or unconfirmed choices are refused here, before any Session is
/// created or permission written.
pub(super) fn plan(args: &str) -> Result<Option<Preset>, &'static str> {
    let mut args = args.split_whitespace();
    let name = args.next();
    let confirmation = args.next();
    if args.next().is_some() {
        return Err(USAGE);
    }
    match (name, confirmation) {
        (None, None) => Ok(None),
        (Some("inspect"), None) => Ok(Some(Preset::Inspect)),
        (Some("author"), None) => Ok(Some(Preset::Author)),
        (Some("maintainer"), None) => Ok(Some(Preset::Maintainer)),
        (Some("bypass"), Some("confirm")) => Ok(Some(Preset::Bypass)),
        (Some("bypass"), None) => Err(
            "Bypass disables permission checks, including configuration protections. To select it explicitly, run /permissions bypass confirm."),
        _ => Err(USAGE),
    }
}

/// The selection was confirmed, but its effective policy was not read back.
pub(super) fn unread(done: &mut Completion, error: &grapt_client::ClientError) {
    done.consume = true;
    done.effect = Effect::Applied;
    done.notice = format!(
        "Permission preset selected; its effective policy was not read back: {error}. Run /permissions to read it before continuing."
    );
    done.view = Some(View::NoticeText {
        notice: done.notice.clone(),
        rows: vec![done.notice.clone()],
    });
}

/// The policy could not be selected or read back.
pub(super) fn unavailable(done: &mut Completion, error: &grapt_client::ClientError) {
    refuse(done, format!(
        "Permission settings unavailable: {error}. Use /permissions to read the effective policy before continuing."
    ));
}

/// The effective policy and grants, read without a choice.
pub(super) fn inspected<C: Connection>(client: &Client<C>, done: &mut Completion) {
    done.consume = true;
    done.view = crate::grants::Snapshot::of(client, "Select an exact grant to withdraw it.".into())
        .map(View::Grants);
}

/// The selected preset, read back as the effective policy.
pub(super) fn selected<C: Connection>(client: &Client<C>, done: &mut Completion) {
    done.consume = true;
    done.effect = Effect::Applied;
    done.view = Some(View::Text(vec![
        "PERMISSIONS".into(),
        client
            .preset_line()
            .unwrap_or_else(|| "Preset unavailable".into()),
        "The server's effective policy governs subsequent work.".into(),
        "/permissions inspect — read and search; deny mutations".into(),
        "/permissions author — file changes; no command execution".into(),
        "/permissions maintainer — read and workspace edits; ask for shell, overwrites and deletes"
            .into(),
        "/permissions bypass confirm — disable permission checks explicitly".into(),
    ]));
}
