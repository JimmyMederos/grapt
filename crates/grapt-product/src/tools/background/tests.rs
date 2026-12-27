//! What a Session is told of a background command's end keeps every value of
//! a configured credential variable private, and says where one was.
use super::*;
use crate::process_control::{Attended, Patience, ShellOwners};
use crate::tools::effects::ShellWaitError;
use grapt_runtime::ToolCancellation;
use grapt_types::ToolCallId;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A variable every test run has. Its value looks like no credential, so only
/// naming it as one keeps it private.
const CREDENTIAL: &str = "CARGO_MANIFEST_DIR";

/// The end of a background command that showed `stdout` and then `failure`.
async fn end(
    stdout: &str,
    failure: ShellWorkFailure,
) -> Result<ShellEnd, Box<dyn std::error::Error>> {
    let credentials = vec![CREDENTIAL.to_owned()];
    let (_cancel, cancellation) = ToolCancellation::channel();
    let call = ToolCallId::new("call_one".to_owned()).ok_or("call")?;
    let owners = ShellOwners::default();
    let started = owners
        .run_detachable(
            ("ses_one".parse()?, call, None),
            cancellation,
            Patience::None,
            (std::future::ready(()), || ()),
            |_| async move { Err::<ShellOutcome, _>(failure) },
        )
        .await?;
    let Attended::Detached(command) = started else {
        return Err("the command ended with its call".into());
    };
    let live = Arc::new(Live::new(&credentials));
    live.stdout(stdout.as_bytes());
    let root = tempfile::tempdir()?;
    let clock = Box::new(grapt_store::SystemClock);
    let artifacts = FilesystemArtifactStore::open(root.path(), b"background-end".to_vec(), clock)?;
    let environment = Arc::new(Environment::parent()?);
    let began = Instant::now();
    let end = ended(
        command,
        live,
        environment,
        began,
        credentials,
        Arc::new(artifacts),
        BackgroundLifetime::interactive(),
    );
    Ok(end.await)
}

/// Every failure here that shows what the operating system said, `detail`.
fn told(detail: &str) -> Vec<ShellWorkFailure> {
    let said = || std::io::Error::other(detail.to_owned());
    vec![
        ShellWorkFailure::Wait(ShellWaitError::Observe(said())),
        #[cfg(any(windows, target_os = "linux"))]
        ShellWorkFailure::Helper(said()),
    ]
}

#[tokio::test]
async fn a_configured_credential_never_reaches_the_record_of_an_end() -> TestResult {
    let secret = std::env::var(CREDENTIAL)?;
    let task = OperationId::new("op_one").ok_or("task")?;
    let credentials = [CREDENTIAL.to_owned()];
    // Cut in the middle of the value, too.
    for before in ["deploy", &"x".repeat(COMMAND_CHARS - 5)] {
        let command = command_line(&format!("{before} {secret} && true"), &credentials);
        assert!(command.starts_with(before), "{command}");
        assert!(!command.contains(&secret[..4]), "{command}");
    }

    // What its cleanup kept in doubt keeps its exit and its own notices.
    let captured = ShellWorkFailure::Captured {
        exit: ShellExit::Code(3),
        notices: vec![format!("left {secret} behind")],
        output: format!("built with {secret}"),
    };
    let ended = end(&format!("built with {secret}"), captured).await?;
    assert_eq!(ended.exit, ShellExit::Code(3));
    assert_eq!(ended.notices.len(), 1, "{ended:?}");
    assert!(ended.notices[0].ends_with(" behind"), "{ended:?}");
    assert!(ended.stdout.starts_with("built with "), "{ended:?}");
    assert!(!ended.text(&task, "make").contains(&secret), "{ended:?}");

    for failure in told(&format!("no answer at {secret}")) {
        let text = end("", failure).await?.text(&task, "make");
        assert!(
            text.contains("no answer at ") && !text.contains(&secret),
            "{text}"
        );
    }
    Ok(())
}

/// Output may stop in the middle of a private value. That part is masked like
/// the whole, not left out unsaid.
#[tokio::test]
async fn an_end_marks_last_bytes_that_began_like_a_credential() -> TestResult {
    let secret = std::env::var(CREDENTIAL)?;
    let last = &secret[..secret.len() / 2];
    for failure in told("no answer") {
        let ended = end(&format!("wrote {last}"), failure).await?;
        assert_eq!(ended.stdout, "wrote [private]");
    }
    Ok(())
}
