//! Best-effort diagnostics never delay service lifecycle or custody release.
use std::sync::{atomic::AtomicU64, Arc, OnceLock};

mod destination;
mod output;
#[cfg(feature = "lsp")]
pub mod protocol;

pub use destination::{file_installed, install_file, write_record};
pub use output::{LossyOutput, Offer};

const LOSS_FIELD: &str = "GRAPT_DIAGNOSTIC_LOSS count_at_least";

/// Process-local document observation version, not a durable edit or checkpoint identity.
#[cfg(feature = "lsp")]
#[derive(Clone, Debug)]
pub struct Version(pub i32);

/// Verified workspace document snapshot sent to a language server.
#[cfg(feature = "lsp")]
#[derive(Clone)]
pub struct Document {
    pub path: std::path::PathBuf,
    pub uri: url::Url,
    pub text: String,
    pub language: String,
    pub version: Version,
}

#[cfg(feature = "lsp")]
impl std::fmt::Debug for Document {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Document")
            .field("path", &self.path)
            .field("language", &self.language)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// Queue one message without its trailing newline; acceptance is not delivery.
/// The loss snapshot includes failed offers and sink writes across all callers.
/// Reports go to the process's log destination, choosing stderr if none was
/// installed; the writer starts with the first report.
pub fn report(message: String) -> (Offer, u64) {
    static OUTPUT: OnceLock<LossyOutput> = OnceLock::new();
    let output =
        OUTPUT.get_or_init(|| LossyOutput::process_log(Arc::new(AtomicU64::new(0)), LOSS_FIELD));
    let offered = output.send(format!("{message}\n"));
    (offered, output.lost_at_least())
}
