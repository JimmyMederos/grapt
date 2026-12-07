//! Self re-exec helper verbs: this executable started again for one narrow
//! job. Each runs before any runtime, installation guard or profile read, in
//! a fixed order, and its exit status is the process's.
use std::ffi::OsString;
use std::io;

use crate::compose;
#[cfg(any(windows, target_os = "linux"))]
use crate::dogfood;

/// Run the helper that `args`, the arguments after the program name, name
/// and return its exit status; `None` when they name none. Windows' terminal
/// helper reads the raw arguments; every other helper needs them as Unicode,
/// and an argument that is not yields `None` for the caller to refuse. Call it
/// first, in a single-threaded process with no runtime, as the sandbox
/// entries require.
pub fn dispatch_helper(args: &[OsString]) -> Option<i32> {
    // A terminal's pseudoconsole root owns no product state and exits with
    // its shell's full status; its arguments need not be Unicode.
    #[cfg(windows)]
    {
        if let Some(code) = dogfood::tool_entry::terminal_shim_main(args) {
            return Some(code);
        }
    }
    let args: Vec<String> = args
        .iter()
        .map(|argument| argument.to_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    if let Some(code) = compose::external_host::probe(&args) {
        return Some(code);
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(result) = grapt_sandbox::Bwrap::inner_main(&args) {
            return Some(sandbox_failed(result));
        }
        if let Some(code) = dogfood::tool_entry::sandbox_helper_main(&args) {
            return Some(code);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(result) = grapt_sandbox::Seatbelt::inner_main(&args) {
            return Some(sandbox_failed(result));
        }
    }
    // Started with a cleared environment over private pipes: no service,
    // config or credential startup may occur, nor any installation guard.
    if args == [grapt_tools::codemode::WORKER_ARGUMENT] {
        return Some(codemode_worker());
    }
    None
}

/// A sandbox entry that returns at all did not reach its command.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sandbox_failed(result: Result<(), grapt_sandbox::SandboxError>) -> i32 {
    if let Err(reason) = result {
        eprintln!("{reason}");
    }
    1
}

fn codemode_worker() -> i32 {
    match grapt_tools::codemode::run_worker(&mut io::stdin().lock(), &mut io::stdout().lock()) {
        Ok(()) => 0,
        Err(_) => {
            crate::server_log::error("CodeMode worker protocol failed");
            2
        }
    }
}

#[cfg(test)]
mod tests;
