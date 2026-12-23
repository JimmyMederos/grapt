//! Deleting a Session erases its text from every file, and only its own.
use grapt_session::{
    create_session, delete_session, fork_session, SessionLifecycleError, SessionListProjector,
    SessionSeed, SessionStore,
};
use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, ReclaimError, Sensitivity,
};
use grapt_store::gateway::{GatewayConfig, StoreGateway};
use grapt_store::{AggregateId, AppendInput, ElectionError, EventStore, WriteError};
use grapt_types::{
    ArtifactId, ClockAuthority, DeterministicAuthorities, EventVersion, IdAuthority, IdToken,
    ProjectId, SessionId, Timestamp,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Default)]
struct Sources {
    ids: AtomicU64,
    now: AtomicI64,
}

impl ClockAuthority for Sources {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.now.load(Ordering::SeqCst))
    }
}
impl IdAuthority for Sources {
    fn mint(&self) -> IdToken {
        IdToken::new(format!("erase{}", self.ids.fetch_add(1, Ordering::SeqCst)))
            .unwrap_or_else(|| panic!("fixture identity refused"))
    }
}

#[derive(Debug)]
struct Clock(Arc<Sources>);
impl ClockAuthority for Clock {
    fn now(&self) -> Timestamp {
        self.0.now()
    }
}

struct Fixture {
    root: tempfile::TempDir,
    store: EventStore,
    artifacts: FilesystemArtifactStore,
    sources: Arc<Sources>,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let sources = Arc::new(Sources::default());
        sources.now.store(1_000, Ordering::SeqCst);
        let clock = Box::new(Clock(Arc::clone(&sources)));
        Ok(Self {
            store: EventStore::open(&root.path().join("events.db"), "erasure")?,
            artifacts: FilesystemArtifactStore::open(root.path().join("artifacts"), b"k", clock)?,
            sources,
            root,
        })
    }

    fn session(&mut self, title: &str) -> TestResult<SessionId> {
        let project = ProjectId::new("prj_erase").ok_or("project")?;
        Ok(create_session(
            &mut self.store,
            &DeterministicAuthorities::new(&*self.sources, &*self.sources),
            &SessionSeed::new(project, "/work/erase", title)?,
            &mut [&mut SessionListProjector],
        )?
        .session)
    }

    fn append(
        &mut self,
        session: &SessionId,
        kind: &str,
        version: u32,
        data: &Value,
    ) -> TestResult {
        let aggregate = AggregateId::Session(session.clone());
        let writer = self.store.fencing_token(&aggregate)?;
        let id = format!("evt_{}", self.sources.mint().as_str()).parse()?;
        let input = AppendInput {
            id: &id,
            aggregate,
            writer,
            kind_name: kind,
            version: EventVersion::new(version).ok_or("version")?,
            created_ms: self.sources.now().as_millis(),
            data,
        };
        self.store.append(input, &mut [])?.1.discard();
        Ok(())
    }

    fn capture(&self, text: &str) -> TestResult<String> {
        let bound = CaptureBound::new(1 << 20, 4096).ok_or("bound")?;
        let kind = ArtifactKind::CapturedOutput;
        let captured =
            self.artifacts
                .capture(text.as_bytes(), bound, kind, Sensitivity::Ordinary)?;
        Ok(captured.reference().id().as_str().to_owned())
    }

    fn stands(&self, artifact: &str) -> TestResult<bool> {
        let id = ArtifactId::new(artifact).ok_or("artifact id")?;
        Ok(self.artifacts.stat(&id).is_ok())
    }

    fn delete(&mut self, session: &SessionId) -> Result<(), SessionLifecycleError> {
        let authorities = DeterministicAuthorities::new(&*self.sources, &*self.sources);
        delete_session(&mut self.store, &self.artifacts, &authorities, session).map(|_| ())
    }

    /// The event kinds still stored for `session`, oldest first.
    fn kinds(&self, session: &SessionId) -> TestResult<Vec<String>> {
        let mut statement = self.store.connection().prepare(
            "SELECT type FROM event WHERE aggregate_family='session' AND aggregate_id=?1
             ORDER BY seq",
        )?;
        let kinds = statement.query_map([session.as_str()], |row| row.get(0))?;
        Ok(kinds.collect::<Result<_, _>>()?)
    }
}

/// Every file under `root` whose bytes hold `text`.
fn files_holding(root: &Path, text: &str) -> TestResult<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if std::fs::read(&path)?
                .windows(text.len())
                .any(|run| run == text.as_bytes())
            {
                found.push(path);
            }
        }
    }
    Ok(found)
}

#[test]
fn a_deleted_session_leaves_no_bytes_once_the_last_reader_lets_go() -> TestResult {
    let mut fixture = Fixture::new()?;
    let doomed = fixture.session("ZQ-title")?;
    let kept = fixture.session("neighbour")?;
    // Interleaved rows of every size, overflow pages included, so the deletion
    // rebalances pages the two Sessions share.
    for row in 0..400_usize {
        let size = 1 + (row * 37) % 700 + if row % 40 == 0 { 9_000 } else { 0 };
        let doomed_row = json!({"text": "ZQ-prompt".repeat(size.div_ceil(9))});
        fixture.append(&doomed, "session.content.appended", 1, &doomed_row)?;
        let kept_row = json!({"text": "n".repeat(size)});
        fixture.append(&kept, "session.content.appended", 1, &kept_row)?;
    }
    let shared = fixture.capture("the same output twice")?;
    let nested = fixture.capture("ZQ-attachment")?;
    let output = fixture.capture(&json!({"value":"ZQ-output","artifacts":[nested]}).to_string())?;
    // The neighbour can undo a patch through files only its manifest names.
    let undone = fixture.capture("a file both sessions read")?;
    let manifest = fixture.capture(&json!({"files":[undone]}).to_string())?;
    let named = json!({"artifacts":[shared, output, undone]});
    fixture.append(&doomed, "session.tool.terminal", 1, &named)?;
    fixture.append(&kept, "session.tool.terminal", 1, &json!({"id": shared}))?;
    fixture.append(&kept, "session.patch.receipt", 1, &json!({"id": manifest}))?;
    let kept_before = fixture.kinds(&kept)?;

    let Fixture {
        root,
        store,
        artifacts,
        sources,
    } = fixture;
    let owner = StoreGateway::start(store, GatewayConfig::default())?;
    let gateway = owner.handle();
    let reader = rusqlite::Connection::open(root.path().join("events.db"))?;
    reader.execute_batch("BEGIN; SELECT * FROM event LIMIT 1")?;
    let (target, erasing) = (doomed.clone(), artifacts.shared_clone());
    let authority = Arc::clone(&sources);
    gateway.exclusive_blocking(move |store| {
        let authorities = DeterministicAuthorities::new(&*authority, &*authority);
        delete_session(store, &erasing, &authorities, &target).map_err(|error| error.to_string())
    })??;
    assert!(!files_holding(root.path(), "ZQ-")?.is_empty());
    assert!(!gateway.scrub_wal_blocking(Duration::from_millis(100)));
    reader.execute_batch("COMMIT")?;
    assert!(gateway.scrub_wal_blocking(Duration::from_secs(20)));
    assert_eq!(files_holding(root.path(), "ZQ-")?, Vec::<PathBuf>::new());

    let late = AggregateId::Session(doomed.clone());
    let elected = gateway.exclusive_blocking(move |store| store.elect_writer(&late).map(|_| ()))?;
    assert!(matches!(
        elected,
        Err(WriteError::Election(ElectionError::Retired { .. }))
    ));
    drop((gateway, owner));
    let store = EventStore::open(&root.path().join("events.db"), "erasure")?;
    let fixture = Fixture {
        root,
        store,
        artifacts,
        sources,
    };
    assert_eq!(fixture.kinds(&doomed)?, ["session.deleted.2"]);
    assert_eq!(fixture.kinds(&kept)?, kept_before);
    for artifact in [&shared, &manifest, &undone] {
        assert!(fixture.stands(artifact)?, "the neighbour lost {artifact}");
    }
    for artifact in [&nested, &output] {
        assert!(
            !fixture.stands(artifact)?,
            "{artifact} outlived its session"
        );
    }
    Ok(())
}

#[test]
fn what_a_fork_reads_from_its_parent_stays_until_the_last_fork_goes() -> TestResult {
    let mut fixture = Fixture::new()?;
    let parent = fixture.session("ZQ-title")?;
    let compacted = json!({"sessionID":parent.as_str(),"reason":"auto","text":"ZQ-summary",
        "recent":"ZQ-recent"});
    let preset = json!({"sessionID":parent.as_str(),"preset":"read-only"});
    fixture.append(&parent, "session.preset.selected", 1, &preset)?;
    fixture.append(&parent, "session.compaction.ended", 1, &compacted)?;
    let authorities = DeterministicAuthorities::new(&*fixture.sources, &*fixture.sources);
    let mut fork = |of: &SessionId| fork_session(&mut fixture.store, &authorities, of, &mut []);
    let child = fork(&parent)?.session;
    let grandchild = fork(&child)?.session;
    fixture.append(&parent, "session.compaction.ended", 1, &compacted)?;

    fixture.delete(&parent)?;
    let limits = ["session.created.1", "session.preset.selected.1"];
    let inherited = [
        &limits[..],
        &["session.compaction.ended.1", "session.deleted.2"],
    ]
    .concat();
    assert_eq!(fixture.kinds(&parent)?, inherited);
    let text: i64 = fixture.store.connection().query_row(
        "SELECT COUNT(*) FROM event WHERE aggregate_id=?1 AND data LIKE '%ZQ-%'",
        [parent.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(text, 0, "a retained row still holds conversation");
    let sessions = SessionStore::over(&fixture.store);
    assert!(sessions.record(&parent).is_err());
    let limit = sessions.ancestor(&parent)?;
    assert_eq!(
        (limit.title.as_str(), limit.preset.as_deref()),
        ("", Some("read-only"))
    );
    assert_eq!(limit.placement, sessions.record(&child)?.placement);

    fixture.delete(&child)?;
    assert_eq!(fixture.kinds(&parent)?, inherited);
    let forked = [&["session.forked.2"], &limits[..], &["session.deleted.2"]].concat();
    assert_eq!(fixture.kinds(&child)?, forked);
    fixture.delete(&grandchild)?;
    for session in [&parent, &child, &grandchild] {
        assert_eq!(fixture.kinds(session)?, ["session.deleted.2"]);
    }
    Ok(())
}

/// A capture is published before the event naming it. Taking the file then
/// would break the other Session's result, and keeping it would leave the
/// deleted text behind, so the deletion waits.
#[test]
fn output_another_session_is_still_saving_defers_the_deletion() -> TestResult {
    let mut fixture = Fixture::new()?;
    let doomed = fixture.session("doomed")?;
    let output = fixture.capture("ZQ-output")?;
    fixture.append(&doomed, "session.tool.terminal", 1, &json!({"id": output}))?;
    fixture.sources.now.store(5_000, Ordering::SeqCst);
    assert_eq!(fixture.capture("ZQ-output")?, output);

    assert!(matches!(
        fixture.delete(&doomed),
        Err(SessionLifecycleError::Reclaim(ReclaimError::InUse))
    ));
    assert!(SessionStore::over(&fixture.store).exists(&doomed)? && fixture.stands(&output)?);
    fixture.sources.now.store(60_000, Ordering::SeqCst);
    fixture.delete(&doomed)?;
    assert!(!fixture.stands(&output)?);
    Ok(())
}
