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
mod checkpoints;
mod clipboard;
mod command_palette;
mod command_pane;
mod composer;
mod config;
mod connect;
mod console {
    //! OS console events are distinct from raw keyboard events.
    //!
    //! Windows reports console control events; Unix reports termination signals.
    //! Both are turned into the same two intents, because the behaviour is one
    //! rule: an interrupt asks the turn to stop, and an unavoidable exit closes the
    //! window deliberately.
    //!
    //! These two things must not be reachable from the rest of the program: the
    //! console's own events, and the rule that once a close begins nothing may
    //! write to the terminal again. This module owns neither product behaviour nor
    //! the terminal interface: it reports an [`event::Event`] with an [`Intent`], and it
    //! carries the [`Access`] flag that keeps cleanup and diagnostics off a
    //! terminal that is going away.
    //!
    //! The variants are platform-split rather than shared with `cfg` on each arm.
    //! A variant only one platform can construct is dead code on the other, and a
    //! lint that says so is right: an `Event::Close` on Unix would be a claim this
    //! platform never makes.
    mod access;
    mod event;
    mod listener {
        //! The console's own event source, one implementation per platform.
        #[cfg(unix)]
        mod unix;
        #[cfg(unix)]
        pub use unix::{Listener, ListenerError};
        #[cfg(windows)]
        mod windows;
        #[cfg(windows)]
        pub use windows::{Listener, ListenerError};
    }

    #[cfg(unix)]
    pub use access::release;
    pub use access::{enter, Access, Restore};
    pub use event::Intent;
    pub use listener::{Listener, ListenerError};
}
mod crew;
mod editor;
mod external_editor;
mod failed_draft;
mod followups;
mod forms;
mod gap_notice {
    //! A live-event gap is a transient condition, not a standing fault.
    //!
    //! The client already recovers by re-reading durable history; the notice exists
    //! so a user is not silently shown a transcript with a hole in it. Rendering it
    //! as a pinned warning block with filler ("Details above; keep editing.") made a
    //! self-healing condition look like a failure the user had to act on, and it
    //! stayed after recovery had finished.
    //!
    //! This keeps one neutral line that exists exactly as long as the condition
    //! does. It claims nothing about a recovery that has not happened yet, and it
    //! does not linger after the fact clears, which would leave the screen asserting
    //! something no longer true. It keeps the caveat that matters: live-only details
    //! the durable records never carried are not coming back.
    const LABEL: &str =
        "Live view refreshing from durable history; live-only details may be missing.";

    #[derive(Default, Clone, PartialEq, Eq)]
    pub struct Notice {
        showing: bool,
    }

    impl Notice {
        /// Observe whether a gap is currently true; report whether that changed.
        pub fn advance(&mut self, gap: bool) -> bool {
            let changed = self.showing != gap;
            self.showing = gap;
            changed
        }

        /// The single neutral line, or `None` once the gap has cleared.
        pub fn label(&self) -> Option<&'static str> {
            self.showing.then_some(LABEL)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn one_neutral_line_shows_only_while_the_gap_is_true() {
            let mut notice = Notice::default();
            assert_eq!(notice.label(), None);
            assert!(notice.advance(true));
            assert_eq!(notice.label(), Some(LABEL));
            // Repeated observations of the same fact change nothing on screen.
            assert!(!notice.advance(true));
            assert_eq!(notice.label(), Some(LABEL));
            assert!(notice.advance(false));
            assert_eq!(notice.label(), None, "the line clears with the condition");
        }
    }
}
mod grants;
mod ids;
mod images;
mod input_bytes;
mod keybindings;
mod keys;
mod launch;
mod list_bar;
mod mail_status;
mod mentions;
mod models;
mod mouse;
mod navigation;
mod notify;
mod output;
mod pacing;
mod paste_fold;
mod permission;
mod present;
mod projects;
mod quit;
mod read_health;
mod recall;
mod record {
    //! Bounded reads of the small records a profile publishes.
    use std::{fs::File, io::Read, path::Path};

    /// Why a bounded profile record could not be read.
    #[derive(Debug, thiserror::Error)]
    pub enum RecordError {
        #[error("{0}")]
        Io(#[from] std::io::Error),
        #[error("profile record exceeds its bound")]
        TooLarge,
    }

    pub fn read(path: &Path, bound: u64) -> Result<String, RecordError> {
        let mut data = String::new();
        File::open(path)?
            .take(bound + 1)
            .read_to_string(&mut data)?;
        if data.len() as u64 > bound {
            return Err(RecordError::TooLarge);
        }
        Ok(data)
    }
}
#[cfg(any(windows, test))]
mod record_input;
mod selection;
#[cfg(test)]
mod selection_tests;
mod sending;
pub mod service;
mod sessions;
mod settings;
mod shortcuts;
mod slash;
mod startup_input;
mod subagents;
mod terminal_loop;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod transcript {
    //! The conversation's rendering, below the TUI's event loop: the transcript
    //! rows and their bounds, markdown and syntax highlighting, the palette, the
    //! turn footer, the prompt rule and the render profiler.

    mod highlight;
    pub(crate) use highlight::HighlightError;
    pub(crate) mod markdown;
    pub(crate) mod palette;
    pub(crate) mod profile;
    pub(crate) mod prompt {
        //! The prompt bound and the validity rule the transcript and the composer
        //! share.

        /// The largest draft the composer accepts, in bytes.
        pub const MAX_DRAFT: usize = 65_536;

        pub fn valid_prompt(text: &str) -> bool {
            !text.trim().is_empty()
                && text.len() <= MAX_DRAFT
                && !text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        }
    }
    pub(crate) mod turn_footer;
    pub(crate) mod view;
}
#[cfg(test)]
mod transcript_tests;
mod ui;
mod ui_ops;
mod usage;
mod usage_report;
mod views;
mod vim;
mod worker_runtime {
    //! Tokio access for the synchronous interface's dedicated worker threads.
    //! Keep the render and protocol threads outside Tokio: local connections
    //! deliberately refuse blocking exchanges inside a runtime.

    use std::future::Future;
    use tokio::runtime::{Builder, Handle, Runtime};

    pub(crate) enum WorkerRuntime {
        Shared(Handle),
        Standalone(Runtime),
    }

    impl WorkerRuntime {
        /// Called only inside the worker thread. A current-thread handle cannot
        /// drive I/O by itself, so standalone workers keep their original driver.
        pub(crate) fn new(shared: Option<Handle>) -> std::io::Result<Self> {
            match shared {
                Some(handle) => Ok(Self::Shared(handle)),
                None => Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map(Self::Standalone),
            }
        }

        pub(crate) fn block_on<F: Future>(&self, work: F) -> F::Output {
            match self {
                Self::Shared(handle) => handle.block_on(work),
                Self::Standalone(runtime) => runtime.block_on(work),
            }
        }
    }
}

#[cfg(test)]
use backend::Command;
use backend::{send, Backend};
use config::Config;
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
    launch(arguments, None, None)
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
    launch(arguments, Some(service), None)
}

/// Run on a dedicated synchronous thread while the host drives its
/// multi-thread runtime. Only the interface workers enter that runtime.
pub fn run_on(
    arguments: Vec<std::ffi::OsString>,
    service: Option<std::sync::Arc<dyn service::Service>>,
    runtime: tokio::runtime::Handle,
) -> std::process::ExitCode {
    if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
        launch(arguments, service, Some(runtime))
    } else {
        // A current-thread host may be waiting synchronously for the interface.
        match service {
            Some(service) => run_with_service(arguments, service),
            None => run_with_arguments(arguments),
        }
    }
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
    runtime: Option<tokio::runtime::Handle>,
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
                    println!("grapt-tui {}", grapt_types::RELEASE_VERSION);
                    return std::process::ExitCode::SUCCESS;
                }
                _ => {}
            }
        }
    }
    let console = crate::console::Access::default();
    let parsed = Config::parse_args(arguments)
        .map(|config| Config {
            service,
            runtime,
            ..config
        })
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

/// The interface's own settings in the profile.
struct Saved {
    bindings: keybindings::Bindings,
    preferences: settings::Preferences,
    pins: sessions::Pins,
    /// Why a file could not be read, for the notice line.
    notice: Option<String>,
}

/// Read the interface's settings. These are optional, so a file that cannot
/// be read does not stop the launch: its defaults stand in and the notice
/// says so. The file is left exactly as it was, and the defaults hold no
/// profile to save into, so nothing writes over it until it is fixed.
fn saved_settings(root: &std::path::Path) -> Saved {
    let mut unreadable = Vec::new();
    let bindings = keybindings::Bindings::load(root).unwrap_or_else(|error| {
        unreadable.push(error.to_string());
        keybindings::Bindings::default()
    });
    let preferences = settings::Preferences::load(root).unwrap_or_else(|error| {
        unreadable.push(error.to_string());
        settings::Preferences::default()
    });
    let pins = sessions::Pins::load(root).unwrap_or_else(|error| {
        unreadable.push(error.to_string());
        sessions::Pins::default()
    });
    let notice = (!unreadable.is_empty()).then(|| {
        format!(
            "{}. Using defaults; the file is kept as it is and not saved over.",
            unreadable.join("; ")
        )
    });
    Saved {
        bindings,
        preferences,
        pins,
        notice,
    }
}

fn run(config: Config, access: &crate::console::Access) -> Result<(), RunError> {
    let Saved {
        bindings,
        preferences,
        pins,
        notice,
    } = saved_settings(&config.root);
    let capture = crate::transcript::profile::Capture::from_env().map_err(RunError::Profile)?;
    let (wake, notification) = mpsc::sync_channel(1);
    let console = crate::console::Listener::new(
        wake.clone(),
        #[cfg(unix)]
        config.runtime.clone(),
    )?;
    let backend = Backend::start(config.clone(), wake.clone()).map_err(RunError::Backend)?;
    #[cfg(windows)]
    let _console_mode = startup_input::windows::Mode::enter().map_err(RunError::Terminal)?;
    let _restore = crate::console::Restore::new(access, output::TerminalOutput::for_restore());
    let mut frames = output::TerminalOutput::for_frames();
    crate::console::enter(&mut frames).map_err(RunError::Terminal)?;
    let input = startup_input::start(
        wake.clone(),
        config.prompt.is_some(),
        #[cfg(unix)]
        config.runtime.clone(),
    )?;
    let input_started = tokio::time::Instant::now();
    let mut notifier = notify::Notifier::new(config.notifications);
    notifier.set_enabled(preferences.values.notifications);
    let bytes = std::cell::Cell::new(0);
    let batch = output::Batch::terminal();
    let terminal = present::terminal(CrosstermBackend::new(output::Output::new(
        frames, &bytes, &batch,
    )))
    .map_err(RunError::Terminal)?;
    let mut ui = Ui::new(config.light);
    ui.bindings = bindings;
    ui.preferences = preferences;
    ui.session.edit().session_pins = pins;
    if let Some(notice) = notice {
        ui.notices.edit().service(notice);
    }
    ui.connect.start(config.clone(), wake.clone())?;
    ui.input
        .mentions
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
        editor: external_editor::Slot::default(),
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
