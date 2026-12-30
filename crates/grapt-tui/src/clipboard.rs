// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// Modified by Grapt: bounded queues, existing wake/clock, session-scoped paste.
#[cfg(target_os = "linux")]
pub(crate) mod linux;
pub(crate) mod read;

use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    time::Duration,
};

use crate::transcript::view::Missing;

pub enum Action {
    Copy(String),
    /// A reply's text, and what of the reply it lacks.
    CopyReply(crate::transcript::view::Reply),
    Paste,
    PastedPath {
        path: std::path::PathBuf,
        text: String,
    },
    Attach {
        path: std::path::PathBuf,
        draft: Option<String>,
    },
}

/// The most text sent through the terminal, in bytes of the text itself;
/// Base64 makes the sequence a third longer. Terminals drop one that is too
/// long without a word, so it is refused here instead.
const MAX_TERMINAL_COPY: usize = 512 * 1024;
const TERMINAL_COPY_TOO_LONG: &str = "Copy exceeds 512 KiB terminal clipboard limit";

/// What a finished copy tells the user.
fn copied(action: &Action) -> String {
    let lines = |text: &str| match text.lines().count() {
        1 => "1 line".to_owned(),
        count => format!("{count} lines"),
    };
    match action {
        Action::Copy(text) if text.contains('\n') => format!("Copied {}", lines(text)),
        Action::CopyReply(reply) => match reply.missing {
            None => format!("Copied response · {}", lines(&reply.text)),
            Some(Missing::Cut(bytes)) => format!(
                "Copied {} · partial: {bytes} bytes of this long response were not kept",
                lines(&reply.text)
            ),
            Some(Missing::Earlier) => format!(
                "Copied {} · scroll up to load the rest of this response",
                lines(&reply.text)
            ),
        },
        Action::Copy(_) | Action::Paste | Action::PastedPath { .. } | Action::Attach { .. } => {
            "Copied".into()
        }
    }
}

/// The sequence that asks the terminal itself to hold `text`, which reaches
/// the user's own computer from an SSH session. tmux forwards it only wrapped,
/// or takes it plain, by its settings.
fn terminal_copy(text: &str, tmux: bool) -> Result<Vec<u8>, ClipboardError> {
    use base64::Engine;
    if text.len() > MAX_TERMINAL_COPY {
        return Err(ClipboardError::Platform(TERMINAL_COPY_TOO_LONG));
    }
    let text = base64::engine::general_purpose::STANDARD.encode(text);
    let plain = format!("\x1b]52;c;{text}\x07").into_bytes();
    if !tmux {
        return Ok(plain);
    }
    let mut both = crate::notify::tmux_passthrough(&plain);
    both.extend(plain);
    Ok(both)
}

/// The footer's word while an image is read; the read's reply replaces it.
const READING: &str = "Reading image…";

#[derive(Default)]
pub struct State {
    epoch: u64,
    pending: Option<Action>,
    hint: Option<(String, Duration)>,
    /// A copy to write to the terminal, which owns its own output.
    terminal: Option<Vec<u8>>,
}

impl State {
    pub fn reset(&mut self) {
        *self = Self {
            epoch: self.epoch.saturating_add(1),
            ..Self::default()
        };
    }
    pub fn request(&mut self, action: Action) {
        self.epoch = self.epoch.saturating_add(1);
        self.pending = Some(action);
    }
    pub fn take_request(&mut self) -> Option<Action> {
        self.pending.take()
    }
    /// Ask the terminal behind `output` to hold a waiting copy, once.
    pub fn send_to(&mut self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        match self.terminal.take() {
            Some(sequence) => {
                output.write_all(&sequence)?;
                output.flush()
            }
            None => Ok(()),
        }
    }
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_ref().map(|(text, _)| text.as_str())
    }
    pub(crate) fn notice(&mut self, text: &str, now: Duration) {
        self.hint = Some((text.into(), now.saturating_add(Duration::from_secs(2))));
    }
    pub fn tick(&mut self, now: Duration) -> bool {
        if self.hint.as_ref().is_some_and(|(_, end)| now >= *end) {
            self.hint = None;
            true
        } else {
            false
        }
    }
}

struct Request {
    epoch: u64,
    action: Action,
    /// What the user is told once the action is a finished copy.
    copied: String,
}
pub(crate) enum Content {
    Text(String),
    Literal(String),
    Image(crate::images::Attachment, Option<String>),
    /// The platform holds no clipboard here; the terminal is asked instead.
    Terminal(Vec<u8>),
}
/// Why a clipboard action produced nothing to apply.
#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    /// The platform clipboard's own refusal, already worded for the footer.
    #[error("{0}")]
    Platform(&'static str),
    #[error("{0}")]
    Image(#[from] grapt_image::ImageError),
    #[error("{0}")]
    Attachment(#[from] crate::images::AttachmentError),
    #[error("Could not start clipboard worker")]
    Start(#[source] std::io::Error),
}

struct Reply {
    epoch: u64,
    result: Result<Option<Content>, ClipboardError>,
    copied: String,
}

pub struct Worker {
    requests: SyncSender<Request>,
    replies: Receiver<Reply>,
    busy: bool,
    pasting: bool,
}

impl Worker {
    pub fn start(wake: SyncSender<()>) -> Result<Self, ClipboardError> {
        let (requests, receiver) = mpsc::sync_channel::<Request>(1);
        let (sender, replies) = mpsc::sync_channel(1);
        let _worker = std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let mut platform = Platform::new();
                while let Ok(request) = receiver.recv() {
                    let result = platform.perform(request.action);
                    if sender
                        .send(Reply {
                            epoch: request.epoch,
                            result,
                            copied: request.copied,
                        })
                        .is_err()
                    {
                        break;
                    }
                    let _ = wake.try_send(());
                }
            })
            .map_err(ClipboardError::Start)?;
        Ok(Self {
            requests,
            replies,
            busy: false,
            pasting: false,
        })
    }

    pub(crate) fn poll_with(
        &mut self,
        state: &mut State,
        can_paste: bool,
        now: Duration,
        mut apply: impl FnMut(&mut State, Content),
    ) -> bool {
        let mut changed = state.tick(now);
        if self.pasting && !can_paste {
            self.pasting = false;
            state.epoch = state.epoch.saturating_add(1);
            state.notice("Paste cancelled: composer is not active", now);
            changed = true;
        }
        let reply = match self.replies.try_recv() {
            Ok(reply) => Some(reply),
            Err(mpsc::TryRecvError::Disconnected) if self.busy => {
                self.busy = false;
                self.pasting = false;
                state.notice("Clipboard unavailable", now);
                changed = true;
                None
            }
            Err(_) => None,
        };
        if let Some(reply) = reply {
            self.busy = false;
            self.pasting = false;
            if state.hint() == Some(READING) {
                state.hint = None;
            }
            if reply.epoch == state.epoch {
                match reply.result {
                    Ok(None) => state.notice(&reply.copied, now),
                    // The terminal never answers, so this says only what was sent.
                    Ok(Some(Content::Terminal(sequence))) => {
                        state.terminal = Some(sequence);
                        let sent = reply.copied.replacen("Copied", "Sent", 1);
                        state.notice(&format!("{sent} to your terminal's clipboard"), now);
                    }
                    Ok(Some(content)) if can_paste => apply(state, content),
                    Ok(Some(_)) => state.notice("Paste cancelled: composer is not active", now),
                    Err(error) => state.notice(&error.to_string(), now),
                }
                changed = true;
            }
        }
        if let Some(action) = state.take_request() {
            if self.busy {
                state.notice("Clipboard busy; try again", now);
            } else {
                self.pasting = matches!(
                    &action,
                    Action::Paste | Action::Attach { .. } | Action::PastedPath { .. }
                );
                let reading = matches!(&action, Action::Attach { .. } | Action::PastedPath { .. });
                if self
                    .requests
                    .try_send(Request {
                        epoch: state.epoch,
                        copied: copied(&action),
                        action,
                    })
                    .is_ok()
                {
                    self.busy = true;
                    if reading {
                        state.hint = Some((READING.into(), Duration::MAX));
                    }
                } else {
                    self.pasting = false;
                    state.notice("Clipboard unavailable", now);
                }
            }
            changed = true;
        }
        changed
    }
}

#[cfg(not(windows))]
#[derive(Default)]
struct Platform {
    clipboard: Option<arboard::Clipboard>,
}

#[cfg(not(windows))]
impl Platform {
    fn new() -> Self {
        Self::default()
    }
    fn text(&mut self, action: Action) -> Result<Option<String>, &'static str> {
        match action {
            Action::Attach { .. } | Action::PastedPath { .. } | Action::CopyReply(_) => {
                Err("Invalid text clipboard request")
            }
            Action::Paste => read::read_text().and_then(paste_text).map(Some),
            Action::Copy(text) => {
                if self.clipboard.is_none() {
                    self.clipboard =
                        Some(arboard::Clipboard::new().map_err(|_| "Clipboard unavailable")?);
                }
                self.clipboard
                    .as_mut()
                    .ok_or("Clipboard unavailable")?
                    .set_text(text)
                    .map(|_| None)
                    .map_err(|_| "Copy failed")
            }
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct Platform;

#[cfg(windows)]
impl Platform {
    fn new() -> Self {
        Self
    }
    fn text(&mut self, action: Action) -> Result<Option<String>, &'static str> {
        use clipboard_win::{formats::CF_UNICODETEXT, raw, Clipboard};
        let _clipboard = Clipboard::new_attempts(5).map_err(|_| "Clipboard busy; try again")?;
        match action {
            Action::Attach { .. } | Action::PastedPath { .. } | Action::CopyReply(_) => {
                Err("Invalid text clipboard request")
            }
            Action::Copy(text) => raw::set_string(&text)
                .map(|_| None)
                .map_err(|_| "Copy failed"),
            Action::Paste => {
                let size = raw::size(CF_UNICODETEXT)
                    .ok_or("Clipboard has no readable text")?
                    .get();
                if size > crate::MAX_DRAFT * 2 + 2 {
                    return Err("Clipboard exceeds 64 KiB; paste refused");
                }
                let mut bytes = vec![0u8; size];
                let count = raw::get(CF_UNICODETEXT, &mut bytes)
                    .map_err(|_| "Clipboard has no readable text")?;
                let units = bytes[..count]
                    .chunks_exact(2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .take_while(|unit| *unit != 0)
                    .collect::<Vec<_>>();
                let text = String::from_utf16(&units)
                    .map_err(|_| "Clipboard text is not valid Unicode")?;
                paste_text(text).map(Some)
            }
        }
    }
}

fn paste_text(text: String) -> Result<String, &'static str> {
    if text.len() > crate::MAX_DRAFT {
        return Err("Clipboard exceeds 64 KiB; paste refused");
    }
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

impl Platform {
    fn perform(&mut self, action: Action) -> Result<Option<Content>, ClipboardError> {
        match action {
            Action::PastedPath { path, text } => Ok(Some(match crate::images::from_path(&path) {
                Ok(image) => Content::Image(image, None),
                Err(_) => Content::Literal(text),
            })),
            Action::Attach { path, draft } => Ok(Some(Content::Image(
                crate::images::from_path(&path)?,
                draft,
            ))),
            Action::Paste => {
                if let Some(bytes) = read::read_image().map_err(ClipboardError::Platform)? {
                    let image = grapt_image::prepare(bytes, grapt_image::Detail::High)?;
                    let image = crate::images::prepared("Clipboard image".into(), image)?;
                    return Ok(Some(Content::Image(image, None)));
                }
                self.text(Action::Paste)
                    .map(|text| text.map(Content::Text))
                    .map_err(ClipboardError::Platform)
            }
            Action::Copy(text) => self.copy(text),
            Action::CopyReply(reply) => self.copy(reply.text),
        }
    }

    /// Copy to this computer's clipboard, or through the terminal when there
    /// is none, or when it is not the user's: an SSH session runs elsewhere.
    fn copy(&mut self, text: String) -> Result<Option<Content>, ClipboardError> {
        let set = |name| std::env::var_os(name).is_some();
        // A forwarded display is the user's own, so Linux tries it first.
        let elsewhere = !cfg!(target_os = "linux") && (set("SSH_CONNECTION") || set("SSH_TTY"));
        if !elsewhere && self.text(Action::Copy(text.clone())).is_ok() {
            return Ok(None);
        }
        let tmux = set("TMUX") || set("TMUX_PANE");
        terminal_copy(&text, tmux).map(|sequence| Some(Content::Terminal(sequence)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_through_the_terminal_is_whole_and_says_it_was_sent(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sequence = terminal_copy("héllo\nthere", false)?;
        assert_eq!(sequence, b"\x1b]52;c;aMOpbGxvCnRoZXJl\x07");
        // tmux takes it wrapped, with every escape doubled, or plain.
        let wrapped = terminal_copy("héllo\nthere", true)?;
        assert!(wrapped.starts_with(b"\x1bPtmux;\x1b\x1b]52;c;") && wrapped.ends_with(&sequence));

        let text = "one\ntwo".to_owned();
        let (requests, _received) = mpsc::sync_channel(1);
        let (sender, replies) = mpsc::sync_channel(1);
        let mut worker = Worker {
            requests,
            replies,
            busy: true,
            pasting: false,
        };
        let mut state = State::default();
        let most = "x".repeat(MAX_TERMINAL_COPY);
        assert!(terminal_copy(&most, false).is_ok());
        let refused = terminal_copy(&format!("{most}x"), false);
        assert_eq!(
            refused.err().map(|error| error.to_string()).as_deref(),
            Some("Copy exceeds 512 KiB terminal clipboard limit")
        );
        let reply = |missing| {
            let text = text.clone();
            copied(&Action::CopyReply(crate::transcript::view::Reply {
                text,
                missing,
            }))
        };
        assert_eq!(reply(None), "Copied response · 2 lines");
        assert!(reply(Some(Missing::Earlier)).contains("scroll up"));
        // Scrolling cannot bring back what the projection cut.
        let cut = reply(Some(Missing::Cut(7)));
        assert!(cut.contains("partial: 7 bytes") && !cut.contains("scroll"));
        assert_eq!(copied(&Action::Copy(text.clone())), "Copied 2 lines");
        sender.send(Reply {
            epoch: 0,
            result: Ok(Some(Content::Terminal(sequence.clone()))),
            copied: reply(None),
        })?;
        worker.poll_with(&mut state, false, Duration::ZERO, |_, _| {});
        let mut terminal = Vec::new();
        state.send_to(&mut terminal)?;
        state.send_to(&mut terminal)?;
        assert_eq!(terminal, sequence, "sent once");
        assert_eq!(
            state.hint(),
            Some("Sent response · 2 lines to your terminal's clipboard")
        );
        Ok(())
    }

    #[test]
    fn ordinary_paste_and_failed_automatic_paths_preserve_the_original_text(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut ui = crate::ui::Ui::new(false);
        let prose = "please inspect screenshot.png";
        assert!(crate::keys::paste(prose, &mut ui));
        assert_eq!(crate::keys::draft(&ui), prose);
        assert!(ui.clipboard.take_request().is_none());
        let missing = "\"missing-image-input-proof.png\"";
        assert!(crate::keys::paste(missing, &mut ui));
        let action = ui
            .clipboard
            .take_request()
            .ok_or("automatic path request")?;
        let mut platform = Platform::new();
        let Some(Content::Literal(text)) = platform.perform(action)? else {
            return Err("failed path lost original paste".into());
        };
        assert!(crate::ui_ops::paste::insert_paste(&text, &mut ui));
        assert_eq!(crate::keys::draft(&ui), format!("{prose}{missing}"));
        assert!(platform
            .perform(Action::Attach {
                path: "missing-image-input-proof.png".into(),
                draft: Some("/attach missing-image-input-proof.png".into())
            })
            .is_err());
        Ok(())
    }
}
