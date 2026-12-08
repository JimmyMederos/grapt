//! A thread that watches over something until its owner is done, and that
//! its owner always waits for: dropped, even while unwinding from a panic,
//! it tells the thread it is done and joins it.
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::thread::JoinHandle;

pub(crate) struct Watcher<T> {
    name: String,
    done: Option<SyncSender<()>>,
    thread: Option<JoinHandle<T>>,
}

impl<T: Send + 'static> Watcher<T> {
    /// Run `watch` on a thread named `name`. Its receiver disconnects once
    /// the owner is done. Should the thread not start, `watch` is dropped
    /// here.
    pub(crate) fn spawn<W>(name: &str, watch: W) -> std::io::Result<Self>
    where
        W: FnOnce(&Receiver<()>) -> T + Send + 'static,
    {
        let (done, finished) = sync_channel(1);
        let thread = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || watch(&finished))?;
        Ok(Self {
            name: name.to_owned(),
            done: Some(done),
            thread: Some(thread),
        })
    }

    /// Tell the thread the owner is done and wait for its result.
    pub(crate) fn finish(mut self) -> std::thread::Result<T> {
        drop(self.done.take());
        match self.thread.take() {
            Some(thread) => thread.join(),
            None => Err(Box::new("watcher already finished")),
        }
    }
}

impl<T> Drop for Watcher<T> {
    fn drop(&mut self) {
        drop(self.done.take());
        let Some(thread) = self.thread.take() else {
            return;
        };
        // An ordinary result is lost with the owner's; a panic is not. It
        // continues in the owner, whose thread reports it, unless the owner
        // is already unwinding: a second panic would abort, so the server log
        // records it instead.
        if let Err(payload) = thread.join() {
            if std::thread::panicking() {
                grapt_product::log_error(format!(
                    "{} panicked while its owner was unwinding: {}",
                    self.name,
                    panic_text(payload.as_ref())
                ));
            } else {
                std::panic::resume_unwind(payload);
            }
        }
    }
}

/// A panic payload's message, when it carries one.
pub(crate) fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a non-text panic payload")
}

#[cfg(test)]
mod tests;
