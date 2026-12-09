//! An idle service's main thread parks between events; it never spins a core.
//!
//! The witness reads the service's main task from /proc: CPU ticks over a quiet
//! window must stay under 5% of one core. A task that stays parked for the whole
//! window makes no new context switches, so switches alone prove nothing; the
//! CPU bound is the invariant.
#![cfg(target_os = "linux")]
use super::*;

/// One core's quiet window, and the share of it an idle service may use.
const WINDOW: Duration = Duration::from_secs(5);
/// Linux reports task times in USER_HZ, which is 100 on every supported target.
const TICKS_PER_SECOND: u64 = 100;
const IDLE_PERCENT: u64 = 5;

/// User plus system ticks of the process main task.
fn main_task(pid: u32) -> u64 {
    let task = format!("/proc/{pid}/task/{pid}");
    let stat = fs::read_to_string(format!("{task}/stat"))
        .unwrap_or_else(|error| panic!("main task stat unreadable: {error}"));
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.split_whitespace().collect())
        .unwrap_or_default();
    let field = |index: usize| -> u64 {
        fields
            .get(index)
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("main task stat field {index} missing: {stat}"))
    };
    // After the command name: state is 0, so utime (14) is 11 and stime (15) 12.
    field(11) + field(12)
}

fn assert_main_thread_parks(child: &process_fixture::ManagedChild, state: &str) {
    let pid = child.id();
    let before = main_task(pid);
    thread::sleep(WINDOW);
    let used = main_task(pid).saturating_sub(before);
    let window = WINDOW.as_secs() * TICKS_PER_SECOND;
    assert!(
        used < window * IDLE_PERCENT / 100,
        "{state}: the idle main thread used {used} of {window} ticks in {WINDOW:?}"
    );
}

#[test]
fn an_idle_service_main_thread_parks() -> TestResult {
    let _journey = process_journey_custody();
    let root = root("idle-cpu-plain");
    let _root_cleanup = super::super::terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 90_000);
    let provider = ProviderFixture::start(Vec::new());
    let mut child = process_fixture::spawn_controlled(&root, provider.address);
    let _address = await_ready(&root, &mut child);
    assert_main_thread_parks(&child, "no sessions");
    child.stop_cleanly(&root).map_err(Into::into)
}
