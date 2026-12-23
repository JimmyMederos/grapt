//! The primary interactive entry is separate from the frozen noninteractive CLI.

use grapt_types::profile_names::{choose, Spelling};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub use crate::terminal_command::{
    ProfileSource, ProfileTrustDecision, TerminalArgumentError, TerminalCommand,
};

pub const HELP: &str = "usage: grapt\n       grapt code [--profile <profile>] [--trust-profile | --revoke-profile-trust] [--setup <account-directory>] [--model <provider/model>] [--agent <id>] [--reasoning-effort <level>] [--session <id>] [--inspect | --author | --maintainer | --dangerously-bypass-permissions] [--] [repository]\n\nOpen the native terminal, reusing a running service or starting one for this window.\nThe repository defaults to the current directory. A repository .grapt profile requires a content-bound trust decision or\nexplicit --profile selection; otherwise use grapt/default in user configuration.\n--trust-profile remembers the selected configuration; --revoke-profile-trust\nrevokes it and exits. Profile trust grants no MCP or plugin process consent.\nOn first start, choose ChatGPT sign-in, an Anthropic API key or an OpenAI API key.
--setup imports explicitly named account inputs into a NEW profile without a provider call.\nUse --model (-m) and --agent to start a new Session with explicit choices.\n--session reopens an existing Session of the profile with its saved choices.\nOtherwise choose an agent, then a model and effort for this directory; Ctrl-P resumes a session.\nMaintainer is the default: inspection, workspace file operations and ordinary shell commands are allowed (sandboxed when OS containment is available); destructive commands and authority edits ask.\n--dangerously-bypass-permissions disables ALL permission checks, including configured\ndenials and authority-file protection; use it only for explicitly unattended work.\nNo preset turns on sandbox network access; set sandbox.network to true in your own grapt.jsonc.\nA preset flag selects trust for each explicitly opened Session; strictest wins.\nIt persists on that Session and changes no profile or repository default.\nEsc interrupts work; /quit exits and drains the owned product.";

impl TerminalCommand {
    /// `user_profile` is where a profile goes when none is named and the
    /// repository has none of its own; see [`user_profile`].
    pub fn parse(
        arguments: &[String],
        current: PathBuf,
        user_profile: Option<PathBuf>,
    ) -> Result<Self, TerminalArgumentError> {
        Self::parse_beside(arguments, current, user_profile, &|_| false)
    }

    /// [`Self::parse`] while sandboxed commands may be running: a repository
    /// path `placeholder` accepts is no profile, whatever is there now.
    pub(crate) fn parse_beside(
        arguments: &[String],
        current: PathBuf,
        user_profile: Option<PathBuf>,
        placeholder: &dyn Fn(&Path) -> bool,
    ) -> Result<Self, TerminalArgumentError> {
        if crate::command::ephemeral::parse_early(arguments).is_some() {
            return Err(TerminalArgumentError::Ephemeral(
                crate::CommandError::EphemeralTarget,
            ));
        }
        if arguments.len() > 15 {
            return Err(argument_error("too many terminal arguments (maximum 15)"));
        }
        if arguments.iter().any(|value| {
            value.is_empty() || value.len() > 4_096 || value.chars().any(char::is_control)
        }) {
            return Err(argument_error(
                "terminal arguments must be nonempty, at most 4096 bytes and contain no control characters",
            ));
        }
        let TerminalOptions {
            profile,
            profile_trust,
            repository,
            setup,
            preset,
            reasoning_effort,
            selection,
            session,
        } = TerminalOptions::parse(arguments)?;
        let absolute = |path: PathBuf| {
            if path.is_absolute() {
                path
            } else {
                current.join(path)
            }
        };
        let repository = absolute(repository.unwrap_or_else(|| current.clone()));
        let (profile, profile_source) = match profile {
            Some(profile) => (absolute(profile), ProfileSource::Explicit),
            None => default_profile(&repository, user_profile.clone(), placeholder)?,
        };
        Ok(Self {
            profile,
            profile_source,
            user_profile,
            profile_trust,
            repository,
            setup: setup.map(absolute),
            preset,
            reasoning_effort,
            selection,
            session,
        })
    }
}

struct TerminalOptions {
    profile: Option<PathBuf>,
    profile_trust: ProfileTrustDecision,
    repository: Option<PathBuf>,
    setup: Option<PathBuf>,
    preset: Option<&'static str>,
    reasoning_effort: Option<String>,
    selection: crate::StartupSelection,
    session: Option<grapt_types::SessionId>,
}

impl TerminalOptions {
    fn parse(arguments: &[String]) -> Result<Self, TerminalArgumentError> {
        let mut options = Self {
            profile: None,
            profile_trust: ProfileTrustDecision::Check,
            repository: None,
            setup: None,
            preset: None,
            reasoning_effort: None,
            selection: crate::StartupSelection::default(),
            session: None,
        };
        let mut positional_only = false;
        let mut values = arguments.iter();
        while let Some(value) = values.next() {
            if !positional_only && value == "--" {
                positional_only = true;
                continue;
            }
            if positional_only {
                if options.repository.replace(PathBuf::from(value)).is_some() {
                    return Err(argument_error(
                        "too many repository paths (expected at most one)",
                    ));
                }
            } else if matches!(value.as_str(), "--trust-profile" | "--revoke-profile-trust") {
                if options.profile_trust != ProfileTrustDecision::Check {
                    return Err(argument_error(
                        "--trust-profile and --revoke-profile-trust cannot be repeated or combined",
                    ));
                }
                options.profile_trust = if value == "--trust-profile" {
                    ProfileTrustDecision::Remember
                } else {
                    ProfileTrustDecision::Revoke
                };
            } else if matches!(
                value.as_str(),
                "--inspect" | "--author" | "--maintainer" | "--dangerously-bypass-permissions"
            ) {
                let name = match value.as_str() {
                    "--inspect" => "inspect",
                    "--author" => "author",
                    "--dangerously-bypass-permissions" => "bypass",
                    _ => "maintainer",
                };
                super::choose_preset(&mut options.preset, name);
            } else if matches!(value.as_str(), "--model" | "-m" | "--agent") {
                let selected = values
                    .next()
                    .filter(|selected| !selected.starts_with('-'))
                    .ok_or_else(|| argument_error("--model and --agent require a value"))?;
                if value == "--agent" {
                    options.selection.set_agent(selected)
                } else {
                    options.selection.set_model(selected)
                }
                .map_err(TerminalArgumentError::Selection)?;
            } else if value == "--reasoning-effort" {
                if options.reasoning_effort.is_some() {
                    return Err(argument_error("duplicate --reasoning-effort option"));
                }
                let effort = values
                    .next()
                    .filter(|effort| !effort.starts_with('-'))
                    .ok_or_else(|| argument_error("missing value for --reasoning-effort"))?;
                if grapt_types::ModelVariantId::new(effort).is_none() {
                    return Err(argument_error("invalid --reasoning-effort level"));
                }
                options.reasoning_effort = Some(effort.clone());
            } else if value == "--session" {
                options.session = Some(session_option(options.session.as_ref(), values.next())?);
            } else if value == "--profile" {
                options.profile = Some(path_option(
                    options.profile.as_ref(),
                    values.next(),
                    "duplicate --profile option",
                    "missing value for --profile",
                )?);
            } else if value == "--setup" {
                options.setup = Some(path_option(
                    options.setup.as_ref(),
                    values.next(),
                    "duplicate --setup option",
                    "missing value for --setup",
                )?);
            } else if value.starts_with('-') {
                return Err(argument_error("unknown terminal option"));
            } else if options.repository.is_none() {
                options.repository = Some(PathBuf::from(value));
            } else {
                return Err(argument_error(
                    "too many repository paths (expected at most one)",
                ));
            }
        }
        options.validate(arguments.len(), positional_only)?;
        Ok(options)
    }

    fn validate(&self, count: usize, positional_only: bool) -> Result<(), TerminalArgumentError> {
        if count
            > 8 + usize::from(self.reasoning_effort.is_some()) * 2
                + usize::from(self.profile_trust != ProfileTrustDecision::Check)
                + usize::from(positional_only)
                + usize::from(self.selection.model.is_some()) * 2
                + usize::from(self.selection.agent.is_some()) * 2
                + usize::from(self.session.is_some()) * 2
        {
            return Err(argument_error(
                "too many terminal arguments for the selected options",
            ));
        }
        if self.session.is_some()
            && (self.setup.is_some()
                || self.reasoning_effort.is_some()
                || !self.selection.is_empty())
        {
            return Err(argument_error(
                "--session reopens an existing Session; --setup, --model, --agent and --reasoning-effort apply to new ones",
            ));
        }
        if self.profile_trust != ProfileTrustDecision::Check && self.profile.is_none() {
            return Err(argument_error(
                "--trust-profile and --revoke-profile-trust require an explicit --profile",
            ));
        }
        Ok(())
    }
}

/// The one `--session` an invocation names: an existing Session's identity.
fn session_option(
    existing: Option<&grapt_types::SessionId>,
    value: Option<&String>,
) -> Result<grapt_types::SessionId, TerminalArgumentError> {
    if existing.is_some() {
        return Err(argument_error("duplicate --session option"));
    }
    value
        .filter(|session| !session.starts_with('-'))
        .ok_or_else(|| argument_error("missing value for --session"))?
        .parse()
        .map_err(TerminalArgumentError::Session)
}

fn path_option(
    existing: Option<&PathBuf>,
    value: Option<&String>,
    duplicate: &'static str,
    missing: &'static str,
) -> Result<PathBuf, TerminalArgumentError> {
    if existing.is_some() {
        return Err(argument_error(duplicate));
    }
    value
        .filter(|path| !path.starts_with('-'))
        .map(PathBuf::from)
        .ok_or_else(|| argument_error(missing))
}

// Diagnostics name only known options, never caller-supplied values or unknown flags.
fn argument_error(message: &'static str) -> TerminalArgumentError {
    TerminalArgumentError::Usage(message)
}

/// Select a candidate, not authority to use it. Repository defaults must pass
/// the content-bound trust check before any account input or process is opened.
/// A path `placeholder` accepts is no profile, whatever is there now.
pub(crate) fn default_profile(
    repository: &Path,
    user_profile: Option<PathBuf>,
    placeholder: &dyn Fn(&Path) -> bool,
) -> Result<(PathBuf, ProfileSource), TerminalArgumentError> {
    let local = prefer_current(
        repository.join(Spelling::Current.project_dir()),
        repository.join(Spelling::Legacy.project_dir()),
        placeholder,
    );
    match std::fs::symlink_metadata(&local) {
        _ if placeholder(&local) => {}
        Ok(_) => return Ok((local, ProfileSource::RepositoryDefault)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        // An unreadable repository profile is not an absent one: falling
        // back would silently switch the user to a different account.
        Err(source) => {
            return Err(TerminalArgumentError::UnreadableProfile {
                path: local,
                source,
            })
        }
    }
    user_profile
        .map(|profile| (profile, ProfileSource::UserDefault))
        .ok_or(TerminalArgumentError::MissingUserProfile)
}

/// The current name of a profile location, or its legacy name from before the
/// product rename when only that one exists. A location that cannot be read
/// counts as present, so a fault never switches the user to another account.
fn prefer_current(
    current: PathBuf,
    legacy: PathBuf,
    placeholder: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    let present = |path: &Path| {
        !placeholder(path)
            && !matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    };
    let choice = choose(present(&current), present(&legacy));
    match (choice.spelling, choice.ignored) {
        (Spelling::Legacy, _) => {
            notice(format!(
                "using {} (its name from before the rename); rename it to {} when convenient",
                legacy.display(),
                current.display()
            ));
            legacy
        }
        (Spelling::Current, Some(_)) => {
            notice(format!(
                "ignoring {} because {} exists",
                legacy.display(),
                current.display()
            ));
            current
        }
        (Spelling::Current, None) => current,
    }
}

/// One line on stderr per distinct notice in this process.
fn notice(message: String) {
    static SHOWN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if let Ok(mut shown) = SHOWN.lock() {
        if shown.insert(message.clone()) {
            eprintln!("grapt: {message}");
        }
    }
}

/// The default profile in the user's configuration directory, from the
/// process environment `variable`: `%APPDATA%\grapt\default` on Windows,
/// otherwise `$XDG_CONFIG_HOME/grapt/default` or `~/.config/grapt/default`.
/// An install from before the rename keeps its pre-rename directory while the
/// `grapt` one is absent. Relative or empty values are ignored, as the XDG
/// specification requires.
pub fn user_profile(variable: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name: &str| {
        variable(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let configuration = if cfg!(windows) {
        absolute("APPDATA")
    } else {
        absolute("XDG_CONFIG_HOME").or_else(|| absolute("HOME").map(|home| home.join(".config")))
    }?;
    Some(prefer_current(
        configuration
            .join(Spelling::Current.profiles_dir())
            .join("default"),
        configuration
            .join(Spelling::Legacy.profiles_dir())
            .join("default"),
        &|_| false,
    ))
}

#[cfg(test)]
mod effort_tests {
    use super::*;

    #[test]
    fn a_held_name_yields_to_the_legacy_profile() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("grapt-held-{}", std::process::id()));
        let held = root.join(Spelling::Current.project_dir());
        let legacy = root.join(Spelling::Legacy.project_dir());
        std::fs::create_dir_all(&held)?;
        std::fs::create_dir(&legacy)?;
        let chosen = default_profile(&root, None, &|path| path == held);
        std::fs::remove_dir_all(&root)?;
        assert_eq!(chosen?, (legacy, ProfileSource::RepositoryDefault));
        Ok(())
    }
    #[test]
    fn reasoning_effort_is_an_explicit_native_launch_option(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let args = [
            "--profile",
            "profile",
            "--setup",
            "account",
            "--inspect",
            "--author",
            "--maintainer",
            "--reasoning-effort",
            "high",
            "repository",
        ]
        .map(str::to_owned);
        let current = std::env::current_dir()?;
        let command = TerminalCommand::parse(&args, current, None)?;
        assert_eq!(command.reasoning_effort.as_deref(), Some("high"));
        Ok(())
    }
}
