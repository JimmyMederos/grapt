//! The Windows console reader cannot yet be parked for a child program.
use super::EditorError;

#[derive(Default)]
pub(crate) struct Slot(());

/// No editor can finish where none can start.
pub(crate) enum Finished {}

impl Slot {
    pub(crate) fn active(&self) -> bool {
        false
    }

    pub(crate) fn start(
        &mut self,
        _draft: String,
        _input: &crate::startup_input::Input,
        _wake: &std::sync::mpsc::SyncSender<()>,
        _notifier: &mut crate::notify::Notifier,
    ) -> Result<(), EditorError> {
        Err(EditorError::Unsupported)
    }

    pub(crate) fn finished(&mut self) -> Option<Finished> {
        None
    }

    pub(crate) fn cancel(&mut self) {}
}

impl Finished {
    pub(crate) fn resume_input(
        self,
        _notifier: &mut crate::notify::Notifier,
        _access: &crate::console::Access,
    ) -> Result<String, EditorError> {
        match self {}
    }
}
