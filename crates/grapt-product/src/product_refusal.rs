//! Service startup and custody refusals shared by the product owners.
use thiserror::Error;

pub(super) const STORE_RECOVERY: &str = "this build cannot read the profile store; start or revert refused. Keep the current installation. Inspect recovery with `grapt-migrate disposition --run-root <existing-run> --served <current-database>`. Restore into a NEW file with `grapt-migrate restore --source <original-database> --backup <matching-backup> --restored <new-database>`. These commands need the actual recorded migration run and matching source/backup; this check creates none.";

#[derive(Debug, Error)]
#[error("plugin application binding is poisoned")]
pub struct PluginBindingError;

#[derive(Debug, Error)]
pub enum ProductRefusal {
    #[error("platform bootstrap refused before bind: {0}")]
    Platform(String),
    #[error("{0}")]
    TerminalSetup(String),
    #[error("{0}. {guidance}", guidance = STORE_RECOVERY)]
    StoreCompatibility(grapt_platform::PlatformStoreRefusal),
    #[error("service input refused: {0}")]
    Input(String),
    #[error("product composition refused: {0}")]
    Compose(String),
    #[error("product composition refused: {0}")]
    PluginBinding(#[from] PluginBindingError),
    #[error("product composition refused: {0}")]
    ApplicationComposition(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("listener bind refused: {0}")]
    Bind(String),
    #[error("authenticated self-probe refused: {0}")]
    Probe(String),
    #[error("registration refused: {0}")]
    Registration(String),
    /// Another owner holds this profile's election.
    #[error("registration refused: {0}")]
    Contended(String),
    #[error("ready receipt custody refused: {0}")]
    Custody(String),
    #[error("host drain or registration release refused: {0}")]
    Shutdown(String),
}

impl ProductRefusal {
    pub(crate) fn application_composition(
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::ApplicationComposition(Box::new(error))
    }
}
