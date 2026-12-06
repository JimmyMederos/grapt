//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../allowed_external_dependencies.rs"]
mod allowed_external_dependencies;
#[path = "../local_connection.rs"]
mod local_connection;
#[path = "../resume_header.rs"]
mod resume_header;
