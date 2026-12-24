//! Deleting a Session erases its text from every file, and only its own.
use grapt_session::{
    create_session, delete_session, finish_erasure, fork_session, Owing, SessionLifecycleError,
    SessionListProjector, SessionSeed, SessionStore,
};
use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, Sensitivity,
};
use grapt_store::purge::NamedDigests;
use grapt_store::{AggregateId, AppendInput, ElectionError, EventStore, WriteError};
use grapt_types::{
    ArtifactId, ClockAuthority, DeterministicAuthorities, EventVersion, IdAuthority, IdToken,
    ProjectId, PromptCacheTtl, SessionId, SessionLaunch, Timestamp,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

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
        capture(&self.artifacts, text)
    }

    /// Let every capture made so far grow old enough to be reclaimed.
    fn later(&self) {
        self.sources.now.fetch_add(60_000, Ordering::SeqCst);
    }

    fn stands(&self, artifact: &str) -> TestResult<bool> {
        let id = ArtifactId::new(artifact).ok_or("artifact id")?;
        Ok(self.artifacts.stat(&id).is_ok())
    }

    fn delete(&mut self, session: &SessionId) -> Result<(), SessionLifecycleError> {
        self.delete_with(session, NamedDigests::new())
    }

    fn delete_with(
        &mut self,
        session: &SessionId,
        derived: NamedDigests,
    ) -> Result<(), SessionLifecycleError> {
        let authorities = DeterministicAuthorities::new(&*self.sources, &*self.sources);
        delete_session(
            &mut self.store,
            &self.artifacts,
            &authorities,
            session,
            derived,
        )?;
        Ok(())
    }

    fn finish(&mut self) -> Result<Owing, SessionLifecycleError> {
        finish_erasure(&mut self.store, &self.artifacts, |_| Ok(true))
    }

    /// Each surviving event's place in the table, which list cursors record.
    fn places(&self) -> TestResult<Vec<(i64, String)>> {
        let sql = "SELECT rowid, id FROM event WHERE type<>'session.deleted.2' ORDER BY rowid";
        let mut statement = self.store.connection().prepare(sql)?;
        let places = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(places.collect::<Result<_, _>>()?)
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

fn capture(artifacts: &FilesystemArtifactStore, text: &str) -> TestResult<String> {
    let bound = CaptureBound::new(1 << 20, 4096).ok_or("bound")?;
    let kind = ArtifactKind::CapturedOutput;
    let captured = artifacts.capture(text.as_bytes(), bound, kind, Sensitivity::Ordinary)?;
    Ok(captured.reference().id().as_str().to_owned())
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

    let database = fixture.root.path().join("events.db");
    let backup = "events.db.pre-rust-migration.1700000000000.42.bak";
    std::fs::copy(&database, fixture.root.path().join(backup))?;
    let bystander = fixture.root.path().join("events.db.bak");
    std::fs::write(&bystander, "someone else's")?;
    fixture.later();

    let reader = rusqlite::Connection::open(&database)?;
    reader.execute_batch("BEGIN; SELECT * FROM event LIMIT 1")?;
    fixture.delete(&doomed)?;
    let places = fixture.places()?;
    assert_eq!(fixture.finish()?, Owing::Rows);
    assert!(!files_holding(fixture.root.path(), "ZQ-")?.is_empty());
    reader.execute_batch("COMMIT")?;
    // Whatever process comes next finishes it.
    fixture.store = EventStore::open(&database, "erasure")?;
    assert_eq!(fixture.finish()?, Owing::Nothing);
    let held = files_holding(fixture.root.path(), "ZQ-")?;
    assert_eq!(held, Vec::<PathBuf>::new());
    assert_eq!(fixture.places()?, places);
    assert!(bystander.exists() && fixture.artifacts.owed()?.is_empty());

    let late = AggregateId::Session(doomed.clone());
    assert!(matches!(
        fixture.store.elect_writer(&late),
        Err(WriteError::Election(ElectionError::Retired { .. }))
    ));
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

/// A subagent, or a fork that has not run, takes its prompt-cache lifetime from
/// its parent's pin or launch, so both stay readable until the last child goes.
#[test]
fn a_deleted_parent_still_chooses_its_childs_cache_lifetime() -> TestResult {
    for (forked, pinned) in [(false, false), (false, true), (true, false)] {
        let mut fixture = Fixture::new()?;
        let project = ProjectId::new("prj_erase").ok_or("project")?;
        let seed = SessionSeed::new(project, "/work/erase", "ZQ-title")?;
        let sources = Arc::clone(&fixture.sources);
        let authorities = DeterministicAuthorities::new(&*sources, &*sources);
        let launched = seed.clone().with_launch(SessionLaunch::Headless);
        let mut list = SessionListProjector;
        let parent = create_session(
            &mut fixture.store,
            &authorities,
            &launched,
            &mut [&mut list],
        )?
        .session;
        if pinned {
            let pin = json!({"sessionID": parent.as_str(), "ttl": "5m"});
            fixture.append(&parent, "session.prompt-cache.pinned", 1, &pin)?;
        }
        let child = if forked {
            fork_session(&mut fixture.store, &authorities, &parent, &mut [])?.session
        } else {
            let seed = seed.with_parent(parent.clone());
            create_session(&mut fixture.store, &authorities, &seed, &mut [&mut list])?.session
        };

        fixture.delete(&parent)?;
        let sessions = SessionStore::over(&fixture.store);
        let own = sessions.record(&child)?;
        assert_eq!((own.launch, own.prompt_cache_ttl), (None, None));
        let above = sessions.ancestor(own.parent.as_ref().ok_or("parent")?)?;
        assert_eq!(above.launch, Some(SessionLaunch::Headless));
        let expected = pinned.then_some(PromptCacheTtl::FiveMinutes);
        assert_eq!(above.prompt_cache_ttl, expected);

        fixture.delete(&child)?;
        for session in [&parent, &child] {
            assert_eq!(fixture.kinds(session)?, ["session.deleted.2"]);
        }
    }
    Ok(())
}

/// A capture is published before the event naming it, so the file stays while
/// another Session's work may still commit one, however old it gets.
#[test]
fn output_another_session_is_still_saving_outlives_the_deletion() -> TestResult {
    for saved in [true, false] {
        let mut fixture = Fixture::new()?;
        let doomed = fixture.session("doomed")?;
        let other = fixture.session("other")?;
        let output = capture(&fixture.artifacts.for_session(&doomed), "ZQ-output")?;
        fixture.append(&doomed, "session.tool.terminal", 1, &json!({"id": output}))?;
        let running = fixture.artifacts.for_session(&other);
        assert_eq!(capture(&running, "ZQ-output")?, output);
        fixture.later();
        // The interruption that precedes a deletion is newer than the capture.
        fixture.append(
            &doomed,
            "session.content.appended",
            1,
            &json!({"text": "x"}),
        )?;

        fixture.delete(&doomed)?;
        assert_eq!(fixture.finish()?, Owing::Files);
        assert!(fixture.stands(&output)?);
        if saved {
            fixture.append(&other, "session.tool.terminal", 1, &json!({"id": output}))?;
        }
        drop(running);
        // Until the work is long over, the event naming it may be queued.
        let owing = if saved { Owing::Nothing } else { Owing::Files };
        assert_eq!(fixture.finish()?, owing);
        fixture.later();
        assert_eq!(fixture.finish()?, Owing::Nothing);
        assert_eq!(fixture.stands(&output)?, saved);
    }
    Ok(())
}

/// Until it commits, a deletion must take nothing: not what the rows name, nor
/// what only its record knows of, nor what it would clear for everyone.
#[test]
fn an_abandoned_deletion_loses_nothing() -> TestResult {
    let mut fixture = Fixture::new()?;
    let session = fixture.session("kept")?;
    let output = fixture.capture("output")?;
    fixture.append(&session, "session.tool.terminal", 1, &json!({"id": output}))?;
    let undo = fixture.capture(r#"{"files":[]}"#)?;
    let derived = NamedDigests::from([undo.clone()]);
    let beside = |name: &str| fixture.root.path().join(name);
    let (database, journal) = (beside("events.db"), beside("restore.json"));
    let backup = beside("events.db.pre-rust-migration.1700000000000.42.bak");
    std::fs::copy(&database, &backup)?;
    std::fs::write(&journal, json!({"checkpoint": undo}).to_string())?;
    fixture.later();
    let finish = |fixture: &mut Fixture| {
        finish_erasure(&mut fixture.store, &fixture.artifacts, |gone| {
            if gone.contains(&undo) {
                std::fs::remove_file(&journal)?;
            }
            Ok(true)
        })
    };

    // The commit fails after everything the deletion does before it. A reader
    // stays, which a rewrite of the database would have to wait for.
    let other = rusqlite::Connection::open(&database)?;
    other.execute_batch(
        "CREATE TABLE pin(id REFERENCES session_list_projection(session_id)
           DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO pin SELECT session_id FROM session_list_projection;
         BEGIN; SELECT * FROM pin;",
    )?;
    for readable in [true, false] {
        let failed = fixture.delete_with(&session, derived.clone());
        assert!(failed.is_err());
        let owed = fixture.root.path().join("artifacts/owed");
        let records = std::fs::read_dir(&owed)?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(records.len(), 2);
        if !readable {
            for record in records {
                std::fs::write(record.path(), &undo)?;
            }
            let refused = finish(&mut fixture);
            assert!(matches!(
                refused,
                Err(SessionLifecycleError::UnreadableRecord)
            ));
        }
        assert_eq!(finish(&mut fixture)?, Owing::Nothing);
        assert!(fixture.artifacts.owed()?.is_empty());
        assert!(SessionStore::over(&fixture.store).exists(&session)?);
        assert!(fixture.stands(&output)? && fixture.stands(&undo)?);
        assert!(journal.exists() && backup.exists());
    }

    other.execute_batch("COMMIT; DROP TABLE pin;")?;
    fixture.delete_with(&session, derived.clone())?;
    assert_eq!(finish(&mut fixture)?, Owing::Nothing);
    assert!(!fixture.stands(&output)? && !fixture.stands(&undo)?);
    assert!(!journal.exists() && !backup.exists());
    Ok(())
}

/// SQLite can leave a copy of a deleted row in the unused space of a page it
/// rebalanced, only for some layouts, so this tries many.
#[test]
fn no_layout_of_deleted_rows_leaves_bytes_behind() -> TestResult {
    let mut fixture = Fixture::new()?;
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state >> 33).map(|value| value % below)
    };
    for round in 0..24 {
        let mark = format!("ZQ{round}-");
        let sessions = [(); 4].map(|()| fixture.session(&mark));
        let sessions = sessions.into_iter().collect::<TestResult<Vec<_>>>()?;
        for _ in 0..30 {
            let session = sessions.get(random(4)?).ok_or("session")?;
            let row = json!({"text": mark.repeat(1 + random(1_400)? / mark.len())});
            fixture.append(session, "session.content.appended", 1, &row)?;
        }
        for session in &sessions {
            fixture.delete(session)?;
        }
        assert_eq!(fixture.finish()?, Owing::Nothing);
        let held = files_holding(fixture.root.path(), &mark)?;
        assert_eq!(held, Vec::<PathBuf>::new(), "round {round}");
    }
    Ok(())
}
