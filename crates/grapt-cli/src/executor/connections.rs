//! Profile operators use one service-owned connection store and vault.
//!
//! CLI UX.
//! Copyright 2025 OpenAI. Modified by Grapt: shared API custody, bounded
//! input and status observation, environment references, JSON progress.
//! License and NOTICE.
use crate::command::login::{ConnectionAction, ConnectionCommand, KeyInput};
use crate::{ApiClient, CliLimits, CommandFailure, ExitClass};
use grapt_api::wire::*;
use grapt_connections::store::{Connection, Store};
use grapt_schema::Optional;
use serde_json::{json, Value};
use std::path::Path;

use super::remote;
use crate::host::Host;

mod oauth;
mod requests;

use oauth::{oauth, SignIn};
use requests::{
    azure_request, bedrock_request, choose_key_source, cloudflare_request, custom_request,
    read_key, vertex_request,
};

type Failure = (ExitClass, String);
const DISCONNECTED: &str = "Disconnected locally. This does not revoke access at the provider.";

pub(super) async fn execute(command: ConnectionCommand, limits: CliLimits, host: &Host) -> u8 {
    let structured = command.json;
    match run(command, limits, host).await {
        Ok(true) => ExitClass::Success.code(),
        Ok(false) => 1,
        Err(error) => {
            let (class, reason) = error.into_exit_message();
            let output = if structured {
                json!({"status":"failed","exit":class,"reason":reason}).to_string()
            } else {
                format!("grapt: {reason}")
            };
            if super::emit(output, !structured, limits).await.is_err() {
                return ExitClass::Output.code();
            }
            class.code()
        }
    }
}

async fn run(
    command: ConnectionCommand,
    limits: CliLimits,
    host: &Host,
) -> Result<bool, CommandFailure> {
    if matches!(command.action, ConnectionAction::List) {
        list_providers(command.json, limits).await?;
        return Ok(true);
    }
    let root = command
        .profile
        .clone()
        .or_else(|| crate::command::terminal::user_profile(|name| std::env::var_os(name)))
        .ok_or((
            ExitClass::Usage,
            "name the profile with --profile <profile>".into(),
        ))?;
    let root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir()
            .map_err(|_| (ExitClass::Usage, "current directory is unreadable".into()))?
            .join(root)
    };
    validate_credential_source(&command.action)?;
    // Retain the pre-service legacy sign-in command. It has no service metadata
    // or database authority and must not be silently converted into a service.
    if let ConnectionAction::Login {
        provider,
        key: KeyInput::Terminal,
        no_browser: false,
        browser: false,
        label: None,
        connection: None,
        setup: None,
        vertex: None,
        bedrock: None,
        azure: None,
        cloudflare: None,
    } = &command.action
    {
        if provider == "chatgpt"
            && !structured_service_profile(&root)?
            && !command.json
            && root.is_dir()
        {
            if super::login::chatgpt(Some(root)).await == ExitClass::Success.code() {
                return Ok(true);
            }
            return Err(CommandFailure::new(
                ExitClass::Remote,
                "legacy ChatGPT sign-in did not finish".into(),
            ));
        }
    }
    let create = matches!(&command.action, ConnectionAction::Login { .. });
    let Some(client) = super::connection_client::open(&root, create, limits, host).await? else {
        if let ConnectionAction::Logout { provider } = &command.action {
            return Err(not_signed_in(provider, &[]).into());
        }
        event(
            command.json,
            json!({"status":"signed_out","connections":[]}),
            "No providers connected.",
            limits,
        )
        .await?;
        return Ok(false);
    };
    let result = operate(&client, &root, command, limits).await;
    let closed = super::connection_client::close(&client).await;
    let usable = result?;
    closed?;
    Ok(usable)
}

fn validate_credential_source(action: &ConnectionAction) -> Result<(), Failure> {
    if let ConnectionAction::Login { provider, key, .. } = action {
        if provider != "chatgpt" {
            let provider = grapt_connections::catalog::KeyProvider::from_id(provider)
                .map_err(|_| protocol())?
                .ok_or((
                    ExitClass::Usage,
                    "this provider has no implemented API key adapter".into(),
                ))?;
            if let KeyInput::Environment(name) = key {
                ensure_environment_allowed(provider, name)?;
            }
        }
    }
    Ok(())
}

fn ensure_environment_allowed(
    provider: grapt_connections::catalog::KeyProvider,
    name: &str,
) -> Result<(), Failure> {
    if !provider.allows_environment(name).map_err(|_| protocol())? {
        return Err((
            ExitClass::Usage,
            "that variable is not a supported credential source for this provider".into(),
        ));
    }
    Ok(())
}

async fn list_providers(json: bool, limits: CliLimits) -> Result<(), Failure> {
    let providers = grapt_connections::catalog::integrations().map_err(|_| protocol())?;
    let mut rows = vec![
        json!({"id":"chatgpt","name":"ChatGPT","supported":true,"methods":["oauth-browser","oauth-device"]}),
    ];
    for provider in providers {
        let mut methods = Vec::new();
        if let Some(key) = provider.key {
            methods.push("key");
            if matches!(provider.id, "azure" | "azure-cognitive-services") {
                methods.push("azure-cli");
            }
            if matches!(provider.id, "google-vertex" | "google-vertex-anthropic") {
                methods.push("google-adc");
            }
            if provider.id == "amazon-bedrock" {
                methods.push("aws-chain");
            }
            if !key.environment_names().map_err(|_| protocol())?.is_empty() {
                methods.push("env");
            }
        }
        rows.push(json!({"id":provider.id,"name":provider.name,
            "supported":provider.key.is_some(),"methods":methods}));
    }
    let text = rows
        .iter()
        .filter_map(|row| {
            row["id"].as_str().map(|id| {
                format!(
                    "{id}{}",
                    if row["supported"] == true {
                        ""
                    } else {
                        " (not yet supported)"
                    }
                )
            })
        })
        .collect::<Vec<_>>()
        .join("\n");
    event(json, json!({"providers":rows}), &text, limits).await
}

fn structured_service_profile(root: &Path) -> Result<bool, Failure> {
    match std::fs::symlink_metadata(root.join("service.conf")) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err((
            ExitClass::Discovery,
            format!("service configuration is unreadable: {:?}", error.kind()),
        )),
    }
}

async fn operate(
    client: &ApiClient,
    root: &Path,
    command: ConnectionCommand,
    limits: CliLimits,
) -> Result<bool, Failure> {
    match command.action {
        ConnectionAction::List => Err(protocol()),
        ConnectionAction::Status => status(client, command.json, limits).await,
        ConnectionAction::Logout { provider } => {
            logout(client, root, provider, command.json, limits).await
        }
        ConnectionAction::Login {
            provider,
            key,
            no_browser,
            browser,
            label,
            connection,
            setup,
            vertex,
            bedrock,
            azure,
            cloudflare,
        } => {
            let profile = command.profile.as_deref();
            if let Some(sign_in) = SignIn::for_login(&provider, no_browser, browser, profile) {
                return oauth(client, sign_in, label, connection, command.json, limits)
                    .await
                    .map(|()| true);
            }
            let id = IntegrationIdDto::try_new(provider.clone()).map_err(|_| protocol())?;
            let provider = grapt_connections::catalog::KeyProvider::from_id(&provider)
                .map_err(|_| protocol())?
                .ok_or((
                    ExitClass::Usage,
                    "this provider has no implemented API key adapter".into(),
                ))?;
            let label = match label {
                Some(label) => {
                    Optional::present(DtoString::try_new(label).map_err(|_| protocol())?)
                }
                None => Optional::absent(),
            };
            let supplied = setup.is_some()
                || vertex.is_some()
                || bedrock.is_some()
                || azure.is_some()
                || cloudflare.is_some();
            let key = choose_key_source(client, provider, key, supplied, limits).await?;
            let azure_cli = key == KeyInput::AzureCli;
            let aws_profile = match &key {
                KeyInput::AwsChain { profile } => Some(profile.clone()),
                _ => None,
            };
            match key {
                KeyInput::Environment(name) => {
                    ensure_environment_allowed(provider, &name)?;
                    client
                        .integration_environment(
                            &id,
                            connection.as_deref(),
                            &IntegrationEnvironmentConnectRequestDto {
                                name: DtoString::try_new(name).map_err(|_| protocol())?,
                                label,
                            },
                        )
                        .await
                        .map_err(remote)?;
                }
                input => {
                    let key = read_key(input, provider, setup.as_deref()).await?;
                    client
                        .integration_key(
                            &id,
                            connection.as_deref(),
                            &IntegrationKeyConnectRequestDto {
                                vertex: vertex_request(vertex)?,
                                watsonx: grapt_schema::Optional::absent(),
                                key: DtoString::try_new(key).map_err(|_| {
                                    (ExitClass::Usage, "API key input is invalid".into())
                                })?,
                                label,
                                custom: custom_request(setup)?,
                                bedrock: bedrock_request(bedrock, aws_profile)?,
                                databricks: Optional::absent(),
                                azure: azure_request(azure, azure_cli)?,
                                cloudflare: cloudflare_request(cloudflare)?,
                            },
                        )
                        .await
                        .map_err(remote)?;
                }
            }
            event(
                command.json,
                json!({"status":"signed_in","provider":provider.id()}),
                "Connected.",
                limits,
            )
            .await?;
            Ok(true)
        }
    }
}

async fn logout(
    client: &ApiClient,
    root: &Path,
    provider: String,
    json: bool,
    limits: CliLimits,
) -> Result<bool, Failure> {
    let records = Store::read_snapshot(root)
        .map_err(|error| {
            (
                ExitClass::Discovery,
                format!("connections are unreadable: {:?}", error.kind()),
            )
        })?
        .ok_or_else(|| not_signed_in(&provider, &[]))?;
    let Some(record) = records
        .connections
        .iter()
        .find(|record| record.id.as_str() == provider)
    else {
        return Err(not_signed_in(&provider, &records.connections));
    };
    let id =
        CredentialIdDto::try_new(format!("cred_{}", record.id.as_str())).map_err(|_| protocol())?;
    client.credential_remove(&id).await.map_err(remote)?;
    event(
        json,
        json!({"status":"signed_out","provider":provider,"revoked":false}),
        DISCONNECTED,
        limits,
    )
    .await?;
    Ok(true)
}

async fn status(client: &ApiClient, structured: bool, limits: CliLimits) -> Result<bool, Failure> {
    let response = serde_json::to_value(client.authentication_status().await.map_err(remote)?)
        .map_err(|_| protocol())?;
    let rows = response["connections"].as_array().ok_or_else(protocol)?;
    let usable = rows
        .iter()
        .any(|row| matches!(row["status"].as_str(), Some("ok" | "renewal-due")));
    let text = if rows.is_empty() {
        "No providers connected.".into()
    } else {
        rows.iter()
            .map(|row| {
                format!(
                    "{}: {} [{}]{}",
                    row["id"].as_str().unwrap_or_default(),
                    row["status"].as_str().unwrap_or_default(),
                    row["backend"].as_str().unwrap_or_default(),
                    row["last4"]
                        .as_str()
                        .map_or_else(String::new, |last4| format!(" …{last4}"))
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    event(
        structured,
        json!({"status":if usable {"signed_in"} else {"signed_out"},"connections":rows}),
        &text,
        limits,
    )
    .await?;
    Ok(usable)
}

async fn event(
    structured: bool,
    value: Value,
    text: &str,
    limits: CliLimits,
) -> Result<(), Failure> {
    super::emit(
        if structured {
            value.to_string()
        } else {
            text.to_owned()
        },
        false,
        limits,
    )
    .await
    .map_err(|reason| (ExitClass::Output, reason.to_string()))
}
fn not_signed_in(provider: &str, connections: &[Connection]) -> Failure {
    let signed_in = if connections.is_empty() {
        "none".to_owned()
    } else {
        connections
            .iter()
            .map(|connection| connection.id.as_str().escape_debug().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    (
        ExitClass::NotFound,
        format!(
            "connection '{}' is not signed in. Signed-in connections: {signed_in}. Use grapt auth status to inspect connection IDs, or grapt login to sign in.",
            provider.escape_debug()
        ),
    )
}
/// The first of a provider's standard key variables that is set and non-empty.
fn protocol() -> Failure {
    (
        ExitClass::Protocol,
        "connection service returned an incompatible response".into(),
    )
}
