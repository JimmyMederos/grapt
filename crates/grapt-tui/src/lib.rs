//! Candidate R: an isolated frontend; never an alternate engine or authority.
//!
//! The `grapt-tui` executable and any host binary start the interface through
//! [`run_with_arguments`], so both parse, refuse and run exactly alike. A
//! host that serves the API itself starts it with [`run_with_service`].
mod action_spec;
mod actions;
mod activity;
mod agents;
mod backend;
mod bridge;
mod catalog_gate;
mod chrome;
mod clipboard;
mod command_palette;
mod command_pane;
mod composer;
mod config;
mod connect;
mod console;
mod editor;
mod failed_draft;
mod followups;
mod forms;
mod gap_notice;
mod grants;
mod ids;
mod images;
mod input_bytes;
mod keybindings;
mod keys;
mod launch;
mod mail_status;
mod mentions;
mod models;
mod mouse;
mod navigation;
mod notify;
mod output;
mod pacing;
mod permission;
mod present;
mod quit;
mod read_health;
mod recall;
mod record;
#[cfg(any(windows, test))]
mod record_input;
mod recovery;
mod selection;
#[cfg(test)]
mod selection_tests;
mod sending;
pub mod service;
mod sessions;
mod settings;
mod slash;
mod startup_input;
mod subagents;
mod terminal_loop;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod transcript;
#[cfg(test)]
mod transcript_tests;
mod ui;
mod ui_ops;
mod usage;
mod views;
#[cfg(windows)]
mod windows_input;

#[cfg(test)]
use backend::Command;
use backend::{send, Backend};
use config::Config;
#[cfg(not(windows))]
use crossterm::event::EnableMouseCapture;
use crossterm::{
    event::{EnableBracketedPaste, EnableFocusChange},
    execute,
    terminal::{self, BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen},
};
#[cfg(test)]
use keys::{draft, edits_composer, handle_key};
use ratatui::backend::CrosstermBackend;
use std::{io, sync::mpsc};
#[cfg(test)]
use terminal_loop::{deliver, PanicClose};
use ui::Ui;

use crate::transcript::prompt::MAX_DRAFT;
use pacing::INTERVAL as FRAME_INTERVAL;

/// Runs the terminal interface for the launch arguments that follow the program
/// name, and returns the exit status the process should end with.
///
/// The interface owns the terminal for its whole run: raw mode, the alternate
/// screen, console signals and the frame loop. Its helper modes re-execute the
/// current executable with `--clipboard-read-image` or `--clipboard-read-text`,
/// so a host binary must hand those arguments here unchanged, or answer them
/// first through [`dispatch_helper`].
pub fn run_with_arguments<I>(arguments: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    launch(arguments, None)
}

/// As [`run_with_arguments`], with every attachment opened through `service`
/// rather than the profile's published endpoint. The profile still holds the
/// interface's own settings, keybindings and pins.
pub fn run_with_service<I>(
    arguments: I,
    service: std::sync::Arc<dyn service::Service>,
) -> std::process::ExitCode
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    launch(arguments, Some(service))
}

/// Runs the clipboard helper the launch arguments name and returns its exit
/// code, or `None` when they name no helper, including when they are not valid
/// Unicode. It is synchronous and needs no runtime, so a host binary may call
/// it before it starts one or takes any installation guard.
pub fn dispatch_helper(arguments: &[std::ffi::OsString]) -> Option<i32> {
    clipboard::read::dispatch(arguments)
}

fn launch<I>(
    arguments: I,
    service: Option<std::sync::Arc<dyn service::Service>>,
) -> std::process::ExitCode
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let arguments: Vec<std::ffi::OsString> = arguments.into_iter().collect();
    if let Some(code) = dispatch_helper(&arguments) {
        return u8::try_from(code).map_or(std::process::ExitCode::FAILURE, Into::into);
    }
    let arguments: Vec<String> = match arguments
        .into_iter()
        .map(std::ffi::OsString::into_string)
        .collect::<Result<_, _>>()
    {
        Ok(arguments) => arguments,
        Err(_) => {
            eprintln!("grapt-tui: launch arguments must be valid Unicode\nRun `grapt-tui --help` for usage.");
            return std::process::ExitCode::FAILURE;
        }
    };
    let mut preflight = arguments.iter();
    if let Some(option) = preflight.next() {
        if preflight.next().is_none() {
            match option.as_str() {
                "--help" | "-h" => {
                    println!("{}", config::HELP);
                    return std::process::ExitCode::SUCCESS;
                }
                "--version" | "-V" => {
                    println!("grapt-tui {}", env!("CARGO_PKG_VERSION"));
                    return std::process::ExitCode::SUCCESS;
                }
                _ => {}
            }
        }
    }
    let console = crate::console::Access::default();
    let parsed = Config::parse_args(arguments)
        .map(|config| Config { service, ..config })
        .map_err(RunError::from);
    match parsed.and_then(|config| run(config, &console)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(reason) => {
            // A startup refusal must reach the user before the process exits,
            // but no exit may wait on a stderr nobody reads. A close that already
            // began gets only a moment: its stderr may be what went away.
            let wait = if console.is_closing() {
                std::time::Duration::from_millis(100)
            } else {
                std::time::Duration::from_secs(1)
            };
            console.report_within(&reason.to_string(), wait);
            std::process::ExitCode::FAILURE
        }
    }
}

/// A test's view of the command channel: each command without its id.
#[cfg(test)]
pub(crate) struct Commands(mpsc::Receiver<(backend::CommandId, Command)>);

#[cfg(test)]
impl Commands {
    pub(crate) fn try_recv(&self) -> Result<Command, mpsc::TryRecvError> {
        self.0.try_recv().map(|(_, command)| command)
    }
    pub(crate) fn try_iter(&self) -> impl Iterator<Item = Command> + '_ {
        self.0.try_iter().map(|(_, command)| command)
    }
    pub(crate) fn try_envelope(&self) -> Result<(backend::CommandId, Command), mpsc::TryRecvError> {
        self.0.try_recv()
    }
}

#[cfg(test)]
pub(crate) fn command_channel() -> (mpsc::Sender<(backend::CommandId, Command)>, Commands) {
    let (sender, receiver) = mpsc::channel();
    (sender, Commands(receiver))
}

/// A burst of commands larger than any queue the UI ever had.
#[cfg(test)]
fn burst(backend: &Backend) -> Result<(), backend::SendError> {
    (0..1_000).try_for_each(|_| send(backend, Command::Models))
}

/// What reached the backend after a whole, in-order `burst`.
#[cfg(test)]
fn after_burst(received: &Commands) -> Result<Vec<Command>, String> {
    let mut burst: Vec<Command> = received.try_iter().collect();
    let rest = burst.split_off(burst.len().min(1_000));
    let whole = burst.len() == 1_000 && burst.iter().all(|c| matches!(c, Command::Models));
    whole
        .then_some(rest)
        .ok_or_else(|| "the burst did not arrive whole".into())
}

/// Why the interface did not start, or ended without a confirmed quit.
#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error("{0}")]
    Launch(#[from] config::LaunchError),
    #[error("{0}")]
    Bindings(#[from] keybindings::BindingsLoadError),
    #[error("{0}")]
    Preferences(#[from] settings::PreferencesError),
    #[error("{0}")]
    Pins(#[from] sessions::PinsLoadError),
    #[error("{0}")]
    Profile(#[source] io::Error),
    #[error("{0}")]
    Console(#[from] console::ListenerError),
    #[error("{0}")]
    Backend(#[source] io::Error),
    #[error("{0}")]
    Terminal(#[source] io::Error),
    #[error("{0}")]
    Input(#[from] startup_input::InputError),
    #[error("{0}")]
    Connect(#[from] connect::ConnectError),
    #[error("{0}")]
    Mentions(#[source] io::Error),
    #[error("{0}")]
    Clipboard(#[from] clipboard::ClipboardError),
    #[error("{0}")]
    Loop(#[from] terminal_loop::LoopError),
}

fn run(config: Config, access: &crate::console::Access) -> Result<(), RunError> {
    let bindings = keybindings::Bindings::load(&config.root)?;
    let preferences = settings::Preferences::load(&config.root)?;
    let pins = sessions::Pins::load(&config.root)?;
    let capture = crate::transcript::profile::Capture::from_env().map_err(RunError::Profile)?;
    let (wake, notification) = mpsc::sync_channel(1);
    let console = crate::console::Listener::new(wake.clone())?;
    let backend = Backend::start(config.clone(), wake.clone()).map_err(RunError::Backend)?;
    #[cfg(windows)]
    let _console_mode = windows_input::Mode::enter(access).map_err(RunError::Terminal)?;
    terminal::enable_raw_mode().map_err(RunError::Terminal)?;
    let _restore = crate::console::Restore::new(access, io::stdout());
    execute!(
        io::stdout(),
        BeginSynchronizedUpdate,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange,
        crossterm::style::Print("\x1b[?1003h\x1b[?1006h"),
        crossterm::style::Print(crate::console::DISABLE_ALTERNATE_SCROLL),
        EndSynchronizedUpdate
    )
    .map_err(RunError::Terminal)?;
    // The Windows guard owns native mouse and VT input together. Crossterm's
    // mouse command replaces that mode and discards bracketed-paste boundaries.
    #[cfg(not(windows))]
    execute!(io::stdout(), EnableMouseCapture).map_err(RunError::Terminal)?;
    let input = startup_input::start(wake.clone(), config.prompt.is_some())?;
    let input_started = tokio::time::Instant::now();
    let mut notifier = notify::Notifier::new(config.notifications);
    notifier.set_enabled(preferences.values.notifications);
    let bytes = std::cell::Cell::new(0);
    let batch = output::Batch::terminal();
    let terminal = present::terminal(CrosstermBackend::new(output::Output::new(
        io::BufWriter::new(io::stdout()),
        &bytes,
        &batch,
    )))
    .map_err(RunError::Terminal)?;
    let mut ui = Ui::new(config.light);
    ui.bindings = bindings;
    ui.preferences = preferences;
    ui.session_pins = pins;
    ui.connect.start(config.clone(), wake.clone())?;
    ui.mentions
        .start(wake.clone())
        .map_err(RunError::Mentions)?;
    ui.launch.start(config.prompt);
    ui.transcript.set_wake(wake.clone());
    let clipboard = clipboard::Worker::start(wake.clone())?;
    terminal_loop::TerminalLoop {
        capture,
        console,
        input,
        terminal,
        input_started,
        notifier,
        ui,
        access,
        backend: &backend,
        wake,
        notification,
        bytes: &bytes,
        batch: &batch,
        presenter: present::Presenter::default(),
        clipboard,
        dirty: true,
        refresh_connections: false,
        last: tokio::time::Instant::now() - FRAME_INTERVAL,
        typing_pause: pacing::TypingPause::new(
            std::env::var("GRAPT_R_TYPE_PAUSE_MS").ok().as_deref(),
        ),
    }
    .run()
    .map_err(RunError::from)
}

#[cfg(test)]
mod form_tests;
