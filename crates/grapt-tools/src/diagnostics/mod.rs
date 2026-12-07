//! Best-effort diagnostics never delay service lifecycle or custody release.
use std::sync::{atomic::AtomicU64, Arc, OnceLock};

mod destination;
mod output;
pub use destination::{file_installed, install_file, write_record};
pub use output::{LossyOutput, Offer};

const LOSS_FIELD: &str = "GRAPT_DIAGNOSTIC_LOSS count_at_least";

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
