//! Hold real file-backed read leases on their own synchronous worker.
use grapt_store::read_pool::{ReadPool, ReadPoolError, READ_WAIT};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

enum ReaderCommand {
    ReleaseOne,
    Stop,
}

/// Transactions stay on a synchronous worker throughout the async witness.
pub(crate) struct HeldReaders {
    commands: mpsc::SyncSender<ReaderCommand>,
    replies: mpsc::Receiver<Result<usize, String>>,
    worker: Option<JoinHandle<()>>,
}

impl HeldReaders {
    pub(crate) fn new(pool: ReadPool) -> Result<Self, String> {
        let (commands, receive) = mpsc::sync_channel(1);
        let (reply, replies) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let mut held = Vec::new();
            for _ in 0..256 {
                match pool.checkout() {
                    Ok(reader) => held.push(reader),
                    Err(ReadPoolError::Busy) => break,
                    Err(error) => {
                        let _ = reply.send(Err(error.to_string()));
                        return;
                    }
                }
            }
            if held.is_empty() || !matches!(pool.checkout(), Err(ReadPoolError::Busy)) {
                let _ = reply.send(Err("reader saturation was not bounded".into()));
                return;
            }
            if reply.send(Ok(held.len())).is_err() {
                return;
            }
            while let Ok(ReaderCommand::ReleaseOne) =
                receive.recv_timeout(READ_WAIT * 8 + Duration::from_secs(5))
            {
                let result = held
                    .pop()
                    .ok_or_else(|| "no held reader".to_owned())
                    .and_then(|reader| reader.finish().map_err(|error| error.to_string()))
                    .map(|()| held.len());
                if reply.send(result).is_err() {
                    break;
                }
            }
        });
        let held = Self {
            commands,
            replies,
            worker: Some(worker),
        };
        held.reply()?;
        Ok(held)
    }

    fn reply(&self) -> Result<usize, String> {
        self.replies
            .recv_timeout(READ_WAIT * 3 + Duration::from_secs(5))
            .map_err(|error| error.to_string())?
    }

    pub(crate) fn release_one(&self) -> Result<(), String> {
        self.commands
            .send(ReaderCommand::ReleaseOne)
            .map_err(|error| error.to_string())?;
        self.reply().map(|_| ())
    }
}

impl Drop for HeldReaders {
    fn drop(&mut self) {
        let _ = self.commands.send(ReaderCommand::Stop);
        if let Some(worker) = self.worker.take() {
            assert!(worker.join().is_ok(), "reader holder panicked");
        }
    }
}
