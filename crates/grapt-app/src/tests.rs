use std::ffi::OsStr;

use super::routes_to_the_server;

fn routes(program: &str, first: &str) -> bool {
    routes_to_the_server(OsStr::new(program), Some(OsStr::new(first)))
}

#[test]
fn the_bundled_stateengine_keeps_verbs_the_server_shares() {
    for verb in ["usage", "startup", "serve"] {
        assert!(!routes("se", verb), "se {verb}");
        assert!(!routes("bin/se", verb), "se {verb}");
        assert!(routes("grapt-app", verb), "grapt-app {verb}");
    }
    if cfg!(windows) {
        assert!(!routes(r"bin\SE.EXE", "usage"));
        assert!(routes(r"bin\Grapt-Server.exe", "anything"));
    }
}

#[test]
fn the_server_is_named_by_its_executable_or_its_verb() {
    assert!(routes("grapt-server", "anything"));
    assert!(routes("secode-server", "anything"));
    assert!(!routes("grapt-app", "run"));
    assert!(!routes_to_the_server(OsStr::new("grapt-app"), None));
}
