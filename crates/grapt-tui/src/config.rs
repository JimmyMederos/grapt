pub const HELP: &str = "Grapt native terminal
Start coding: grapt
Options: grapt code [--profile PROFILE] [DIRECTORY]
Attach directly: grapt-tui --service PROFILE [--directory DIR | --session ID]
Prepared seat: add --prompt TEXT to an exact --session; --reasoning-effort LEVEL overrides its effort before submission.
Display: --light selects a light theme; --dark selects a dark theme (default).
When both theme flags are present, the last one wins.
Notifications are enabled by default; --no-notifications disables them.

Defaults: Ctrl+A connect · F7 agents · F3 model/effort · Ctrl+P commands · F1 help · F4 usage · F6 questions
Enter sends · Shift+Enter newline · Ctrl+R recall · Esc interrupts · Ctrl+C interrupts/clears; press twice to exit · /quit exits · /vim toggles Vim keys";

use crate::record::read;
use crate::service::{AttachError, Attached, Limits};
use grapt_api::ProductHealth;
use grapt_client::{wire::SessionWireId, BasicCredential, Bounds, HttpConnection};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub root: PathBuf,
    pub directory: Option<String>,
    pub session: Option<SessionWireId>,
    pub expected: Option<ProductHealth>,
    pub reasoning_effort: Option<String>,
    pub light: bool,
    pub notifications: bool,
    pub prompt: Option<String>,
    pub preset: Option<grapt_client::preset::Preset>,
    /// Host runtime for dedicated async workers, absent in the standalone binary.
    pub runtime: Option<tokio::runtime::Handle>,
    /// A service injected by the host binary. `None` attaches to the
    /// profile's published endpoint.
    pub service: Option<std::sync::Arc<dyn crate::service::Service>>,
}

#[derive(serde::Deserialize)]
struct Ready {
    schema: String,
    operation: String,
    pid: u32,
    build: String,
    environment: String,
    service_instance: String,
    observed_endpoint: String,
}

/// A launch option the parser refused; shown with the usage pointer.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("too many launch options")]
    TooManyOptions,
    #[error("missing value for {0}")]
    MissingValue(&'static str),
    #[error("invalid value for {0}")]
    InvalidValue(&'static str),
    #[error("invalid --reasoning-effort level")]
    InvalidEffort,
    #[error("duplicate {0} option")]
    Duplicate(String),
    /// Only an option-shaped ASCII name is kept for display.
    #[error("unknown launch option {0}")]
    UnknownNamed(String),
    #[error("unknown launch option")]
    Unknown,
}

/// Why the launch arguments did not form a configuration.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("{0}\nRun `grapt-tui --help` for usage.")]
    Usage(#[from] UsageError),
    #[error("invalid expected product identity")]
    ExpectedUnparsable(#[source] serde_json::Error),
    #[error("invalid expected product identity")]
    ExpectedInvalid(#[source] grapt_api::ProductHealthError),
    #[error("invalid expected product identity")]
    ExpectedNoncanonical,
    #[error("startup prompt must be nonempty text of at most 64 KiB")]
    InvalidPrompt,
    #[error("--prompt requires an exact --session")]
    PromptWithoutSession,
    #[error("--directory is required without --session")]
    MissingDirectory,
    #[error("session identity exceeds its bound")]
    SessionTooLong,
    #[error("invalid session identity")]
    InvalidSession(#[source] serde_json::Error),
    #[error("--service is required")]
    MissingService,
}

impl Config {
    pub fn parse_args(arguments: impl IntoIterator<Item = String>) -> Result<Self, LaunchError> {
        let mut args = arguments.into_iter();
        let (mut root, mut directory, mut session, mut preset) = (None, None, None, None);
        let mut light = None;
        let mut notifications = true;
        let mut prompt = None;
        let mut expected = None;
        let mut reasoning_effort = None;
        let mut options = 0;
        while let Some(arg) = args.next() {
            options += 1;
            if options > 12 {
                return Err(UsageError::TooManyOptions.into());
            }
            match arg.as_str() {
                "--service" if root.is_none() => {
                    root = Some(PathBuf::from(value(&mut args, "--service")?))
                }
                "--directory" if directory.is_none() => {
                    directory = Some(value(&mut args, "--directory")?)
                }
                "--session" if session.is_none() => session = Some(value(&mut args, "--session")?),
                "--expect-health" if expected.is_none() => {
                    let raw = value(&mut args, "--expect-health")?;
                    let health: ProductHealth =
                        serde_json::from_str(&raw).map_err(LaunchError::ExpectedUnparsable)?;
                    let checked = ProductHealth::new(
                        health.pid,
                        health.build.clone(),
                        health.environment.clone(),
                        health.service_instance.clone(),
                    )
                    .map_err(LaunchError::ExpectedInvalid)?;
                    if !checked.matches_identity(&health) {
                        return Err(LaunchError::ExpectedNoncanonical);
                    }
                    expected = Some(checked);
                }
                "--reasoning-effort" if reasoning_effort.is_none() => {
                    let effort = value(&mut args, "--reasoning-effort")?;
                    if grapt_client::wire::ModelVariantWireId::parse(effort.clone()).is_none() {
                        return Err(UsageError::InvalidEffort.into());
                    }
                    reasoning_effort = Some(effort);
                }
                "--prompt" if prompt.is_none() => {
                    let text = args.next().ok_or(UsageError::MissingValue("--prompt"))?;
                    if !crate::transcript::prompt::valid_prompt(&text) {
                        return Err(LaunchError::InvalidPrompt);
                    }
                    prompt = Some(text);
                }
                "--light" => light = Some(true),
                "--dark" => light = Some(false),
                "--no-notifications" => notifications = false,
                "--service" | "--directory" | "--session" | "--expect-health"
                | "--reasoning-effort" | "--prompt" => {
                    return Err(UsageError::Duplicate(arg.clone()).into());
                }
                flag => match grapt_client::preset::from_flag(flag) {
                    Some(next) => preset = Some(grapt_client::preset::strictest(preset, next)),
                    None => return Err(unknown_option(flag).into()),
                },
            }
        }
        if prompt.is_some() && session.is_none() {
            return Err(LaunchError::PromptWithoutSession);
        }
        if session.is_none() && directory.is_none() {
            return Err(LaunchError::MissingDirectory);
        }
        let session = session
            .map(|session: String| {
                if session.len() > 256 {
                    return Err(LaunchError::SessionTooLong);
                }
                serde_json::from_value(serde_json::Value::String(session))
                    .map_err(LaunchError::InvalidSession)
            })
            .transpose()?;
        let root = root.ok_or(LaunchError::MissingService)?;
        // Unreadable display settings are reported once the interface draws;
        // until then the theme falls back to its default.
        let saved_light =
            crate::settings::Preferences::load(&root).is_ok_and(|saved| saved.values.light);
        Ok(Self {
            root,
            directory,
            session,
            expected,
            reasoning_effort,
            light: light.unwrap_or(saved_light),
            notifications,
            prompt,
            preset,
            runtime: None,
            service: None,
        })
    }

    /// Open one attachment: through the injected service when there is one,
    /// otherwise to the profile's published endpoint. Either way, a launch
    /// that named its product refuses any other.
    pub fn attach(&self, bounds: Bounds) -> Result<Attached, AttachError> {
        let limits = Limits::new(bounds);
        let attached = match &self.service {
            Some(service) => service.attach(limits)?,
            None => {
                let (commands, events, health) = self.connect(limits)?;
                Attached {
                    commands: Box::new(commands),
                    events: Box::new(events),
                    health,
                }
            }
        };
        self.refuse_other(&attached.health)?;
        Ok(attached)
    }

    fn refuse_other(&self, health: &ProductHealth) -> Result<(), AttachError> {
        if self
            .expected
            .as_ref()
            .is_some_and(|expected| !expected.matches_identity(health))
        {
            return Err(AttachError::OtherProduct);
        }
        Ok(())
    }

    /// Attach to the profile's published endpoint, checking a named product
    /// before any request is sent.
    pub fn connect(
        &self,
        limits: Limits,
    ) -> Result<(HttpConnection, HttpConnection, ProductHealth), AttachError> {
        // Same readiness/identity checks as the existing TUI startup adapter.
        let path = self.root.join("serve-ready.json");
        let receipt = read(&path, 8192)?;
        let ready: Ready = serde_json::from_str(&receipt).map_err(AttachError::InvalidReceipt)?;
        if !grapt_api::product_health::accepts_product_ready_schema(&ready.schema)
            || ready.operation != "serve"
        {
            return Err(AttachError::IncompatibleReceipt);
        }
        let health = ProductHealth::new(
            ready.pid,
            ready.build,
            ready.environment,
            ready.service_instance,
        )
        .map_err(AttachError::InvalidIdentity)?;
        self.refuse_other(&health)?;
        let raw = read(&self.root.join("basic.credential"), 512)?;
        if raw.contains('\r') || raw.lines().count() != 1 {
            return Err(AttachError::MalformedCredential);
        }
        let (user, secret) = raw
            .trim_end_matches('\n')
            .split_once(':')
            .ok_or(AttachError::MalformedCredential)?;
        let credential =
            BasicCredential::new(user, secret).map_err(AttachError::InvalidCredential)?;
        let mut stream = HttpConnection::attach_endpoint(
            &ready.observed_endpoint,
            credential.clone(),
            limits.events,
        )?;
        let mut peer =
            HttpConnection::attach_endpoint(&ready.observed_endpoint, credential, limits.commands)?;
        if !peer.address().ip().is_loopback() {
            return Err(AttachError::NotLoopback);
        }
        peer.verify_product(&health)?;
        if receipt != read(&path, 8192)? || raw != read(&self.root.join("basic.credential"), 512)? {
            return Err(AttachError::ReadinessChanged);
        }
        stream.pin_product(health.clone());
        peer.pin_product(health.clone());
        Ok((peer, stream, health))
    }
}

fn unknown_option(argument: &str) -> UsageError {
    // Only an option-shaped ASCII name may be displayed. Never echo an
    // attached value, positional text, controls, or an unbounded argument.
    let name = argument.split('=').next().unwrap_or_default();
    let tail = name.trim_start_matches('-');
    if name.starts_with('-')
        && name.len() <= 64
        && !tail.is_empty()
        && tail
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    {
        UsageError::UnknownNamed(name.to_owned())
    } else {
        UsageError::Unknown
    }
}

fn value(
    args: &mut impl Iterator<Item = String>,
    option: &'static str,
) -> Result<String, UsageError> {
    let value = args.next().ok_or(UsageError::MissingValue(option))?;
    if value.is_empty() || value.len() > 8192 || value.chars().any(char::is_control) {
        return Err(UsageError::InvalidValue(option));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option_error(message: &str) -> String {
        format!("{message}\nRun `grapt-tui --help` for usage.")
    }

    fn parse(extra: &[&str]) -> Result<Config, LaunchError> {
        Config::parse_args(
            ["--service", "/tmp/fixture", "--session", "ses_000000000001"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(str::to_owned),
        )
    }

    #[test]
    fn notifications_default_on_and_can_be_disabled() -> Result<(), Box<dyn std::error::Error>> {
        assert!(parse(&[])?.notifications);
        assert!(!parse(&["--no-notifications"])?.notifications);
        Ok(())
    }

    #[test]
    fn display_help_matches_parser_defaults_and_last_theme_flag(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for hint in [
            "--light selects a light theme",
            "--dark selects a dark theme (default)",
            "the last one wins",
            "Notifications are enabled by default",
            "--no-notifications disables them",
        ] {
            assert!(HELP.contains(hint), "missing help: {hint}");
        }
        for (flags, light, notifications) in [
            (vec![], false, true),
            (vec!["--light"], true, true),
            (vec!["--dark"], false, true),
            (vec!["--dark", "--light"], true, true),
            (vec!["--light", "--dark"], false, true),
            (vec!["--light", "--no-notifications"], true, false),
            (vec!["--no-notifications", "--dark"], false, false),
        ] {
            let config = parse(&flags)?;
            assert_eq!((config.light, config.notifications), (light, notifications));
        }
        Ok(())
    }

    #[test]
    fn malformed_options_name_the_option_but_never_its_value(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let refusal =
            |args: Vec<&str>| match Config::parse_args(args.into_iter().map(str::to_owned)) {
                Err(error) => Ok(error.to_string()),
                Ok(_) => Err("malformed launch arguments were accepted".to_owned()),
            };
        for option in [
            "--service",
            "--directory",
            "--session",
            "--expect-health",
            "--reasoning-effort",
            "--prompt",
        ] {
            assert_eq!(
                refusal(vec![option])?,
                option_error(&format!("missing value for {option}"))
            );
            let first = match option {
                "--expect-health" => {
                    r#"{"schema":"secode.api.health.v1","pid":1,"build":"test","environment":"test","service_instance":"test"}"#
                }
                "--reasoning-effort" => "high",
                _ => "DO_NOT_PRINT",
            };
            let error = refusal(vec![option, first, option, "SECOND_SECRET"])?;
            assert_eq!(error, option_error(&format!("duplicate {option} option")));
            assert!(!error.contains(first) && !error.contains("SECOND_SECRET"));
        }
        for option in ["--service", "--directory", "--session"] {
            for invalid in ["".to_owned(), "SECRET\u{1b}".to_owned(), "x".repeat(8193)] {
                assert_eq!(
                    refusal(vec![option, &invalid])?,
                    option_error(&format!("invalid value for {option}"))
                );
            }
        }
        assert_eq!(
            refusal(vec!["--unknown=SECRET"])?,
            option_error("unknown launch option --unknown")
        );
        for unknown in [
            "POSITIONAL_SECRET".to_owned(),
            "--bad\u{1b}SECRET".to_owned(),
            format!("--{}", "x".repeat(100)),
        ] {
            assert_eq!(
                refusal(vec![&unknown])?,
                option_error("unknown launch option")
            );
        }
        assert_eq!(
            refusal(vec!["--dark"; 13])?,
            option_error("too many launch options")
        );
        Ok(())
    }

    #[test]
    fn repeated_display_flags_keep_the_existing_precedence(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let config = parse(&[
            "--light",
            "--light",
            "--dark",
            "--no-notifications",
            "--no-notifications",
        ])?;
        assert!(!config.light && !config.notifications);
        Ok(())
    }

    #[test]
    fn prompt_is_literal_multiline_and_bounded() -> Result<(), Box<dyn std::error::Error>> {
        let text = "/literal\r\n第二行\tvalue\n";
        assert_eq!(parse(&["--prompt", text])?.prompt.as_deref(), Some(text));
        assert!(parse(&["--prompt", &"x".repeat(crate::MAX_DRAFT)]).is_ok());
        for invalid in [
            "",
            " ",
            "bad\0text",
            "bad\x1btext",
            &"x".repeat(crate::MAX_DRAFT + 1),
        ] {
            assert!(parse(&["--prompt", invalid]).is_err());
        }
        assert!(parse(&["--prompt"]).is_err());
        assert!(parse(&["--prompt", "one", "--prompt", "two"]).is_err());
        assert_eq!(
            parse(&["--reasoning-effort", "high"])?
                .reasoning_effort
                .as_deref(),
            Some("high")
        );
        assert!(Config::parse_args(
            [
                "--service",
                "/tmp/fixture",
                "--directory",
                "/repo",
                "--reasoning-effort",
                "high"
            ]
            .into_iter()
            .map(str::to_owned)
        )
        .is_ok());
        assert!(parse(&["--directory", "--prompt", "text"]).is_err());
        Ok(())
    }

    #[test]
    fn attach_refusals_keep_their_typed_causes() -> Result<(), Box<dyn std::error::Error>> {
        use std::error::Error as _;
        let profile = crate::test_support::Profile::new()?;
        let config = profile.config()?;
        let Err(missing) = config.attach(Bounds::PRODUCTION) else {
            return Err("attached without a readiness receipt".into());
        };
        let io = missing
            .source()
            .and_then(|record| record.source())
            .and_then(|cause| cause.downcast_ref::<std::io::Error>())
            .ok_or("the receipt read lost its io cause")?;
        assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(missing.to_string(), io.to_string());
        std::fs::write(profile.0.join("serve-ready.json"), "{")?;
        let Err(malformed) = config.attach(Bounds::PRODUCTION) else {
            return Err("attached with a malformed readiness receipt".into());
        };
        assert_eq!(malformed.to_string(), "invalid readiness receipt");
        assert!(malformed
            .source()
            .is_some_and(|cause| cause.is::<serde_json::Error>()));
        Ok(())
    }
}
