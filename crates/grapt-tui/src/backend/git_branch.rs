//! Bounded, off-thread Git branch lookup for the active workspace directory.
//!
//! Repository paths are untrusted: reads never run on the TUI render/input
//! thread, refuse symlinks/FIFOs/devices, cap file reads and branch length,
//! and refuse `.git` `gitdir:` indirections outside the workspace root.
use std::{
    fs::{File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::{mpsc::SyncSender, Arc, Condvar, Mutex, MutexGuard},
};

const MAX_ANCESTORS: usize = 16;
const MAX_HEAD_BYTES: u64 = 512;
const MAX_BRANCH_CHARS: usize = 64;

#[derive(Default)]
struct State {
    request: Option<String>,
    answer: Option<(String, Option<String>)>,
    closed: bool,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

/// The shared slot, or `None` once a thread panicked while holding it: the
/// lookup then fails closed and the branch stays unknown.
fn lock(shared: &Shared) -> Option<MutexGuard<'_, State>> {
    shared.0.lock().ok()
}

/// Single-slot off-thread branch resolver owned by the backend driver.
pub(super) struct BranchResolver {
    wake: SyncSender<()>,
    shared: Option<Shared>,
    requested: Option<String>,
    resolved: Option<String>,
}

impl BranchResolver {
    pub(super) fn new(wake: SyncSender<()>) -> Self {
        Self {
            wake,
            shared: None,
            requested: None,
            resolved: None,
        }
    }

    /// Observe the current workspace directory; enqueues an off-thread lookup
    /// when it changes and clears any stale branch immediately.
    pub(super) fn observe(&mut self, directory: Option<&str>) -> bool {
        if self.requested.as_deref() == directory {
            return false;
        }
        self.requested = directory.map(str::to_owned);
        let cleared = self.resolved.take().is_some();
        let Some(dir) = directory else {
            return cleared;
        };
        if let Some(shared) = self.ensure_worker() {
            let Some(mut state) = lock(&shared) else {
                return cleared;
            };
            if !state.closed {
                state.request = Some(dir.to_owned());
                state.answer = None;
                drop(state);
                shared.1.notify_one();
            }
        }
        cleared
    }

    /// Collect any finished lookup for the currently requested directory.
    pub(super) fn poll(&mut self) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        let Some((dir, branch)) = lock(shared).and_then(|mut state| state.answer.take()) else {
            return false;
        };
        if self.requested.as_deref() != Some(dir.as_str()) {
            return false;
        }
        if self.resolved == branch {
            return false;
        }
        self.resolved = branch;
        true
    }

    pub(super) fn current(&self) -> Option<String> {
        self.resolved.clone()
    }

    fn ensure_worker(&mut self) -> Option<Shared> {
        if let Some(shared) = &self.shared {
            return Some(Arc::clone(shared));
        }
        let shared = Shared::default();
        let worker = Arc::clone(&shared);
        let wake = self.wake.clone();
        std::thread::Builder::new()
            .name("tui-r-git".into())
            .spawn(move || work(&worker, &wake))
            .ok()?;
        self.shared = Some(Arc::clone(&shared));
        Some(shared)
    }
}

impl Drop for BranchResolver {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            if let Some(mut state) = lock(shared) {
                state.closed = true;
            }
            shared.1.notify_all();
        }
    }
}

fn work(shared: &Shared, wake: &SyncSender<()>) {
    loop {
        let dir = {
            let Some(mut state) = lock(shared) else {
                return;
            };
            loop {
                if state.closed {
                    return;
                }
                if let Some(dir) = state.request.take() {
                    break dir;
                }
                let Ok(next) = shared.1.wait(state) else {
                    return;
                };
                state = next;
            }
        };
        let branch = resolve_git_branch(&dir);
        let Some(mut state) = lock(shared) else {
            return;
        };
        if state.closed {
            return;
        }
        // Only publish if no newer request superseded this one while running.
        if state.request.is_none() {
            state.answer = Some((dir, branch));
            drop(state);
            let _ = wake.try_send(());
        }
    }
}

/// Safely read the active Git branch or short detached HEAD commit for `directory`.
///
/// Refuses symlinks, FIFOs, devices, oversized files, and `.git` `gitdir:` targets
/// outside the containing workspace directory.
pub(crate) fn resolve_git_branch(directory: &str) -> Option<String> {
    let mut current = Path::new(directory);
    for _ in 0..MAX_ANCESTORS {
        let git_entry = current.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&git_entry) else {
            current = current.parent()?;
            continue;
        };
        let head_path = if meta.file_type().is_dir() {
            git_entry.join("HEAD")
        } else if meta.file_type().is_file() {
            resolve_contained_gitdir(current, &git_entry)?.join("HEAD")
        } else {
            // Symlink, FIFO, socket, or device at `.git`: refuse immediately.
            return None;
        };
        let head = read_regular_file_bounded(&head_path)?;
        return parse_head(&head);
    }
    None
}

fn resolve_contained_gitdir(root: &Path, git_file: &Path) -> Option<PathBuf> {
    let raw = read_regular_file_bounded(git_file)?;
    let first = raw.lines().next()?.trim();
    let target = first.strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    let candidate = Path::new(target);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let canonical_root = std::fs::canonicalize(root).ok()?;
    let canonical_dir = std::fs::canonicalize(&joined).ok()?;
    if !canonical_dir.starts_with(&canonical_root) {
        return None;
    }
    let meta = std::fs::symlink_metadata(&canonical_dir).ok()?;
    meta.file_type().is_dir().then_some(canonical_dir)
}

fn read_regular_file_bounded(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let file = open_regular_nonblocking(path)?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::with_capacity(MAX_HEAD_BYTES as usize);
    file.take(MAX_HEAD_BYTES).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

#[cfg(unix)]
fn open_regular_nonblocking(path: &Path) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()
}

#[cfg(not(unix))]
fn open_regular_nonblocking(path: &Path) -> Option<File> {
    OpenOptions::new().read(true).open(path).ok()
}

fn parse_head(head: &str) -> Option<String> {
    let first = head.lines().next()?.trim();
    if let Some(branch) = first.strip_prefix("ref: refs/heads/") {
        let branch: String = branch
            .trim()
            .chars()
            .filter(|ch| !ch.is_control())
            .take(MAX_BRANCH_CHARS)
            .collect();
        return (!branch.is_empty()).then_some(branch);
    }
    if first.len() >= 7 && first.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(first[..7].to_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn unique_temp_dir(label: &str) -> Result<PathBuf, std::io::Error> {
        let dir =
            std::env::temp_dir().join(format!("grapt-git-branch-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn a_poisoned_slot_fails_closed_and_the_worker_still_stops() -> TestResult {
        let (wake, _woken) = std::sync::mpsc::sync_channel(1);
        let mut resolver = BranchResolver::new(wake);
        let shared = resolver.ensure_worker().ok_or("worker")?;
        let poisoner = Arc::clone(&shared);
        let _ = std::thread::spawn(move || {
            let _held = poisoner.0.lock();
            panic!("poison the slot");
        })
        .join();
        assert!(shared.0.lock().is_err(), "the slot is poisoned");
        assert!(!resolver.observe(Some("/nonexistent")));
        assert!(!resolver.poll());
        assert_eq!(resolver.current(), None);
        drop(resolver);
        Ok(())
    }

    #[test]
    fn resolves_branch_detached_sha_and_bounds_length() -> TestResult {
        let dir = unique_temp_dir("valid")?;
        let dir_str = dir.to_str().ok_or("non-utf8 temp dir")?;
        let git = dir.join(".git");
        std::fs::create_dir_all(&git)?;
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        assert_eq!(resolve_git_branch(dir_str), Some("main".to_owned()));

        std::fs::write(
            git.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )?;
        assert_eq!(resolve_git_branch(dir_str), Some("0123456".to_owned()));

        let long_name = "a".repeat(200);
        std::fs::write(git.join("HEAD"), format!("ref: refs/heads/{long_name}\n"))?;
        let resolved = resolve_git_branch(dir_str).ok_or("expected bounded branch")?;
        assert_eq!(resolved.chars().count(), MAX_BRANCH_CHARS);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn refuses_external_gitdir_outside_workspace() -> TestResult {
        let external = unique_temp_dir("external-target")?;
        std::fs::write(external.join("HEAD"), "ref: refs/heads/secret\n")?;
        let workspace = unique_temp_dir("external-ws")?;
        let ws_str = workspace.to_str().ok_or("non-utf8 workspace dir")?;
        std::fs::write(
            workspace.join(".git"),
            format!("gitdir: {}\n", external.display()),
        )?;
        assert_eq!(
            resolve_git_branch(ws_str),
            None,
            "external gitdir must be refused"
        );
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&external);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_fifo_and_dev_zero_symlink_without_blocking() -> TestResult {
        use std::os::unix::fs::symlink;

        let dir = unique_temp_dir("fifo")?;
        let dir_str = dir.to_str().ok_or("non-utf8 temp dir")?.to_owned();
        let git = dir.join(".git");
        std::fs::create_dir_all(&git)?;
        let fifo = git.join("HEAD");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status()?;
        assert!(status.success(), "mkfifo failed");

        // Regression witness: neither Ui::workspace_update nor resolve_git_branch may block on FIFO.
        let (tx, rx) = std::sync::mpsc::channel();
        let dir_clone = dir_str.clone();
        std::thread::spawn(move || {
            let mut ui = crate::ui::Ui::new(false);
            ui.workspace
                .update(|workspace| workspace.move_to(Some(&dir_clone)));
            let direct = resolve_git_branch(&dir_clone);
            let _ = tx.send((ui.workspace.git_branch.clone(), direct));
        });
        let (ui_branch, direct) = rx.recv_timeout(Duration::from_secs(3))?;
        assert_eq!(ui_branch, None);
        assert_eq!(direct, None);

        // Symlink to /dev/zero must be refused without reading or growing memory.
        std::fs::remove_file(&fifo)?;
        symlink("/dev/zero", &fifo)?;
        assert_eq!(resolve_git_branch(&dir_str), None);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn resolver_resolves_off_thread_and_wakes_driver() -> TestResult {
        let dir = unique_temp_dir("worker")?;
        let dir_str = dir.to_str().ok_or("non-utf8 temp dir")?;
        let git = dir.join(".git");
        std::fs::create_dir_all(&git)?;
        std::fs::write(git.join("HEAD"), "ref: refs/heads/feature/test\n")?;

        let (wake_tx, wake_rx) = std::sync::mpsc::sync_channel(1);
        let mut resolver = BranchResolver::new(wake_tx);
        resolver.observe(Some(dir_str));
        wake_rx.recv_timeout(Duration::from_secs(3))?;
        assert!(resolver.poll());
        assert_eq!(resolver.current().as_deref(), Some("feature/test"));

        assert!(resolver.observe(None));
        assert_eq!(resolver.current(), None);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
