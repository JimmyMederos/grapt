//! The familiar plugin commands call the product's authenticated installer.
use super::*;
use grapt_api::wire::{BoundedString, ClaudePluginRequestDto};

/// Why a plugin command did not start the installer.
#[derive(Debug, thiserror::Error)]
enum PluginCommandError {
    #[error("{0}")]
    Split(#[from] crate::slash::expand::SplitError),
    #[error("Marketplace source exceeds 4096 bytes")]
    SourceTooLong,
    #[error("Plugin identity exceeds 257 bytes")]
    IdentityTooLong,
    #[error("Use /plugin marketplace add <source> or /plugin install <name@marketplace>; quote paths with spaces.")]
    Usage,
    #[error("{0}")]
    Client(#[from] grapt_client::ClientError),
}

pub(super) fn run<C: Connection>(client: &mut Client<C>, text: &str, done: &mut Completion) {
    let request = (|| -> Result<_, PluginCommandError> {
        let args = grapt_client::composer_commands::argument(text, "/plugin").unwrap_or_default();
        let values = crate::slash::expand::split(args)?;
        match values.as_slice() {
            [marketplace, add, source] if marketplace == "marketplace" && add == "add" => {
                Ok(ClaudePluginRequestDto::MarketplaceAdd {
                    source: BoundedString::try_new(source.clone())
                        .map_err(|_| PluginCommandError::SourceTooLong)?,
                })
            }
            [install, plugin] if install == "install" => Ok(ClaudePluginRequestDto::Install {
                plugin: BoundedString::try_new(plugin.clone())
                    .map_err(|_| PluginCommandError::IdentityTooLong)?,
            }),
            _ => Err(PluginCommandError::Usage),
        }
    })();
    match request.and_then(|request| {
        client
            .begin_claude_plugin(request)
            .map_err(PluginCommandError::from)
    }) {
        Ok(Some(lines)) => {
            done.notice = lines.join("\n");
            done.view = Some(View::Notice(done.notice.clone()));
        }
        Ok(None) => {
            done.notice = "Installing plugin setup…".into();
        }
        Err(error) => {
            done.notice = error.to_string();
            done.view = Some(View::Notice(done.notice.clone()));
        }
    }
}
