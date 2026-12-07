//! A store root can hold names this store never wrote: a FIFO or device in
//! an object's place, a directory where an object belongs, or a forged record
//! that wins a publication race. Each is refused, never served or blocked on.

use grapt_store::artifact::ArtifactStore;

use super::identity_and_integrity::find_object;
use super::{bound, capture, store, ArtifactKind, Scratch, Sensitivity};

/// Plant FIFOs at `paths`, then require `read` to answer within five seconds.
/// A read blocked opening one is released by opening its write end.
#[cfg(unix)]
fn answers_beside_fifos<T: Send + 'static>(
    paths: &[std::path::PathBuf],
    read: impl FnOnce() -> T + Send + 'static,
) -> T {
    for path in paths {
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(path));
        let _ = std::fs::remove_file(path);
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.is_ok_and(|status| status.success()), "mkfifo {path:?}");
    }
    let (sent, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || sent.send(read()));
    answer
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or_else(|_| {
            for path in paths {
                let _ = std::fs::OpenOptions::new().write(true).open(path);
            }
            panic!("the store blocked opening a FIFO planted in its root")
        })
}

#[cfg(unix)]
#[test]
fn fifos_planted_in_a_store_root_are_refused_without_blocking() {
    use super::{budget, identity_and_integrity::find_meta};
    use grapt_store::artifact::{FetchError, StatError};
    let scratch = Scratch::new("fifos");
    let store = store(&scratch, 1);
    let record = capture(&store, b"record behind a fifo", 4096);
    let object = capture(&store, b"object behind a fifo", 4096);
    let planted = [
        find_meta(&scratch.0, record.reference().id().as_str()),
        find_object(&scratch.0, object.reference().id().as_str()),
    ];
    let (record, object) = (record.reference().id().clone(), object.reference().clone());
    let (stat, fetched) = answers_beside_fifos(&planted, move || {
        let stat = store.stat(&record).map(|_| ());
        (stat, store.fetch(&object, 0, budget(4096)).map(|_| ()))
    });
    assert_eq!(stat, Err(StatError::Unavailable));
    assert_eq!(fetched, Err(FetchError::Unavailable));
}

/// Forges the record in the window after the capture finds its name free and
/// before it renames its own there: the first clock read after the object
/// sync, which opens the metadata sync span.
#[derive(Debug)]
struct ForgeAfterLookup(std::path::PathBuf, std::sync::atomic::AtomicBool);

impl grapt_types::timing::TimingObserver for ForgeAfterLookup {
    fn now(&self) -> grapt_types::Timestamp {
        if self.1.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = std::fs::create_dir_all(self.0.parent().unwrap_or(&self.0));
            let _ = std::fs::write(&self.0, "v1\nforged\n");
        }
        grapt_types::Timestamp::from_millis(0)
    }

    fn record(&self, sample: grapt_types::timing::TimingSample) {
        let synced = sample.stage == grapt_types::timing::TimingStage::ArtifactObjectSync;
        self.1.fetch_or(synced, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn a_name_taken_before_or_during_publication_refuses_the_capture() {
    use super::identity_and_integrity::find_meta;
    use grapt_types::timing::{TimingClass, TimingContext, TimingScope};
    // The same bytes have the same identity in every store.
    let first = Scratch::new("occupied-source");
    let identity = capture(&store(&first, 1), b"occupied name", 4096);
    let id = identity.reference().id().as_str();
    for forge in [false, true] {
        let scratch = Scratch::new("occupied");
        let (object, record) = (find_object(&scratch.0, id), find_meta(&scratch.0, id));
        let mut store = store(&scratch, 1);
        if !forge {
            assert!(std::fs::create_dir_all(&object).is_ok());
        } else {
            let observer = std::sync::Arc::new(ForgeAfterLookup(record, false.into()));
            let scope = TimingScope {
                session: None,
                attempt: None,
                class: TimingClass::Other,
            };
            store = store.with_timing(TimingContext { observer, scope });
        }
        let captured = store.capture(
            b"occupied name".as_slice(),
            bound(4096, 64),
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        );
        assert!(captured.is_err(), "forged={forge}: {captured:?}");
        assert!(store.stat(identity.reference().id()).is_err());
        let left = std::fs::read_dir(scratch.0.join("tmp")).map(Iterator::count);
        // A refused capture removes its temporary.
        assert_eq!(left.ok(), Some(0));
    }
}
