//! The `grapt-app` executable: the command line, the terminal interface and
//! the service in one process.
//!
//! Entry is synchronous and ordered. The server's own names and its verbs go
//! to the product, which owns its runtime, installation guard and exit. A
//! launcher may start the server through a path that does not carry its
//! name, so a verb alone is enough. Then the
//! product's and the interface's helper modes run, before any runtime,
//! installation guard or log exists. Everything else is the command line,
//! with this process hosting the services it would start as children.
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;

use grapt_cli::entrypoint::{self, Invocation};
use grapt_cli::Host;

mod client;
mod host;
mod interface;
mod own_thread;
mod process_log;
mod started;

fn main() {
    let mut raw = std::env::args_os();
    let program = raw.next().unwrap_or_default();
    let arguments: Vec<OsString> = raw.collect();
    if names_the_server(&program)
        || arguments
            .first()
            .is_some_and(|verb| names_a_server_verb(verb))
    {
        // Reads this process's arguments itself and never returns.
        grapt_product::run();
        return;
    }
    if let Some(code) = grapt_product::dispatch_helper(&arguments) {
        std::process::exit(code);
    }
    if let Some(code) = grapt_tui::dispatch_helper(&arguments) {
        std::process::exit(code);
    }
    let host = Arc::new(host::AppHost::default());
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("grapt: the async runtime cannot start: {:?}", error.kind());
            std::process::exit(2);
        }
    };
    let invocation = Invocation::new(program, arguments);
    let mut code = runtime.block_on(entrypoint::run(invocation, Host::embedded(host.clone())));
    // Off the runtime: a host's stop blocks until its service has drained.
    if let Err(error) = host.stop_started() {
        eprintln!("grapt: {error}");
        if code == 0 {
            code = 1;
        }
    }
    // Exit without joining runtime threads: a run cancelled while its stdout
    // reader was not draining leaves one blocked in that write.
    std::process::exit(code)
}

/// The server's own verbs. None is a command line verb: the command line
/// passes them only to the product children it starts.
const SERVER_VERBS: &[&str] = &[
    "serve",
    "serve-service",
    "serve-terminal",
    "serve-connections",
    "serve-ephemeral",
    "init-profile",
    "check-profile",
    "check-models",
    "startup",
    "handover",
    "toolchain",
    "usage",
    "sandbox-policy",
    "cleanup-sessions",
    "retire-service",
];

fn names_a_server_verb(verb: &OsStr) -> bool {
    verb.to_str()
        .is_some_and(|verb| SERVER_VERBS.contains(&verb))
}

/// Whether this process was started under the server's name.
fn names_the_server(program: &OsStr) -> bool {
    let Some(name) = Path::new(program).file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let name = if cfg!(windows) {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    };
    let name = match name.strip_suffix(".exe") {
        Some(stem) if cfg!(windows) => stem,
        _ => &name,
    };
    matches!(name, "grapt-server" | "secode-server")
}
