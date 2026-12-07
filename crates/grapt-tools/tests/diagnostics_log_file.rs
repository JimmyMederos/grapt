//! Server records, diagnostics and directly built outputs share an installed
//! file, each line whole.
use std::io::ErrorKind;
use std::sync::{atomic::AtomicU64, Arc};
use std::time::Duration;

#[test]
fn concurrent_writers_leave_only_whole_records() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("server.log");
    grapt_tools::diagnostics::install_file(std::fs::File::create(&path)?)?;
    let timing = Arc::new(grapt_tools::diagnostics::LossyOutput::process_log(
        Arc::new(AtomicU64::new(0)),
        "LOSS",
    ));
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let timing = Arc::clone(&timing);
            std::thread::spawn(move || {
                for line in 0..25 {
                    let record = format!("server {writer} {line} {}\n", "x".repeat(512));
                    let _written = grapt_tools::diagnostics::write_record(record.as_bytes());
                    let _offered =
                        grapt_tools::diagnostics::report(format!("diag {writer} {line}"));
                    let _sampled = timing.send(format!("timing {writer} {line}\n"));
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().map_err(|_| "a writer panicked")?;
    }
    let mut text = String::new();
    for _ in 0..200 {
        text = std::fs::read_to_string(&path)?;
        let count = |prefix| text.lines().filter(|line| line.starts_with(prefix)).count();
        if count("diag ") == 100 && count("timing ") == 100 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(text.lines().count(), 300, "{text}");
    assert!(text.lines().all(|line| {
        (line.starts_with("diag ") || line.starts_with("timing ")) && line.split(' ').count() == 3
            || line.starts_with("server ") && line.ends_with(&"x".repeat(512))
    }));
    let again =
        grapt_tools::diagnostics::install_file(std::fs::File::create(path.with_extension("2"))?);
    assert!(again.is_err_and(|error| error.kind() == ErrorKind::AlreadyExists));
    Ok(())
}
