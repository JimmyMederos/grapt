//! What `grapt run` does about an embedded product that is alive but cannot
//! serve its history reads, and about one that died, in the middle of a turn.

use super::*;
use tokio::time::Instant;

/// Past every short budget: a busy read alone was given up on after 26 s.
const HELD: Duration = Duration::from_secs(36);

/// An embedded run that `disturb` acts on while its provider's answer is held,
/// with the file that holds its product's reads: how it ended, and how soon.
fn disturbed(
    label: &str,
    disturb: impl FnOnce(&mut Child, &Path) -> std::io::Result<()>,
) -> std::io::Result<(Option<i32>, String, Duration)> {
    let _custody = process_journey_custody();
    let base = root(label);
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let config = layout.service.join("service.conf");
    let patient = fs::read_to_string(&config)?.replace("head_ms=30000", "head_ms=300000");
    fs::write(config, patient)?;
    let (entered, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let provider = ProviderFixture::start(vec![Script::HeldOutput {
        bytes: 32,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    }]);
    let product = process_fixture::installed_product_binary();
    let hold = base.join("hold-reads");
    let mut run = process_fixture::embedded_run(&layout, provider.address, product.path())
        .args(["--prompt", "long task"])
        .env("GRAPT_TESTKIT_HOLD_READS", &hold)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let _ = entered.wait();
    let disturbed = disturb(&mut run, &hold);
    let began = Instant::now();
    let _ = release.wait();
    let output = run.wait_with_output()?;
    let took = began.elapsed();
    drop(provider);
    process_fixture::cleanup(&base);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    disturbed.map(|()| (output.status.code(), stderr, took))
}

#[test]
fn an_embedded_run_outlasts_reads_its_live_product_cannot_serve() -> std::io::Result<()> {
    let mut ended_early = None;
    let (code, stderr, _) = disturbed("cli-observer-busy", |run, hold| {
        fs::write(hold, b"")?;
        thread::sleep(HELD);
        ended_early = run.try_wait()?;
        fs::remove_file(hold)
    })?;
    assert_eq!((ended_early, code), (None, Some(0)), "{stderr}");
    assert!(stderr.contains("is busy (history-read)"), "{stderr}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_embedded_run_ends_at_once_when_its_product_dies() -> std::io::Result<()> {
    let (code, stderr, took) = disturbed("cli-observer-dead", |run, _| {
        let parent = run.id().to_string();
        let killed = Command::new("pkill")
            .args(["-KILL", "-P", &parent])
            .status()?;
        assert!(killed.success(), "the product was not found: {killed}");
        Ok(())
    })?;
    assert_eq!(code, Some(12), "{stderr}");
    assert!(
        stderr.contains("the embedded service exited with"),
        "{stderr}"
    );
    // A proven exit is not waited out: one refused read, its pause, the report.
    assert!(took < Duration::from_secs(12), "{took:?}");
    Ok(())
}
