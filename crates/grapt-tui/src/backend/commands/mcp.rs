//! MCP argument groups use the existing quoted command parser, never expansion.
use super::{Completion, View};
use crate::backend::step::Turn;
use grapt_api::wire::McpContentRequestDto;
use grapt_client::{
    client::McpContent, composer_commands::argument, view, Accepted, Client, ClientError,
    Connection, Done,
};

/// Why an MCP content or prompt command could not become a request.
#[derive(Debug, thiserror::Error)]
enum McpCommandError {
    #[error("{0}")]
    Split(#[from] crate::slash::expand::SplitError),
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
    #[error("Use /mcp resources <server> or /mcp read/pin/unpin <server> <uri>; quote names or URIs containing spaces.")]
    Usage,
    #[error("Use name=value for every named prompt argument; draft kept.")]
    UnnamedArgument,
    #[error("Unknown prompt argument {0}; draft kept.")]
    UnknownArgument(String),
    #[error("Duplicate prompt argument {0}; draft kept.")]
    DuplicateArgument(String),
    #[error("Too many prompt arguments; quote multiword values. Draft kept.")]
    TooManyArguments,
    #[error("Prompt needs argument <{0}>; draft kept.")]
    MissingArgument(String),
}

pub(super) const STAGED_IMAGES: &str = "MCP content commands cannot include staged images. Send or remove the images first; draft kept.";

pub(super) fn content_command<C: Connection>(
    client: &mut Client<C>,
    command: &str,
    done: &mut Completion,
    defer_prompt: bool,
) -> bool {
    let Some(args) = grapt_client::composer_commands::argument(command, "/mcp") else {
        return false;
    };
    let action = args.split_whitespace().next().unwrap_or_default();
    if !matches!(action, "resources" | "read" | "pin" | "unpin") {
        return false;
    }
    if action == "read" && defer_prompt {
        done.notice = STAGED_IMAGES.into();
        return true;
    }
    let request = (|| -> Result<_, McpCommandError> {
        let words = crate::slash::expand::split(args)?;
        match words.as_slice() {
            [action, server] if action == "resources" => {
                Ok((server.clone(), McpContentRequestDto::Resources {}))
            }
            [action, server, uri] if action == "pin" || action == "unpin" => Ok((
                server.clone(),
                serde_json::from_value(
                    serde_json::json!({"action":"pin_resource", "uri":uri,"pinned":action == "pin"}),
                )?,
            )),
            [action, server, uri] if action == "read" => Ok((
                server.clone(),
                serde_json::from_value(serde_json::json!({"action":"read_resource", "uri":uri}))?,
            )),
            _ => Err(McpCommandError::Usage),
        }
    })();
    match request {
        Ok((server, request)) => begin_content(client, &server, request, done),
        Err(error) => done.notice = error.to_string(),
    }
    true
}

pub(super) fn prompt<C: Connection>(
    client: &mut Client<C>,
    binding: &grapt_client::wire::McpPrompt,
    args: &str,
    done: &mut Completion,
) {
    let request = arguments(binding, args).and_then(|arguments| {
        serde_json::from_value(
            serde_json::json!({"action":"prompt","name":binding.name,"arguments":arguments}),
        )
        .map_err(McpCommandError::from)
    });
    match request {
        Ok(request) => begin_content(client, &binding.server, request, done),
        Err(error) => done.notice = error.to_string(),
    }
}

fn arguments(
    binding: &grapt_client::wire::McpPrompt,
    args: &str,
) -> Result<std::collections::BTreeMap<String, String>, McpCommandError> {
    let words = crate::slash::expand::split(args)?;
    let named = words.iter().any(|word| {
        word.split_once('=')
            .is_some_and(|(name, _)| binding.arguments.iter().any(|arg| arg.name == name))
    });
    let mut values = std::collections::BTreeMap::new();
    if named {
        for word in words {
            let (name, value) = word
                .split_once('=')
                .ok_or(McpCommandError::UnnamedArgument)?;
            if !binding.arguments.iter().any(|arg| arg.name == name) {
                return Err(McpCommandError::UnknownArgument(name.to_owned()));
            }
            if values.insert(name.to_owned(), value.to_owned()).is_some() {
                return Err(McpCommandError::DuplicateArgument(name.to_owned()));
            }
        }
    } else {
        if words.len() > binding.arguments.len() {
            return Err(McpCommandError::TooManyArguments);
        }
        values.extend(
            binding
                .arguments
                .iter()
                .zip(words)
                .map(|(arg, value)| (arg.name.clone(), value)),
        );
    }
    for arg in &binding.arguments {
        if arg.required && values.get(&arg.name).is_none_or(|value| value.is_empty()) {
            return Err(McpCommandError::MissingArgument(arg.name.clone()));
        }
    }
    Ok(values)
}

/// Start the request on the operator connection, which a Session change
/// cancels. A resource read or pin first needs a Session: the command lane
/// creates it, then hands the request back to be sent.
fn begin_content<C: Connection>(
    client: &mut Client<C>,
    server: &str,
    request: McpContentRequestDto,
    done: &mut Completion,
) {
    let content = Content {
        server: server.to_owned(),
        request,
    };
    if matches!(
        content.request,
        McpContentRequestDto::ReadResource { .. } | McpContentRequestDto::PinResource { .. }
    ) {
        done.content = Some(content);
    } else {
        send(client, content, done);
    }
}

/// A planned MCP content request.
#[derive(Debug)]
pub struct Content {
    server: String,
    request: McpContentRequestDto,
}

/// Send the request on the operator connection; its answer settles through
/// `poll_mcp_content`, or at once on a synchronous connection.
pub(in crate::backend) fn send<C: Connection>(
    client: &mut Client<C>,
    content: Content,
    done: &mut Completion,
) {
    let begun = client
        .prepare_mcp_content(&content.server, &content.request)
        .and_then(|call| client.begin_mcp_content(call));
    match begun {
        Ok(Some(content)) => complete(client, content, done),
        Ok(None) => {
            done.session = client.selected().cloned();
            done.notice = "Reading MCP content; draft kept.".into();
        }
        Err(error) => {
            done.notice = error.to_string();
            done.view = Some(View::Notice(done.notice.clone()));
        }
    }
}

/// The Session a resource read or pin needs, made on the lane before the
/// request is sent, and the completion it settles.
#[derive(Debug)]
pub(in crate::backend) struct Preparing {
    stage: Stage,
    content: Content,
    done: Completion,
}

/// Where the Session stands: the step whose answer comes next.
#[derive(Debug, Clone, Copy)]
enum Stage {
    /// The draft's Session.
    Draft,
    /// A new Session, when none is selected and no draft waits.
    Create,
}

/// Start making the Session the request `done` was planned with needs.
pub(in crate::backend) fn begin<C: Connection>(
    client: &mut Client<C>,
    mut done: Completion,
) -> Turn<Preparing, Completion> {
    let Some(content) = done.content.take() else {
        return Turn::Settle(done);
    };
    match client.prepare_draft_session() {
        Ok(first) => Turn::Step(
            Preparing {
                stage: Stage::Draft,
                content,
                done,
            },
            Ok(first),
        ),
        Err(refusal) => {
            done.notice = refusal.to_string();
            done.view = Some(View::Notice(done.notice.clone()));
            Turn::Settle(done)
        }
    }
}

impl Preparing {
    /// Go on to the next Session step, or settle: with the request handed
    /// back in `content` once its Session is ready, otherwise with why not.
    pub(in crate::backend) fn advance<C: Connection>(
        self,
        client: &mut Client<C>,
        result: Result<Done, ClientError>,
    ) -> Turn<Self, Completion> {
        let Self {
            stage,
            content,
            mut done,
        } = self;
        match (stage, result) {
            (_, Ok(Done::Made(session, why))) => {
                done.made_unentered(&session, &why);
                done.notice = format!("{} MCP content was not requested.", done.notice);
            }
            (Stage::Draft, Ok(_)) if client.selected().is_none() => {
                let create = client.prepare_create_session().map(Accepted::Next);
                return Turn::Step(
                    Self {
                        stage: Stage::Create,
                        content,
                        done,
                    },
                    create,
                );
            }
            (_, Ok(_)) => {
                done.session = client.selected().cloned();
                done.content = Some(content);
                return Turn::Settle(done);
            }
            (_, Err(error)) => {
                done.notice = grapt_client::client::draft_unfinished(error);
                done.view = Some(View::Notice(done.notice.clone()));
            }
        }
        Turn::Settle(done)
    }
}

pub(in crate::backend) fn complete<C: Connection>(
    client: &Client<C>,
    content: McpContent,
    done: &mut Completion,
) {
    // The completion stays with the Session the request was sent for.
    match content {
        McpContent::Subscription(notice) => {
            done.consume = true;
            done.effect = super::Effect::Applied;
            done.notice = notice;
            done.view = Some(View::Mcp {
                rows: grapt_client::view::mcp_summary_lines(client, 120),
                verbose: false,
            });
        }
        McpContent::Resources(lines) => {
            done.notice = "MCP resources ready. Use /mcp read <server> <uri> to add one.".into();
            done.consume = true;
            done.view = Some(View::Text(lines));
        }
        McpContent::User(content) => {
            // The submission creates the draft's Session on the lane.
            done.session = client.selected().cloned();
            done.prepared_prompt = Some(content.text.as_str().into());
            done.prepared_files = content.files.as_slice().to_vec();
        }
    }
}

pub(super) fn dispatch<C: Connection>(
    client: &mut Client<C>,
    command: &str,
    done: &mut Completion,
    defer_prompt: bool,
) {
    if content_command(client, command, done, defer_prompt) {
        return;
    }
    let legacy = command == "/mcps";
    let args = argument(command, "/mcp").unwrap_or_default();
    let verbose = args.eq_ignore_ascii_case("verbose");
    if let Some((
        action @ ("login" | "logout" | "enable" | "disable" | "reconnect" | "approve" | "revoke"),
        server,
    )) = args
        .split_once(char::is_whitespace)
        .map(|(action, server)| (action, server.trim()))
        .filter(|(_, server)| !server.is_empty())
    {
        let result = match action {
            "login" => client.begin_mcp_sign_in(server),
            "logout" => client.begin_mcp_sign_out(server),
            "enable" => client.begin_mcp_enabled(server, true),
            "disable" => client.begin_mcp_enabled(server, false),
            "approve" => client.begin_mcp_approve(server),
            "revoke" => client.begin_mcp_revoke(server),
            _ => client.begin_mcp_reconnect(server),
        };
        match result {
            Ok(Some(lines)) => {
                done.consume = true;
                done.view = Some(View::Text(lines));
            }
            Ok(None) => done.notice = "MCP operation in progress; draft kept.".into(),
            Err(error) => done.notice = error.to_string(),
        }
        return;
    }
    if !legacy && !args.is_empty() && !verbose {
        done.notice = "Use /mcp [verbose | resources <server> | read <server> <uri> | pin/unpin <server> <uri> | enable <server> | disable <server> | reconnect <server> | login <server> | logout <server> | approve <server> | revoke <server>].".into();
        return;
    }
    let result = if legacy {
        client.refresh_mcp()
    } else {
        client.refresh_mcp_inspection()
    };
    if result.is_ok() && client.mcp_catalog_pending() {
        done.notice =
            "MCP inspection in progress; startup questions remain answerable from the command palette; draft kept."
                .into();
        return;
    }
    done.consume = true;
    done.view = Some(View::Mcp {
        rows: if verbose {
            view::mcp_detail_lines(client, 120)
        } else {
            view::mcp_summary_lines(client, 120)
        },
        verbose,
    });
    if let Err(error) = result {
        done.notice = error.to_string();
    } else if !legacy && !verbose {
        done.notice =
            "Use /mcp resources <server> to browse; /mcp read <server> <uri> to add context, pin/unpin to watch updates; /help for server management."
                .into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn declared_arguments_keep_quoted_code_and_refuse_ambiguous_named_values(
    ) -> crate::test_support::Result {
        let binding = grapt_client::wire::McpPrompt {
            server: "book".into(),
            name: "review".into(),
            arguments: vec![
                grapt_client::wire::McpArgument {
                    name: "subject".into(),
                    required: true,
                },
                grapt_client::wire::McpArgument {
                    name: "style".into(),
                    required: false,
                },
            ],
        };
        assert_eq!(
            arguments(&binding, "'code x=1'")?
                .get("subject")
                .map(String::as_str),
            Some("code x=1")
        );
        assert_eq!(
            arguments(&binding, "subject='code x=1' style=terse")?
                .get("style")
                .map(String::as_str),
            Some("terse")
        );
        for invalid in [
            "",
            "one two three",
            "subject=one subject=two",
            "subject=one unknown=two",
            "one style=terse",
        ] {
            assert!(
                arguments(&binding, invalid).is_err(),
                "accepted invalid declared arguments"
            );
        }
        Ok(())
    }
}
