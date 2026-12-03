//! The `grapt-tui` executable: its launch arguments go to the library unchanged.

fn main() -> std::process::ExitCode {
    grapt_tui::run_with_arguments(std::env::args_os().skip(1))
}
