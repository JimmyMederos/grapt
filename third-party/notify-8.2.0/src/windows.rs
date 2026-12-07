#![allow(missing_docs)]
//! Watcher implementation for Windows' directory management APIs
//!
//! For more information see the [ReadDirectoryChangesW reference][ref].
//!
//! [ref]: https://msdn.microsoft.com/en-us/library/windows/desktop/aa363950(v=vs.85).aspx

use crate::{bounded, unbounded, BoundSender, Config, Receiver, Sender};
use crate::{event::*, WatcherKind};
use crate::{Error, EventHandler, RecursiveMode, Result, Watcher};
use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::os::raw::c_void;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_OPERATION_ABORTED, ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
    FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY,
    FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{
    CreateSemaphoreW, ReleaseSemaphore, SleepEx, WaitForSingleObjectEx, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIo, OVERLAPPED};

const BUF_SIZE: u32 = 16384;

#[derive(Clone)]
struct ReadData {
    path: PathBuf,
    dir: PathBuf,
    is_recursive: bool,
    read: Arc<ReadState>,
}

#[derive(Default)]
struct ReadState {
    stopping: AtomicBool,
    pending: AtomicBool,
}

#[repr(C, align(4))]
struct WatchBuffer([u8; BUF_SIZE as usize]);

struct ReadDirectoryRequest {
    event_handler: Arc<Mutex<dyn EventHandler>>,
    buffer: WatchBuffer,
    handle: HANDLE,
    data: ReadData,
    action_tx: Sender<Action>,
}

impl ReadDirectoryRequest {
    fn unwatch(&self) {
        let _ = self.action_tx.send(Action::ReadEnded(
            self.data.path.clone(),
            self.data.read.clone(),
        ));
    }
}

enum Action {
    Watch(PathBuf, RecursiveMode),
    Unwatch(PathBuf),
    ReadEnded(PathBuf, Arc<ReadState>),
    Stop,
    Configure(Config, BoundSender<Result<bool>>),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MetaEvent {
    SingleWatchComplete,
    WatcherAwakened,
}

struct WatchState {
    dir_handle: OwnedHandle,
    read: Arc<ReadState>,
}

struct ReadDirectoryChangesServer {
    tx: Sender<Action>,
    rx: Receiver<Action>,
    event_handler: Arc<Mutex<dyn EventHandler>>,
    meta_tx: Sender<MetaEvent>,
    cmd_tx: Sender<Result<PathBuf>>,
    watches: HashMap<PathBuf, WatchState>,
    wakeup_sem: Arc<OwnedHandle>,
}

impl ReadDirectoryChangesServer {
    fn start(
        event_handler: Arc<Mutex<dyn EventHandler>>,
        meta_tx: Sender<MetaEvent>,
        cmd_tx: Sender<Result<PathBuf>>,
        wakeup_sem: Arc<OwnedHandle>,
    ) -> Result<Sender<Action>> {
        let (action_tx, action_rx) = unbounded();
        thread::Builder::new()
            .name("notify-rs windows loop".to_string())
            .spawn({
                let tx = action_tx.clone();
                move || {
                    let server = ReadDirectoryChangesServer {
                        tx,
                        rx: action_rx,
                        event_handler,
                        meta_tx,
                        cmd_tx,
                        watches: HashMap::new(),
                        wakeup_sem,
                    };
                    server.run();
                }
            })
            .map_err(Error::io)?;
        Ok(action_tx)
    }

    fn run(mut self) {
        loop {
            // process all available actions first
            let mut stopped = false;

            while let Ok(action) = self.rx.try_recv() {
                match action {
                    Action::Watch(path, recursive_mode) => {
                        let res = self.add_watch(path, recursive_mode.is_recursive());
                        let _ = self.cmd_tx.send(res);
                    }
                    Action::Unwatch(path) => self.remove_watch(path),
                    Action::ReadEnded(path, read) => {
                        if self
                            .watches
                            .get(&path)
                            .is_some_and(|ws| Arc::ptr_eq(&ws.read, &read))
                        {
                            self.remove_watch(path);
                        }
                    }
                    Action::Stop => {
                        stopped = true;
                        for (_, ws) in self.watches.drain() {
                            stop_watch(ws, &self.meta_tx);
                        }
                        break;
                    }
                    Action::Configure(config, tx) => {
                        self.configure_raw_mode(config, tx);
                    }
                }
            }

            if stopped {
                break;
            }

            unsafe {
                // wait with alertable flag so that the completion routine fires
                let waitres = WaitForSingleObjectEx(self.wakeup_sem.as_raw_handle(), 100, 1);
                if waitres == WAIT_OBJECT_0 {
                    let _ = self.meta_tx.send(MetaEvent::WatcherAwakened);
                }
            }
        }
    }

    fn add_watch(&mut self, path: PathBuf, is_recursive: bool) -> Result<PathBuf> {
        // path must exist and be either a file or directory
        if !path.is_dir() && !path.is_file() {
            return Err(
                Error::generic("Input watch path is neither a file nor a directory.")
                    .add_path(path),
            );
        }

        let (watching_file, dir_target) = {
            if path.is_dir() {
                (false, path.clone())
            } else {
                // emulate file watching by watching the parent directory
                let parent = path
                    .parent()
                    .ok_or_else(|| Error::path_not_found().add_path(path.clone()))?;
                (true, parent.to_path_buf())
            }
        };

        let encoded_path: Vec<u16> = dir_target
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let handle;
        unsafe {
            handle = CreateFileW(
                encoded_path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_DELETE | FILE_SHARE_WRITE,
                ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            );

            if handle == INVALID_HANDLE_VALUE {
                return Err(if watching_file {
                    Error::generic(
                        "You attempted to watch a single file, but parent \
                         directory could not be opened.",
                    )
                    .add_path(path)
                } else {
                    // TODO: Call GetLastError for better error info?
                    Error::path_not_found().add_path(path)
                });
            }
        }
        // SAFETY: CreateFileW returned a new, valid directory handle.
        let dir_handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let read = Arc::new(ReadState::default());
        let rd = ReadData {
            path: path.clone(),
            dir: dir_target,
            read: Arc::clone(&read),
            is_recursive,
        };
        start_read(&rd, self.event_handler.clone(), handle, self.tx.clone())
            .map_err(|error| Error::io(error).add_path(path.clone()))?;
        if let Some(old) = self
            .watches
            .insert(path.clone(), WatchState { dir_handle, read })
        {
            stop_watch(old, &self.meta_tx);
        }
        Ok(path)
    }

    fn remove_watch(&mut self, path: PathBuf) {
        if let Some(ws) = self.watches.remove(&path) {
            stop_watch(ws, &self.meta_tx);
        }
    }

    fn configure_raw_mode(&mut self, _config: Config, tx: BoundSender<Result<bool>>) {
        tx.send(Ok(false))
            .expect("configuration channel disconnect");
    }
}

fn stop_watch(ws: WatchState, meta_tx: &Sender<MetaEvent>) {
    // A success APC may already be queued. Mark the registration stopped
    // before cancelling or closing the handle, so it cannot start a new read.
    ws.read.stopping.store(true, Ordering::Relaxed);
    if ws.read.pending.load(Ordering::Relaxed) {
        unsafe { CancelIo(ws.dir_handle.as_raw_handle()) };
    }
    drop(ws.dir_handle);
    // The callback owns its buffer until Windows has returned the request.
    // Alertable waits dispatch APCs without polling a closed semaphore.
    while ws.read.pending.load(Ordering::Relaxed) {
        unsafe { SleepEx(INFINITE, 1) };
    }
    let _ = meta_tx.send(MetaEvent::SingleWatchComplete);
}

fn start_read(
    rd: &ReadData,
    event_handler: Arc<Mutex<dyn EventHandler>>,
    handle: HANDLE,
    action_tx: Sender<Action>,
) -> std::io::Result<()> {
    let request = Box::into_raw(Box::new(ReadDirectoryRequest {
        event_handler,
        handle,
        buffer: WatchBuffer([0u8; BUF_SIZE as usize]),
        data: rd.clone(),
        action_tx,
    }));

    let flags = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_ATTRIBUTES
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_CREATION
        | FILE_NOTIFY_CHANGE_SECURITY;

    let monitor_subdir = i32::from(rd.path == rd.dir && rd.is_recursive);
    // In completion routine mode hEvent is reserved for the caller. Both
    // allocations remain live until the issuing thread dispatches the APC.
    let overlapped = Box::into_raw(Box::new(OVERLAPPED {
        hEvent: request.cast(),
        ..OVERLAPPED::default()
    }));
    let queued = unsafe {
        ReadDirectoryChangesW(
            handle,
            ptr::addr_of_mut!((*request).buffer.0).cast::<c_void>(),
            BUF_SIZE,
            monitor_subdir,
            flags,
            ptr::null_mut(), // only used for synchronous reads
            overlapped,
            Some(handle_event),
        )
    };
    if queued == 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: a failed submission will not invoke the completion routine.
        unsafe {
            drop(Box::from_raw(overlapped));
            drop(Box::from_raw(request));
        }
        return Err(error);
    }
    rd.read.pending.store(true, Ordering::Relaxed);
    Ok(())
}

unsafe extern "system" fn handle_event(
    error_code: u32,
    bytes_written: u32,
    overlapped: *mut OVERLAPPED,
) {
    // Each accepted submission transfers ownership to exactly one callback.
    let overlapped = Box::from_raw(overlapped);
    let request = Box::from_raw(overlapped.hEvent.cast::<ReadDirectoryRequest>());
    request.data.read.pending.store(false, Ordering::Relaxed);
    if request.data.read.stopping.load(Ordering::Relaxed) {
        return;
    }
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        complete_read(&request, error_code, bytes_written);
    })) {
        // User callbacks may panic with a payload whose destructor also panics.
        std::mem::forget(panic);
    }
}

fn complete_read(request: &ReadDirectoryRequest, error_code: u32, bytes_written: u32) {
    match error_code {
        ERROR_OPERATION_ABORTED => return,
        ERROR_SUCCESS => (),
        ERROR_ACCESS_DENIED if request.data.dir.exists() => (),
        code => {
            request.unwatch();
            emit_event(
                request,
                Err(Error::io(std::io::Error::from_raw_os_error(code as i32))),
            );
            return;
        }
    }
    if let Err(error) = start_read(
        &request.data,
        request.event_handler.clone(),
        request.handle,
        request.action_tx.clone(),
    ) {
        request.unwatch();
        emit_event(request, Err(Error::io(error)));
    }

    if bytes_written == 0 {
        emit_event(
            request,
            Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)),
        );
        return;
    }
    let Some(mut records) = request.buffer.0.get(..bytes_written as usize) else {
        emit_event(
            request,
            Err(Error::generic("invalid directory change byte count")),
        );
        return;
    };
    while let Some((kind, name, next)) = read_record(records) {
        if let Some(kind) = kind {
            let path = request.data.dir.join(name);
            if request.data.path == request.data.dir || request.data.path == path {
                emit_event(request, Ok(Event::new(kind).add_path(path)));
            }
        }
        if next == 0 {
            return;
        }
        let Some(rest) = records.get(next..) else {
            break;
        };
        records = rest;
    }
    emit_event(
        request,
        Err(Error::generic("invalid directory change record")),
    );
}

fn read_record(record: &[u8]) -> Option<(Option<EventKind>, OsString, usize)> {
    // FILE_NOTIFY_INFORMATION begins with three DWORDs followed by UTF-16.
    // Wine can also supply entries aligned only to a UTF-16 code unit.
    let mut fields = record.get(..12)?.chunks_exact(4);
    let next = u32::from_le_bytes(fields.next()?.try_into().ok()?) as usize;
    let action = u32::from_le_bytes(fields.next()?.try_into().ok()?);
    let name_len = u32::from_le_bytes(fields.next()?.try_into().ok()?) as usize;
    let end = 12usize.checked_add(name_len)?;
    if name_len % 2 != 0 || (next != 0 && next < end) {
        return None;
    }
    let name: Vec<_> = record
        .get(12..end)?
        .chunks_exact(2)
        .filter_map(|unit| Some(u16::from_le_bytes(unit.try_into().ok()?)))
        .collect();
    let kind = match action {
        FILE_ACTION_RENAMED_OLD_NAME => Some(EventKind::Modify(ModifyKind::Name(RenameMode::From))),
        FILE_ACTION_RENAMED_NEW_NAME => Some(EventKind::Modify(ModifyKind::Name(RenameMode::To))),
        FILE_ACTION_ADDED => Some(EventKind::Create(CreateKind::Any)),
        FILE_ACTION_REMOVED => Some(EventKind::Remove(RemoveKind::Any)),
        FILE_ACTION_MODIFIED => Some(EventKind::Modify(ModifyKind::Any)),
        _ => None,
    };
    Some((kind, OsString::from_wide(&name), next))
}

fn emit_event(request: &ReadDirectoryRequest, event: Result<Event>) {
    if let Ok(mut handler) = request.event_handler.lock() {
        handler.handle_event(event);
    }
}

/// Watcher implementation based on ReadDirectoryChanges
#[derive(Debug)]
pub struct ReadDirectoryChangesWatcher {
    tx: Sender<Action>,
    cmd_rx: Mutex<Receiver<Result<PathBuf>>>,
    wakeup_sem: Arc<OwnedHandle>,
}

impl ReadDirectoryChangesWatcher {
    pub fn create(
        event_handler: Arc<Mutex<dyn EventHandler>>,
        meta_tx: Sender<MetaEvent>,
    ) -> Result<ReadDirectoryChangesWatcher> {
        let (cmd_tx, cmd_rx) = unbounded();

        let wakeup_sem = unsafe { CreateSemaphoreW(ptr::null_mut(), 0, 1, ptr::null_mut()) };
        if wakeup_sem.is_null() || wakeup_sem == INVALID_HANDLE_VALUE {
            return Err(Error::generic("Failed to create wakeup semaphore."));
        }

        // Each endpoint owns a reference through its last wait or release.
        let wakeup_sem = Arc::new(unsafe { OwnedHandle::from_raw_handle(wakeup_sem) });
        let action_tx = ReadDirectoryChangesServer::start(
            event_handler,
            meta_tx,
            cmd_tx,
            Arc::clone(&wakeup_sem),
        )?;

        Ok(ReadDirectoryChangesWatcher {
            tx: action_tx,
            cmd_rx: Mutex::new(cmd_rx),
            wakeup_sem,
        })
    }

    fn wakeup_server(&mut self) {
        // breaks the server out of its wait state.  right now this is really just an optimization,
        // so that if you add a watch you don't block for 100ms in watch() while the
        // server sleeps.
        unsafe {
            ReleaseSemaphore(self.wakeup_sem.as_raw_handle(), 1, ptr::null_mut());
        }
    }

    fn send_action_require_ack(&mut self, action: Action, pb: &PathBuf) -> Result<()> {
        self.tx
            .send(action)
            .map_err(|_| Error::generic("Error sending to internal channel"))?;

        // wake 'em up, we don't want to wait around for the ack
        self.wakeup_server();

        let ack_pb = self
            .cmd_rx
            .get_mut()
            .map_err(|_| Error::generic("watch command channel is poisoned"))?
            .recv()
            .map_err(|_| Error::generic("Error receiving from command channel"))?
            .map_err(|e| Error::generic(&format!("Error in watcher: {:?}", e)))?;

        if pb.as_path() != ack_pb.as_path() {
            Err(Error::generic(&format!(
                "Expected ack for {:?} but got \
                 ack for {:?}",
                pb, ack_pb
            )))
        } else {
            Ok(())
        }
    }

    fn watch_inner(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        let pb = if path.is_absolute() {
            path.to_owned()
        } else {
            let p = env::current_dir().map_err(Error::io)?;
            p.join(path)
        };
        // path must exist and be either a file or directory
        if !pb.is_dir() && !pb.is_file() {
            return Err(Error::generic(
                "Input watch path is neither a file nor a directory.",
            ));
        }
        self.send_action_require_ack(Action::Watch(pb.clone(), recursive_mode), &pb)
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        let pb = if path.is_absolute() {
            path.to_owned()
        } else {
            let p = env::current_dir().map_err(Error::io)?;
            p.join(path)
        };
        let res = self
            .tx
            .send(Action::Unwatch(pb))
            .map_err(|_| Error::generic("Error sending to internal channel"));
        self.wakeup_server();
        res
    }
}

impl Watcher for ReadDirectoryChangesWatcher {
    fn new<F: EventHandler>(event_handler: F, _config: Config) -> Result<Self> {
        // create dummy channel for meta event
        // TODO: determine the original purpose of this - can we remove it?
        let (meta_tx, _) = unbounded();
        let event_handler = Arc::new(Mutex::new(event_handler));
        Self::create(event_handler, meta_tx)
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_inner(path, recursive_mode)
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.unwatch_inner(path)
    }

    fn configure(&mut self, config: Config) -> Result<bool> {
        let (tx, rx) = bounded(1);
        self.tx.send(Action::Configure(config, tx))?;
        rx.recv()?
    }

    fn kind() -> crate::WatcherKind {
        WatcherKind::ReadDirectoryChangesWatcher
    }
}

impl Drop for ReadDirectoryChangesWatcher {
    fn drop(&mut self) {
        let _ = self.tx.send(Action::Stop);
        // better wake it up
        self.wakeup_server();
    }
}

#[test]
fn pending_reads_are_drained_when_a_watch_is_replaced_or_dropped() -> Result<()> {
    use std::time::Duration;

    let dir = tempfile::tempdir().map_err(Error::io)?;
    for round in 0..24 {
        let (meta_tx, meta_rx) = unbounded();
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let handler: Arc<Mutex<dyn EventHandler>> = Arc::new(Mutex::new(event_tx));
        let mut watcher = ReadDirectoryChangesWatcher::create(handler, meta_tx)?;
        watcher.watch(dir.path(), RecursiveMode::NonRecursive)?;
        let path = dir.path().join(format!("entry-{round}"));
        std::fs::write(&path, "first").map_err(Error::io)?;
        watcher.watch(dir.path(), RecursiveMode::Recursive)?;
        std::fs::write(&path, "second").map_err(Error::io)?;
        let event = event_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| Error::generic(&error.to_string()))??;
        assert!(event.paths.contains(&path));
        watcher.unwatch(dir.path())?;
        drop(watcher);
        // Two acknowledgements prove that each registration, including any
        // queued successful APC, was retired.
        for _ in 0..2 {
            loop {
                match meta_rx
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|error| Error::generic(&error.to_string()))?
                {
                    MetaEvent::SingleWatchComplete => break,
                    MetaEvent::WatcherAwakened => (),
                }
            }
        }
    }
    Ok(())
}
