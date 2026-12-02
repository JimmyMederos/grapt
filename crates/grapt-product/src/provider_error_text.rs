//! One last-error-only private diagnostic, never durable product history.
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub(crate) const LOG: &str = "logs/provider-error.txt";

pub(crate) fn open(root: &Path) -> Result<grapt_provider::ProviderErrorText, String> {
    if !crate::input::read_provider_error_text(&root.join("service.conf"))
        .map_err(|error| error.to_string())?
    {
        return Ok(grapt_provider::ProviderErrorText::disabled());
    }
    let path = root.join(LOG);
    let label = path
        .to_str()
        .ok_or("provider error-text path is not UTF-8")?;
    grapt_provider::ProviderErrorText::at(label).map_err(str::to_owned)
}

/// The reader carries its own volatile detail to this product observer. One
/// blocking task completes file I/O off-lock, then uses the existing notice
/// append under the normal writer. No raw body or masked text enters that row.
#[derive(Clone)]
pub(crate) struct Observer<I> {
    pub root: PathBuf,
    pub session: grapt_types::SessionId,
    pub execution: grapt_types::ExecutionId,
    pub inbox: I,
    pub ids: std::sync::Arc<grapt_store::OsRandomIds>,
    pub clock: std::sync::Arc<grapt_store::SystemClock>,
}
// Execution still constructs the observer with the shared inbox until the
// final composition cutover. Only the gateway observer accesses storage.
impl grapt_runtime::ProviderErrorObserver
    for Observer<std::sync::Arc<std::sync::Mutex<grapt_inbox::Inbox>>>
{
    fn observe(
        &self,
        attempt: grapt_types::PhysicalAttemptId,
        detail: grapt_provider::ProviderErrorDetail,
    ) -> grapt_runtime::BoxFuture<'static, ()> {
        let observer = Observer {
            root: self.root.clone(),
            session: self.session.clone(),
            execution: self.execution.clone(),
            inbox: grapt_inbox::InboxGateway::shared(std::sync::Arc::clone(&self.inbox)),
            ids: self.ids.clone(),
            clock: self.clock.clone(),
        };
        observer.observe(attempt, detail)
    }
}

impl grapt_runtime::ProviderErrorObserver for Observer<grapt_inbox::InboxGateway> {
    fn observe(
        &self,
        attempt: grapt_types::PhysicalAttemptId,
        detail: grapt_provider::ProviderErrorDetail,
    ) -> grapt_runtime::BoxFuture<'static, ()> {
        // Earlier EnableHint rows remain readable. Disabled capture emits no notice.
        if !detail.enabled() {
            return Box::pin(async {});
        }
        let observer = self.clone();
        Box::pin(async move {
            let capture = observer.capture_notice(attempt, move |sink| {
                if let Some(frame) = detail.terminal_frame() {
                    sink.write_bounded(frame.as_str(), grapt_provider::TERMINAL_DETAIL_BYTES)
                } else {
                    detail
                        .text()
                        .ok_or_else(|| io::Error::other("provider error-text body was unavailable"))
                        .and_then(|text| sink.write(text.as_str()))
                }
            });
            if let Err(error) = capture.await {
                crate::diagnostics::report(format!(
                    "provider error-detail observer failed: {error}"
                ));
            }
        })
    }
}

impl Observer<grapt_inbox::InboxGateway> {
    fn capture_notice(
        self,
        attempt: grapt_types::PhysicalAttemptId,
        capture: impl FnOnce(&FileSink) -> io::Result<()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        // Once started, the same blocking task owns the file and its durable
        // notice, even if cancellation ends the provider reader's wait.
        tokio::task::spawn_blocking(move || {
            use grapt_session::notice::ProviderErrorOutcome;
            let sink = FileSink {
                path: self.root.join(LOG),
            };
            let outcome = match capture(&sink) {
                Ok(()) => {
                    crate::diagnostics::report(format!(
                        "provider error details saved to {} (last error only)",
                        sink.path.display()
                    ));
                    ProviderErrorOutcome::Saved
                }
                Err(error) => {
                    crate::diagnostics::report(format!(
                        "provider error-text save failed at {}: {error}",
                        sink.path.display()
                    ));
                    ProviderErrorOutcome::Unavailable
                }
            };
            let Self {
                inbox: gateway,
                session,
                execution,
                clock,
                ids,
                ..
            } = self;
            let result = gateway
                .exclusive_blocking(move |inbox| {
                    let authorities = grapt_types::DeterministicAuthorities::new(&*clock, &*ids);
                    grapt_session::notice::record_provider_error_detail(
                        inbox.store_mut(),
                        &authorities,
                        &session,
                        &execution,
                        &attempt,
                        outcome,
                    )
                })
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            if let Err(error) = result {
                // The reader may have dropped its join handle.
                crate::diagnostics::report(format!("provider error-detail notice failed: {error}"));
            }
        })
    }
}

/// Called only by the bounded diagnostic writer, never by the provider reader.
pub(crate) fn save_usage(root: &Path, text: &str) -> io::Result<()> {
    FileSink {
        path: root.join(LOG),
    }
    .write_bounded(text, grapt_provider::TERMINAL_DETAIL_BYTES)
}

struct FileSink {
    path: PathBuf,
}
impl FileSink {
    fn write(&self, text: &str) -> io::Result<()> {
        self.write_bounded(text, grapt_provider::ERROR_TEXT_BYTES)
    }
    fn write_bounded(&self, text: &str, bound: usize) -> io::Result<()> {
        if text.len() > bound {
            return Err(io::Error::other(
                "provider error text exceeded its byte bound",
            ));
        }
        let directory = self
            .path
            .parent()
            .ok_or_else(|| io::Error::other("diagnostic has no parent"))?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.recursive(false).create(directory) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let held = fs::symlink_metadata(directory)?;
                if !held.is_dir() || linked(&held) {
                    return Err(io::Error::other(
                        "diagnostic directory is not a real directory",
                    ));
                }
            }
            Err(error) => return Err(error),
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }
        match fs::symlink_metadata(&self.path) {
            Ok(held) if !held.is_file() || linked(&held) => {
                return Err(io::Error::other("diagnostic is not a regular file"))
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        // Exclusive creation cannot follow a preexisting pending link or FIFO.
        // At most two bounded files exist; no per-attempt filenames accumulate.
        let pending = self.path.with_extension("txt.pending");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&pending)?;
        let saved = (|| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(text.as_bytes())?;
            drop(file);
            // Windows rename cannot replace an existing destination. Only this
            // component-owned last-error file is removed, after the new record
            // is complete. Windows inherits the service profile's ACL policy.
            #[cfg(windows)]
            if self.path.exists() {
                fs::remove_file(&self.path)?;
            }
            fs::rename(&pending, &self.path)
        })();
        if saved.is_err() {
            let _cleanup = fs::remove_file(&pending);
        }
        saved
    }
}

fn linked(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    false
}

/// Fixed advisory copy rendered through the public system-message DTO.
pub(crate) fn notice_row(
    notice: grapt_session::notice::ProviderErrorDetailNotice,
) -> Result<(u64, String, String), String> {
    let suffix = notice
        .position
        .event
        .as_str()
        .strip_prefix("evt_")
        .ok_or("notice event identity has no prefix")?;
    let id = format!("msg_{suffix}");
    let message: grapt_api::u3a::SessionMessageSystemDto = serde_json::from_value(serde_json::json!({
        "type":"system", "id":id,
        "metadata":{"providerErrorDetail":true,"executionID":notice.execution.as_str(),"attemptID":notice.attempt.as_str()},
        "time":{"created":notice.position.created_ms}, "text":notice.outcome.text(),
    })).map_err(|error| error.to_string())?;
    let raw = serde_json::to_string(&message).map_err(|error| error.to_string())?;
    Ok((notice.position.seq, id, raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancelled_observer_keeps_the_committed_file_notice(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_session::notice::{provider_error_detail_notices, ProviderErrorOutcome};
        use grapt_types::{DeterministicAuthorities, ExecutionId, PhysicalAttemptId, ProjectId};
        use std::sync::Arc;
        use std::time::Duration;

        let root = tempfile::tempdir()?;
        let ids = Arc::new(grapt_store::OsRandomIds::seed()?);
        let clock = Arc::new(grapt_store::SystemClock);
        let mut inbox = grapt_inbox::Inbox::new(grapt_store::EventStore::open_in_memory()?)?;
        let authorities = DeterministicAuthorities::new(&*clock, &*ids);
        let session = grapt_runtime::SessionPorts::new(&mut inbox, &authorities)
            .create(&grapt_session::SessionSeed::new(
                ProjectId::new("prj_diagnostic").ok_or("project")?,
                root.path().to_str().ok_or("fixture path")?.to_owned(),
                "diagnostic fixture",
            )?)?
            .session;
        let gateway = grapt_inbox::InboxGateway::shared(Arc::new(std::sync::Mutex::new(inbox)));
        let execution = ExecutionId::new("exe_diagnostic").ok_or("execution")?;
        let attempt = PhysicalAttemptId::new("pat_diagnostic").ok_or("attempt")?;
        let observer = Observer {
            root: root.path().to_owned(),
            session: session.clone(),
            execution: execution.clone(),
            inbox: gateway.clone(),
            ids,
            clock,
        };
        let (started, entered) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::sync_channel(1);
        let worker = observer.capture_notice(attempt.clone(), move |sink| {
            let _ = started.send(());
            resume
                .recv_timeout(Duration::from_secs(3))
                .map_err(io::Error::other)?;
            sink.write("masked diagnostic")
        });
        let waiter = tokio::spawn(worker);
        tokio::time::timeout(Duration::from_secs(3), entered).await??;
        waiter.abort();
        let cancelled = waiter.await;
        assert!(cancelled.is_err_and(|error| error.is_cancelled()));
        assert!(!root.path().join(LOG).exists());
        release.send(())?;

        let notice = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let target = session.clone();
                let notices = gateway.exclusive_blocking(move |inbox| {
                    provider_error_detail_notices(inbox.store().connection(), &target)
                })??;
                if let Some(notice) = notices.into_iter().next() {
                    return Ok::<_, Box<dyn std::error::Error>>(notice);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert_eq!(notice.attempt, attempt);
        assert_eq!(notice.execution, execution);
        assert_eq!(notice.outcome, ProviderErrorOutcome::Saved);
        assert_eq!(
            fs::read_to_string(root.path().join(LOG))?,
            "masked diagnostic"
        );
        Ok(())
    }

    #[test]
    fn last_error_overwrites_with_exact_bound_and_private_permissions(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root =
            std::env::temp_dir().join(format!("grapt-provider-error-file-{}", std::process::id()));
        fs::create_dir(&root)?;
        let sink = FileSink {
            path: root.join(LOG),
        };
        sink.write(&"x".repeat(512))?;
        assert_eq!(fs::metadata(&sink.path)?.len(), 512);
        sink.write("second error")?;
        assert_eq!(fs::read_to_string(&sink.path)?, "second error");
        assert!(!sink.path.with_extension("txt.pending").exists());
        assert!(sink.write(&"x".repeat(513)).is_err());
        assert_eq!(fs::read_to_string(&sink.path)?, "second error");
        sink.write_bounded(&"x".repeat(4096), grapt_provider::TERMINAL_DETAIL_BYTES)?;
        assert_eq!(fs::metadata(&sink.path)?.len(), 4096);
        assert!(sink
            .write_bounded(&"x".repeat(4097), grapt_provider::TERMINAL_DETAIL_BYTES)
            .is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&sink.path)?.permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(sink.path.parent().ok_or("parent")?)?
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn linked_blocked_or_missing_destinations_fail_without_altering_other_files(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "grapt-provider-error-refusal-{}",
            std::process::id()
        ));
        fs::create_dir(&root)?;
        let sink = FileSink {
            path: root.join(LOG),
        };
        fs::create_dir(root.join("logs"))?;
        fs::create_dir(&sink.path)?;
        assert!(sink.write("first").is_err());
        fs::remove_dir(&sink.path)?;
        fs::write(
            sink.path.with_extension("txt.pending"),
            "prior pending record",
        )?;
        assert!(sink.write("second").is_err());
        assert_eq!(
            fs::read_to_string(sink.path.with_extension("txt.pending"))?,
            "prior pending record"
        );
        fs::remove_file(sink.path.with_extension("txt.pending"))?;
        #[cfg(unix)]
        {
            let outside = root.join("unrelated");
            fs::write(&outside, "unchanged")?;
            std::os::unix::fs::symlink(&outside, &sink.path)?;
            assert!(sink.write("third").is_err());
            assert_eq!(fs::read_to_string(outside)?, "unchanged");
        }
        fs::remove_dir_all(&root)?;
        let missing = FileSink {
            path: root.join("missing/logs/provider-error.txt"),
        };
        assert!(missing.write("fourth").is_err());
        Ok(())
    }
}
