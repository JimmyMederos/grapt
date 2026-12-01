//! Compatibility repair is explicit native consent, never a model or shell task.
use super::{Client, Completion, Connection, Effect, View};
use grapt_client::wire::{SandboxWorktreeConfig, Spelled};

const USAGE: &str = "Use /sandbox worktree-config to preview, then /sandbox worktree-config create confirm to consent to creating that exact empty file. Changing sessions requires a fresh preview.";

/// Whether `/sandbox` creates the previewed file, or only previews it.
pub(super) fn plan(args: &str) -> Result<bool, &'static str> {
    let words: Vec<_> = args.split_whitespace().collect();
    match words.as_slice() {
        ["worktree-config"] => Ok(false),
        ["worktree-config", "create", "confirm"] => Ok(true),
        _ => Err(USAGE),
    }
}

/// Render the preview or creation result in the Session it was run in.
pub(super) fn shown<C: Connection>(
    client: &Client<C>,
    create: bool,
    result: Result<SandboxWorktreeConfig, grapt_client::ClientError>,
    done: &mut Completion,
) {
    done.session = client.selected().cloned();
    match result {
        Ok(reply) => {
            let mut rows = vec![if create {
                "SANDBOX WORKTREE CONFIG — creation result".into()
            } else {
                "SANDBOX WORKTREE CONFIG — read-only preview".into()
            }];
            if let Some(session) = &done.session {
                rows.push(format!("Session: {}", session.spelled()));
            }
            if let Some(path) = &reply.path {
                rows.push(format!(
                    "Exact backend path: {}",
                    serde_json::Value::String(path.clone())
                ));
            }
            rows.extend(reply.text.lines().map(str::to_owned));
            if !create && reply.missing {
                rows.push("No file written. Opening or closing this pane is NOT consent.".into());
                rows.push("To consent to creating only this empty file, close the pane and enter /sandbox worktree-config create confirm. Sandbox permissions remain unchanged.".into());
            } else if reply.missing {
                rows.push("Still missing; creation was not confirmed. Inspect the result, then preview again before any new attempt.".into());
            } else if reply.text.is_empty() {
                rows.push("No missing worktree-config file reported; nothing to create.".into());
            }
            done.consume = true;
            if create {
                // The file may now exist: the result is kept wherever it lands.
                done.effect = Effect::Applied;
                done.notice =
                    "Creation response received; see the result. No automatic retry.".into();
                done.view = Some(View::NoticeText {
                    notice: done.notice.clone(),
                    rows,
                });
            } else {
                done.notice = "Sandbox preview opened; no file written.".into();
                done.view = Some(View::Text(rows));
            }
        }
        Err(error) => {
            done.notice = error.to_string();
            if create {
                let rows = vec![
                    "SANDBOX WORKTREE CONFIG — request not confirmed".into(),
                    done.notice.clone(),
                    "No automatic retry. A sent request may have created the file; inspect it and run /sandbox worktree-config again before any new attempt.".into(),
                ];
                done.view = Some(View::NoticeText {
                    notice: "Sandbox file creation not confirmed; inspect the result. Draft kept."
                        .into(),
                    rows,
                });
            }
        }
    }
}
