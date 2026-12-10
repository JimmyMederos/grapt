use std::ffi::OsStr;

use super::{entry, Entry};

fn route(program: &str, first: &str) -> Entry {
    entry(OsStr::new(program), Some(OsStr::new(first)))
}

#[test]
fn the_bundled_stateengine_and_server_routing_match() {
    for first in ["usage", "startup", "serve", "--external-host-capabilities"] {
        assert_eq!(route("se", first), Entry::CommandLine, "se {first}");
        assert_eq!(route("bin/se", first), Entry::CommandLine, "se {first}");
    }
    if cfg!(windows) {
        assert_eq!(route(r"bin\SE.EXE", "usage"), Entry::CommandLine);
        assert_eq!(route(r"bin\Grapt-Server.exe", "anything"), Entry::Server);
    }
    for (prog, arg, want) in [
        ("grapt", "usage", Entry::Server),
        ("grapt", "startup", Entry::Server),
        ("grapt", "serve", Entry::Server),
        ("grapt-server", "anything", Entry::Server),
        ("secode-server", "anything", Entry::Server),
        ("grapt", "--external-host-capabilities", Entry::Helpers),
        ("grapt", "run", Entry::Helpers),
    ] {
        assert_eq!(route(prog, arg), want, "{prog} {arg}");
    }
    assert_eq!(entry(OsStr::new("grapt"), None), Entry::Helpers);
}
