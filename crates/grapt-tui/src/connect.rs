// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// . Modified for engine-owned
// multi-provider authentication, bounded input, and cancellable HTTP attempts.
use crate::config::Config;
use crate::transcript::palette::Palette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_api::wire::{
    AzureProviderRequestDto, BedrockProviderRequestDto, ConnectionInfoDto, CredentialIdDto,
    CredentialUpdateRequestDto, CustomProtocolDto, CustomProviderRequestDto,
    DatabricksProviderRequestDto, IntegrationAttemptStatusDto, IntegrationIdDto,
    IntegrationInfoDto, IntegrationKeyConnectRequestDto, IntegrationListResponseDto,
    IntegrationMethodDto, IntegrationOAuthAttemptDto, IntegrationOAuthCompleteRequestDto,
    IntegrationOAuthConnectRequestDto, IntegrationOAuthConnectResponseDto,
    IntegrationOAuthMethodDto, IntegrationOAuthMode, IntegrationOAuthStatusResponseDto,
    IntegrationPromptDto, IntegrationWhenDto, IntegrationWhenOperator,
};
use ratatui::{layout::Rect, Frame};
use std::{collections::BTreeMap, sync::mpsc::SyncSender};
mod cloudflare;
mod draw;
mod input;
mod worker;
pub use worker::ConnectError;
use worker::{Reply, Request, Worker};

/// Why the connection dialog's input cannot be sent yet; each names the fix.
#[derive(Debug, thiserror::Error)]
enum InputError {
    #[error("No provider selected")]
    NoProvider,
    #[error("Enter a connection label.")]
    MissingLabel,
    #[error("Type disconnect to confirm.")]
    ConfirmDisconnect,
    #[error("Connection dialog closed")]
    DialogClosed,
    #[error("Choose an option")]
    ChooseOption,
    #[error("Invalid sign-in answers")]
    InvalidAnswers(#[source] serde_json::Error),
    #[error("Enter the model ID that this context window belongs to.")]
    ContextWithoutModel,
    #[error("Enter the model's context window in tokens (512 to 16777216).")]
    ContextWindow,
    #[error("Enter the API base URL.")]
    MissingBaseUrl,
    #[error("Enter the protocol as chat, responses or anthropic.")]
    Protocol,
    #[error("Invalid connection input")]
    InvalidInput(#[source] serde_json::Error),
    /// The bounded DTO's refusal, which it reports only as text.
    #[error("Invalid connection input")]
    InvalidGatewayInput(&'static str),
    #[error("Paste the service-account JSON key.")]
    MissingServiceAccount,
    #[error("Enter an API key.")]
    MissingKey,
    #[error("Enter a region and model ID.")]
    BedrockFields,
    #[error("Enter the workspace URL and model ID.")]
    DatabricksFields,
    #[error("Enter an Azure endpoint, catalog model and deployment name.")]
    AzureFields,
    #[error("Input is too long.")]
    TooLong,
    #[error("Enter a token, account ID, gateway ID and model provider.")]
    GatewayFields,
}

#[derive(Default)]

pub struct Connect {
    worker: Option<Worker>,
    config: Option<Config>,
    wake: Option<SyncSender<()>>,
    pane: Option<Pane>,
    providers: Vec<IntegrationInfoDto>,
    first: bool,
    catalog_loaded: bool,
    busy: bool,
    cancellation: Cancellation,
    unconfirmed: Option<IntegrationOAuthAttemptDto>,
    pub notice: Option<String>,
}
#[derive(Default)]
struct Cancellation {
    dismiss: bool,
    failed: bool,
}

struct Pane {
    screen: Screen,
    provider: Option<IntegrationInfoDto>,
    selected: usize,
    input: String,
    label: String,
    key_field: usize,
    endpoint: String,
    model: String,
    context: String,
    protocol: String,
    region: String,
    deployment: String,
    project: String,
    location: String,
    google_adc: bool,
    aws_chain: bool,
    azure_cli: bool,
    notice: String,
    offset: usize,
    page: usize,
    /// The row the sign-in link was last painted on, which a click opens.
    link: Option<Rect>,
}
enum Screen {
    Providers,
    Choices,
    Key,
    Gateway(cloudflare::Draft),
    Prompt {
        method: IntegrationOAuthMethodDto,
        index: usize,
        inputs: BTreeMap<String, String>,
    },
    Attempt(IntegrationOAuthAttemptDto),
    Rename(CredentialIdDto),
    Remove(CredentialIdDto),
}
enum Choice {
    GoogleAdc,
    AwsChain,
    AzureCli,
    Key(String),
    OAuth(IntegrationOAuthMethodDto),
    Rename(CredentialIdDto, String),
    Remove(CredentialIdDto, String),
}
impl Pane {
    fn new() -> Self {
        Self {
            screen: Screen::Providers,
            provider: None,
            selected: 0,
            input: String::new(),
            label: String::new(),
            key_field: 0,
            endpoint: String::new(),
            model: String::new(),
            context: String::new(),
            protocol: String::new(),
            region: String::new(),
            deployment: String::new(),
            project: String::new(),
            location: String::new(),
            google_adc: false,
            aws_chain: false,
            azure_cli: false,
            notice: String::new(),
            offset: 0,
            page: 1,
            link: None,
        }
    }
    fn is_vertex(&self) -> bool {
        self.provider.as_ref().is_some_and(|p| {
            matches!(
                p.id().get().as_str(),
                "google-vertex" | "google-vertex-anthropic"
            )
        })
    }
    fn is_watsonx(&self) -> bool {
        self.provider
            .as_ref()
            .is_some_and(|p| p.id().get().as_str() == "watsonx")
    }
    fn is_cloud(&self) -> bool {
        self.is_vertex() || self.is_watsonx()
    }
    fn choices(&self) -> Vec<Choice> {
        let Some(provider) = &self.provider else {
            return Vec::new();
        };
        let mut rows: Vec<_> = provider
            .methods()
            .get()
            .as_slice()
            .iter()
            .filter_map(|m| match m {
                IntegrationMethodDto::Key(k) => Some(Choice::Key(
                    k.label()
                        .as_present()
                        .map(|s| s.as_str().to_owned())
                        .unwrap_or_else(|| "API key".into()),
                )),
                IntegrationMethodDto::OAuth(o) if provider.id().get().as_str() != "anthropic" => {
                    Some(Choice::OAuth(o.as_ref().clone()))
                }
                _ => None,
            })
            .collect();
        if self.azure() {
            rows.insert(0, Choice::AzureCli);
        }
        if self.is_vertex() {
            rows.insert(0, Choice::GoogleAdc);
        }
        if self.bedrock() {
            rows.insert(0, Choice::AwsChain);
        }
        for connection in provider.connections().get().as_slice() {
            if let ConnectionInfoDto::Credential(c) = connection {
                rows.push(Choice::Rename(
                    c.id().get().clone(),
                    c.label().get().as_str().into(),
                ));
                rows.push(Choice::Remove(
                    c.id().get().clone(),
                    c.label().get().as_str().into(),
                ));
            }
        }
        rows
    }
    fn reset_input(&mut self) {
        self.input.clear();
        self.google_adc = false;
        self.aws_chain = false;
        self.azure_cli = false;
        self.label.clear();
        self.key_field = 0;
        self.endpoint.clear();
        self.model.clear();
        self.context.clear();
        self.protocol.clear();
        self.region.clear();
        self.deployment.clear();
        self.project.clear();
        self.location.clear();
        self.selected = 0;
        self.offset = 0;
        self.notice.clear();
    }
    fn custom(&self) -> bool {
        self.provider
            .as_ref()
            .is_some_and(|provider| provider.id().get().as_str() == "custom")
    }
    fn endpoint_provider(&self) -> Option<&'static grapt_connections::catalog::EndpointProvider> {
        self.provider.as_ref().and_then(|provider| {
            grapt_connections::catalog::endpoint_provider(provider.id().get().as_str())
        })
    }
    fn endpoint_inputs(&self) -> bool {
        self.custom() || self.endpoint_provider().is_some()
    }
    /// The entered API base, or a local server's usual one when left empty.
    fn endpoint_base(&self) -> &str {
        match self.endpoint.trim() {
            "" => self
                .endpoint_provider()
                .and_then(|row| row.local)
                .map_or("", |local| local.base),
            entered => entered,
        }
    }
    /// True when the active form accepts an empty API key on local HTTP.
    fn api_key_optional(&self) -> bool {
        (self.custom()
            && (self.endpoint.trim().is_empty() || self.endpoint.trim().starts_with("http://")))
            || self.endpoint_provider().is_some_and(|row| {
                row.permits_empty_local_key && self.endpoint_base().starts_with("http://")
            })
    }
    fn bedrock(&self) -> bool {
        self.provider
            .as_ref()
            .is_some_and(|provider| provider.id().get().as_str() == "amazon-bedrock")
    }
    fn databricks(&self) -> bool {
        self.provider
            .as_ref()
            .is_some_and(|provider| provider.id().get().as_str() == "databricks")
    }
    fn azure(&self) -> bool {
        self.provider.as_ref().is_some_and(|provider| {
            matches!(
                provider.id().get().as_str(),
                "azure" | "azure-cognitive-services"
            )
        })
    }
    fn key_input(&mut self) -> &mut String {
        match self.key_field {
            1 => &mut self.label,
            2 if self.is_cloud() => &mut self.project,
            3 if self.is_cloud() => &mut self.location,
            4 if self.is_cloud() => &mut self.model,
            2 => &mut self.endpoint,
            3 => &mut self.model,
            4 if self.bedrock() => &mut self.region,
            4 if self.azure() => &mut self.deployment,
            4 => &mut self.context,
            5 if self.custom() => &mut self.protocol,
            _ => &mut self.input,
        }
    }
}
impl Connect {
    pub fn start(&mut self, config: Config, wake: SyncSender<()>) -> Result<(), ConnectError> {
        self.first = true;
        self.config = Some(config.clone());
        self.wake = Some(wake.clone());
        self.worker = Some(Worker::start(config, wake)?);
        self.busy = true;
        Ok(())
    }
    pub fn visible(&self) -> bool {
        self.pane.is_some()
    }

    /// True once the provider catalog has loaded and confirmed zero active connections.
    pub fn zero_connections(&self) -> bool {
        self.catalog_loaded
            && !self
                .providers
                .iter()
                .any(|row| !row.connections().get().as_slice().is_empty())
    }
    pub fn accepts_input(&self) -> bool {
        self.visible() && !self.busy
    }
    pub fn open(&mut self, directory: Option<&str>) {
        if self.visible() {
            return;
        }
        let directory = directory
            .map(str::to_owned)
            .or_else(|| self.config.as_ref().and_then(|c| c.directory.clone()));
        if let Some(config) = &mut self.config {
            config.directory = directory.clone();
        }
        self.cancellation.dismiss = false;
        self.pane = Some(Pane::new());
        if let Some(attempt) = self.unconfirmed.take() {
            if let Some(pane) = &mut self.pane {
                pane.screen = Screen::Attempt(attempt);
                pane.notice = "Cancellation was not confirmed. Esc retries cancellation.".into();
            }
            return;
        }
        if self.busy {
            return;
        }
        if self.worker.is_none() {
            if let (Some(config), Some(wake)) = (&self.config, &self.wake) {
                match Worker::start(config.clone(), wake.clone()) {
                    Ok(worker) => {
                        self.worker = Some(worker);
                        self.busy = true;
                        return;
                    }
                    Err(error) => {
                        self.error(error.to_string());
                        return;
                    }
                }
            }
        }
        self.request(Request::List(directory));
    }
    fn request(&mut self, request: Request) {
        match self
            .worker
            .as_ref()
            .map(|w| w.requests.try_send(request).is_ok())
        {
            Some(true) => {
                self.busy = true;
                if let Some(p) = &mut self.pane {
                    p.notice = "Working… Esc cancels".into();
                }
            }
            _ => self.error("Connection worker unavailable. Close and reopen to retry.".into()),
        }
    }
    fn error(&mut self, error: String) {
        self.busy = false;
        self.cancellation.failed = self.cancellation.dismiss
            && self
                .pane
                .as_ref()
                .is_some_and(|p| matches!(p.screen, Screen::Attempt(_)));
        self.cancellation.dismiss = false;
        if let Some(pane) = &mut self.pane {
            pane.notice = if self.cancellation.failed {
                "Cancellation not confirmed. Esc closes; Ctrl+A reopens the pending attempt.".into()
            } else {
                error
            };
        } else {
            self.notice = Some(error);
        }
    }
    /// Returns (redraw, refresh model catalog). No auth data enters the composer.
    pub fn poll(&mut self) -> (bool, bool) {
        let mut changed = false;
        let mut refresh = false;
        for _ in 0..4 {
            let reply = match self.worker.as_ref().map(|w| w.replies.try_recv()) {
                Some(Ok(reply)) => reply,
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    self.worker = None;
                    self.error(
                        "Connection service unavailable. Ctrl+A reopens connections.".into(),
                    );
                    return (true, refresh);
                }
                _ => break,
            };
            changed = true;
            self.busy = false;
            match reply {
                Reply::Catalog(mut rows, updated) => {
                    rows.sort_by(|a, b| {
                        priority(a)
                            .cmp(&priority(b))
                            .then(a.name().get().as_str().cmp(b.name().get().as_str()))
                    });
                    self.first = false;
                    self.catalog_loaded = true;
                    self.providers = rows;
                    refresh |= updated;
                    if updated {
                        self.unconfirmed = None;
                        self.cancellation.failed = false;
                    }
                    if self.cancellation.dismiss {
                        self.pane = None;
                        self.cancellation.dismiss = false;
                    } else if updated {
                        let mut pane = Pane::new();
                        pane.notice = "Connection saved. Esc closes connections.".into();
                        self.pane = Some(pane);
                    } else if let Some(pane) = &mut self.pane {
                        pane.notice.clear();
                    }
                }
                Reply::Attempt(attempt) => {
                    if let Some(pane) = &mut self.pane {
                        pane.reset_input();
                        pane.screen = Screen::Attempt(attempt);
                    }
                    if self.cancellation.dismiss {
                        self.request(Request::Cancel);
                    }
                }
                Reply::Cancelled => {
                    // Completion can win the race with Esc; re-read model truth.
                    refresh = true;
                    self.cancellation.failed = false;
                    self.unconfirmed = None;
                    self.pane = None;
                    self.cancellation.dismiss = false;
                }
                Reply::Notice(notice) => {
                    if self.cancellation.dismiss {
                        self.request(Request::Cancel);
                    } else if let Some(p) = &mut self.pane {
                        p.notice = notice;
                    }
                }
                Reply::Failed(error) => self.error(error.to_string()),
            }
        }
        (changed, refresh)
    }
    fn provider_usable(provider: &IntegrationInfoDto) -> bool {
        !provider.connections().get().as_slice().is_empty()
            || provider.methods().get().as_slice().iter().any(|method| {
                matches!(method, IntegrationMethodDto::Key(_))
                    || matches!(method, IntegrationMethodDto::OAuth(_) if provider.id().get().as_str() != "anthropic")
            })
    }

    fn usable_count(&self) -> usize {
        self.providers
            .iter()
            .filter(|provider| Self::provider_usable(provider))
            .count()
    }

    fn entries(&self) -> Vec<usize> {
        let query = self
            .pane
            .as_ref()
            .map(|p| p.input.to_lowercase())
            .unwrap_or_default();
        self.providers
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (Self::provider_usable(p)
                    && format!("{} {}", p.name().get().as_str(), p.id().get().as_str())
                        .to_lowercase()
                        .contains(&query))
                .then_some(i)
            })
            .collect()
    }
    pub fn url(&self) -> Option<String> {
        match &self.pane.as_ref()?.screen {
            Screen::Attempt(attempt) => Some(attempt.url().get().as_str().into()),
            _ => None,
        }
    }
    /// A click on the sign-in link opens it as Ctrl+O does, with the whole
    /// link however little of it the panel shows. True when it landed.
    pub fn click(&mut self, column: u16, row: u16) -> bool {
        let Some(pane) = &self.pane else {
            return false;
        };
        let Screen::Attempt(attempt) = &pane.screen else {
            return false;
        };
        let on_link = pane
            .link
            .is_some_and(|area| area.contains(ratatui::layout::Position::new(column, row)));
        if on_link {
            let url = attempt.url().get().as_str().into();
            self.request(Request::Open(url));
        }
        on_link
    }
    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, palette: Palette) {
        draw::draw(self, frame, area, palette);
    }
}
fn priority(provider: &IntegrationInfoDto) -> u8 {
    match provider.id().get().as_str() {
        "chatgpt" => 0,
        "openai" => 1,
        "anthropic" => 2,
        "google" => 3,
        _ => 4,
    }
}
fn condition(when: Option<&IntegrationWhenDto>, inputs: &BTreeMap<String, String>) -> bool {
    when.is_none_or(|w| {
        let equal = inputs
            .get(w.key().get().as_str())
            .is_some_and(|v| v == w.value().get().as_str());
        match *w.op().get() {
            IntegrationWhenOperator::Eq => equal,
            IntegrationWhenOperator::Neq => !equal,
        }
    })
}

#[cfg(test)]
mod tests;
