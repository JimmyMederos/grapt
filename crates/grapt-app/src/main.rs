//! The shipped `grapt` executable: the command line, the terminal interface and
//! the service in one process.
//!
//! Entry is synchronous and ordered. Under the bundled StateEngine's name,
//! everything goes to the command line, which hands it over. Otherwise the
//! server's own names and its verbs go to the product, which owns its
//! runtime, installation guard and exit; a launcher may start the server
//! through a path that does not carry its name, so a verb alone is enough.
//! The fixed Windows launcher first hands a server verb to the active build.
//! Then the product's and the interface's helper modes run, before any
//! runtime, installation guard or log exists. Everything else is the command
//! line, with this process hosting the services it would start as children.
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;

use grapt_cli::entrypoint::{self, Invocation};
use grapt_cli::Host;

mod client {
    //! Clients of an embedded host, served in process.
    use grapt_api::{AuthenticatedApiService, LocalHost};
    use grapt_cli::{ApiClient, CliLimits, ExitClass, HostFailure};
    use grapt_client::http::BasicCredential;
    use grapt_product::embed::EmbeddedHost;

    /// The credential a client of `host` presents.
    pub(crate) fn credential(host: &EmbeddedHost) -> Result<BasicCredential, HostFailure> {
        let credential = host.credential();
        BasicCredential::new(credential.username(), credential.secret()).map_err(|error| {
            HostFailure {
                class: ExitClass::Authentication,
                message: format!(
                    "embedded host credential is unusable: {error}; restart to mint another"
                ),
            }
        })
    }

    /// A client of a host's `service` served in process on the caller's runtime.
    pub(crate) fn client(
        service: &AuthenticatedApiService,
        credential: BasicCredential,
    ) -> Result<ApiClient, HostFailure> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| HostFailure {
            class: ExitClass::Child,
            message: "an in-process client needs the command line's runtime".to_owned(),
        })?;
        let local = LocalHost::on(service.clone(), runtime);
        ApiClient::in_process(local, credential, CliLimits::production()).map_err(|error| {
            HostFailure {
                class: ExitClass::from(&error),
                message: error.to_string(),
            }
        })
    }
}
mod doctor;
mod host;
mod hosts;
mod interface;
mod process_log;
mod watcher;

fn main() {
    let mut raw = std::env::args_os();
    let program = raw.next().unwrap_or_default();
    let arguments: Vec<OsString> = raw.collect();
    match entry(&program, arguments.first().map(OsString::as_os_str)) {
        Entry::Server => {
            // The fixed Windows launcher hands the verb to the active build.
            if let Some(code) = entrypoint::server_redirect(&arguments) {
                std::process::exit(code);
            }
            // Reads this process's arguments itself and never returns.
            grapt_product::run();
            return;
        }
        Entry::Helpers => {
            if let Some(code) = grapt_product::dispatch_helper(&arguments) {
                std::process::exit(code);
            }
            if let Some(code) = grapt_tui::dispatch_helper(&arguments) {
                std::process::exit(code);
            }
        }
        Entry::CommandLine => {}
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
        entrypoint::report_exit_notice(format!("grapt: {error}"));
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

/// Where an invocation goes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// The server, by its executable's name or its verb.
    Server,
    /// A process helper, if the arguments name one; else the command line.
    Helpers,
    /// Straight to the command line: the bundled StateEngine's name, whose
    /// every verb and flag the command line hands over.
    CommandLine,
}

/// Where `program`, started with `first` as its first argument, goes.
fn entry(program: &OsStr, first: Option<&OsStr>) -> Entry {
    let name = executable_name(program);
    if name.as_deref() == Some("se") {
        return Entry::CommandLine;
    }
    let verb = first
        .and_then(OsStr::to_str)
        .is_some_and(|verb| SERVER_VERBS.contains(&verb));
    if verb || matches!(name.as_deref(), Some("grapt-server" | "secode-server")) {
        Entry::Server
    } else {
        Entry::Helpers
    }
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
