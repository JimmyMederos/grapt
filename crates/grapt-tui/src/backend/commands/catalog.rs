//! Custom workspace commands and `/commands` catalog listing.
use super::{mcp, submit, Completion, View};
use grapt_client::{Client, Connection};

pub(super) fn custom<C: Connection>(
    client: &mut Client<C>,
    text: &str,
    defer_prompt: bool,
) -> Option<Completion> {
    let command = text.trim().strip_prefix('/')?;
    let (name, args) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let mut done = Completion::new(text);
    done.session = client.selected().cloned();
    // /review is advertised with built-ins, but its server catalog owns the task.
    if crate::slash::builtin(name) && name != "review" {
        done.notice = format!("Use /{name} with the arguments shown in /help; draft kept.");
        done.view = Some(View::Notice(done.notice.clone()));
        return Some(done);
    }
    let Some(row) = client
        .commands()
        .iter()
        .find(|row| crate::actions::command_name(row) == name)
    else {
        done.notice = match client.commands_status() {
            Some(note) => format!("{note} Draft kept; use /commands to reload."),
            None => {
                format!("Unknown command /{name}. Use //{command} to send /{command} literally.")
            }
        };
        done.view = Some(View::Notice(done.notice.clone()));
        return Some(done);
    };
    if let Some(reason) = &row.unavailable {
        done.notice = format!("/{name} unavailable: {reason} ({})", row.source);
        done.view = Some(View::Notice(done.notice.clone()));
        return Some(done);
    }
    if let Some(binding) = row.mcp.clone() {
        if defer_prompt {
            done.notice = mcp::STAGED_IMAGES.into();
            done.view = Some(View::Notice(done.notice.clone()));
        } else {
            mcp::prompt(client, &binding, args.trim(), &mut done);
        }
        return Some(done);
    }
    if row.unsupported {
        done.notice = "This command requires agent/model, subtask or shell-template execution unavailable in R; draft kept.".into();
        return Some(done);
    }
    match crate::slash::expand::expand_with_paths(&row.template, args.trim(), row.claude.as_ref()) {
        Ok(prompt) => {
            if row.origin == grapt_client::wire::CommandOrigin::Builtin {
                submit(client, &prompt, &mut done);
            } else {
                // Stage these exact bytes in the existing editor. No Session or
                // provider input exists until the user closes the preview and
                // presses Enter again; catalog reloads cannot replace the task.
                let origin = match row.origin {
                    grapt_client::wire::CommandOrigin::Project => "Project",
                    _ => "User",
                };
                let mut lines = vec![format!("{origin} command /{name}"), row.source.clone(),
                    "Preview only. Esc returns to the staged draft; edit it, then Enter to send. Clear the draft to cancel.".into(), String::new()];
                lines.extend(prompt.lines().map(str::to_owned));
                if lines.len() > 8_000
                    || lines
                        .iter()
                        .map(|v| {
                            crate::transcript::markdown::literal(v)
                                .len()
                                .saturating_add(1)
                        })
                        .sum::<usize>()
                        > 60_000
                {
                    done.notice =
                        "Command expansion exceeds the complete preview bound; draft kept.".into();
                    done.view = Some(View::Notice(done.notice.clone()));
                    return Some(done);
                }
                done.view = Some(View::Text(lines));
                done.notice = "Command preview only; nothing submitted.".into();
            }
            if !done.consume {
                let mut editable = prompt;
                let start = editable.len() - editable.trim_start().len();
                if editable[start..].starts_with('/') {
                    editable.insert(start, '/');
                }
                done.replacement = Some(editable);
            }
        }
        Err(error) => done.notice = error.to_string(),
    }
    Some(done)
}

/// `/commands`: the workspace commands and their status, then a reload unless
/// the service was refused.
pub(super) fn list_commands<C: Connection>(client: &mut Client<C>, done: &mut Completion) {
    let mut lines = vec!["WORKSPACE COMMANDS".into()];
    lines.extend(client.commands().iter().map(|row| {
        if let Some(reason) = &row.unavailable {
            return format!("/{} unavailable: {} ({})", row.name, reason, row.source);
        }
        format!(
            "/{} [{}]  {}{}",
            crate::actions::command_name(row),
            match row.origin {
                grapt_client::wire::CommandOrigin::Builtin => "server-owned",
                grapt_client::wire::CommandOrigin::Mcp => "MCP prompt",
                _ => "workspace template",
            },
            row.description,
            if row.unsupported {
                " (specialized execution unavailable in R)"
            } else {
                ""
            }
        )
    }));
    if let Some(note) = client.commands_status() {
        lines.push(note.into());
    }
    if !client.commands_refused() {
        lines.push("Tab completes a command. Enter runs built-ins and MCP prompts; workspace templates open a preview.".into());
        lines.push("Workspace preview: Esc back to the staged draft, edit, then Enter to send. Reloading workspace commands…".into());
        client.refresh_commands();
    }
    done.consume = true;
    done.view = Some(View::Text(lines));
}
