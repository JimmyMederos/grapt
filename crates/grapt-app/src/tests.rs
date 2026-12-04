use std::ffi::OsStr;

use super::{entry, Entry};

fn route(program: &str, first: &str) -> Entry {
    entry(OsStr::new(program), Some(OsStr::new(first)))
}

#[test]
fn the_bundled_stateengine_gets_every_verb_and_flag() {
    for first in ["usage", "startup", "serve", "--external-host-capabilities"] {
        assert_eq!(route("se", first), Entry::CommandLine, "se {first}");
        assert_eq!(route("bin/se", first), Entry::CommandLine, "se {first}");
    }
    if cfg!(windows) {
        assert_eq!(route(r"bin\SE.EXE", "usage"), Entry::CommandLine);
        assert_eq!(route(r"bin\Grapt-Server.exe", "anything"), Entry::Server);
    }
}

#[test]
fn the_server_is_named_by_its_executable_or_its_verb() {
    for verb in ["usage", "startup", "serve"] {
        assert_eq!(route("grapt-app", verb), Entry::Server, "grapt-app {verb}");
    }
    assert_eq!(route("grapt-server", "anything"), Entry::Server);
    assert_eq!(route("secode-server", "anything"), Entry::Server);
    assert_eq!(
        route("grapt-app", "--external-host-capabilities"),
        Entry::Helpers
    );
    assert_eq!(route("grapt-app", "run"), Entry::Helpers);
    assert_eq!(entry(OsStr::new("grapt-app"), None), Entry::Helpers);
}
