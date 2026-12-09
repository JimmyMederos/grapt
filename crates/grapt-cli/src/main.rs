use grapt_cli::entrypoint::{self, Invocation};
use grapt_cli::Host;

fn main() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(result) = sandbox_helper() {
        if let Err(error) = result {
            eprintln!("{error}");
        }
        std::process::exit(1);
    }
    entrypoint::main(Invocation::from_env(), Host::standalone())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sandbox_helper() -> Option<Result<(), grapt_sandbox::SandboxError>> {
    let arguments = std::env::args_os()
        .skip(1)
        .map(|argument| argument.into_string().ok())
        .collect::<Option<Vec<_>>>()?;
    #[cfg(target_os = "linux")]
    return grapt_sandbox::Bwrap::inner_main(&arguments);
    #[cfg(target_os = "macos")]
    return grapt_sandbox::Seatbelt::inner_main(&arguments);
}
