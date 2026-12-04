use super::dispatch_helper;
use std::ffi::OsString;

fn dispatch(args: &[&str]) -> Option<i32> {
    dispatch_helper(&args.iter().map(OsString::from).collect::<Vec<_>>())
}

#[test]
fn ordinary_commands_are_no_helper() {
    assert_eq!(dispatch(&[]), None);
    assert_eq!(dispatch(&["serve"]), None);
    assert_eq!(dispatch(&["--help"]), None);
    assert_eq!(dispatch(&["--version"]), None);
}

#[test]
fn the_external_host_probe_answers_before_any_guard() {
    assert_eq!(dispatch(&["--external-host-capabilities"]), Some(0));
    assert_eq!(
        dispatch(&["--external-host-capabilities", "extra"]),
        Some(2)
    );
}

#[cfg(unix)]
#[test]
fn arguments_that_are_not_unicode_are_left_to_the_caller() {
    use std::os::unix::ffi::OsStringExt;
    let raw = [OsString::from_vec(vec![0xff, 0xfe])];
    assert_eq!(dispatch_helper(&raw), None);
}
