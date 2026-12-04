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
mod hosts;
mod interface;
mod process_log;

fn main() {
    let mut raw = std::env::args_os();
    let program = raw.next().unwrap_or_default();
    let arguments: Vec<OsString> = raw.collect();
    if routes_to_the_server(&program, arguments.first().map(OsString::as_os_str)) {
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
    // The command line's own finish normally stopped every host already.
    if let Err(error) = host.drain() {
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

/// Whether `program`, started with `first` as its first argument, is the
/// server. The bundled StateEngine's name is never the server's, whatever
/// its arguments: the command line hands it over.
fn routes_to_the_server(program: &OsStr, first: Option<&OsStr>) -> bool {
    let name = executable_name(program);
    if name.as_deref() == Some("se") {
        return false;
    }
    matches!(name.as_deref(), Some("grapt-server" | "secode-server"))
        || first
            .and_then(OsStr::to_str)
            .is_some_and(|verb| SERVER_VERBS.contains(&verb))
}

/// `program`'s file name, without `.exe` and case-folded on Windows.
fn executable_name(program: &OsStr) -> Option<String> {
    let name = Path::new(program).file_name()?.to_str()?;
    if !cfg!(windows) {
        return Some(name.to_owned());
    }
    let name = name.to_ascii_lowercase();
    Some(
        name.strip_suffix(".exe")
            .map_or_else(|| name.clone(), str::to_owned),
    )
}

#[cfg(test)]
mod tests;
