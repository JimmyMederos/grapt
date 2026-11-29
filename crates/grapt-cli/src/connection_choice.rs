//! How a command connects to the product service.
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionChoice {
    Discover {
        service_root: PathBuf,
    },
    Remote {
        endpoint: String,
        credential_file: PathBuf,
    },
    Embedded {
        product_binary: PathBuf,
        service_root: PathBuf,
    },
    /// No connection was named: the user's default profile, through its
    /// running service or one this command owns until it exits.
    DefaultProfile,
}
