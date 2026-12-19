//! Bounded reads of the artifacts a continuation replays: each refuses past
//! the tool-text bound rather than shorten what history recorded.

use grapt_provider::{CodexToolText, MAX_CODEX_TOOL_TEXT_BYTES};
use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_types::CaptureDisposition;

#[cfg(feature = "testkit")]
thread_local! {
    /// Artifact page bytes fetched on this thread: lets a caller's test prove
    /// a refused request never read past its byte bound.
    pub static FETCHED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One artifact read recorded during a compaction lineage step.
#[derive(Debug, Clone)]
pub enum ArtifactDependency {
    /// Complete artifact verified through [`fetch_bytes_bounded`].
    Whole {
        reference: grapt_types::ArtifactRef,
        disposition: CaptureDisposition,
    },
    /// Bounded first-chunk prefix verified through `artifacts.fetch(ref, 0, budget)`.
    Prefix {
        reference: grapt_types::ArtifactRef,
        budget: u64,
    },
}

impl ArtifactDependency {
    pub fn id(&self) -> &grapt_types::ArtifactId {
        match self {
            Self::Whole { reference, .. } | Self::Prefix { reference, .. } => reference.id(),
        }
    }

    pub fn validate(&self, artifacts: &FilesystemArtifactStore) -> bool {
        match self {
            Self::Whole {
                reference,
                disposition,
            } => matches!(
                fetch_bytes_bounded(
                    artifacts,
                    reference,
                    *disposition,
                    "cached lineage dependency",
                    tool_artifact_read_bound(),
                ),
                Ok(Ok(_))
            ),
            Self::Prefix { reference, budget } => ReadBudget::new(*budget)
                .is_some_and(|bound| artifacts.fetch(reference, 0, bound).is_ok()),
        }
    }
}

struct DepCollector {
    max_deps: usize,
    overflowed: bool,
    seen: std::collections::HashSet<(grapt_types::ArtifactId, bool)>,
    deps: Vec<ArtifactDependency>,
}

thread_local! {
    static DEP_COLLECTOR: std::cell::RefCell<Option<DepCollector>> =
        const { std::cell::RefCell::new(None) };
}

/// Record every artifact read during `f`.
/// Returns `None` if the dependency count exceeded `max_deps` or any read
/// observed an unreadable/degraded artifact.
pub fn record_dependencies<T>(
    max_deps: usize,
    f: impl FnOnce() -> T,
) -> (T, Option<Vec<ArtifactDependency>>) {
    struct Guard(Option<DepCollector>);
    impl Drop for Guard {
        fn drop(&mut self) {
            DEP_COLLECTOR.with(|cell| {
                *cell.borrow_mut() = self.0.take();
            });
        }
    }
    let previous = DEP_COLLECTOR.with(|cell| {
        cell.borrow_mut().replace(DepCollector {
            max_deps,
            overflowed: false,
            seen: std::collections::HashSet::new(),
            deps: Vec::new(),
        })
    });
    let _guard = Guard(previous);
    let output = f();
    let collected = DEP_COLLECTOR.with(|cell| {
        cell.borrow_mut()
            .take()
            .filter(|c| !c.overflowed)
            .map(|c| c.deps)
    });
    (output, collected)
}

pub(crate) fn note_uncacheable() {
    DEP_COLLECTOR.with(|cell| {
        if let Some(collector) = cell.borrow_mut().as_mut() {
            collector.overflowed = true;
        }
    });
}

pub(crate) fn note_prefix_dependency(reference: &grapt_types::ArtifactRef, budget: u64) {
    record_dep(
        ArtifactDependency::Prefix {
            reference: reference.clone(),
            budget,
        },
        false,
    );
}

fn note_dependency(
    reference: &grapt_types::ArtifactRef,
    disposition: CaptureDisposition,
    ok: bool,
) {
    if !ok {
        note_uncacheable();
        return;
    }
    record_dep(
        ArtifactDependency::Whole {
            reference: reference.clone(),
            disposition,
        },
        true,
    );
}

fn record_dep(dep: ArtifactDependency, whole: bool) {
    DEP_COLLECTOR.with(|cell| {
        if let Some(collector) = cell.borrow_mut().as_mut() {
            if collector.overflowed {
                return;
            }
            if collector.seen.insert((dep.id().clone(), whole)) {
                if collector.deps.len() >= collector.max_deps {
                    collector.overflowed = true;
                } else {
                    collector.deps.push(dep);
                }
            }
        }
    });
}

pub fn tool_artifact_read_bound() -> usize {
    usize::try_from(grapt_runtime::TOOL_ARTIFACT_MAX_BYTES).unwrap_or(MAX_CODEX_TOOL_TEXT_BYTES)
}

fn read_bytes(
    artifacts: &FilesystemArtifactStore,
    reference: &grapt_types::ArtifactRef,
    disposition: CaptureDisposition,
    label: &str,
) -> Result<Vec<u8>, ArtifactReadError> {
    fetch_bytes(artifacts, reference, disposition, label)?.map_err(|source| {
        ArtifactReadError::Unavailable {
            label: label.to_owned(),
            source,
        }
    })
}

/// What a tool output projects when the store cannot produce its artifact. Its
/// terminal still proves the call ended; only the output is lost, so the model
/// is told that, not refused a turn.
pub fn unreadable_output(label: &str) -> String {
    format!("[Harness notice: the recorded {label} is unavailable or corrupt and cannot be shown. The call's effect may have occurred; verify the current state before relying on it.]")
}

/// The outer error refuses the read's bounds; the inner one is the store
/// failing to produce verified bytes.
pub fn fetch_bytes(
    artifacts: &FilesystemArtifactStore,
    reference: &grapt_types::ArtifactRef,
    disposition: CaptureDisposition,
    label: &str,
) -> Result<Result<Vec<u8>, grapt_store::artifact::FetchError>, ArtifactReadError> {
    fetch_bytes_bounded(
        artifacts,
        reference,
        disposition,
        label,
        MAX_CODEX_TOOL_TEXT_BYTES,
    )
}

pub fn fetch_bytes_bounded(
    artifacts: &FilesystemArtifactStore,
    reference: &grapt_types::ArtifactRef,
    disposition: CaptureDisposition,
    label: &str,
    max_bytes: usize,
) -> Result<Result<Vec<u8>, grapt_store::artifact::FetchError>, ArtifactReadError> {
    if !disposition.is_complete() {
        return Err(ArtifactReadError::Truncated {
            label: label.to_owned(),
        });
    }
    if reference.length() > max_bytes as u64 {
        return Err(ArtifactReadError::DeclaredTooLarge {
            label: label.to_owned(),
        });
    }
    let budget = ReadBudget::new(max_bytes as u64).ok_or(ArtifactReadError::ZeroBudget)?;
    let mut offset = 0u64;
    let mut bytes = Vec::new();
    loop {
        let page = match artifacts.fetch(reference, offset, budget) {
            Ok(page) => page,
            Err(error) => {
                note_dependency(reference, disposition, false);
                return Ok(Err(error));
            }
        };
        if bytes.len().saturating_add(page.bytes().len()) > max_bytes {
            return Err(ArtifactReadError::FetchedTooLarge {
                label: label.to_owned(),
            });
        }
        #[cfg(feature = "testkit")]
        FETCHED_BYTES.with(|fetched| fetched.set(fetched.get() + page.bytes().len()));
        bytes.extend_from_slice(page.bytes());
        match page.next_offset() {
            Some(next) => offset = next,
            None => break,
        }
    }
    if bytes.len() as u64 != reference.length() {
        return Err(ArtifactReadError::LengthChanged {
            label: label.to_owned(),
        });
    }
    note_dependency(reference, disposition, true);
    Ok(Ok(bytes))
}

pub fn read_text(
    artifacts: &FilesystemArtifactStore,
    reference: &grapt_types::ArtifactRef,
    disposition: CaptureDisposition,
    label: &str,
) -> Result<CodexToolText, ArtifactReadError> {
    let bytes = read_bytes(artifacts, reference, disposition, label)?;
    let text = String::from_utf8(bytes).map_err(|error| ArtifactReadError::InvalidUtf8 {
        label: label.to_owned(),
        source: error.utf8_error(),
    })?;
    CodexToolText::try_new(text).map_err(ArtifactReadError::from)
}

pub fn read_output_text(
    artifacts: &FilesystemArtifactStore,
    reference: &grapt_types::ArtifactRef,
    disposition: CaptureDisposition,
    label: &str,
) -> Result<CodexToolText, ArtifactReadError> {
    OutputReads::new(artifacts).text(reference, disposition, label)
}

/// The output reads for one terminal. A fetch failure yields the unreadable
/// notice as text and is remembered, so the caller reports the output as
/// failed and no structured receipt parser ever sees the notice.
#[derive(Debug)]
pub struct OutputReads<'a> {
    pub artifacts: &'a FilesystemArtifactStore,
    unreadable: std::cell::Cell<bool>,
}

impl<'a> OutputReads<'a> {
    pub fn new(artifacts: &'a FilesystemArtifactStore) -> Self {
        Self {
            artifacts,
            unreadable: std::cell::Cell::new(false),
        }
    }

    /// Whether any read for this terminal could not be served.
    pub fn unreadable(&self) -> bool {
        self.unreadable.get()
    }

    /// The notice that stands in for an output the store cannot produce.
    pub fn notice(&self, label: &str) -> String {
        self.unreadable.set(true);
        unreadable_output(label)
    }

    pub fn string(
        &self,
        reference: &grapt_types::ArtifactRef,
        disposition: CaptureDisposition,
        label: &str,
    ) -> Result<String, ArtifactReadError> {
        let max_bytes = tool_artifact_read_bound();
        let bytes =
            match fetch_bytes_bounded(self.artifacts, reference, disposition, label, max_bytes)? {
                Ok(bytes) => bytes,
                Err(_) => return Ok(self.notice(label)),
            };
        output_string(bytes, max_bytes)
    }

    pub fn text(
        &self,
        reference: &grapt_types::ArtifactRef,
        disposition: CaptureDisposition,
        label: &str,
    ) -> Result<CodexToolText, ArtifactReadError> {
        let bytes = match fetch_bytes(self.artifacts, reference, disposition, label)? {
            Ok(bytes) => bytes,
            Err(_) => {
                return CodexToolText::try_new(self.notice(label)).map_err(ArtifactReadError::from)
            }
        };
        let text = output_string(bytes, MAX_CODEX_TOOL_TEXT_BYTES)?;
        CodexToolText::try_new(text).map_err(ArtifactReadError::from)
    }
}

fn output_string(bytes: Vec<u8>, max_bytes: usize) -> Result<String, ArtifactReadError> {
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(error) => {
            const MARKER: &str =
                "\n[tool output projection: invalid UTF-8 bytes were replaced explicitly]";
            let lossy = String::from_utf8_lossy(error.as_bytes());
            let budget = max_bytes.saturating_sub(MARKER.len());
            let mut end = lossy.len().min(budget);
            while !lossy.is_char_boundary(end) {
                end = end
                    .checked_sub(1)
                    .ok_or(ArtifactReadError::Utf8BoundaryUnderflow)?;
            }
            let mut text = lossy[..end].to_owned();
            text.push_str(MARKER);
            Ok(text)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ArtifactReadError {
    #[error("{0}")]
    TextTooLarge(#[from] grapt_provider::CodexToolTextTooLarge),
    #[error("{label} artifact is truncated")]
    Truncated { label: String },
    #[error("{label} artifact exceeds the continuation bound")]
    DeclaredTooLarge { label: String },
    #[error("{label} artifact exceeded the continuation bound")]
    FetchedTooLarge { label: String },
    #[error("{label} artifact length changed during reconstruction")]
    LengthChanged { label: String },
    #[error("continuation artifact read bound is zero")]
    ZeroBudget,
    #[error("tool output UTF-8 projection boundary underflow")]
    Utf8BoundaryUnderflow,
    #[error("{label} artifact is unavailable or corrupt: {source}")]
    Unavailable {
        label: String,
        #[source]
        source: grapt_store::artifact::FetchError,
    },
    #[error("{label} artifact is not UTF-8")]
    InvalidUtf8 {
        label: String,
        #[source]
        source: std::str::Utf8Error,
    },
}

#[cfg(test)]
impl From<ArtifactReadError> for String {
    fn from(error: ArtifactReadError) -> Self {
        error.to_string()
    }
}
