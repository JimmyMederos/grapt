use grapt_cli::entrypoint::{self, Invocation};
use grapt_cli::Host;

fn main() {
    entrypoint::main(Invocation::from_env(), Host::standalone())
}
