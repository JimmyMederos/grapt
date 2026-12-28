use super::*;
use crate::application::test_gateway::TestGateway;
use crate::test_clock::FixedClock;
use crate::tmp_guard::Dir;
use grapt_store::{AggregateId, EventStore};
use grapt_types::{IdToken, Timestamp};
use std::sync::atomic::{AtomicU64, Ordering};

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
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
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
    fn replace_store(&mut self, store: EventStore) -> Result<(), String> {
        self.inbox = TestGateway::start(store)?;
        self.effective.gateway = self.inbox.gateway();
        Ok(())
    }
    /// Run fixture work on the inbox writer and wait for it.
    fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(
                &mut grapt_session::inbox::LentInbox<'_>,
            ) -> Result<R, Box<dyn std::error::Error + Send + Sync>>
            + Send
            + 'static,
    ) -> Result<R, Box<dyn std::error::Error>> {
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
fn text(prepared: &PreparedInstructions) -> String {
    let mut items = prepared.current.clone();
    items.extend(prepared.notices.clone());
    items
        .iter()
        .map(|item| match item {
            CodexInputItem::Message(message) => {
                assert_eq!(message.role, MessageRole::System);
                message.content.as_str()
            }
            _ => panic!("instruction source produced a tool item"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn scc_instructions_refresh_preserves_order_epoch_and_restart(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = Fixture::new()?;
    std::fs::write(fixture.root.join("config/AGENTS.md"), "global rule")?;
    std::fs::write(fixture.root.join("project/AGENTS.md"), "project rule")?;
    std::fs::write(fixture.root.join("project/sub/AGENTS.md"), "near rule")?;
    std::fs::write(fixture.root.join("AGENTS.md"), "foreign rule")?;
    let first = text(&fixture.effective.refresh()?);
    assert!(
        first.contains("global rule")
            && first.contains("near rule")
            && first.contains("project rule")
    );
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
    let mut store = EventStore::open(&fixture.root.join("events.sqlite3"), "scc-restart")?;
    store.elect_writer(&AggregateId::Session(fixture.effective.session.clone()))?;
    fixture.replace_store(store)?;
    assert_eq!(changed, text(&fixture.effective.refresh()?));
    Ok(())
}

#[test]
fn scc_unavailable_is_not_empty_or_removed() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("project/AGENTS.md");
    std::fs::create_dir(&file)?;
    assert!(fixture.effective.refresh().is_err());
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
fn scc_session_context_renders_strings_and_excludes_the_superseded_identity_packet(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let session = fixture.effective.session.clone();
    fixture.on_writer(move |inbox| {
        InstructionService::put_entry(
            inbox.store_mut(),
            &session,
            &InstructionKey::new("writing").ok_or("key")?,
            r#""Use concise reports.""#,
            1,
        )?;
        InstructionService::put_entry(
            inbox.store_mut(),
            &session,
            &InstructionKey::new("stateengine-identity").ok_or("key")?,
            r#"{"scope":"project","project_id":"fixture","agent_id":"agt_fixture","instruction":"Keep the coding task moving","assembled_model_input":"SCC_OLD_PACKET: call resume yourself"}"#,
            1,
        )?;
        Ok(())
    })?;
    let rendered = text(&fixture.effective.refresh()?);
    assert!(rendered.contains("Session context writing:\nUse concise reports."));
    assert!(rendered.contains("Keep the coding task moving"));
    assert!(!rendered.contains("SCC_OLD_PACKET"));
    assert!(rendered.contains(crate::application::stateengine_resume::BOUND_RESUME_GUIDANCE));
    Ok(())
}

// SKILLS-DELEGATION-01 J01: scope, precedence and distinct failure classes.

#[test]
fn skd_precedence_is_stated_once_and_discovery_order_is_preserved(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    std::fs::write(fixture.root.join("config/AGENTS.md"), "global rule")?;
    std::fs::write(fixture.root.join("project/AGENTS.md"), "project rule")?;
    std::fs::write(fixture.root.join("project/sub/AGENTS.md"), "near rule")?;
    let rendered = text(&fixture.effective.refresh()?);
    assert_eq!(rendered.matches("AGENTS.md precedence:").count(), 1);
    let precedence = rendered.find("AGENTS.md precedence:");
    assert!(precedence < rendered.find("global rule"));
    assert!(rendered.find("global rule") < rendered.find("near rule"));
    assert!(rendered.find("near rule") < rendered.find("project rule"));
    Ok(())
}

#[test]
fn skd_absent_instructions_render_no_precedence_statement() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = Fixture::new()?;
    let rendered = text(&fixture.effective.refresh()?);
    assert!(!rendered.contains("AGENTS.md precedence:"));
    assert!(!rendered.contains("Instructions from:"));
    Ok(())
}

#[test]
fn skd_non_utf8_instructions_are_unavailable_not_empty() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("project/AGENTS.md");
    std::fs::write(&file, "last good rule")?;
    let good = text(&fixture.effective.refresh()?);
    assert!(good.contains("last good rule"));
    std::fs::write(&file, [0xff, 0xfe, 0x00, 0x41])?;
    let after = text(&fixture.effective.refresh()?);
    assert!(
        after.contains("last good rule"),
        "last known good was dropped"
    );
    assert!(
        after.contains("not UTF-8"),
        "the failure lost its reason: {after}"
    );
    Ok(())
}

#[test]
fn skd_oversized_instructions_are_unavailable_not_truncated(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("project/AGENTS.md");
    std::fs::write(&file, "last good rule")?;
    fixture.effective.refresh()?;
    std::fs::write(&file, "x".repeat(MAX_FILE_BYTES + 1))?;
    let after = text(&fixture.effective.refresh()?);
    assert!(after.contains("last good rule"));
    assert!(after.contains("bounded regular file"));
    assert!(
        !after.contains(&"x".repeat(1024)),
        "an oversized file leaked into the request"
    );
    Ok(())
}

#[test]
fn skd_deleted_instructions_are_withdrawn() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("project/sub/AGENTS.md");
    std::fs::write(&file, "temporary rule")?;
    assert!(text(&fixture.effective.refresh()?).contains("temporary rule"));
    std::fs::remove_file(&file)?;
    let after = text(&fixture.effective.refresh()?);
    assert!(!after.contains("temporary rule"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn skd_project_instructions_linking_outside_the_project_are_refused(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    std::fs::write(fixture.root.join("project/AGENTS.md"), "project rule")?;
    let good = text(&fixture.effective.refresh()?);
    assert!(good.contains("project rule"));
    std::fs::write(fixture.root.join("outside.md"), "foreign linked rule")?;
    std::os::unix::fs::symlink(
        fixture.root.join("outside.md"),
        fixture.root.join("project/sub/AGENTS.md"),
    )?;
    let after = text(&fixture.effective.refresh()?);
    assert!(
        !after.contains("foreign linked rule"),
        "a foreign file contributed"
    );
    assert!(
        after.contains("project rule"),
        "last known good was dropped"
    );
    assert!(after.contains("resolves outside the directory it governs"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn skd_project_instructions_refuse_in_scope_sibling_and_dangling_symlinks(
) -> Result<(), Box<dyn std::error::Error>> {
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
    std::os::unix::fs::symlink(
        fixture.root.join("project/sibling/real-rules.txt"),
        fixture.root.join("project/sub/AGENTS.override.md"),
    )?;
    let after_sibling = text(&fixture.effective.refresh()?);
    assert!(
        !after_sibling.contains("sibling linked rule"),
        "in-scope sibling symlink contributed"
    );
    assert!(
        after_sibling.contains("must not be a symlink"),
        "expected symlink refusal, got: {after_sibling}"
    );

    // Dangling symlink must also be refused before its target is ever created.
    std::fs::remove_file(fixture.root.join("project/sub/AGENTS.override.md"))?;
    std::os::unix::fs::symlink(
        fixture.root.join("project/sibling/future-target.txt"),
        fixture.root.join("project/sub/AGENTS.md"),
    )?;
    let after_dangling = text(&fixture.effective.refresh()?);
    assert!(
        after_dangling.contains("must not be a symlink"),
        "expected dangling symlink refusal, got: {after_dangling}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn skd_scoped_instructions_refuse_in_scope_sibling_and_dangling_symlinks(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    std::fs::create_dir_all(session.join("a"))?;
    std::fs::create_dir_all(session.join("sibling"))?;
    std::fs::write(session.join("sibling/rules.txt"), "scoped sibling rule")?;
    std::os::unix::fs::symlink(
        session.join("sibling/rules.txt"),
        session.join("a/AGENTS.md"),
    )?;
    let canonical = std::fs::canonicalize(&session)?;
    let scoped = scoped_for_read(&canonical, &canonical.join("a/file.rs")).instructions;
    assert_eq!(scoped.len(), 1);
    match &scoped[0].content {
        Err(reason) => assert!(reason.contains("must not be a symlink"), "{reason}"),
        Ok(content) => panic!("in-scope sibling symlink was delivered: {content}"),
    }

    std::fs::remove_file(session.join("a/AGENTS.md"))?;
    std::os::unix::fs::symlink(
        session.join("sibling/dangling.txt"),
        session.join("a/AGENTS.override.md"),
    )?;
    let scoped = scoped_for_read(&canonical, &canonical.join("a/file.rs")).instructions;
    assert_eq!(scoped.len(), 1);
    match &scoped[0].content {
        Err(reason) => assert!(reason.contains("must not be a symlink"), "{reason}"),
        Ok(content) => panic!("dangling symlink was delivered: {content}"),
    }

    // A scoped `..` import crossing an in-scope directory symlink must still be
    // refused by the link-refusing component walk, while a real directory `..`
    // import inside scope continues to work.
    std::fs::remove_file(session.join("a/AGENTS.override.md"))?;
    std::fs::create_dir_all(session.join("real_dir"))?;
    std::fs::write(session.join("target.md"), "real parent import target")?;
    std::fs::write(session.join("a/target.md"), "lexical target in a")?;
    std::os::unix::fs::symlink(session.join("real_dir"), session.join("a/dir_symlink"))?;
    std::fs::write(session.join("a/AGENTS.md"), "@dir_symlink/../target.md\n")?;
    let via_symlink = scoped_for_read(&canonical, &canonical.join("a/file.rs")).instructions;
    let symlink_contents: Vec<_> = via_symlink.iter().map(|item| &item.content).collect();
    assert!(
        via_symlink.iter().any(|item| item
            .content
            .as_ref()
            .is_err_and(|r| r.contains("must not be a symlink"))),
        "dir_symlink/../target.md was not refused as a symlink: {symlink_contents:?}"
    );
    assert!(
        !via_symlink.iter().any(|item| item
            .content
            .as_ref()
            .is_ok_and(|c| c.contains("real parent import target"))),
        "dir_symlink/../target.md delivered content through a symlink: {symlink_contents:?}"
    );

    std::fs::write(session.join("a/AGENTS.md"), "@../target.md\n")?;
    let via_real = scoped_for_read(&canonical, &canonical.join("a/file.rs")).instructions;
    let real_contents: Vec<_> = via_real.iter().map(|item| &item.content).collect();
    assert!(
        via_real.iter().any(|item| item
            .content
            .as_ref()
            .is_ok_and(|c| c.contains("real parent import target"))),
        "real parent import inside scope failed: {real_contents:?}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn skd_scoped_instructions_succeed_beneath_execute_only_ancestor(
) -> Result<(), Box<dyn std::error::Error>> {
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
fn skd_global_instructions_may_link_into_a_dotfiles_tree() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = Fixture::new()?;
    std::fs::write(fixture.root.join("dotfiles.md"), "dotfiles rule")?;
    std::os::unix::fs::symlink(
        fixture.root.join("dotfiles.md"),
        fixture.root.join("config/AGENTS.md"),
    )?;
    let rendered = text(&fixture.effective.refresh()?);
    assert!(rendered.contains("dotfiles rule"));
    Ok(())
}

#[test]
fn skd_scoped_instructions_cover_only_directories_below_the_session(
) -> Result<(), Box<dyn std::error::Error>> {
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
fn skd_unusable_scoped_instructions_are_reported_not_dropped(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    std::fs::create_dir_all(session.join("a"))?;
    std::fs::write(session.join("a/AGENTS.md"), [0xff, 0xfe])?;
    let session = std::fs::canonicalize(&session)?;
    let scoped = scoped_for_read(&session, &session.join("a/file.rs")).instructions;
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].path, "a/AGENTS.md");
    match &scoped[0].content {
        Err(reason) => assert!(reason.contains("not UTF-8"), "{reason}"),
        Ok(content) => panic!("an unreadable scoped file was delivered: {content}"),
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn skd_scoped_instructions_linking_outside_the_session_are_refused(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    std::fs::create_dir_all(session.join("a"))?;
    std::fs::write(fixture.root.join("outside.md"), "foreign scoped rule")?;
    std::os::unix::fs::symlink(fixture.root.join("outside.md"), session.join("a/AGENTS.md"))?;
    let session = std::fs::canonicalize(&session)?;
    let scoped = scoped_for_read(&session, &session.join("a/file.rs")).instructions;
    assert_eq!(scoped.len(), 1);
    match &scoped[0].content {
        Err(reason) => assert!(reason.contains("resolves outside"), "{reason}"),
        Ok(content) => panic!("a foreign scoped file was delivered: {content}"),
    }
    Ok(())
}

#[test]
fn skd_scoped_instructions_stop_at_their_aggregate_bound() -> Result<(), Box<dyn std::error::Error>>
{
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
    match &scoped[1].content {
        Err(reason) => assert!(reason.contains("exceed 64 KiB"), "{reason}"),
        Ok(_) => panic!("the aggregate bound was not enforced"),
    }
    Ok(())
}

#[test]
fn skd_scoped_only_reads_carry_the_precedence_contract() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let session = fixture.root.join("project/sub");
    std::fs::create_dir_all(session.join("pkg/deep"))?;
    std::fs::write(session.join("pkg/AGENTS.md"), "parent: four spaces")?;
    std::fs::write(session.join("pkg/deep/AGENTS.md"), "child: two spaces")?;
    let session = std::fs::canonicalize(&session)?;
    let rendered = scoped_for_read(&session, &session.join("pkg/deep/file.rs")).render_text();
    let contract = rendered
        .find(SCOPED_PRECEDENCE)
        .ok_or("no precedence contract")?;
    let child = rendered
        .find("child: two spaces")
        .ok_or("child rule missing")?;
    let parent = rendered
        .find("parent: four spaces")
        .ok_or("parent rule missing")?;
    assert!(contract < child && child < parent, "{rendered}");
    assert!(SCOPED_PRECEDENCE.contains("user gives in this conversation override"));
    assert!(scoped_for_read(&session, &session.join("top.rs"))
        .render_text()
        .is_empty());
    Ok(())
}

#[test]
fn skd_the_scoped_walk_reports_its_bound_exactly() -> Result<(), Box<dyn std::error::Error>> {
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
fn skd_skill_guidance_defers_metadata_until_discovery() -> Result<(), Box<dyn std::error::Error>> {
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
fn skd_an_unreadable_skill_catalog_does_not_stop_a_new_session(
) -> Result<(), Box<dyn std::error::Error>> {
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
fn skd_a_broken_skill_catalog_keeps_the_last_guidance() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = Fixture::new()?;
    fixture.effective.roots.skills =
        SkillsLoad::Loaded(vec![skill("release-notes", "Draft release notes.")]);
    fixture.effective.refresh()?;
    // Restart: the last guidance comes from the durable store, not memory.
    let mut store = EventStore::open(&fixture.root.join("events.sqlite3"), "skd-restart")?;
    store.elect_writer(&AggregateId::Session(fixture.effective.session.clone()))?;
    fixture.replace_store(store)?;
    fixture.effective.roots.skills =
        SkillsLoad::Unavailable("skill directory is unreadable".to_owned());
    let rendered = text(&fixture.effective.refresh()?);
    assert!(
        rendered.contains("1 available skills"),
        "last guidance dropped"
    );
    assert!(rendered.contains("skill directory is unreadable"));
    Ok(())
}

#[test]
fn skd_no_offered_skills_withdraws_the_guidance() -> Result<(), Box<dyn std::error::Error>> {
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
fn a_session_keeps_its_epochs_base_bytes_and_tools_across_a_rewind(
) -> Result<(), Box<dyn std::error::Error>> {
    let shown = |request: &grapt_provider::ChatGptCodexRequest| {
        let names: Vec<_> = request.tools.iter().map(|tool| tool.name.clone()).collect();
        let input = format!("{:?}", request.input);
        let base = input.contains("read_lines reads source with line numbers.");
        (
            names.contains(&"read_lines".to_owned()),
            names.contains(&"subagent".to_owned()),
            base,
        )
    };
    let current = Fixture::new()?;
    assert_eq!(
        shown(&planned_catalog_request(&current, Vec::new(), false)?),
        (false, false, false)
    );
    // A Session that began before the record holds the base it began with.
    let legacy = Fixture::new()?;
    let observations = vec![SourceObservation::Available {
        key: key("core/base")?,
        value: InstructionValue::Text(builtin_epoch::base_for_lens(LensPin::canonical_legacy(
            HostShell::current_default(),
        ))),
    }];
    {
        let input = RefreshInput {
            event: "evt_legacy_baseline".parse()?,
            session: legacy.effective.session.clone(),
            created_ms: 1,
            required: Vec::new(),
            observations,
        };
        legacy.on_writer(move |inbox| {
            InstructionService::refresh(inbox.store_mut(), input)?;
            Ok(())
        })?;
    }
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
fn an_epoch_a_newer_grapt_recorded_is_kept_across_a_rewind(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let text = |value: &str| InstructionValue::Text(value.to_owned());
    {
        let input = RefreshInput {
            event: "evt_newer_baseline".parse()?,
            session: fixture.effective.session.clone(),
            created_ms: 1,
            required: Vec::new(),
            observations: vec![
                SourceObservation::Available {
                    key: key("core/base")?,
                    value: text("newer base"),
                },
                SourceObservation::Available {
                    key: key(builtin_epoch::KEY)?,
                    value: text("3"),
                },
            ],
        };
        fixture.on_writer(move |inbox| {
            InstructionService::refresh(inbox.store_mut(), input)?;
            Ok(())
        })?;
    }
    // A rewind clears both; the refresh restores the ones the Session held.
    for rewound in [false, true] {
        if rewound {
            rewind(&fixture)?;
        }
        let request = planned_catalog_request(&fixture, Vec::new(), false)?;
        let names: Vec<_> = request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(!names.contains(&"read_lines") && !names.contains(&"subagent"));
        assert!(format!("{:?}", request.input).contains("newer base"));
        assert_eq!(held(&fixture, "core/base")?.as_deref(), Some("newer base"));
        assert_eq!(held(&fixture, builtin_epoch::KEY)?.as_deref(), Some("3"));
    }
    Ok(())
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
fn a_model_switch_moves_an_auto_lens_with_its_guidance_and_date(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::tool_lens::LensSelection;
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
        (4, ModelToolFamily::Gemini, "google@1+sh", "1970-01-05"),
    ] {
        fixture.effective.clock = Arc::new(Day(day));
        let (selection, host) = (LensSelection::Auto, HostShell::PosixSh);
        let choice = LensChoice {
            pin: grapt_engine::tool_lens::resolve_pin(selection, family, host, true),
            family,
            auto: true,
        };
        let through = fixture.history().ok().map(|history| history.through);
        let prepared = fixture.effective.refresh_with_catalog(None, None, choice)?;
        let pin = prepared
            .tools
            .lens
            .effective_pin(&prepared.tools.epoch, host);
        assert_eq!(pin.to_string(), lens);
        let shown = text(&prepared);
        assert!(
            shown.contains(&format!("Current UTC date: {date}")),
            "{shown}"
        );
        let reader = match family {
            ModelToolFamily::Claude => "and Read reads",
            ModelToolFamily::Gemini => "and read_file reads",
            ModelToolFamily::Muse => "and read reads UTF-8",
            ModelToolFamily::GptCodex | ModelToolFamily::Unknown => "and read reads files",
        };
        assert!(shown.contains(reader), "{shown}");
        // Staying on one family writes nothing, so the cached prefix holds.
        let unmoved = Some(fixture.history()?.through) == through;
        assert_eq!(unmoved, previous == Some(family), "{family:?} on day {day}");
        previous = Some(family);
        let updates = format!(
            "{:?}",
            prepared
                .updates
                .iter()
                .map(epoch_update)
                .collect::<Vec<_>>()
        );
        assert!(!updates.contains("core/tool-lens"), "{updates}");
    }
    Ok(())
}

#[test]
fn core_date_stays_frozen_across_utc_midnight_for_all_lenses_and_refreshes_on_compaction(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::tool_lens::LensSelection;
    for family in [
        ModelToolFamily::Claude,
        ModelToolFamily::GptCodex,
        ModelToolFamily::Gemini,
    ] {
        let mut fixture = Fixture::new()?;
        let host = HostShell::PosixSh;
        let choice = LensChoice {
            pin: grapt_engine::tool_lens::resolve_pin(LensSelection::Auto, family, host, true),
            family,
            auto: true,
        };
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
fn rewind(fixture: &Fixture) -> Result<(), Box<dyn std::error::Error>> {
    let session = fixture.effective.session.clone();
    fixture.on_writer(move |inbox| {
        let data = serde_json::json!({"sessionID": session.as_str(), "to": "msg_boundary"});
        let aggregate = AggregateId::Session(session.clone());
        let writer = inbox.store_mut().fencing_token(&aggregate)?;
        let input = grapt_store::AppendInput {
            id: &"evt_rewind".parse()?,
            aggregate,
            writer,
            kind_name: "session.revert.committed",
            version: grapt_types::EventVersion::new(1).ok_or("version")?,
            created_ms: 2,
            data: &data,
        };
        let projector = &mut grapt_session::instruction::InstructionProjector;
        inbox
            .store_mut()
            .append(input, &mut [projector])?
            .1
            .discard();
        Ok(())
    })
}

/// Compact the Session, which begins its next instruction epoch.
fn compact(
    fixture: &Fixture,
    event: &'static str,
    created_ms: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let session = fixture.effective.session.clone();
    fixture.on_writer(move |inbox| {
        let aggregate = AggregateId::Session(session.clone());
        let writer = inbox.store().fencing_token(&aggregate)?;
        let data = serde_json::json!({"sessionID":session.as_str(), "reason":"auto", "text":"compacted", "recent":"recent"});
        let input = grapt_store::AppendInput {
            id: &event.parse()?,
            aggregate,
            writer,
            kind_name: "session.compaction.ended",
            version: grapt_types::EventVersion::new(1).ok_or("version")?,
            created_ms,
            data: &data,
        };
        let projector = &mut grapt_session::instruction::InstructionProjector;
        inbox
            .store_mut()
            .append(input, &mut [projector])?
            .1
            .discard();
        Ok(())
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
fn held(fixture: &Fixture, name: &str) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let (session, name) = (fixture.effective.session.clone(), key(name)?);
    fixture.on_writer(move |inbox| {
        let current = InstructionService::current(inbox.store(), &session)?;
        let mut values = current.values.unwrap_or_default().into_iter();
        Ok(values.find(|row| row.key == name).map(|row| row.value))
    })
}

const OLD_BASE: &str = "the base an earlier Grapt recorded";

/// An open Session as an earlier Grapt left it: its own base, no surface.
fn upgraded(choice: LensChoice) -> Result<Fixture, Box<dyn std::error::Error>> {
    let mut fixture = Fixture::new()?;
    fixture.effective.refresh_with_catalog(None, None, choice)?;
    let input = RefreshInput {
        event: "evt_earlier_grapt".parse()?,
        session: fixture.effective.session.clone(),
        created_ms: 1_000,
        required: Vec::new(),
        observations: vec![SourceObservation::Available {
            key: key("core/base")?,
            value: InstructionValue::Text(OLD_BASE.to_owned()),
        }],
    };
    fixture.on_writer(move |inbox| {
        InstructionService::refresh(inbox.store_mut(), input)?;
        Ok(())
    })?;
    fixture.effective.interactive = true;
    Ok(fixture)
}

#[test]
fn an_open_session_keeps_its_base_across_an_upgrade_until_its_lens_or_epoch_changes(
) -> Result<(), Box<dyn std::error::Error>> {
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
        // A new epoch takes both.
        compact(&fixture, "evt_upgraded_compacted", 2_000)?;
        fixture.effective.refresh_with_catalog(None, None, choice)?;
        assert_eq!(held(&fixture, "core/base")?, base(choice));
        assert_eq!(held(&fixture, "core/surface")?.as_deref(), Some(SURFACE));

        // The model changes family, so the recorded base names absent tools.
        let moved = lens(LensId::Google, SH, Gemini);
        let fixture = upgraded(choice)?;
        fixture.effective.refresh_with_catalog(None, None, moved)?;
        assert_eq!(held(&fixture, "core/base")?, base(moved));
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
fn a_window_attached_after_a_cross_host_resume_waits_for_the_next_epoch(
) -> Result<(), Box<dyn std::error::Error>> {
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

/// The request a compaction leaves carries what its new epoch takes. The one
/// before it is sized with that, so what admission accepted still fits.
#[test]
fn a_compaction_is_sized_with_what_its_new_epoch_takes() -> Result<(), Box<dyn std::error::Error>> {
    use crate::continuation::{admission::DiagnosisSlot, DurableContinuation};
    let choice = lens(
        LensId::Canonical,
        HostShell::PosixSh,
        ModelToolFamily::GptCodex,
    );
    // A provider that takes updates keeps the old base beside the new one.
    for epochs in [true, false] {
        let fixture = upgraded(choice)?;
        compact(&fixture, "evt_sized_first", 2_000)?;
        // An epoch an earlier Grapt began, so its baseline is the old base.
        let input = RefreshInput {
            event: "evt_sized_begun".parse()?,
            session: fixture.effective.session.clone(),
            created_ms: 2_001,
            required: Vec::new(),
            observations: vec![SourceObservation::AvailableForEpoch {
                key: key("core/base")?,
                value: InstructionValue::Text(OLD_BASE.to_owned()),
            }],
        };
        fixture.on_writer(move |inbox| {
            InstructionService::refresh(inbox.store_mut(), input)?;
            Ok(())
        })?;
        let history = [CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "hello".into(),
        })];
        let sized = || -> Result<(String, u64), Box<dyn std::error::Error>> {
            let slot = DiagnosisSlot::default();
            let (continuation, _scratch) = DurableContinuation::empty_for_test("sized-epoch")?;
            let context = epochs.then_some(continuation);
            let request = plan_in(&fixture, Default::default(), context, slot.clone())?;
            let bytes = slot
                .rebuilt_wire_bytes(&history)
                .map_err(|error| format!("{error:?}"))?;
            Ok((format!("{request:?}"), bytes.ok_or("no recorded request")?))
        };
        let (open, expected) = sized()?;
        assert!(open.contains(OLD_BASE) && !open.contains("core/surface"));
        compact(&fixture, "evt_sized_second", 3_000)?;
        let (_, actual) = sized()?;
        let new = held(&fixture, "core/base")?.ok_or("base")?;
        assert!(new.len() > OLD_BASE.len() + 1_000);
        assert_eq!(held(&fixture, "core/surface")?.as_deref(), Some(SURFACE));
        assert!(
            (actual..actual + 200).contains(&expected),
            "epochs {epochs}: sized {expected}, sent {actual}"
        );
    }
    Ok(())
}

#[test]
fn only_an_interactive_session_is_told_of_the_terminal() -> Result<(), Box<dyn std::error::Error>> {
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
fn epoch_prefix_survives_replacement_removal_and_reopen() -> Result<(), Box<dyn std::error::Error>>
{
    let mut fixture = Fixture::new()?;
    let path = fixture.root.join("project/AGENTS.md");
    std::fs::write(&path, "original project rule")?;
    let first = fixture.effective.refresh()?;
    let source_text = |items: &[CodexInputItem]| {
        items
            .iter()
            .map(|item| match item {
                CodexInputItem::Message(message) => message.content.clone(),
                _ => panic!("instruction context contains a non-message"),
            })
            .collect::<Vec<_>>()
    };
    std::fs::write(&path, "replacement project rule")?;
    let changed = fixture.effective.refresh()?;
    assert_eq!(source_text(&first.initial), source_text(&changed.initial));
    assert!(text(&changed).contains("replacement project rule"));
    assert!(!text(&changed).contains("original project rule"));
    let update = changed.updates.last().ok_or("replacement update missing")?;
    let tail = source_text(&[epoch_update(update)]).join("\n");
    assert!(tail.contains("core/instructions replaces its previously supplied value"));
    assert!(tail.contains("replacement project rule"));
    std::fs::remove_file(&path)?;
    let removed = fixture.effective.refresh()?;
    let update = removed.updates.last().ok_or("removal update missing")?;
    assert!(source_text(&[epoch_update(update)])
        .join("\n")
        .contains("no longer applies"));
    let mut store = EventStore::open(&fixture.root.join("events.sqlite3"), "epoch-reopen")?;
    store.elect_writer(&AggregateId::Session(fixture.effective.session.clone()))?;
    fixture.replace_store(store)?;
    let reopened = fixture.effective.refresh()?;
    assert_eq!(source_text(&first.initial), source_text(&reopened.initial));
    assert_eq!(removed.updates, reopened.updates);
    Ok(())
}

#[test]
fn cache04_session_partition_uses_typed_identity_without_demoting_system_authority(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    std::fs::write(
        fixture.root.join("project/AGENTS.md"),
        "Session ID: quoted repository text stays in the stable policy",
    )?;
    let tools = catalog("{}");
    let prepared = fixture
        .effective
        .refresh_with_tools(Some((&tools, false)))?;
    for epochs in [false, true] {
        assert_eq!(
            prepared.session_context(),
            Some("Session ID: ses_scc_instructions")
        );
        let prefix = prepared.prefix(epochs, false);
        let mut text = String::new();
        for item in prefix {
            let CodexInputItem::Message(message) = item else {
                panic!("instruction was not System text")
            };
            assert_eq!(message.role, MessageRole::System);
            text.push_str(&message.content);
        }
        assert!(text.contains("Session ID: quoted repository text"));
        assert!(!text.contains("ses_scc_instructions"));
        assert_eq!(
            prepared.prefix(epochs, true),
            if epochs {
                prepared.initial.clone()
            } else {
                prepared.current.clone()
            }
        );
    }
    Ok(())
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
fn mcp_tool_epoch_keeps_the_header_and_orders_changes_across_failure_and_reopen(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = Fixture::new()?;
    let original = catalog(r#"{"type":"object","properties":{"old":{"type":"string"}}}"#);
    let replacement = catalog(r#"{"type":"object","properties":{"new":{"type":"string"}}}"#);
    let first = fixture
        .effective
        .refresh_with_tools(Some((&original, false)))?;
    assert_eq!(first.tools.frozen.as_ref(), Some(&original));
    assert!(first.updates.is_empty());
    assert!(
        !text(&first).contains("fixture_lookup"),
        "header metadata is not repeated in system text"
    );
    let changed = fixture
        .effective
        .refresh_with_tools(Some((&replacement, false)))?;
    assert_eq!(changed.tools.frozen.as_ref(), Some(&original));
    assert_eq!(first.initial, changed.initial);
    assert_eq!(changed.updates.len(), 1);
    let update = changed.updates.first().ok_or("missing catalog update")?;
    let CodexInputItem::Message(update_text) = epoch_update(update) else {
        return Err("update must be a message".into());
    };
    assert!(update_text.content.contains("MCP catalog update"));
    assert!(update_text.content.contains("new"));
    assert!(!update_text.content.contains(tool_epoch::FROZEN));
    let unavailable = fixture.effective.refresh_with_tools(Some((&[], true)))?;
    assert_eq!(unavailable.tools.frozen, changed.tools.frozen);
    assert_eq!(
        unavailable.updates, changed.updates,
        "failed refresh keeps the last good catalog"
    );
    assert!(text(&unavailable).contains("MCP discovery is temporarily incomplete"));
    let mut store = EventStore::open(&fixture.root.join("events.sqlite3"), "mcp-epoch-reopen")?;
    store.elect_writer(&AggregateId::Session(fixture.effective.session.clone()))?;
    fixture.replace_store(store)?;
    let reopened = fixture
        .effective
        .refresh_with_tools(Some((&replacement, false)))?;
    assert_eq!(reopened.tools.frozen, first.tools.frozen);
    assert_eq!(reopened.updates, changed.updates);
    let removed = fixture.effective.refresh_with_tools(Some((&[], false)))?;
    assert_eq!(removed.tools.frozen, first.tools.frozen);
    assert_eq!(
        removed.updates.len(),
        2,
        "a confirmed empty catalog is a real chronological change"
    );
    assert!(text(&removed).contains("MCP catalog update"));
    compact(&fixture, "evt_mcp_epoch_compacted", 1_000)?;
    let compacted = fixture.effective.refresh_with_tools(Some((&[], false)))?;
    assert_eq!(compacted.tools.frozen, first.tools.frozen);
    assert!(compacted.updates.is_empty());
    assert!(compacted.initial.iter().any(|item| matches!(item, CodexInputItem::Message(message) if message.content.contains("MCP catalog update"))), "compaction must carry the current catalog into the new epoch baseline");
    let other = Fixture::new()?;
    assert_eq!(
        other
            .effective
            .refresh_with_tools(Some((&replacement, false)))?
            .tools
            .frozen,
        Some(replacement)
    );
    Ok(())
}

#[test]
fn production_requests_keep_the_tools_header_after_catalog_failure_and_change(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = Fixture::new()?;
    let original = catalog(r#"{"type":"object","properties":{"old":{"type":"string"}}}"#);
    let replacement = catalog(r#"{"type":"object","properties":{"new":{"type":"string"}}}"#);
    let mut requests = Vec::new();
    for (definitions, refresh_failed) in [
        (original.clone(), false),
        (Vec::new(), true),
        (replacement, false),
    ] {
        requests.push(planned_catalog_request(
            &fixture,
            definitions,
            refresh_failed,
        )?);
    }
    assert_eq!(requests[0].tools, requests[1].tools);
    assert_eq!(requests[0].tools, requests[2].tools);
    assert!(requests[0].tools.contains(&original[0]));
    for request in [&requests[0], &requests[2]] {
        assert!(request.input.iter().any(|item| matches!(item, CodexInputItem::Message(message) if message.content.contains("Use fixture_lookup for exact record identifiers."))));
    }
    // The first server is absent from the live publication even while another
    // server's discovery is incomplete. Its old guidance must be withdrawn.
    assert!(!requests[1].input.iter().any(|item| matches!(item, CodexInputItem::Message(message) if message.content.contains("Use fixture_lookup for exact record identifiers."))));
    assert!(requests[2].input.iter().any(|item| matches!(item, CodexInputItem::Message(message) if message.content.contains("MCP catalog update"))));
    // The journal is the owner, so recreating it from durable facts retains the header.
    let mut store = EventStore::open(&fixture.root.join("events.sqlite3"), "mcp-plan-reopen")?;
    store.elect_writer(&AggregateId::Session(fixture.effective.session.clone()))?;
    fixture.replace_store(store)?;
    assert_eq!(
        fixture
            .effective
            .refresh_with_tools(Some((&[], true)))?
            .tools
            .frozen,
        Some(original)
    );
    let removed = planned_catalog_request(&fixture, Vec::new(), false)?;
    assert!(!removed.input.iter().any(|item| matches!(item, CodexInputItem::Message(message) if message.content.contains("Use fixture_lookup for exact record identifiers."))));
    let current = fixture.effective.refresh_with_tools(Some((&[], false)))?;
    assert!(current.updates.iter().any(|update| update.changes.iter().any(
        |change| matches!(change, grapt_session::instruction::InstructionChange::Removed { key } if key.as_str() == "core/mcp-guidance")
    )));
    Ok(())
}

#[test]
fn first_failed_or_partial_mcp_discovery_recovers_after_reopen(
) -> Result<(), Box<dyn std::error::Error>> {
    for partial in [Vec::new(), catalog("{}")] {
        let mut fixture = Fixture::new()?;
        let first_request = planned_catalog_request(&fixture, partial.clone(), true)?;
        assert!(!first_request
            .tools
            .iter()
            .any(|tool| tool.name == "fixture_lookup"));
        let failed = fixture
            .effective
            .refresh_with_tools(Some((&partial, true)))?;
        assert!(
            failed.tools.frozen.is_none(),
            "a failed snapshot must never install the Session header"
        );
        assert!(text(&failed).contains("Before the first complete discovery"));
        let mut store =
            EventStore::open(&fixture.root.join("events.sqlite3"), "first-failure-reopen")?;
        store.elect_writer(&AggregateId::Session(fixture.effective.session.clone()))?;
        fixture.replace_store(store)?;
        let complete = catalog(r#"{"type":"object"}"#);
        let recovered_request = planned_catalog_request(&fixture, complete.clone(), false)?;
        assert!(
            recovered_request.tools.contains(&complete[0]),
            "recovery must offer the direct tool on the existing Session"
        );
        let recovered = fixture
            .effective
            .refresh_with_tools(Some((&complete, false)))?;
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
    assert!(
        crate::execution::project_catalog(&BTreeMap::new(), &pending, false)
            .0
            .refresh_failed
    );
    let (complete, (published, unavailable)) = registry
        .with_tool_catalog_at(
            "work",
            ".",
            &BTreeMap::from([("healthy".into(), healthy)]),
            false,
            None,
            |entries, _| {
                (
                    crate::execution::project_catalog(entries, &[], false).0,
                    crate::execution::project_catalog(entries, &pending, false),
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
async fn pending_peer_preserves_healthy_tools_on_first_request(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_, published) = sibling_catalogs().await?;
    let request = plan_published(&Fixture::new()?, published)?;
    assert!(request
        .tools
        .iter()
        .any(|tool| tool.name == "healthy_stateengine_resume"));
    Ok(())
}

#[tokio::test]
async fn pending_peer_does_not_restore_frozen_membership() -> Result<(), Box<dyn std::error::Error>>
{
    let (complete, published) = sibling_catalogs().await?;
    let fixture = Fixture::new()?;
    let first = planned_catalog_request(&fixture, catalog("{}"), false)?;
    let updated = plan_published(&fixture, complete)?;
    assert_ne!(first.tools, updated.tools);
    let pending = plan_published(&fixture, published)?;
    assert_eq!(pending.tools, updated.tools);
    assert!(pending
        .tools
        .iter()
        .any(|tool| tool.name == "healthy_stateengine_resume"));
    assert!(!pending
        .tools
        .iter()
        .any(|tool| tool.name == "fixture_lookup"));
    Ok(())
}

fn planned_catalog_request(
    fixture: &Fixture,
    definitions: Vec<grapt_provider::ToolDefinition>,
    refresh_failed: bool,
) -> Result<grapt_provider::ChatGptCodexRequest, Box<dyn std::error::Error>> {
    let mut published = grapt_extensions::mcp::PublishedTools {
        definitions,
        refresh_failed,
        ..Default::default()
    };
    for definition in &published.definitions {
        published.routes.insert(
            definition.name.clone(),
            grapt_extensions::mcp::McpRoute {
                description: definition.description.clone(),
                output_schema: None,
                server: "epoch-fixture".into(),
                tool: grapt_mcp::McpToolName::new(&definition.name).ok_or("tool")?,
                launch: grapt_extensions::mcp::LaunchIdentity {
                    declaration: std::sync::Arc::new(grapt_extensions::mcp::Declaration::Disabled),
                    program: "fixture".into(),
                    cwd: "/fixture".into(),
                    arguments: Vec::new(),
                    incarnation: 1,
                },
            },
        );
    }
    if !published.definitions.is_empty() {
        published.instructions.insert(
            "epoch-fixture".into(),
            "Use fixture_lookup for exact record identifiers.".into(),
        );
    }
    plan_published(fixture, published)
}

fn plan_published(
    fixture: &Fixture,
    published: grapt_extensions::mcp::PublishedTools,
) -> Result<grapt_provider::ChatGptCodexRequest, Box<dyn std::error::Error>> {
    plan_in(fixture, published, None, Default::default())
}

/// Plan on `durable` history, or on a transient one, recording to `slot`.
fn plan_in(
    fixture: &Fixture,
    published: grapt_extensions::mcp::PublishedTools,
    durable: Option<crate::continuation::DurableContinuation>,
    slot: crate::continuation::admission::DiagnosisSlot,
) -> Result<grapt_provider::ChatGptCodexRequest, Box<dyn std::error::Error>> {
    use crate::production::{tests::projection_targets, ProductPlan};
    use grapt_provider::{ProtocolFamily, ProviderRequest};
    use grapt_runtime::{AttemptPlan, HistoryGeneration};
    let targets = projection_targets(ProtocolFamily::ChatGptCodex)?;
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
        family: ProtocolFamily::ChatGptCodex,
        first_target: Some(targets.issue()?),
        targets,
    };
    let cache = grapt_provider::PromptCacheKey::for_session(&fixture.effective.session)?;
    let plan = match durable {
        Some(durable) => ProductPlan::new(route, "hello".into(), cache, published, durable, step),
        None => ProductPlan::transient(route, "hello".into(), cache, published, Vec::new(), step),
    };
    let mut plan = plan
        .with_admission_diagnosis(slot)
        .with_instructions(instructions);
    let planned = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    let ProviderRequest::ChatGptCodex(request) = planned.request else {
        return Err("wrong family".into());
    };
    Ok(request)
}

#[test]
fn mid_session_project_memory_error_emits_no_notice_once_recorded(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = Fixture::new()?;
    let first = fixture.effective.refresh()?;
    assert!(first.notices.is_empty());

    // Turn 2: simulate a mid-session memory read error after core/project-memory
    // was already established as Absent on turn 1.
    fixture.effective.roots.project_memory =
        ProjectMemoryLoad::Unavailable("corrupt MEMORY.md".to_owned());
    let second = fixture.effective.refresh()?;
    assert!(
        second.notices.is_empty(),
        "mid-session memory error must not inject a notice after session start: {:?}",
        second.notices
    );
    Ok(())
}

/// Every tool name a lens's base spells out is one that lens offers, on every
/// host. Names that are also English words (`read`, `patch`) are checked where
/// the base is rendered.
#[test]
fn each_lens_base_names_only_tools_that_lens_offers() -> Result<(), Box<dyn std::error::Error>> {
    use grapt_provider::ProtocolFamily;
    let mut surfaces = Vec::new();
    for &id in LensId::ALL {
        for host in [HostShell::PosixSh, HostShell::WindowsCmd] {
            let route = match id {
                LensId::Anthropic => ProtocolFamily::AnthropicMessages,
                LensId::Google => ProtocolFamily::GoogleGemini,
                LensId::Canonical | LensId::Muse => ProtocolFamily::OpenAiCompatible,
                LensId::OpenAi | LensId::OpenAiShell => ProtocolFamily::OpenAiResponses,
            };
            let pin = lens(id, host, ModelToolFamily::Unknown).pin;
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
