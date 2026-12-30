use super::*;
use crate::application::test_gateway::TestGateway;
use crate::production::tests::publication;
use crate::test_clock::FixedClock;
use crate::tmp_guard::Dir;
use grapt_extensions::instructions::ScopedInstruction;
use grapt_store::{AggregateId, EventStore};
use grapt_types::{IdToken, Timestamp};
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::sync::atomic::{AtomicU64, Ordering};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

mod override_tests;
mod rules_tests;

#[derive(Debug, Default)]
struct Ids(AtomicU64);
impl IdAuthority for Ids {
    fn mint(&self) -> IdToken {
        IdToken::new(format!("scc{}", self.0.fetch_add(1, Ordering::Relaxed)))
            .unwrap_or_else(|| panic!("fixture ID invalid"))
    }
}
struct Fixture {
    root: Dir,
    effective: EffectiveInstructions,
    inbox: TestGateway,
}
impl Fixture {
    fn new() -> TestResult<Self> {
        let root = Dir::new("scc")?;
        std::fs::create_dir(root.join("project"))?;
        std::fs::create_dir(root.join("project/sub"))?;
        std::fs::create_dir(root.join("config"))?;
        let session: SessionId = "ses_scc_instructions".parse()?;
        let mut store = EventStore::open(&root.join("events.sqlite3"), "scc-instructions")?;
        store.elect_writer(&AggregateId::Session(session.clone()))?;
        InstructionService::ensure_tables(&mut store)?;
        let inbox = TestGateway::start(store)?;
        let effective = EffectiveInstructions {
            roots: InstructionRoots {
                agents: String::new(),
                directory: root.join("project/sub"),
                project: root.join("project"),
                config: root.join("config"),
                skills: SkillsLoad::Loaded(Vec::new()),
                skill_warnings: Vec::new(),
                project_memory: ProjectMemoryLoad::Loaded(None),
            },
            gateway: inbox.gateway(),
            session,
            ids: Arc::new(Ids::default()),
            clock: Arc::new(FixedClock(1_000)),
            interactive: false,
        };
        Ok(Self {
            root,
            effective,
            inbox,
        })
    }
    /// One rule at each scope a Session reads, broadest first.
    fn write_rules(&self) -> std::io::Result<()> {
        std::fs::write(self.root.join("config/AGENTS.md"), "global rule")?;
        std::fs::write(self.root.join("project/AGENTS.md"), "project rule")?;
        std::fs::write(self.root.join("project/sub/AGENTS.md"), "near rule")
    }
    /// Reopen the journal with a fresh service and `writer`.
    fn reopen(&mut self, writer: &str) -> TestResult {
        let mut store = EventStore::open(&self.root.join("events.sqlite3"), writer)?;
        store.elect_writer(&AggregateId::Session(self.effective.session.clone()))?;
        self.inbox = TestGateway::start(store)?;
        self.effective.gateway = self.inbox.gateway();
        Ok(())
    }
    /// Record what an earlier or later Grapt would have.
    fn record(
        &self,
        event: &'static str,
        created_ms: i64,
        observations: Vec<SourceObservation>,
    ) -> TestResult {
        let input = RefreshInput {
            event: event.parse()?,
            session: self.effective.session.clone(),
            created_ms,
            required: Vec::new(),
            observations,
        };
        self.on_writer(move |inbox| {
            InstructionService::refresh(inbox.store_mut(), input)?;
            Ok(())
        })
    }
    fn refresh_tools(
        &self,
        tools: &[grapt_provider::ToolDefinition],
        failed: bool,
    ) -> Result<PreparedInstructions, RefreshError> {
        self.effective.refresh_with_tools(Some((tools, failed)))
    }
    /// Run fixture work on the inbox writer and wait for it.
    fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(
                &mut grapt_session::inbox::LentInbox<'_>,
            ) -> Result<R, Box<dyn std::error::Error + Send + Sync>>
            + Send
            + 'static,
    ) -> TestResult<R> {
        self.inbox
            .on_writer(work)?
            .map_err(|error| error as Box<dyn std::error::Error>)
    }
    fn history(&self) -> Result<grapt_session::instruction::InstructionHistory, String> {
        let session = self.effective.session.clone();
        self.inbox
            .on_writer(move |inbox| {
                InstructionService::history(inbox.store(), &session).map_err(|e| e.to_string())
            })??
            .ok_or_else(|| "missing baseline".to_owned())
    }
}
/// What `items` say, each of them a System message.
fn system_texts(items: &[CodexInputItem]) -> Vec<&str> {
    (items.iter())
        .map(|item| match item {
            CodexInputItem::Message(item) if item.role == MessageRole::System => &item.content[..],
            _ => panic!("instruction was not System text: {item:?}"),
        })
        .collect()
}
fn text(prepared: &PreparedInstructions) -> String {
    [&prepared.current[..], &prepared.notices]
        .map(|items| system_texts(items).join("\n"))
        .join("\n")
}
/// What the open epoch's updates say, in order.
fn updates(prepared: &PreparedInstructions) -> Vec<CodexInputItem> {
    let items = prepared.update_items().into_iter();
    items.map(|(_, item)| item).collect()
}

#[test]
fn scc_instructions_refresh_preserves_order_epoch_and_restart() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.write_rules()?;
    std::fs::write(fixture.root.join("AGENTS.md"), "foreign rule")?;
    let first = text(&fixture.effective.refresh()?);
    for rule in ["global rule", "near rule", "project rule"] {
        assert!(first.contains(rule));
    }
    assert!(first.find("global rule") < first.find("near rule"));
    assert!(first.find("near rule") < first.find("project rule"));
    assert!(!first.contains("foreign rule"));
    assert!(first.contains("Session ID: ses_scc_instructions"));
    assert!(first.contains("You are Grapt"));
    assert!(first.contains("Batch independent tool calls in a single response"));
    let before = fixture.history()?;
    assert_eq!(first, text(&fixture.effective.refresh()?));
    assert_eq!(before, fixture.history()?);
    std::fs::write(fixture.root.join("project/sub/AGENTS.md"), "changed rule")?;
    let changed = text(&fixture.effective.refresh()?);
    assert!(changed.contains("changed rule"));
    assert!(!changed.contains("near rule"));
    assert_eq!(before.epoch, fixture.history()?.epoch);
    assert!(fixture.history()?.through > before.through);
    // Reopen the durable store with a fresh consumer. The old values cannot be
    // supplied by the previous service object or its in-memory projection.
    fixture.reopen("scc-restart")?;
    assert_eq!(changed, text(&fixture.effective.refresh()?));
    Ok(())
}

#[test]
fn scc_unavailable_is_not_empty_or_removed() -> TestResult {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("project/AGENTS.md");
    std::fs::create_dir(&file)?;
    assert!(fixture.effective.refresh().is_err());
    assert!(fixture
        .effective
        .roots
        .ambient()?
        .workspace(&fixture.effective.roots.directory, false)
        .contains("Root instructions: temporarily unavailable"));
    std::fs::remove_dir(&file)?;
    std::fs::write(&file, "retained while unavailable")?;
    let initial = text(&fixture.effective.refresh()?);
    std::fs::remove_file(&file)?;
    std::fs::create_dir(&file)?;
    let unavailable = text(&fixture.effective.refresh()?);
    assert!(unavailable.contains("retained while unavailable"));
    assert!(unavailable.contains("Instruction source core/instructions is temporarily unavailable"));
    assert!(unavailable.contains("bounded regular file"));
    assert!(unavailable.contains("repair the source and retry refresh"));
    assert!(unavailable.len() <= initial.len() + 1024);
    std::fs::remove_dir(&file)?;
    std::fs::write(&file, "")?;
    let empty = text(&fixture.effective.refresh()?);
    assert!(!empty.contains("retained while unavailable"));
    assert!(empty.contains("Instructions from:"));
    std::fs::remove_file(&file)?;
    let removed = text(&fixture.effective.refresh()?);
    assert!(!removed.contains("Instructions from:"));
    assert!(removed.contains("Current UTC date: 1970-01-01"));
    Ok(())
}

#[test]
fn scc_session_context_renders_strings_and_excludes_the_superseded_identity_packet() -> TestResult {
    let fixture = Fixture::new()?;
    let session = fixture.effective.session.clone();
    fixture.on_writer(move |inbox| {
        for (name, value) in [
            ("writing", r#""Use concise reports.""#),
            ("stateengine-identity", r#"{"scope":"project","project_id":"fixture","agent_id":"agt_fixture","instruction":"Keep the coding task moving","assembled_model_input":"SCC_OLD_PACKET: call resume yourself"}"#),
        ] {
            let name = InstructionKey::new(name).ok_or("key")?;
            InstructionService::put_entry(inbox.store_mut(), &session, &name, value, 1)?;
        }
        Ok(())
    })?;
    let rendered = text(&fixture.effective.refresh()?);
    assert!(rendered.contains("Session context writing:\nUse concise reports."));
    assert!(rendered.contains("Keep the coding task moving"));
    assert!(!rendered.contains("SCC_OLD_PACKET"));
    assert!(rendered.contains(crate::application::stateengine_resume::BOUND_RESUME_GUIDANCE));
    assert_eq!(held(&fixture, "core/stateengine")?, None);
    assert!(!rendered.contains("se atlas"));
    Ok(())
}

// SKILLS-DELEGATION-01 J01: scope, precedence and distinct failure classes.

#[test]
fn skd_precedence_is_stated_once_and_discovery_order_is_preserved() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write_rules()?;
    let rendered = text(&fixture.effective.refresh()?);
    assert_eq!(rendered.matches("AGENTS.md precedence:").count(), 1);
    let precedence = rendered.find("AGENTS.md precedence:");
    assert!(precedence < rendered.find("global rule"));
    assert!(rendered.find("global rule") < rendered.find("near rule"));
    assert!(rendered.find("near rule") < rendered.find("project rule"));
    Ok(())
}

#[test]
fn skd_absent_instructions_render_no_precedence_statement() -> TestResult {
    let fixture = Fixture::new()?;
    let rendered = text(&fixture.effective.refresh()?);
    assert!(!rendered.contains("AGENTS.md precedence:"));
    assert!(!rendered.contains("Instructions from:"));
    Ok(())
}

#[test]
fn skd_non_utf8_instructions_are_unavailable_not_empty() -> TestResult {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("project/AGENTS.md");
    std::fs::write(&file, "last good rule")?;
    let good = text(&fixture.effective.refresh()?);
    assert!(good.contains("last good rule"));
    std::fs::write(&file, [0xff, 0xfe, 0x00, 0x41])?;
    let after = text(&fixture.effective.refresh()?);
    assert!(after.contains("last good rule"), "{after}");
    assert!(after.contains("not UTF-8"), "{after}");
    Ok(())
}

#[test]
fn skd_oversized_instructions_are_unavailable_not_truncated() -> TestResult {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("project/AGENTS.md");
    std::fs::write(&file, "last good rule")?;
    fixture.effective.refresh()?;
    std::fs::write(&file, "x".repeat(MAX_FILE_BYTES + 1))?;
    let after = text(&fixture.effective.refresh()?);
    assert!(after.contains("last good rule"));
    assert!(after.contains("bounded regular file"));
    let leaked = after.contains(&"x".repeat(1024));
    assert!(!leaked, "an oversized file leaked into the request");
    Ok(())
}

#[test]
fn skd_deleted_instructions_are_withdrawn() -> TestResult {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("project/sub/AGENTS.md");
    std::fs::write(&file, "temporary rule")?;
    assert!(text(&fixture.effective.refresh()?).contains("temporary rule"));
    std::fs::remove_file(&file)?;
    let after = text(&fixture.effective.refresh()?);
    assert!(!after.contains("temporary rule"));
    Ok(())
}

/// `scoped` was withheld, for the `expected` reason.
fn assert_refused(scoped: &ScopedInstruction, expected: &str) {
    match &scoped.content {
        Err(reason) => assert!(reason.contains(expected), "{reason}"),
        Ok(content) => panic!("{} was delivered: {content}", scoped.path),
    }
}

#[cfg(unix)]
#[test]
fn skd_project_instructions_linking_outside_the_project_are_refused() -> TestResult {
    let fixture = Fixture::new()?;
    std::fs::write(fixture.root.join("project/AGENTS.md"), "project rule")?;
    let good = text(&fixture.effective.refresh()?);
    assert!(good.contains("project rule"));
    std::fs::write(fixture.root.join("outside.md"), "foreign linked rule")?;
    symlink(
        fixture.root.join("outside.md"),
        fixture.root.join("project/sub/AGENTS.md"),
    )?;
    let after = text(&fixture.effective.refresh()?);
    assert!(!after.contains("foreign linked rule"), "{after}");
    assert!(after.contains("project rule"), "{after}");
    assert!(after.contains("resolves outside the directory it governs"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn skd_project_instructions_refuse_in_scope_sibling_and_dangling_symlinks() -> TestResult {
    let fixture = Fixture::new()?;
    std::fs::write(fixture.root.join("project/AGENTS.md"), "project rule")?;
    let good = text(&fixture.effective.refresh()?);
    assert!(good.contains("project rule"));

    // Cross-sibling symlink inside the project root must be refused.
    std::fs::create_dir_all(fixture.root.join("project/sibling"))?;
    std::fs::write(
        fixture.root.join("project/sibling/real-rules.txt"),
        "sibling linked rule",
    )?;
    symlink(
        fixture.root.join("project/sibling/real-rules.txt"),
        fixture.root.join("project/sub/AGENTS.override.md"),
    )?;
    let sibling = text(&fixture.effective.refresh()?);
    assert!(!sibling.contains("sibling linked rule"));
    assert!(sibling.contains("must not be a symlink"), "{sibling}");

    // Dangling symlink must also be refused before its target is ever created.
    std::fs::remove_file(fixture.root.join("project/sub/AGENTS.override.md"))?;
    symlink(
        fixture.root.join("project/sibling/future-target.txt"),
        fixture.root.join("project/sub/AGENTS.md"),
    )?;
    let dangling = text(&fixture.effective.refresh()?);
    assert!(dangling.contains("must not be a symlink"), "{dangling}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn skd_scoped_instructions_refuse_in_scope_sibling_and_dangling_symlinks() -> TestResult {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    std::fs::create_dir_all(session.join("a"))?;
    std::fs::create_dir_all(session.join("sibling"))?;
    std::fs::write(session.join("sibling/rules.txt"), "scoped sibling rule")?;
    symlink(
        session.join("sibling/rules.txt"),
        session.join("a/AGENTS.md"),
    )?;
    let canonical = std::fs::canonicalize(&session)?;
    let scoped = scoped_for_read(&canonical, &canonical.join("a/file.rs")).instructions;
    assert_eq!(scoped.len(), 1);
    assert_refused(&scoped[0], "must not be a symlink");

    std::fs::remove_file(session.join("a/AGENTS.md"))?;
    symlink(
        session.join("sibling/dangling.txt"),
        session.join("a/AGENTS.override.md"),
    )?;
    let scoped = scoped_for_read(&canonical, &canonical.join("a/file.rs")).instructions;
    assert_eq!(scoped.len(), 1);
    assert_refused(&scoped[0], "must not be a symlink");

    // A scoped `..` import crossing an in-scope directory symlink must still be
    // refused by the link-refusing component walk, while a real directory `..`
    // import inside scope continues to work.
    std::fs::remove_file(session.join("a/AGENTS.override.md"))?;
    std::fs::create_dir_all(session.join("real_dir"))?;
    std::fs::write(session.join("target.md"), "real parent import target")?;
    std::fs::write(session.join("a/target.md"), "lexical target in a")?;
    symlink(session.join("real_dir"), session.join("a/dir_symlink"))?;
    std::fs::write(session.join("a/AGENTS.md"), "@dir_symlink/../target.md\n")?;
    let via_symlink = scoped_for_read(&canonical, &canonical.join("a/file.rs")).instructions;
    let delivered = |scoped: &[ScopedInstruction]| {
        let texts = scoped.iter().filter_map(|item| item.content.as_ref().ok());
        texts.cloned().collect::<String>()
    };
    let refused = |item: &ScopedInstruction| matches!(&item.content, Err(reason) if reason.contains("must not be a symlink"));
    assert!(via_symlink.iter().any(refused), "{via_symlink:?}");
    assert!(!delivered(&via_symlink).contains("real parent import target"));

    std::fs::write(session.join("a/AGENTS.md"), "@../target.md\n")?;
    let via_real = scoped_for_read(&canonical, &canonical.join("a/file.rs")).instructions;
    assert!(
        delivered(&via_real).contains("real parent import target"),
        "{via_real:?}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn skd_scoped_instructions_succeed_beneath_execute_only_ancestor() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new()?;
    let ancestor = fixture.root.join("exec-only");
    let scope = ancestor.join("workspace");
    std::fs::create_dir_all(scope.join("sub"))?;
    std::fs::write(scope.join("sub/AGENTS.md"), "beneath execute-only ancestor")?;
    let canonical_scope = std::fs::canonicalize(&scope)?;

    // Restrict the ancestor directory to search/execute-only (0111): not
    // readable with O_RDONLY, but traversable with O_PATH | O_DIRECTORY.
    std::fs::set_permissions(&ancestor, std::fs::Permissions::from_mode(0o111))?;
    let outcome = scoped_for_read(&canonical_scope, &canonical_scope.join("sub/file.rs"));
    let _restore = std::fs::set_permissions(&ancestor, std::fs::Permissions::from_mode(0o700));
    assert_eq!(outcome.instructions.len(), 1);
    match &outcome.instructions[0].content {
        Ok(content) => assert!(
            content.contains("beneath execute-only ancestor"),
            "{content}"
        ),
        Err(reason) => panic!("execute-only ancestor refused readable instructions: {reason}"),
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn skd_global_instructions_may_link_into_a_dotfiles_tree() -> TestResult {
    let fixture = Fixture::new()?;
    std::fs::write(fixture.root.join("dotfiles.md"), "dotfiles rule")?;
    symlink(
        fixture.root.join("dotfiles.md"),
        fixture.root.join("config/AGENTS.md"),
    )?;
    let rendered = text(&fixture.effective.refresh()?);
    assert!(rendered.contains("dotfiles rule"));
    Ok(())
}

#[test]
fn skd_scoped_instructions_cover_only_directories_below_the_session() -> TestResult {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    let deep = session.join("a/b");
    std::fs::create_dir_all(&deep)?;
    std::fs::write(session.join("AGENTS.md"), "session-level rule")?;
    std::fs::write(session.join("a/AGENTS.md"), "a rule")?;
    std::fs::write(deep.join("AGENTS.md"), "b rule")?;
    std::fs::write(deep.join("file.rs"), "fn main() {}\n")?;
    let session = std::fs::canonicalize(&session)?;
    let scoped = scoped_for_read(&session, &session.join("a/b/file.rs")).instructions;
    let rendered: Vec<(String, String)> = scoped
        .into_iter()
        .map(|scoped| scoped.content.map(|content| (scoped.path, content)))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        rendered,
        vec![
            ("a/b/AGENTS.md".to_owned(), "b rule".to_owned()),
            ("a/AGENTS.md".to_owned(), "a rule".to_owned()),
        ]
    );
    assert!(scoped_for_read(&session, &session.join("top.rs")).is_empty());
    Ok(())
}

#[test]
fn skd_unusable_scoped_instructions_are_reported_not_dropped() -> TestResult {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    std::fs::create_dir_all(session.join("a"))?;
    std::fs::write(session.join("a/AGENTS.md"), [0xff, 0xfe])?;
    let session = std::fs::canonicalize(&session)?;
    let scoped = scoped_for_read(&session, &session.join("a/file.rs")).instructions;
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].path, "a/AGENTS.md");
    assert_refused(&scoped[0], "not UTF-8");
    Ok(())
}

#[cfg(unix)]
#[test]
fn skd_scoped_instructions_linking_outside_the_session_are_refused() -> TestResult {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    std::fs::create_dir_all(session.join("a"))?;
    std::fs::write(fixture.root.join("outside.md"), "foreign scoped rule")?;
    symlink(fixture.root.join("outside.md"), session.join("a/AGENTS.md"))?;
    let session = std::fs::canonicalize(&session)?;
    let scoped = scoped_for_read(&session, &session.join("a/file.rs")).instructions;
    assert_eq!(scoped.len(), 1);
    assert_refused(&scoped[0], "resolves outside");
    Ok(())
}

#[test]
fn skd_scoped_instructions_stop_at_their_aggregate_bound() -> TestResult {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    let deep = session.join("a/b");
    std::fs::create_dir_all(&deep)?;
    std::fs::write(deep.join("AGENTS.md"), "b".repeat(MAX_FILE_BYTES - 10))?;
    std::fs::write(session.join("a/AGENTS.md"), "a".repeat(64))?;
    let session = std::fs::canonicalize(&session)?;
    let scoped = scoped_for_read(&session, &session.join("a/b/file.rs")).instructions;
    assert_eq!(scoped.len(), 2);
    assert!(scoped[0].content.is_ok());
    assert_refused(&scoped[1], "exceed 64 KiB");
    Ok(())
}

#[test]
fn skd_scoped_only_reads_carry_the_precedence_contract() -> TestResult {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    std::fs::create_dir_all(session.join("pkg/deep"))?;
    std::fs::write(session.join("pkg/AGENTS.md"), "parent: four spaces")?;
    std::fs::write(session.join("pkg/deep/AGENTS.md"), "child: two spaces")?;
    let session = std::fs::canonicalize(&session)?;
    let rendered = scoped_for_read(&session, &session.join("pkg/deep/file.rs")).render_text();
    let at = |needle: &str| rendered.find(needle).ok_or("missing from the read");
    let contract = at(SCOPED_PRECEDENCE)?;
    let (child, parent) = (at("child: two spaces")?, at("parent: four spaces")?);
    assert!(contract < child && child < parent, "{rendered}");
    assert!(SCOPED_PRECEDENCE.contains("user gives in this conversation override"));
    assert!(scoped_for_read(&session, &session.join("top.rs"))
        .render_text()
        .is_empty());
    Ok(())
}

#[test]
fn skd_the_scoped_walk_reports_its_bound_exactly() -> TestResult {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    let at = |depth: usize| vec!["a"; depth].join("/");
    std::fs::create_dir_all(session.join(at(MAX_FILES + 1)))?;
    std::fs::write(session.join("a/AGENTS.md"), "depth-one rule")?;
    let session = std::fs::canonicalize(&session)?;
    // Exactly at the bound: every directory is checked, so nothing is unknown.
    let bounded = scoped_for_read(&session, &session.join(at(MAX_FILES)).join("f.rs"));
    assert!(bounded.unchecked.is_none());
    assert_eq!(bounded.instructions.len(), 1);
    assert!(bounded.render_text().contains("depth-one rule"));
    // One directory beyond: the unchecked directory is named, not inferred absent.
    let beyond = scoped_for_read(&session, &session.join(at(MAX_FILES + 1)).join("f.rs"));
    assert_eq!(beyond.unchecked.as_deref(), Some("a"));
    assert!(beyond.instructions.is_empty());
    let rendered = beyond.render_text();
    assert!(rendered.contains(SCOPED_PRECEDENCE), "{rendered}");
    assert!(
        rendered.contains("Scoped instructions incomplete") && rendered.contains("a and the"),
        "{rendered}"
    );
    Ok(())
}

// SKILLS-DELEGATION-01 J02: skill guidance is metadata, optional and honest.

fn skill(id: &str, description: &str) -> crate::catalogs::SkillSummary {
    crate::catalogs::SkillSummary {
        id: id.to_owned(),
        name: id.to_owned(),
        description: description.to_owned(),
    }
}

#[test]
fn skd_skill_guidance_defers_metadata_until_discovery() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.effective.roots.skills =
        SkillsLoad::Loaded(vec![skill("release-notes", "Draft release notes.")]);
    let rendered = text(&fixture.effective.refresh()?);
    assert!(rendered.contains("1 available skills"));
    assert!(rendered.contains("task keywords"));
    assert!(!rendered.contains("release-notes"));
    assert!(!rendered.contains("Draft release notes."));
    assert!(rendered.contains("Use the skill tool to load a skill"));
    Ok(())
}

#[test]
fn skill_count_and_metadata_size_do_not_expand_the_initial_prompt() {
    let skills = vec![skill("release-notes", &"long metadata ".repeat(1_000)); 1_000];
    let rendered = render_skills(&skills);
    assert!(rendered.len() < 512);
    assert!(rendered.contains("1000 available skills"));
    assert!(rendered.contains("next_cursor"));
    assert!(!rendered.contains("long metadata"));
}

#[test]
fn skd_an_unreadable_skill_catalog_does_not_stop_a_new_session() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.effective.roots.skills =
        SkillsLoad::Unavailable("skill frontmatter is malformed".to_owned());
    let rendered = text(&fixture.effective.refresh()?);
    assert!(!rendered.contains("available skills"));
    assert!(rendered.contains("core/skill-guidance is temporarily unavailable"));
    assert!(rendered.contains("skill frontmatter is malformed"));
    Ok(())
}

#[test]
fn skd_a_broken_skill_catalog_keeps_the_last_guidance() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.effective.roots.skills =
        SkillsLoad::Loaded(vec![skill("release-notes", "Draft release notes.")]);
    fixture.effective.refresh()?;
    // Restart: the last guidance comes from the durable store, not memory.
    fixture.reopen("skd-restart")?;
    fixture.effective.roots.skills =
        SkillsLoad::Unavailable("skill directory is unreadable".to_owned());
    let rendered = text(&fixture.effective.refresh()?);
    assert!(rendered.contains("1 available skills"), "{rendered}");
    assert!(rendered.contains("skill directory is unreadable"));
    Ok(())
}

#[test]
fn skd_no_offered_skills_withdraws_the_guidance() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.effective.roots.skills =
        SkillsLoad::Loaded(vec![skill("release-notes", "Draft release notes.")]);
    fixture.effective.refresh()?;
    fixture.effective.roots.skills = SkillsLoad::Loaded(Vec::new());
    let rendered = text(&fixture.effective.refresh()?);
    assert!(!rendered.contains("available skills"));
    Ok(())
}

#[test]
fn a_session_keeps_its_epochs_base_bytes_and_tools_across_a_rewind() -> TestResult {
    let shown = |request: &grapt_provider::ChatGptCodexRequest| {
        let input = format!("{:?}", request.input);
        let base = input.contains("read_lines reads source with line numbers.");
        let [lines, subagent] = ["read_lines", "subagent"].map(|name| offers(request, name));
        (lines, subagent, base)
    };
    let current = Fixture::new()?;
    assert_eq!(
        shown(&planned_catalog_request(&current, Vec::new(), false)?),
        (false, false, false)
    );
    // A Session that began before the record holds the base it began with.
    let legacy = Fixture::new()?;
    let base =
        builtin_epoch::base_for_lens(LensPin::canonical_legacy(HostShell::current_default()));
    let base = vec![held_value("core/base", &base)?];
    legacy.record("evt_legacy_baseline", 1, base)?;
    rewind(&current)?;
    rewind(&legacy)?;
    // A rewind clears the instructions but not the epoch either began in.
    assert_eq!(
        shown(&planned_catalog_request(&current, Vec::new(), false)?),
        (false, false, false)
    );
    for _ in 0..2 {
        let request = planned_catalog_request(&legacy, Vec::new(), false)?;
        assert_eq!(shown(&request), (true, true, true));
    }
    Ok(())
}

#[test]
fn an_epoch_a_newer_grapt_recorded_is_kept_across_a_rewind() -> TestResult {
    let fixture = Fixture::new()?;
    let base = held_value("core/base", "newer base")?;
    let epoch = held_value(builtin_epoch::KEY, "3")?;
    fixture.record("evt_newer_baseline", 1, vec![base, epoch])?;
    // A rewind clears both; the refresh restores the ones the Session held.
    for rewound in [false, true] {
        if rewound {
            rewind(&fixture)?;
        }
        let request = planned_catalog_request(&fixture, Vec::new(), false)?;
        assert!(!offers(&request, "read_lines") && !offers(&request, "subagent"));
        assert!(format!("{:?}", request.input).contains("newer base"));
        assert_eq!(held(&fixture, "core/base")?.as_deref(), Some("newer base"));
        assert_eq!(held(&fixture, builtin_epoch::KEY)?.as_deref(), Some("3"));
    }
    Ok(())
}

/// What `auto` pins for `family` on a POSIX host.
fn auto_lens(family: ModelToolFamily) -> LensChoice {
    let selection = grapt_types::tool_lens::LensSelection::Auto;
    LensChoice {
        pin: grapt_engine::tool_lens::resolve_pin(selection, family, HostShell::PosixSh, true),
        family,
        auto: true,
    }
}

/// A clock stopped at the start of one day after the epoch.
#[derive(Debug)]
struct Day(i64);
impl ClockAuthority for Day {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0 * 86_400_000)
    }
}

#[test]
fn a_model_switch_moves_an_auto_lens_with_its_guidance_and_date() -> TestResult {
    let mut fixture = Fixture::new()?;
    let mut previous = None;
    // The day, the model's family, then the lens and date the Session shows.
    for (day, family, lens, date) in [
        (1, ModelToolFamily::Claude, "anthropic@1+sh", "1970-01-02"),
        (1, ModelToolFamily::Claude, "anthropic@1+sh", "1970-01-02"),
        (2, ModelToolFamily::Muse, "muse@1+sh", "1970-01-03"),
        (3, ModelToolFamily::Muse, "muse@1+sh", "1970-01-03"),
        (3, ModelToolFamily::GptCodex, "canonical@2+sh", "1970-01-04"),
        (4, ModelToolFamily::Muse, "muse@1+sh", "1970-01-05"),
        (4, ModelToolFamily::Gemini, "google@2+sh", "1970-01-05"),
    ] {
        fixture.effective.clock = Arc::new(Day(day));
        let choice = auto_lens(family);
        let through = fixture.history().ok().map(|history| history.through);
        let prepared = fixture.effective.refresh_with_catalog(None, None, choice)?;
        let tools = &prepared.tools;
        let pin = tools.lens.effective_pin(&tools.epoch, HostShell::PosixSh);
        assert_eq!(pin.to_string(), lens);
        let shown = text(&prepared);
        let date = format!("Current UTC date: {date}");
        assert!(shown.contains(&date), "{shown}");
        let reader = match family {
            ModelToolFamily::Claude => "and Read reads",
            ModelToolFamily::Gemini => "and read_file (Path",
            ModelToolFamily::Muse => "and read reads UTF-8",
            ModelToolFamily::GptCodex | ModelToolFamily::Unknown => "and read reads files",
        };
        assert!(shown.contains(reader), "{shown}");
        // Staying on one family writes nothing, so the cached prefix holds.
        let unmoved = Some(fixture.history()?.through) == through;
        assert_eq!(unmoved, previous == Some(family), "{family:?} on day {day}");
        previous = Some(family);
        let updates = format!("{:?}", updates(&prepared));
        assert!(!updates.contains("core/tool-lens"), "{updates}");
    }
    Ok(())
}

#[test]
fn core_date_stays_frozen_across_utc_midnight_for_all_lenses_and_refreshes_on_compaction(
) -> TestResult {
    for family in [
        ModelToolFamily::Claude,
        ModelToolFamily::GptCodex,
        ModelToolFamily::Gemini,
    ] {
        let mut fixture = Fixture::new()?;
        let choice = auto_lens(family);
        fixture.effective.clock = Arc::new(Day(1));
        let day1 = fixture.effective.refresh_with_catalog(None, None, choice)?;
        let through1 = fixture.history()?.through;
        assert!(text(&day1).contains("Current UTC date: 1970-01-02"));

        // Midnight rollover within the same epoch must not mutate `core/date`.
        fixture.effective.clock = Arc::new(Day(2));
        let day2 = fixture.effective.refresh_with_catalog(None, None, choice)?;
        assert_eq!(fixture.history()?.through, through1, "{family:?}");
        assert!(day2.updates.is_empty(), "{family:?}");
        assert!(text(&day2).contains("Current UTC date: 1970-01-02"));

        // Compaction opens a new epoch and refreshes `core/date` cleanly.
        compact(&fixture, "evt_date_epoch_compacted", 2 * 86_400_000)?;
        let compacted = fixture.effective.refresh_with_catalog(None, None, choice)?;
        let through_compacted = fixture.history()?.through;
        assert!(text(&compacted).contains("Current UTC date: 1970-01-03"));
        // Next midnight inside the new epoch stays frozen on `1970-01-03`.
        fixture.effective.clock = Arc::new(Day(3));
        let day3 = fixture.effective.refresh_with_catalog(None, None, choice)?;
        assert_eq!(fixture.history()?.through, through_compacted, "{family:?}");
        assert!(text(&day3).contains("Current UTC date: 1970-01-03"));
    }
    Ok(())
}

/// Commit a rewind, which clears the Session's instruction history.
fn rewind(fixture: &Fixture) -> TestResult {
    let data = serde_json::json!({"to": "msg_boundary"});
    begin_epoch(fixture, "session.revert.committed", "evt_rewind", 2, data)
}

/// Compact the Session, which begins its next instruction epoch.
fn compact(fixture: &Fixture, event: &'static str, created_ms: i64) -> TestResult {
    let data = serde_json::json!({"reason":"auto", "text":"compacted", "recent":"recent"});
    begin_epoch(fixture, "session.compaction.ended", event, created_ms, data)
}

fn begin_epoch(
    fixture: &Fixture,
    kind_name: &'static str,
    event: &'static str,
    created_ms: i64,
    mut data: serde_json::Value,
) -> TestResult {
    let session = fixture.effective.session.clone();
    data["sessionID"] = session.as_str().into();
    fixture.on_writer(move |inbox| {
        let aggregate = AggregateId::Session(session);
        let input = grapt_store::AppendInput {
            id: &event.parse()?,
            writer: inbox.store().fencing_token(&aggregate)?,
            aggregate,
            kind_name,
            version: grapt_types::EventVersion::new(1).ok_or("version")?,
            created_ms,
            data: &data,
        };
        let projector = &mut grapt_session::instruction::InstructionProjector;
        let appended = inbox.store_mut().append(input, &mut [projector])?;
        appended.1.discard();
        Ok(())
    })
}

/// `name` recorded as `value`, whatever it held.
fn held_value(name: &str, value: &str) -> TestResult<SourceObservation> {
    Ok(SourceObservation::Available {
        key: key(name)?,
        value: InstructionValue::Text(value.to_owned()),
    })
}

use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion, ModelToolFamily};

fn lens(id: LensId, host: HostShell, family: ModelToolFamily) -> LensChoice {
    let pin = match id {
        LensId::Canonical => LensPin::canonical_current(host),
        _ => LensPin::new(id, LensVersion::V1, host),
    };
    LensChoice {
        pin,
        family,
        auto: true,
    }
}

/// The text the Session currently holds for `name`.
fn held(fixture: &Fixture, name: &str) -> TestResult<Option<String>> {
    let (session, name) = (fixture.effective.session.clone(), key(name)?);
    fixture.on_writer(move |inbox| {
        let current = InstructionService::current(inbox.store(), &session)?;
        let mut values = current.values.unwrap_or_default().into_iter();
        Ok(values.find(|row| row.key == name).map(|row| row.value))
    })
}

#[test]
fn workspace_is_sampled_for_the_next_epoch_without_changing_the_open_one() -> TestResult {
    let fixture = Fixture::new()?;
    let choice = auto_lens(ModelToolFamily::GptCodex);
    let refresh = |sandboxed_shell| {
        fixture.effective.refresh_with_catalog(
            Some((&[], false)),
            Some(RequestGuidance {
                mcp: "",
                stateengine: StateEngine::default(),
                sandboxed_shell,
            }),
            choice,
        )
    };
    let first = refresh(false)?;
    let facts = || -> TestResult<String> {
        held(&fixture, "core/workspace")?.ok_or("workspace absent".into())
    };
    let initial = facts()?;
    assert!(initial.contains("Git repository: no") && initial.contains("Root instructions: none"));
    std::fs::create_dir(fixture.root.join("project/.git"))?;
    std::fs::write(fixture.root.join("project/AGENTS.md"), "new rule")?;
    let warm = refresh(true)?;
    assert_eq!(first.initial, warm.initial);
    assert_eq!(initial, facts()?);
    let next = warm.next_prefix(false, PrefixShape::Whole);
    assert!([warm.next_update(true), &next]
        .iter()
        .all(|next| says(next, "Git repository: yes")));
    compact(&fixture, "evt_workspace_compacted", 2_000)?;
    let compacted = refresh(true)?;
    let updated = facts()?;
    assert!(updated.contains("Git repository: yes"));
    assert!(updated.contains("Root instructions: loaded"));
    let sandboxed = updated.contains("Sandbox: Linux (bwrap)");
    assert_eq!(sandboxed, cfg!(target_os = "linux"));
    assert!(says(&compacted.prefix(false, PrefixShape::Whole), &updated));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_hook_removing_shell_tools_preserves_the_workspace_prefix() -> TestResult {
    use grapt_provider::{ProtocolFamily::ChatGptCodex, ProviderRequest};
    let fixture = Fixture::new()?;
    let request = |filter: bool| -> TestResult<_> {
        let route = (
            ChatGptCodex,
            crate::production::tests::projection_targets(ChatGptCodex)?,
        );
        let environment = crate::tools::shell_environment::Environment::read(
            &fixture.root.join("config"),
            &fixture.effective.roots.directory,
            &[],
        )?;
        let request = plan_in(
            &fixture,
            Default::default(),
            route,
            None,
            Default::default(),
            |plan| {
                let plan = plan.with_shell_environment(environment);
                if filter {
                    plan.with_hook_edit(|_, tools| {
                        tools.retain(|tool| !matches!(tool.name.as_str(), "shell" | "exec_command"))
                    })
                } else {
                    plan
                }
            },
        )?;
        let ProviderRequest::ChatGptCodex(request) = request else {
            return Err("wrong family".into());
        };
        Ok(request)
    };
    let first = request(false)?;
    let warm = request(true)?;
    assert!(offers(&first, "shell") || offers(&first, "exec_command"));
    assert!(!offers(&warm, "shell") && !offers(&warm, "exec_command"));
    assert!(says(&first.input, "Sandbox: Linux (bwrap)"));
    assert_eq!(first.input, warm.input);
    Ok(())
}

/// SC-REL-11: a Session an earlier Grapt began keeps its warm prefix, byte
/// for byte, until compaction or a rewind begins its next epoch.
#[test]
fn an_open_session_keeps_its_prefix_layout_until_its_next_epoch() -> TestResult {
    let responses = |plan: &PreparedInstructions| plan.prefix(true, PrefixShape::RuntimeContext);
    let layered = |plan: &PreparedInstructions| is_layered(&responses(plan)[..]);
    let compaction = |fixture: &Fixture| compact(fixture, "evt_layout_compacted", 2_000);
    for boundary in [&compaction as &dyn Fn(&Fixture) -> TestResult, &rewind] {
        let mut fixture = Fixture::new()?;
        assert!(layered(&fixture.effective.refresh()?));
        // What the earlier Grapt left: every source, and no layout record.
        let layout = key(grapt_session::instruction::PREFIX_LAYOUT_KEY)?;
        let removed = SourceObservation::Removed { key: layout };
        fixture.record("evt_earlier_layout", 1_000, vec![removed])?;
        let earlier = epoch::prepare(fixture.history()?, [None, None, None], &[])?;
        fixture.reopen("layout-upgrade")?;
        for _ in 0..2 {
            let open = fixture.effective.refresh()?;
            assert!(!layered(&open) && open.updates.is_empty());
            assert_eq!(responses(&open), earlier.initial);
            assert_eq!(open.current, earlier.current);
        }
        boundary(&fixture)?;
        let next = fixture.effective.refresh()?;
        assert!(layered(&next));
        assert_eq!(responses(&next), responses(&fixture.effective.refresh()?));
    }
    Ok(())
}

const OLD_BASE: &str = "the base an earlier Grapt recorded";

/// An open Session as an earlier Grapt left it: its own base, no surface and
/// no prefix layout.
fn upgraded(choice: LensChoice) -> TestResult<Fixture> {
    let mut fixture = Fixture::new()?;
    fixture.effective.refresh_with_catalog(None, None, choice)?;
    let removed = |name| key(name).map(|key| SourceObservation::Removed { key });
    let layout = removed(grapt_session::instruction::PREFIX_LAYOUT_KEY)?;
    let (base, workspace) = (
        held_value("core/base", OLD_BASE)?,
        removed("core/workspace")?,
    );
    fixture.record("evt_earlier_grapt", 1_000, vec![base, workspace, layout])?;
    fixture.effective.interactive = true;
    Ok(fixture)
}

#[test]
fn an_open_session_keeps_its_base_across_an_upgrade_until_its_lens_or_epoch_changes() -> TestResult
{
    use ModelToolFamily::{Claude, Gemini, GptCodex};
    const SH: HostShell = HostShell::PosixSh;
    let base = |choice: LensChoice| Some(builtin_epoch::base_for_lens(choice.pin));
    for choice in [
        lens(LensId::Canonical, SH, GptCodex),
        lens(LensId::Anthropic, SH, Claude),
    ] {
        let fixture = upgraded(choice)?;
        let through = fixture.history()?.through;
        for _ in 0..2 {
            fixture.effective.refresh_with_catalog(None, None, choice)?;
            // Not one event: neither the base nor a surface moves the prefix.
            assert_eq!(fixture.history()?.through, through);
        }
        assert_eq!(held(&fixture, "core/base")?.as_deref(), Some(OLD_BASE));
        assert_eq!(held(&fixture, "core/surface")?, None);
        assert_eq!(held(&fixture, "core/workspace")?, None);
        // A new epoch takes all three.
        compact(&fixture, "evt_upgraded_compacted", 2_000)?;
        fixture.effective.refresh_with_catalog(None, None, choice)?;
        assert_eq!(held(&fixture, "core/base")?, base(choice));
        assert_eq!(held(&fixture, "core/surface")?.as_deref(), Some(SURFACE));

        // The model changes family, so the recorded base names absent tools.
        let moved = lens(LensId::Google, SH, Gemini);
        let fixture = upgraded(choice)?;
        fixture.effective.refresh_with_catalog(None, None, moved)?;
        assert_eq!(held(&fixture, "core/base")?, base(moved));
        assert!(held(&fixture, "core/workspace")?.is_some());
        assert_eq!(held(&fixture, "core/surface")?.as_deref(), Some(SURFACE));
    }
    // The record keeps its host, but the base follows the shell offered now,
    // there and back again.
    let fixture = upgraded(lens(LensId::Anthropic, SH, Claude))?;
    for host in [HostShell::WindowsCmd, SH] {
        let choice = lens(LensId::Anthropic, host, Claude);
        fixture.effective.refresh_with_catalog(None, None, choice)?;
        assert_eq!(held(&fixture, "core/base")?, base(choice), "{host}");
    }
    Ok(())
}

/// A resume on another host leaves the record naming the first one. Only the
/// request that replaces the base there may bring the surface with it.
#[test]
fn a_window_attached_after_a_cross_host_resume_waits_for_the_next_epoch() -> TestResult {
    use HostShell::{PosixSh, WindowsCmd};
    let on = |host| lens(LensId::Anthropic, host, ModelToolFamily::Claude);
    let mut fixture = Fixture::new()?;
    let refresh = |fixture: &Fixture, host| {
        fixture
            .effective
            .refresh_with_catalog(None, None, on(host))
            .map(drop)
    };
    for host in [PosixSh, WindowsCmd] {
        refresh(&fixture, host)?;
    }
    let through = fixture.history()?.through;
    fixture.effective.interactive = true;
    refresh(&fixture, WindowsCmd)?;
    assert_eq!(fixture.history()?.through, through, "the prefix moved");
    assert_eq!(held(&fixture, "core/surface")?, None);
    // Back on the first host the base is replaced, and the surface joins it.
    refresh(&fixture, PosixSh)?;
    assert_eq!(held(&fixture, "core/surface")?.as_deref(), Some(SURFACE));
    Ok(())
}

/// The next epoch of [`upgraded`], still an earlier Grapt's and on the old base.
fn begun_earlier(choice: LensChoice) -> TestResult<Fixture> {
    let fixture = upgraded(choice)?;
    compact(&fixture, "evt_sized_first", 2_000)?;
    let base = SourceObservation::AvailableForEpoch {
        key: key("core/base")?,
        value: InstructionValue::Text(OLD_BASE.to_owned()),
    };
    fixture.record("evt_sized_begun", 2_001, vec![base])?;
    Ok(fixture)
}

/// Whether the opening closes on one runtime item that holds what names the
/// directory, day and Session.
fn is_layered(items: &[CodexInputItem]) -> bool {
    let place = ["Working directory: ", "Current UTC date: "];
    let opening = items.iter().map_while(|item| match item {
        CodexInputItem::Message(item) if item.role.is_instruction() => Some(item),
        _ => None,
    });
    opening.last().is_some_and(|last| {
        last.role == MessageRole::RuntimeContext
            && last.content.contains("Session ID: ses_scc_instructions")
            && place.iter().all(|fact| last.content.contains(fact))
    })
}

type SizedModel = (grapt_provider::ProtocolFamily, &'static str, &'static str);

/// The request `fixture` plans for "hello", its encoded bytes, and the bytes
/// a compaction that left only "hello" is sized with.
fn sized(
    fixture: &Fixture,
    (family, provider, model): SizedModel,
    durable: bool,
    configure: impl FnOnce(crate::production::ProductPlan) -> crate::production::ProductPlan,
) -> TestResult<(grapt_provider::ProviderRequest, u64, u64)> {
    use crate::continuation::{admission::DiagnosisSlot, DurableContinuation};
    let slot = DiagnosisSlot::default();
    let (continuation, _scratch) = DurableContinuation::empty_for_test("sized-epoch")?;
    let targets = crate::production::tests::projection_targets_for_model(family, provider, model)?;
    let context = durable.then_some(continuation);
    let (published, route) = (Default::default(), (family, targets));
    let request = plan_in(fixture, published, route, context, slot.clone(), configure)?;
    let history = [CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content: "hello".into(),
    })];
    let sized = slot
        .rebuilt_wire_bytes(&history)
        .map_err(|error| format!("{error:?}"))?;
    let sent = grapt_provider::RequestEncoding::default().wire_bytes(&request)?;
    Ok((request, sent, sized.ok_or("no recorded request")?))
}

/// The request a compaction leaves carries what its new epoch takes. The one
/// before it is sized with that, so what admission accepted still fits.
#[test]
fn a_compaction_is_sized_with_what_its_new_epoch_takes() -> TestResult {
    use grapt_provider::ProtocolFamily::{AnthropicMessages, ChatGptCodex};
    use ModelToolFamily::{Claude, GptCodex};
    let codex = (ChatGptCodex, "openai", "gpt-5-codex");
    // Takes no System message once the conversation has begun.
    let claude = (AnthropicMessages, "anthropic", "claude-haiku-4-5");
    let host = HostShell::current_default();
    let canonical = lens(LensId::Canonical, host, GptCodex);
    let anthropic = lens(LensId::Anthropic, host, Claude);
    // A provider that takes updates keeps the old base beside the new one.
    // The others carry the new one in its place, ahead of the conversation.
    for (model, choice, durable) in [
        (codex, canonical, true),
        (codex, canonical, false),
        (claude, anthropic, true),
    ] {
        let fixture = begun_earlier(choice)?;
        let (open, _, expected) = sized(&fixture, model, durable, |plan| plan)?;
        let shown = says(open.items(), OLD_BASE) && !says(open.items(), SURFACE);
        assert!(shown && !is_layered(open.items()));
        compact(&fixture, "evt_sized_second", 3_000)?;
        let (sent, actual, _) = sized(&fixture, model, durable, |plan| plan)?;
        assert_eq!(is_layered(sent.items()), model == codex);
        let new = held(&fixture, "core/base")?.ok_or("base")?;
        assert!(new.len() > OLD_BASE.len() + 1_000);
        assert_eq!(held(&fixture, "core/surface")?.as_deref(), Some(SURFACE));
        assert_eq!(expected, actual, "{model:?} durable {durable}: sized, sent");
    }
    Ok(())
}

/// A context hook edits the next epoch's opening as it edits this one's, so
/// the sizing carries what it added and never less than what it lets through.
#[test]
fn a_compaction_is_sized_with_what_a_context_hook_leaves() -> TestResult {
    const PLACE: &str = "Instruction source core/environment:";
    let drops: crate::production::HookEdit = |system, _| {
        system.retain(|part| part["text"].as_str().is_none_or(|t| !t.starts_with(PLACE)));
    };
    let adds: crate::production::HookEdit =
        |system, _| system.push(serde_json::json!({"text":"HOOK RULE"}));
    let codex = (
        grapt_provider::ProtocolFamily::ChatGptCodex,
        "openai",
        "gpt-5",
    );
    let choice = auto_lens(ModelToolFamily::GptCodex);
    for (older, added) in [(true, false), (true, true), (false, false), (false, true)] {
        let fixture = begun_earlier(choice)?;
        if !older {
            compact(&fixture, "evt_layered", 2_500)?;
        }
        let edit = if added { adds } else { drops };
        let plan = || sized(&fixture, codex, true, |plan| plan.with_hook_edit(edit));
        plan()?;
        std::fs::write(fixture.root.join("project/AGENTS.md"), "MID-EPOCH RULE")?;
        let (open, _, expected) = plan()?;
        assert_eq!(is_layered(open.items()), !older);
        assert_eq!(says(open.items(), PLACE), !older || added);
        compact(&fixture, "evt_hooked", 3_000)?;
        let (sent, actual, _) = plan()?;
        assert!(is_layered(sent.items()) && says(sent.items(), "MID-EPOCH RULE"));
        assert_eq!(says(sent.items(), "HOOK RULE"), added);
        assert_eq!(expected, actual, "older {older}, added {added}");
    }
    Ok(())
}

#[test]
fn only_an_interactive_session_is_told_of_the_terminal() -> TestResult {
    // `plan` is an agent under `/agents`; there is no `/plan` command.
    assert!(SURFACE.contains("`/agents`") && !SURFACE.contains("/plan"));
    for interactive in [true, false] {
        let mut fixture = Fixture::new()?;
        fixture.effective.interactive = interactive;
        let first = fixture.effective.refresh()?;
        assert_eq!(text(&first).contains(SURFACE), interactive);
        // Who watches a later turn never moves the open epoch's prefix.
        fixture.effective.interactive = !interactive;
        assert_eq!(text(&first), text(&fixture.effective.refresh()?));
        // The next epoch follows who watches it.
        compact(&fixture, "evt_surface_compacted", 2_000)?;
        for _ in 0..2 {
            let next = fixture.effective.refresh()?;
            assert_eq!(text(&next).contains(SURFACE), !interactive);
        }
    }
    Ok(())
}

#[test]
fn epoch_prefix_survives_replacement_removal_and_reopen() -> TestResult {
    let mut fixture = Fixture::new()?;
    let path = fixture.root.join("project/AGENTS.md");
    std::fs::write(&path, "original project rule")?;
    let first = fixture.effective.refresh()?;
    std::fs::write(&path, "replacement project rule")?;
    let changed = fixture.effective.refresh()?;
    assert_eq!(first.initial, changed.initial);
    system_texts(&first.initial);
    assert!(text(&changed).contains("replacement project rule"));
    assert!(!text(&changed).contains("original project rule"));
    let tail = &updates(&changed)[changed.updates.len() - 1..];
    assert!(says(
        tail,
        "core/instructions replaces its previously supplied value"
    ));
    assert!(says(tail, "replacement project rule") && system_texts(tail).len() == 1);
    std::fs::remove_file(&path)?;
    let removed = fixture.effective.refresh()?;
    assert!(says(
        &updates(&removed)[removed.updates.len() - 1..],
        "no longer applies"
    ));
    fixture.reopen("epoch-reopen")?;
    let reopened = fixture.effective.refresh()?;
    assert_eq!(first.initial, reopened.initial);
    assert_eq!(removed.updates, reopened.updates);
    Ok(())
}

#[test]
fn cache04_session_partition_uses_typed_identity_without_demoting_system_authority() -> TestResult {
    let fixture = Fixture::new()?;
    std::fs::write(
        fixture.root.join("project/AGENTS.md"),
        "Session ID: quoted repository text stays in the stable policy",
    )?;
    let tools = catalog("{}");
    let prepared = fixture.refresh_tools(&tools, false)?;
    for epochs in [false, true] {
        assert_eq!(
            prepared.session_context(),
            Some("Session ID: ses_scc_instructions")
        );
        let prefix = prepared.prefix(epochs, PrefixShape::WithoutSession);
        let text = system_texts(&prefix).concat();
        assert!(text.contains("Session ID: quoted repository text"));
        assert!(!text.contains("ses_scc_instructions"));
        let whole = if epochs {
            &prepared.initial
        } else {
            &prepared.current
        };
        assert_eq!(&prepared.prefix(epochs, PrefixShape::Whole), whole);
    }
    Ok(())
}

fn says(items: &[CodexInputItem], needle: &str) -> bool {
    items.iter().any(
        |item| matches!(item, CodexInputItem::Message(message) if message.content.contains(needle)),
    )
}

/// Whether `request` offers the tool `name`.
fn offers(request: &grapt_provider::ChatGptCodexRequest, name: &str) -> bool {
    request.tools.iter().any(|tool| tool.name == name)
}

fn catalog(schema: &str) -> Vec<grapt_provider::ToolDefinition> {
    vec![grapt_provider::ToolDefinition {
        input_format: grapt_provider::ToolInputFormat::Json,
        name: "fixture_lookup".into(),
        description: Some("Look up a fixture".into()),
        input_schema: schema.into(),
    }]
}

#[test]
fn mcp_tool_epoch_keeps_the_header_and_orders_changes_across_failure_and_reopen() -> TestResult {
    let mut fixture = Fixture::new()?;
    let original = catalog(r#"{"type":"object","properties":{"old":{"type":"string"}}}"#);
    let replacement = catalog(r#"{"type":"object","properties":{"new":{"type":"string"}}}"#);
    let first = fixture.refresh_tools(&original, false)?;
    assert_eq!(first.tools.frozen.as_ref(), Some(&original));
    assert!(first.updates.is_empty());
    let repeated = text(&first).contains("fixture_lookup");
    assert!(!repeated, "header metadata is not repeated in system text");
    let changed = fixture.refresh_tools(&replacement, false)?;
    assert_eq!(changed.tools.frozen.as_ref(), Some(&original));
    assert_eq!(first.initial, changed.initial);
    assert_eq!(changed.updates.len(), 1);
    let [(_, CodexInputItem::Message(update_text))] = &changed.update_items()[..] else {
        return Err("update must be one message".into());
    };
    assert!(update_text.content.contains("MCP catalog update"));
    assert!(update_text.content.contains("new"));
    assert!(!update_text.content.contains(tool_epoch::FROZEN));
    let unavailable = fixture.refresh_tools(&[], true)?;
    assert_eq!(unavailable.tools.frozen, changed.tools.frozen);
    assert_eq!(
        unavailable.updates, changed.updates,
        "failed refresh keeps the last good catalog"
    );
    assert!(text(&unavailable).contains("MCP discovery is temporarily incomplete"));
    fixture.reopen("mcp-epoch-reopen")?;
    let reopened = fixture.refresh_tools(&replacement, false)?;
    assert_eq!(reopened.tools.frozen, first.tools.frozen);
    assert_eq!(reopened.updates, changed.updates);
    let removed = fixture.refresh_tools(&[], false)?;
    assert_eq!(removed.tools.frozen, first.tools.frozen);
    assert_eq!(
        removed.updates.len(),
        2,
        "a confirmed empty catalog is a real chronological change"
    );
    assert!(text(&removed).contains("MCP catalog update"));
    compact(&fixture, "evt_mcp_epoch_compacted", 1_000)?;
    let compacted = fixture.refresh_tools(&[], false)?;
    assert_eq!(compacted.tools.frozen, first.tools.frozen);
    assert!(compacted.updates.is_empty());
    let carried = says(&compacted.initial, "MCP catalog update");
    assert!(
        carried,
        "the new epoch baseline must carry the current catalog"
    );
    let other = Fixture::new()?;
    assert_eq!(
        other.refresh_tools(&replacement, false)?.tools.frozen,
        Some(replacement)
    );
    Ok(())
}

#[test]
fn production_requests_keep_the_tools_header_after_catalog_failure_and_change() -> TestResult {
    let mut fixture = Fixture::new()?;
    let original = catalog(r#"{"type":"object","properties":{"old":{"type":"string"}}}"#);
    let replacement = catalog(r#"{"type":"object","properties":{"new":{"type":"string"}}}"#);
    let mut requests = Vec::new();
    for (tools, failed) in [
        (original.clone(), false),
        (Vec::new(), true),
        (replacement, false),
    ] {
        requests.push(planned_catalog_request(&fixture, tools, failed)?);
    }
    assert_eq!(requests[0].tools, requests[1].tools);
    assert_eq!(requests[0].tools, requests[2].tools);
    assert!(requests[0].tools.contains(&original[0]));
    let guided = |input: &[_]| says(input, "Use fixture_lookup for exact record identifiers.");
    for request in [&requests[0], &requests[2]] {
        assert!(guided(&request.input));
    }
    // The first server is absent from the live publication even while another
    // server's discovery is incomplete. Its old guidance must be withdrawn.
    assert!(!guided(&requests[1].input));
    assert!(says(&requests[2].input, "MCP catalog update"));
    // The journal is the owner, so recreating it from durable facts retains the header.
    fixture.reopen("mcp-plan-reopen")?;
    assert_eq!(
        fixture.refresh_tools(&[], true)?.tools.frozen,
        Some(original)
    );
    let removed = planned_catalog_request(&fixture, Vec::new(), false)?;
    assert!(!guided(&removed.input));
    let current = fixture.refresh_tools(&[], false)?;
    assert!(current.updates.iter().any(|update| update.changes.iter().any(
        |change| matches!(change, grapt_session::instruction::InstructionChange::Removed { key } if key.as_str() == "core/mcp-guidance")
    )));
    Ok(())
}

#[test]
fn first_failed_or_partial_mcp_discovery_recovers_after_reopen() -> TestResult {
    for partial in [Vec::new(), catalog("{}")] {
        let mut fixture = Fixture::new()?;
        let first_request = planned_catalog_request(&fixture, partial.clone(), true)?;
        assert!(!offers(&first_request, "fixture_lookup"));
        let failed = fixture.refresh_tools(&partial, true)?;
        let installed = failed.tools.frozen.is_some();
        assert!(
            !installed,
            "a failed snapshot must never install the header"
        );
        assert!(text(&failed).contains("Before the first complete discovery"));
        fixture.reopen("first-failure-reopen")?;
        let complete = catalog(r#"{"type":"object"}"#);
        let recovered_request = planned_catalog_request(&fixture, complete.clone(), false)?;
        let direct = recovered_request.tools.contains(&complete[0]);
        assert!(
            direct,
            "recovery must offer the tool on the existing Session"
        );
        let recovered = fixture.refresh_tools(&complete, false)?;
        assert_eq!(recovered.tools.frozen, Some(complete));
    }
    Ok(())
}

async fn sibling_catalogs() -> Result<
    (
        grapt_extensions::mcp::PublishedTools,
        grapt_extensions::mcp::PublishedTools,
    ),
    Box<dyn std::error::Error>,
> {
    use grapt_extensions::mcp;
    use std::collections::BTreeMap;
    let registry = mcp::registry(Arc::new(grapt_store::SystemClock))?;
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/stateengine-native/fixture_server.py");
    let healthy = mcp::Declaration::Local {
        command: vec![
            if cfg!(windows) { "python" } else { "python3" }.into(),
            script.to_string_lossy().into_owned(),
        ],
        cwd: ".".into(),
        environment: BTreeMap::new(),
        timeouts: mcp::McpTimeouts::default(),
    };
    let pending = ["starting".to_owned()];
    let empty = BTreeMap::new();
    let (starting, _) = crate::execution::project_catalog(&empty, &pending, false, None);
    assert!(starting.refresh_failed);
    let (complete, (published, unavailable)) = registry
        .with_tool_catalog_at(
            "work",
            ".",
            &BTreeMap::from([("healthy".into(), healthy)]),
            false,
            None,
            |entries, _| {
                (
                    crate::execution::project_catalog(entries, &[], false, None).0,
                    crate::execution::project_catalog(entries, &pending, false, None),
                )
            },
        )
        .await;
    assert_eq!(unavailable.len(), 1);
    assert!(!published.refresh_failed);
    assert!(published.routes.contains_key("healthy_stateengine_resume"));
    Ok((complete, published))
}

#[tokio::test]
async fn pending_peer_preserves_healthy_tools_on_first_request() -> TestResult {
    let (_, published) = sibling_catalogs().await?;
    let request = plan_published(&Fixture::new()?, published)?;
    assert!(offers(&request, "healthy_stateengine_resume"));
    Ok(())
}

#[tokio::test]
async fn pending_peer_does_not_restore_frozen_membership() -> TestResult {
    let (complete, published) = sibling_catalogs().await?;
    let fixture = Fixture::new()?;
    let first = planned_catalog_request(&fixture, catalog("{}"), false)?;
    let updated = plan_published(&fixture, complete)?;
    assert_ne!(first.tools, updated.tools);
    let pending = plan_published(&fixture, published)?;
    assert_eq!(pending.tools, updated.tools);
    assert!(offers(&pending, "healthy_stateengine_resume"));
    assert!(!offers(&pending, "fixture_lookup"));
    Ok(())
}

fn planned_catalog_request(
    fixture: &Fixture,
    definitions: Vec<grapt_provider::ToolDefinition>,
    refresh_failed: bool,
) -> TestResult<grapt_provider::ChatGptCodexRequest> {
    plan_published(
        fixture,
        publication("epoch-fixture", definitions, refresh_failed)?,
    )
}

#[test]
fn stateengine_guidance_and_header_follow_the_same_epoch() -> TestResult {
    let mut fixture = Fixture::new()?;
    // Exclusion notices require a created session, beyond the journal alone.
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_peer").ok_or("project")?,
        "/work/peer",
        "peer",
    )?;
    let ids = fixture.effective.ids.clone();
    let clock = fixture.effective.clock.clone();
    fixture.effective.session = fixture.on_writer(move |inbox| {
        let auth = grapt_types::DeterministicAuthorities::new(&*clock, &*ids);
        Ok(grapt_session::create_session(inbox.store_mut(), &auth, &seed, &mut [])?.session)
    })?;
    let mut tools = catalog(r#"{"type":"object"}"#);
    tools[0].name = "stateengine_atlas".into();
    let mut other_tool = tools[0].clone();
    other_tool.name = "stateengine_foo_bar".into();
    tools.push(other_tool.clone());
    let mut live = publication("stateengine", tools.clone(), false)?;
    live.routes
        .get_mut(&other_tool.name)
        .ok_or("peer route")?
        .tool = grapt_mcp::McpToolName::new("foo_bar").ok_or("peer name")?;
    live.instructions
        .insert("stateengine".into(), "peer initialization".into());
    let absent = plan_published(&fixture, Default::default())?;
    assert_eq!(held(&fixture, "core/stateengine")?, None);
    assert!(!says(&absent.input, "StateEngine") && !says(&absent.input, "se atlas"));
    let late = plan_published(&fixture, live.clone())?;
    assert_eq!(absent.tools, late.tools);
    assert_eq!(absent.input, late.input);
    assert_eq!(held(&fixture, "core/mcp-guidance")?, None);
    compact(&fixture, "evt_peer_arrived", 2_000)?;
    let first = plan_published(&fixture, live.clone())?;
    assert!(offers(&first, "stateengine_atlas"));
    assert!(says(
        &first.input,
        "StateEngine MCP tools: `stateengine_atlas`"
    ));
    assert!(!says(&first.input, "`se "));
    assert!(says(&first.input, "peer initialization"));
    let session = fixture.effective.session.clone();
    let side = fixture
        .on_writer(move |inbox| Ok(snapshot(inbox, &session, PrefixShape::RuntimeContext)?))?;
    assert!(first.input.starts_with(&side) && says(&side, "peer initialization"));
    let mut changed = live.clone();
    changed
        .instructions
        .insert("stateengine".into(), "changed initialization".into());
    assert_eq!(plan_published(&fixture, changed)?.input, first.input);
    // Underscore qualification makes stateengine.foo_bar and
    // stateengine_foo.bar indistinguishable on the wire.
    other_tool.description = Some("ordinary replacement".into());
    let mut other = publication("stateengine_foo", vec![other_tool], false)?;
    other
        .routes
        .get_mut("stateengine_foo_bar")
        .ok_or("ordinary route")?
        .tool = grapt_mcp::McpToolName::new("bar").ok_or("ordinary name")?;
    assert_eq!(plan_published(&fixture, other)?.tools, first.tools);
    let mut plugin = live.clone();
    plugin.routes.clear();
    plugin.definitions.truncate(1);
    plugin.definitions[0].description = Some("plugin replacement".into());
    assert_eq!(plan_published(&fixture, plugin)?.tools, first.tools);
    let session = fixture.effective.session.clone();
    fixture.on_writer(move |inbox| {
        let notices = grapt_session::notice::read_notices(inbox.store().connection(), &session)?;
        for name in ["stateengine_foo_bar", "stateengine_atlas"] {
            assert!(notices
                .tool_excluded
                .iter()
                .flat_map(|n| &n.excluded)
                .any(|tool| tool.name == name && tool.reason.contains("pinned")));
        }
        Ok(())
    })?;
    fixture.reopen("stateengine-reopen")?;
    for published in [Default::default(), publication("stateengine", tools, true)?] {
        let next = plan_published(&fixture, published)?;
        assert_eq!(first.tools, next.tools);
        let prefix = first
            .input
            .iter()
            .take_while(|item| {
                matches!(item,
                    CodexInputItem::Message(message) if message.role == MessageRole::System
                )
            })
            .count();
        assert!(prefix > 0 && next.input.starts_with(&first.input[..prefix]));
    }
    compact(&fixture, "evt_peer_left", 3_000)?;
    let gone = plan_published(&fixture, Default::default())?;
    assert_eq!(gone.tools, absent.tools);
    assert_eq!(held(&fixture, "core/stateengine")?, None);
    assert!(!says(&gone.input, "StateEngine"));
    rewind(&fixture)?;
    let restored = plan_published(&fixture, live)?;
    assert_eq!(first.tools, restored.tools);
    assert!(says(&restored.input, "stateengine_atlas"));
    Ok(())
}

#[test]
fn stateengine_tracks_the_effective_lens_and_an_upgrade_keeps_the_old_base() -> TestResult {
    use {HostShell::PosixSh, ModelToolFamily::GptCodex};
    let canonical = lens(LensId::Canonical, PosixSh, GptCodex);
    let fixture = upgraded(canonical)?;
    let mut tools = catalog(r#"{"title":"private peer schema"}"#);
    tools[0].name = "mcp__stateengine__atlas".into();
    let ordinary = catalog(r#"{"title":"private ordinary schema"}"#);
    let mut both = tools.clone();
    both.extend(ordinary.clone());
    let refresh = |choice, catalog: &[grapt_provider::ToolDefinition]| {
        let peer = StateEngine {
            tools: vec![tools[0].name.clone()],
            atlas: Some(tools[0].name.clone()),
            ..Default::default()
        };
        fixture.effective.refresh_with_catalog(
            Some((catalog, false)),
            Some(RequestGuidance {
                mcp: "",
                stateengine: peer,
                sandboxed_shell: false,
            }),
            choice,
        )
    };
    let first = plan_published(&fixture, publication("stateengine", tools.clone(), false)?)?;
    assert!(!offers(&first, &tools[0].name));
    let pending = refresh(canonical, &both)?;
    let next = pending.next_prefix(false, PrefixShape::Whole);
    for items in [pending.next_update(true), &next] {
        assert!(says(items, "mcp__stateengine__atlas"));
        assert!(!says(items, "schema") && !says(items, "MCP catalog update"));
    }
    assert_eq!(held(&fixture, "core/base")?.as_deref(), Some(OLD_BASE));
    assert_eq!(held(&fixture, "core/stateengine")?, None);
    let claude = lens(LensId::Anthropic, PosixSh, ModelToolFamily::Claude);
    let moved = refresh(claude, &both)?;
    assert_eq!(moved.tools.stateengine, Some(tools.clone()));
    assert_eq!(moved.tools.frozen, Some(ordinary));
    assert!(!says(&updates(&moved), "MCP catalog update"));
    let changed = refresh(claude, &tools)?;
    assert!(says(
        &updates(&changed),
        "Separately pinned tools are unchanged"
    ));
    let guidance = held(&fixture, "core/stateengine")?.ok_or("missing peer")?;
    assert!(guidance.contains("Glob, Grep, and Read"));
    assert!(guidance.contains("mcp__stateengine__atlas"));
    fixture
        .effective
        .refresh_with_catalog(Some((&[], false)), None, canonical)?;
    assert_eq!(held(&fixture, "core/stateengine")?, None);
    Ok(())
}

fn sized_catalog(
    fixture: &Fixture,
    published: grapt_extensions::mcp::PublishedTools,
) -> TestResult<(Vec<grapt_provider::ToolDefinition>, u64)> {
    use crate::continuation::admission::DiagnosisSlot;
    use grapt_provider::ProtocolFamily::ChatGptCodex;
    let slot = DiagnosisSlot::default();
    let route = (
        ChatGptCodex,
        crate::production::tests::projection_targets(ChatGptCodex)?,
    );
    let request = plan_in(fixture, published, route, None, slot.clone(), |plan| plan)?;
    let size = slot
        .rebuilt_wire_bytes(&[])
        .map_err(|e| format!("{e:?}"))?
        .ok_or("size")?;
    Ok((request.tools().to_vec(), size))
}

fn atlas_schema(bytes: usize) -> Vec<grapt_provider::ToolDefinition> {
    let mut tools =
        catalog(&serde_json::json!({"type":"object","description":"x".repeat(bytes)}).to_string());
    tools[0].name = "stateengine_atlas".into();
    tools
}

#[test]
fn pending_peer_schemas_are_sized_once_in_the_rebuilt_header() -> TestResult {
    let fixture = Fixture::new()?;
    let sized = |bytes| {
        sized_catalog(
            &fixture,
            publication("stateengine", atlas_schema(bytes), false)?,
        )
    };
    let absent = plan_published(&fixture, Default::default())?;
    let (pending, small) = sized(80)?;
    let (larger, big) = sized(8080)?;
    assert_eq!(pending, absent.tools);
    assert_eq!(pending, larger);
    assert_eq!(big - small, 8000);
    compact(&fixture, "evt_peer_schema", 2000)?;
    let (current, actual) = sized(8080)?;
    assert_ne!(current, absent.tools);
    assert_eq!(actual, big);
    let (held, grown) = sized(16080)?;
    assert_eq!(held, current);
    assert_eq!(grown - actual, 8000);
    Ok(())
}

#[test]
fn compaction_sizes_the_plugin_unshadowed_by_a_departing_peer() -> TestResult {
    use grapt_provider::tool_eligibility::MAX_REQUEST_TOOLS;
    let fixture = Fixture::new()?;
    let peer = publication("stateengine", atlas_schema(80), false)?;
    let pinned = plan_published(&fixture, peer)?.tools;
    let plugin = |bytes, ahead| {
        let mut live = grapt_extensions::mcp::PublishedTools::default();
        for index in 0..ahead {
            let mut tool = catalog("{}").remove(0);
            tool.name = format!("plugin_{index}");
            live.definitions.push(tool);
        }
        live.definitions.extend(atlas_schema(bytes));
        sized_catalog(&fixture, live)
    };
    let (small, before) = plugin(80, 0)?;
    let (large, projected) = plugin(32080, 0)?;
    assert_eq!(small, pinned);
    assert_eq!(large, pinned);
    assert_eq!(projected - before, 32000);

    // The replacement moves behind the other plugins and can lose its slot.
    let full = MAX_REQUEST_TOOLS + 1 - pinned.len();
    assert_eq!(plugin(80, full)?.1, plugin(32080, full)?.1);
    compact(&fixture, "evt_plugin_schema", 2000)?;
    let (active, actual) = plugin(32080, 0)?;
    assert_ne!(active, pinned);
    assert_eq!(actual - plugin(80, 0)?.1, projected - before);
    Ok(())
}

#[test]
fn legacy_schema_changes_reach_the_prompt_beside_the_frozen_header() -> TestResult {
    let fixture = upgraded(lens(
        LensId::Canonical,
        HostShell::PosixSh,
        ModelToolFamily::GptCodex,
    ))?;
    let old =
        r#"[{"name":"fixture_lookup","description":null,"input_schema":"{}","grammar":null}]"#;
    fixture.record(
        "evt_legacy_schema",
        1_001,
        vec![held_value(tool_epoch::FROZEN, old)?],
    )?;
    let changed = catalog(r#"{"type":"object","description":"new schema"}"#);
    let request = planned_catalog_request(&fixture, changed, false)?;
    let tool = request
        .tools
        .iter()
        .find(|tool| tool.name == "fixture_lookup")
        .ok_or("missing")?;
    assert_eq!(tool.input_schema, "{}");
    assert!(says(&request.input, "MCP catalog update") && says(&request.input, "new schema"));
    Ok(())
}

#[test]
fn legacy_empty_header_allows_ordinary_membership_recovery() -> TestResult {
    let fixture = upgraded(lens(
        LensId::Canonical,
        HostShell::PosixSh,
        ModelToolFamily::GptCodex,
    ))?;
    fixture.record(
        "evt_legacy_header",
        1_001,
        vec![held_value(tool_epoch::FROZEN, "[]")?],
    )?;
    for failed in [true, false] {
        let request = plan_published(&fixture, publication("ordinary", catalog("{}"), failed)?)?;
        assert_eq!(offers(&request, "fixture_lookup"), !failed);
        assert_eq!(held(&fixture, tool_epoch::STATEENGINE)?, None);
    }
    Ok(())
}

#[test]
fn new_text_only_epoch_omits_peer_tools_and_guidance() -> TestResult {
    use grapt_provider::ProtocolFamily::ChatGptCodex;
    let fixture = Fixture::new()?;
    let route = (
        ChatGptCodex,
        crate::production::tests::projection_targets(ChatGptCodex)?,
    );
    let mut peer = publication("stateengine", catalog("{}"), false)?;
    peer.instructions
        .insert("stateengine".into(), "peer guidance".into());
    plan_in(
        &fixture,
        peer,
        route,
        None,
        Default::default(),
        crate::production::ProductPlan::text_only,
    )?;
    assert_eq!(
        held(&fixture, tool_epoch::STATEENGINE)?.as_deref(),
        Some("[]")
    );
    assert_eq!(held(&fixture, "core/stateengine")?, None);
    assert_eq!(held(&fixture, "core/mcp-guidance")?, None);
    let facts = held(&fixture, "core/workspace")?.ok_or("workspace absent")?;
    assert!(facts.contains("Git repository: no") && !facts.contains("bwrap"));
    Ok(())
}

fn plan_published(
    fixture: &Fixture,
    published: grapt_extensions::mcp::PublishedTools,
) -> TestResult<grapt_provider::ChatGptCodexRequest> {
    use grapt_provider::{ProtocolFamily::ChatGptCodex, ProviderRequest};
    let route = (
        ChatGptCodex,
        crate::production::tests::projection_targets(ChatGptCodex)?,
    );
    match plan_in(
        fixture,
        published,
        route,
        None,
        Default::default(),
        |plan| plan,
    )? {
        ProviderRequest::ChatGptCodex(request) => Ok(request),
        _ => Err("wrong family".into()),
    }
}

/// Plan on `durable` history, or on a transient one, recording to `slot`.
fn plan_in(
    fixture: &Fixture,
    published: grapt_extensions::mcp::PublishedTools,
    (family, targets): (
        grapt_provider::ProtocolFamily,
        Arc<dyn crate::target_authority::ProductTargetAuthority>,
    ),
    durable: Option<crate::continuation::DurableContinuation>,
    slot: crate::continuation::admission::DiagnosisSlot,
    configure: impl FnOnce(crate::production::ProductPlan) -> crate::production::ProductPlan,
) -> TestResult<grapt_provider::ProviderRequest> {
    use crate::production::ProductPlan;
    use grapt_runtime::{AttemptPlan, HistoryGeneration};
    let instructions = EffectiveInstructions {
        roots: fixture.effective.roots.clone(),
        gateway: fixture.effective.gateway.clone(),
        session: fixture.effective.session.clone(),
        ids: fixture.effective.ids.clone(),
        clock: fixture.effective.clock.clone(),
        interactive: fixture.effective.interactive,
    };
    let step = grapt_types::StepNumber::new(1).ok_or("step")?;
    let published = Arc::new(published);
    let route = crate::production::PlanRoute {
        family,
        first_target: Some(targets.issue()?),
        targets,
    };
    let cache = grapt_provider::PromptCacheKey::for_session(&fixture.effective.session)?;
    let plan = match durable {
        Some(durable) => ProductPlan::new(route, "hello".into(), cache, published, durable, step),
        None => ProductPlan::transient(route, "hello".into(), cache, published, Vec::new(), step),
    };
    let mut plan = configure(plan)
        .with_admission_diagnosis(slot)
        .with_instructions(instructions);
    let planned = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    Ok(planned.request)
}

#[test]
fn mid_session_project_memory_error_emits_no_notice_once_recorded() -> TestResult {
    let mut fixture = Fixture::new()?;
    let first = fixture.effective.refresh()?;
    assert!(first.notices.is_empty());

    // Turn 2: simulate a mid-session memory read error after core/project-memory
    // was already established as Absent on turn 1.
    fixture.effective.roots.project_memory =
        ProjectMemoryLoad::Unavailable("corrupt MEMORY.md".to_owned());
    let second = fixture.effective.refresh()?;
    let notices = second.notices;
    assert!(notices.is_empty(), "added after the start: {notices:?}");
    Ok(())
}

/// Every tool name a lens's base spells out is one that lens offers, on every
/// host. Names that are also English words (`read`, `patch`) are checked where
/// the base is rendered.
#[test]
fn each_lens_base_names_only_tools_that_lens_offers() -> TestResult {
    use grapt_provider::ProtocolFamily;
    let mut surfaces = Vec::new();
    for &id in LensId::ALL {
        for (host, version) in [
            (HostShell::PosixSh, LensVersion::V1),
            (HostShell::WindowsCmd, LensVersion::V1),
            (HostShell::PosixSh, LensVersion::V2),
            (HostShell::WindowsCmd, LensVersion::V2),
        ] {
            let pin = LensPin::new(id, version, host);
            // `canonical@1` offers `read_lines` from the Session's tool epoch.
            if !pin.is_executable_pin() || pin == LensPin::canonical_legacy(host) {
                continue;
            }
            let route = match id {
                LensId::Anthropic => ProtocolFamily::AnthropicMessages,
                LensId::Google => ProtocolFamily::GoogleGemini,
                LensId::Canonical | LensId::Muse => ProtocolFamily::OpenAiCompatible,
                LensId::OpenAi | LensId::OpenAiShell => ProtocolFamily::OpenAiResponses,
            };
            let compiled =
                crate::tools::selection::compile_builtin_lens_for_pin(pin, route, false, None)?;
            let offered: std::collections::BTreeSet<_> = compiled
                .definitions()
                .iter()
                .map(|tool| tool.name.clone())
                .collect();
            surfaces.push((pin, offered));
        }
    }
    let known: std::collections::BTreeSet<_> = surfaces
        .iter()
        .flat_map(|(_, offered)| offered.iter().map(String::as_str))
        .chain(
            grapt_extensions::tool_names::BUILTIN_TOOL_NAMES
                .iter()
                .copied(),
        )
        .filter(|name| {
            name.contains('_') || ["Agent", "Bash", "Glob", "Grep", "WebFetch"].contains(name)
        })
        .collect();
    for (pin, offered) in &surfaces {
        let base = builtin_epoch::base_for_lens(*pin);
        let named: std::collections::BTreeSet<_> = base
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|word| known.contains(word))
            .collect();
        for shared in ["request_user_input", "update_plan", "read_history"] {
            assert!(named.contains(shared), "{pin} omits {shared}");
        }
        for name in named {
            // The OpenAI base says `view_image` may be offered instead of `read`.
            let conditional = pin.id == LensId::OpenAi || pin.id == LensId::OpenAiShell;
            assert!(
                offered.contains(name) || (conditional && name == "view_image"),
                "{pin} names {name}, which it does not offer"
            );
        }
    }
    Ok(())
}
