//! Explicit profile connection operators. Secret values are never argv options.
use crate::command_error::CommandError;
use std::path::PathBuf;

const USAGE: &str = "usage: grapt login [provider] [--profile <profile>] [--key-stdin | --api-key-env <name> | --azure-cli | --google-adc | --aws | --aws-profile <name>] [--region <region>] [--deployment <name>] [--google-project <id>] [--google-location <location>] [--id <connection>] [--label <label>] [--base-url <url>] [--protocol chat|responses|anthropic] [--model <id> [--context-window <tokens>]] [--cf-account <account>] [--cf-gateway <gateway>] [--cf-provider <provider>] [--browser | --no-browser] [--json]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyInput {
    Terminal,
    AzureCli,
    Stdin,
    Environment(String),
    GoogleAdc,
    AwsChain { profile: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointCoordinates {
    pub base_url: String,
    /// Absent: every model the endpoint lists.
    pub model: Option<String>,
    /// Present only with a model: the user's own window for it.
    pub context_window: Option<u32>,
    /// A custom endpoint's wire; absent is Chat Completions.
    pub protocol: Option<grapt_api::wire::CustomProtocolDto>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AzureCoordinates {
    pub endpoint: String,
    pub deployment: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VertexCoordinates {
    pub project: String,
    pub location: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedrockCoordinates {
    pub region: String,
    pub model: String,
    pub endpoint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionAction {
    List,
    Login {
        provider: String,
        key: KeyInput,
        no_browser: bool,
        /// Sign in to OpenRouter in the browser instead of entering a key.
        browser: bool,
        label: Option<String>,
        connection: Option<String>,
        setup: Option<Box<EndpointCoordinates>>,
        vertex: Option<Box<VertexCoordinates>>,
        bedrock: Option<Box<BedrockCoordinates>>,
        azure: Option<Box<AzureCoordinates>>,
        cloudflare: Option<grapt_types::cloudflare::CloudflareGatewayScope>,
    },
    Logout {
        provider: String,
    },
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionCommand {
    pub profile: Option<PathBuf>,
    pub json: bool,
    pub action: ConnectionAction,
}

pub(super) fn parse(arguments: &[String]) -> Result<ConnectionCommand, CommandError> {
    operator("login", arguments)
}

pub(super) fn operator(
    verb: &str,
    arguments: &[String],
) -> Result<ConnectionCommand, CommandError> {
    if arguments.len() > 20 {
        return Err(CommandError::Login(
            "too many connection arguments (maximum 20)",
        ));
    }
    let listing = verb == "login"
        && arguments
            .first()
            .is_none_or(|value| value.starts_with("--"));
    let (provider, rest) = if listing {
        (None, arguments)
    } else if verb == "auth" {
        if arguments.first().map(String::as_str) != Some("status") {
            return Err(CommandError::Login(
                "usage: grapt auth status [--profile <profile>] [--json]",
            ));
        }
        (None, &arguments[1..])
    } else {
        let provider = arguments.first().ok_or(CommandError::Login(USAGE))?;
        if grapt_api::wire::connection_target(provider).is_err() {
            return Err(CommandError::Login("provider identity is invalid"));
        }
        (Some(provider.clone()), &arguments[1..])
    };
    let mut options = LoginOptions::new(KeyInput::Terminal);
    options.read(verb, rest)?;
    let vertex = options.vertex(provider.as_deref())?;
    let bedrock = options.bedrock(provider.as_deref(), verb)?;
    let azure = options.azure(provider.as_deref(), verb)?;
    let setup = options.setup(provider.as_deref(), verb)?;
    let cloudflare = options.cloudflare(provider.as_deref(), verb)?;
    let action = match provider {
        None if listing => {
            if options.no_browser
                || options.browser
                || options.key != KeyInput::Terminal
                || options.label.is_some()
                || options.connection.is_some()
            {
                return Err(CommandError::Login(
                    "provider listing accepts only --profile and --json",
                ));
            }
            ConnectionAction::List
        }
        None => ConnectionAction::Status,
        Some(provider) if verb == "logout" => ConnectionAction::Logout { provider },
        Some(provider) => {
            options.check_sign_in(&provider)?;
            // A local server reached over plain HTTP takes the empty key
            // without a prompt, so it needs no key source for JSON output.
            let keyless_local = grapt_connections::catalog::endpoint_provider(&provider)
                .is_some_and(|row| row.local.is_some())
                && setup
                    .as_ref()
                    .is_some_and(|setup| setup.base_url.starts_with("http://"));
            if options.json
                && provider != "chatgpt"
                && !options.browser
                && options.key == KeyInput::Terminal
                && !keyless_local
            {
                return Err(CommandError::Login(
                    "JSON login requires --key-stdin or --api-key-env",
                ));
            }
            ConnectionAction::Login {
                provider,
                key: options.key,
                no_browser: options.no_browser,
                browser: options.browser,
                label: options.label,
                connection: options.connection,
                setup,
                vertex,
                bedrock,
                azure,
                cloudflare,
            }
        }
    };
    Ok(ConnectionCommand {
        profile: options.profile,
        json: options.json,
        action,
    })
}

struct LoginOptions {
    profile: Option<PathBuf>,
    json: bool,
    no_browser: bool,
    browser: bool,
    key: KeyInput,
    label: Option<String>,
    connection: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    context_window: Option<u32>,
    protocol: Option<grapt_api::wire::CustomProtocolDto>,
    google_project: Option<String>,
    google_location: Option<String>,
    region: Option<String>,
    deployment: Option<String>,
    cf_account: Option<String>,
    cf_gateway: Option<String>,
    cf_provider: Option<String>,
}

impl LoginOptions {
    /// Refuse browser and key choices `provider`'s sign-in does not offer.
    fn check_sign_in(&self, provider: &str) -> Result<(), CommandError> {
        if provider == "chatgpt" && self.key != KeyInput::Terminal {
            return Err(CommandError::Login(
                "ChatGPT uses OAuth; use openai for an API key",
            ));
        }
        if self.no_browser && provider != "chatgpt" {
            return Err(CommandError::Login(
                "--no-browser applies to ChatGPT sign-in",
            ));
        }
        if self.browser && provider != "openrouter" {
            return Err(CommandError::Login(
                "--browser applies to OpenRouter sign-in; ChatGPT opens the browser by default",
            ));
        }
        if self.browser && self.key != KeyInput::Terminal {
            return Err(CommandError::Login(
                "choose --browser sign-in or an API key input, not both",
            ));
        }
        Ok(())
    }

    fn new(key: KeyInput) -> Self {
        Self {
            profile: None,
            json: false,
            no_browser: false,
            browser: false,
            key,
            label: None,
            connection: None,
            base_url: None,
            model: None,
            context_window: None,
            protocol: None,
            google_project: None,
            google_location: None,
            region: None,
            deployment: None,
            cf_account: None,
            cf_gateway: None,
            cf_provider: None,
        }
    }

    fn read(&mut self, verb: &str, arguments: &[String]) -> Result<(), CommandError> {
        let mut seen = std::collections::BTreeSet::new();
        let mut rest = arguments.iter();
        while let Some(option) = rest.next() {
            let canonical = match option.as_str() {
                "--jsonl" => "--json",
                value => value,
            };
            if !seen.insert(canonical) {
                return Err(CommandError::Login("duplicate connection option"));
            }
            match canonical {
                "--json" => self.json = true,
                "--no-browser" if verb == "login" => self.no_browser = true,
                "--browser" if verb == "login" => self.browser = true,
                "--azure-cli" if verb == "login" => {
                    if self.key != KeyInput::Terminal {
                        return Err(CommandError::Login("choose one credential input"));
                    }
                    self.key = KeyInput::AzureCli;
                }
                "--google-adc" if verb == "login" => {
                    if self.key != KeyInput::Terminal {
                        return Err(CommandError::Login("choose one credential input"));
                    }
                    self.key = KeyInput::GoogleAdc;
                }
                "--aws" if verb == "login" => {
                    if self.key != KeyInput::Terminal {
                        return Err(CommandError::Login("choose one credential input"));
                    }
                    self.key = KeyInput::AwsChain { profile: None };
                }
                "--key-stdin" if verb == "login" => {
                    if self.key != KeyInput::Terminal {
                        return Err(CommandError::Login("choose one API key input"));
                    }
                    self.key = KeyInput::Stdin;
                }
                "--profile" | "--label" | "--api-key-env" | "--id" | "--base-url" | "--model"
                | "--context-window" | "--protocol" | "--deployment" | "--google-project"
                | "--google-location" | "--region" | "--aws-profile" | "--cf-account"
                | "--cf-gateway" | "--cf-provider" => {
                    let value = rest
                        .next()
                        .ok_or(CommandError::Login("connection option needs a value"))?;
                    self.read_value(verb, canonical, value)?;
                }
                other => return Err(CommandError::UnknownOption(other.into())),
            }
        }
        Ok(())
    }

    fn read_value(&mut self, verb: &str, canonical: &str, value: &str) -> Result<(), CommandError> {
        let maximum = if matches!(canonical, "--profile" | "--base-url") {
            4096
        } else {
            256
        };
        if value.trim().is_empty() || value.len() > maximum || value.chars().any(char::is_control) {
            return Err(CommandError::Login(
                "connection option is empty, oversized or contains control characters",
            ));
        }
        match canonical {
            "--google-project" if verb == "login" => self.google_project = Some(value.to_owned()),
            "--google-location" if verb == "login" => self.google_location = Some(value.to_owned()),
            "--region" if verb == "login" => self.region = Some(value.to_owned()),
            "--deployment" if verb == "login" => self.deployment = Some(value.to_owned()),
            "--aws-profile" if verb == "login" => {
                if self.key != KeyInput::Terminal {
                    return Err(CommandError::Login("choose one credential input"));
                }
                self.key = KeyInput::AwsChain {
                    profile: Some(value.to_owned()),
                };
            }
            "--cf-account" if verb == "login" => self.cf_account = Some(value.to_owned()),
            "--cf-gateway" if verb == "login" => self.cf_gateway = Some(value.to_owned()),
            "--cf-provider" if verb == "login" => self.cf_provider = Some(value.to_owned()),
            "--profile" => self.profile = Some(PathBuf::from(value)),
            "--label" if verb == "login" => self.label = Some(value.to_owned()),
            "--base-url" if verb == "login" => self.base_url = Some(value.trim().to_owned()),
            "--model" if verb == "login" => self.model = Some(value.trim().to_owned()),
            "--context-window" if verb == "login" => {
                self.context_window = Some(
                    value
                        .parse::<u32>()
                        .ok()
                        .filter(|value| (512..=16_777_216).contains(value))
                        .ok_or(CommandError::Login(
                            "context window must be 512 to 16777216 tokens",
                        ))?,
                );
            }
            "--protocol" if verb == "login" => {
                use grapt_api::wire::CustomProtocolDto;
                self.protocol = Some(match value.trim() {
                    "chat" => CustomProtocolDto::Chat,
                    "responses" => CustomProtocolDto::Responses,
                    "anthropic" => CustomProtocolDto::Anthropic,
                    _ => {
                        return Err(CommandError::Login(
                            "--protocol is chat, responses or anthropic",
                        ))
                    }
                });
            }
            "--id" if verb == "login" => {
                if grapt_api::wire::connection_target(value).is_err() {
                    return Err(CommandError::Login("connection identity is invalid"));
                }
                self.connection = Some(value.to_owned());
            }
            "--api-key-env" if verb == "login" => {
                if self.key != KeyInput::Terminal {
                    return Err(CommandError::Login("choose one API key input"));
                }
                if !environment_name(value) {
                    return Err(CommandError::Login("environment variable name is invalid"));
                }
                self.key = KeyInput::Environment(value.to_owned());
            }
            _ => return Err(CommandError::Login("this option requires login")),
        }
        Ok(())
    }

    fn vertex(
        &mut self,
        provider: Option<&str>,
    ) -> Result<Option<Box<VertexCoordinates>>, CommandError> {
        Ok(if self.key == KeyInput::GoogleAdc {
            if !matches!(provider, Some("google-vertex" | "google-vertex-anthropic")) {
                return Err(CommandError::Login(
                    "--google-adc requires login google-vertex or google-vertex-anthropic",
                ));
            }
            if self.base_url.is_some() || self.context_window.is_some() {
                return Err(CommandError::Login(
                    "Vertex uses its project and location endpoint",
                ));
            }
            Some(Box::new(VertexCoordinates {
                project: self.google_project.take().unwrap_or_default(),
                location: self.google_location.take().unwrap_or_default(),
                model: self
                    .model
                    .take()
                    .ok_or(CommandError::Login("Google ADC requires --model"))?,
            }))
        } else {
            if self.google_project.is_some() || self.google_location.is_some() {
                return Err(CommandError::Login(
                    "Google coordinates require --google-adc",
                ));
            }
            None
        })
    }

    fn bedrock(
        &mut self,
        provider: Option<&str>,
        verb: &str,
    ) -> Result<Option<Box<BedrockCoordinates>>, CommandError> {
        Ok(if provider == Some("amazon-bedrock") && verb == "login" {
            if self.context_window.is_some() || matches!(self.key, KeyInput::Environment(_)) {
                return Err(CommandError::Login(
                    "Bedrock accepts a bearer token or --aws/--aws-profile with --region and --model",
                ));
            }
            Some(Box::new(BedrockCoordinates {
                region: self
                    .region
                    .take()
                    .ok_or(CommandError::Login("Bedrock requires --region"))?,
                model: self
                    .model
                    .take()
                    .ok_or(CommandError::Login("Bedrock requires --model"))?,
                endpoint: self.base_url.take(),
            }))
        } else {
            if self.region.is_some() || matches!(self.key, KeyInput::AwsChain { .. }) {
                return Err(CommandError::Login(
                    "AWS credential selection and --region require login amazon-bedrock",
                ));
            }
            None
        })
    }

    fn azure(
        &mut self,
        provider: Option<&str>,
        verb: &str,
    ) -> Result<Option<Box<AzureCoordinates>>, CommandError> {
        Ok(
            if matches!(provider, Some("azure" | "azure-cognitive-services")) && verb == "login" {
                if self.context_window.is_some() || matches!(self.key, KeyInput::Environment(_)) {
                    return Err(CommandError::Login(
                        "Azure requires an endpoint, deployment and catalog model",
                    ));
                }
                Some(Box::new(AzureCoordinates {
                    endpoint: self
                        .base_url
                        .take()
                        .ok_or(CommandError::Login("Azure requires --base-url"))?,
                    deployment: self
                        .deployment
                        .take()
                        .ok_or(CommandError::Login("Azure requires --deployment"))?,
                    model: self
                        .model
                        .take()
                        .ok_or(CommandError::Login("Azure requires --model"))?,
                }))
            } else {
                if self.deployment.is_some() || self.key == KeyInput::AzureCli {
                    return Err(CommandError::Login(
                    "--azure-cli and --deployment require login azure or azure-cognitive-services",
                ));
                }
                None
            },
        )
    }

    fn setup(
        &mut self,
        provider: Option<&str>,
        verb: &str,
    ) -> Result<Option<Box<EndpointCoordinates>>, CommandError> {
        let endpoint = provider.filter(|id| {
            *id == "custom" || grapt_connections::catalog::endpoint_provider(id).is_some()
        });
        Ok(match endpoint {
            Some(id) if verb == "login" => {
                if self.protocol.is_some() && id != "custom" {
                    return Err(CommandError::Login(
                        "--protocol applies to a custom endpoint; this provider's wire is fixed",
                    ));
                }
                if self.context_window.is_some() && self.model.is_none() {
                    return Err(CommandError::Login("--context-window requires --model"));
                }
                if matches!(self.key, KeyInput::Environment(_)) {
                    return Err(CommandError::Login(
                        "endpoint setup requires an entered key or --key-stdin",
                    ));
                }
                let base_url = self
                    .base_url
                    .take()
                    .or_else(|| {
                        grapt_connections::catalog::endpoint_provider(id)
                            .and_then(|row| row.local)
                            .map(|local| local.base.to_owned())
                    })
                    .ok_or(CommandError::Login("enter --base-url for this provider"))?;
                Some(Box::new(EndpointCoordinates {
                    base_url,
                    model: self.model.take(),
                    context_window: self.context_window.take(),
                    protocol: self.protocol.take(),
                }))
            }
            _ if self.base_url.is_some()
                || self.model.is_some()
                || self.context_window.is_some()
                || self.protocol.is_some() =>
            {
                return Err(CommandError::Login(
                    "this provider does not accept endpoint setup",
                ))
            }
            _ => None,
        })
    }

    fn cloudflare(
        &mut self,
        provider: Option<&str>,
        verb: &str,
    ) -> Result<Option<grapt_types::cloudflare::CloudflareGatewayScope>, CommandError> {
        Ok(
            if provider == Some("cloudflare-ai-gateway") && verb == "login" {
                if matches!(self.key, KeyInput::Environment(_)) {
                    return Err(CommandError::Login(
                    "Cloudflare requires token input with account, gateway and provider coordinates",
                ));
                }
                let invalid_scope = || {
                    CommandError::Login(
                        "Cloudflare requires valid --cf-account, --cf-gateway and --cf-provider",
                    )
                };
                Some(grapt_types::cloudflare::CloudflareGatewayScope::new(
                    self.cf_account
                        .take()
                        .ok_or_else(invalid_scope)?
                        .try_into()
                        .map_err(|_| invalid_scope())?,
                    self.cf_gateway
                        .take()
                        .ok_or_else(invalid_scope)?
                        .try_into()
                        .map_err(|_| invalid_scope())?,
                    self.cf_provider
                        .take()
                        .ok_or_else(invalid_scope)?
                        .try_into()
                        .map_err(|_| invalid_scope())?,
                ))
            } else {
                if self.cf_account.is_some()
                    || self.cf_gateway.is_some()
                    || self.cf_provider.is_some()
                {
                    return Err(CommandError::Login(
                        "Cloudflare coordinates require login cloudflare-ai-gateway",
                    ));
                }
                None
            },
        )
    }
}

fn environment_name(name: &str) -> bool {
    name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(input: &[&str]) -> Vec<String> {
        input.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn connection_operators_refuse_secret_argv_and_conflicting_input_modes() {
        for args in [
            vec!["chatgpt", "--profile"],
            vec!["chatgpt", "--key-stdin"],
            vec!["anthropic", "--key", "secret"],
            vec!["openai", "--json"],
            vec!["openai", "--key-stdin", "--api-key-env", "OPENAI_API_KEY"],
            vec!["openai", "--api-key-env", "../secret"],
            vec!["openai", "--api-key-env", "KEY=VALUE"],
            vec!["openai", "--profile", "a", "--profile", "b"],
            vec!["openai", "--id", "../foreign"],
            vec!["openai", "--id", ".hidden"],
            vec!["openai", "--json", "--jsonl"],
        ] {
            assert!(parse(&words(&args)).is_err(), "{args:?}");
        }
        let parsed = parse(&words(&[
            "anthropic",
            "--api-key-env",
            "ANTHROPIC_API_KEY",
            "--json",
            "--profile",
            "/p",
        ]));
        assert_eq!(
            parsed.ok(),
            Some(ConnectionCommand {
                profile: Some(PathBuf::from("/p")),
                json: true,
                action: ConnectionAction::Login {
                    provider: "anthropic".into(),
                    key: KeyInput::Environment("ANTHROPIC_API_KEY".into()),
                    no_browser: false,
                    browser: false,
                    label: None,
                    connection: None,
                    setup: None,
                    vertex: None,
                    bedrock: None,
                    azure: None,
                    cloudflare: None,
                },
            })
        );
        assert!(matches!(
            parse(&[]),
            Ok(ConnectionCommand {
                action: ConnectionAction::List,
                ..
            })
        ));
        assert!(operator("logout", &words(&["openai", "--key-stdin"])).is_err());
        assert!(operator("auth", &words(&["status", "--json"])).is_ok());
        assert!(parse(&words(&["chatgpt", "--no-browser", "--json"])).is_ok());
    }

    #[test]
    fn a_local_preset_needs_no_coordinates_and_a_window_needs_its_model() {
        let setup = |args: &[&str]| match parse(&words(args)) {
            Ok(ConnectionCommand {
                action: ConnectionAction::Login { setup, .. },
                ..
            }) => setup.map(|setup| *setup),
            _ => None,
        };
        assert_eq!(
            setup(&["ollama"]),
            Some(EndpointCoordinates {
                base_url: "http://127.0.0.1:11434/v1".into(),
                model: None,
                context_window: None,
                protocol: None,
            })
        );
        assert_eq!(
            setup(&[
                "vllm",
                "--base-url",
                "http://127.0.0.1:9000/v1",
                "--model",
                "m"
            ]),
            Some(EndpointCoordinates {
                base_url: "http://127.0.0.1:9000/v1".into(),
                model: Some("m".into()),
                context_window: None,
                protocol: None,
            })
        );
        assert!(parse(&words(&["ollama", "--context-window", "65536"])).is_err());
        // JSON login to a local server over HTTP needs no key source; HTTPS still does.
        assert!(setup(&["vllm", "--base-url", "http://127.0.0.1:18020/v1", "--json"]).is_some());
        assert!(setup(&["llamacpp", "--json"]).is_some());
        assert!(parse(&words(&[
            "vllm",
            "--base-url",
            "https://gpu.example/v1",
            "--json"
        ]))
        .is_err());
        assert!(parse(&words(&[
            "custom",
            "--base-url",
            "http://127.0.0.1:9/v1",
            "--json"
        ]))
        .is_err());
        assert!(
            parse(&words(&["custom"])).is_err(),
            "custom has no usual address"
        );
        assert!(parse(&words(&["openai", "--model", "m"])).is_err());
        // Only a custom endpoint chooses its wire.
        let custom = [
            "custom",
            "--base-url",
            "https://gw.example/v1",
            "--protocol",
        ];
        assert_eq!(
            setup(&[&custom[..], &["anthropic"]].concat()).and_then(|setup| setup.protocol),
            Some(grapt_api::wire::CustomProtocolDto::Anthropic)
        );
        assert!(parse(&words(&[&custom[..], &["grpc"]].concat())).is_err());
        assert!(parse(&words(&["vllm", "--protocol", "responses"])).is_err());
        assert!(parse(&words(&["openai", "--protocol", "chat"])).is_err());
    }
}
