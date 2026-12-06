//! A store root can hold names this store never wrote: a FIFO or device in
//! an object's place, or a directory where an object belongs. Each must be
//! refused promptly, never opened as if it were an artifact.

use grapt_artifact::ArtifactStore;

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
    use grapt_artifact::{FetchError, StatError};
    let scratch = Scratch::new("fifos");
    let store = store(&scratch, 1);
    let record = capture(&store, b"record behind a fifo", 4096);
    let object = capture(&store, b"object behind a fifo", 4096);
    // A name of another store's shape is never looked up at all.
    let foreign = grapt_types::ArtifactId::new("art_planted");
    let foreign = foreign.unwrap_or_else(|| panic!("a foreign identity must construct"));
    let planted = [
        find_meta(&scratch.0, record.reference().id().as_str()),
        find_object(&scratch.0, object.reference().id().as_str()),
        find_meta(&scratch.0, foreign.as_str()),
    ];
    let (record, object) = (record.reference().id().clone(), object.reference().clone());
    let (stat, fetched, absent) = answers_beside_fifos(&planted, move || {
        (
            store.stat(&record).map(|_| ()),
            store.fetch(&object, 0, budget(4096)).map(|_| ()),
            store.stat(&foreign).map(|_| ()),
        )
    });
    assert_eq!(stat, Err(StatError::Unavailable));
    assert_eq!(fetched, Err(FetchError::Unavailable));
    assert_eq!(absent, Err(StatError::Unavailable));
}

#[test]
fn a_directory_at_an_object_or_record_name_refuses_the_capture() {
    use super::identity_and_integrity::find_meta;
    // The same bytes have the same identity in every store, so the first store
    // names the object and record the others must publish.
    let first = Scratch::new("occupied-source");
    let identity = capture(&store(&first, 1), b"occupied name", 4096);
    let id = identity.reference().id().as_str();
    type Name = fn(&std::path::Path, &str) -> std::path::PathBuf;
    for (label, occupy) in [("object", find_object as Name), ("record", find_meta)] {
        let scratch = Scratch::new(label);
        let store = store(&scratch, 1);
        assert!(std::fs::create_dir_all(occupy(&scratch.0, id)).is_ok());
        let captured = store.capture(
            b"occupied name".as_slice(),
            bound(4096, 64),
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        );
        assert!(
            captured.is_err(),
            "a directory at the {label}: {captured:?}"
        );
        let left = std::fs::read_dir(scratch.0.join("tmp")).map(Iterator::count);
        assert_eq!(
            left.ok(),
            Some(0),
            "a refused capture must remove its temporary"
        );
    }
}
