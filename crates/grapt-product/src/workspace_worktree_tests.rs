use super::*;
use grapt_types::{IdAuthority, ProjectId};

type TestResult = Result<(), Box<dyn std::error::Error>>;
struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn git(directory: &Path, args: &[&str]) -> TestResult {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(directory)
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .args(["-c", "user.name=Test"])
        .args(["-c", "user.email=test@example.invalid"])
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(())
}

/// Fields drop in order: the application stops before its directory is removed.
struct Fixture {
    application: std::sync::Arc<ServerApplication>,
    _driver: crate::prompt_driver::PromptDriver,
    session: grapt_types::SessionId,
    query: ProjectCurrentLocationQueryDto,
    repo: PathBuf,
    source: PathBuf,
    root: Root,
}

/// A committed repository whose session starts in a nested source directory.
fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let ids = grapt_store::OsRandomIds::seed()?;
    let root = Root(std::env::temp_dir().join(format!("worktree-api-{}", ids.mint().as_str())));
    let repo = root.0.join("repo");
    let source = repo.join("nested");
    std::fs::create_dir_all(&source)?;
    git(&repo, &["init", "-q"])?;
    std::fs::write(source.join("file.txt"), "initial")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "initial"])?;
    let service = root.0.join("service");
    std::fs::create_dir(&service)?;
    let (application, driver) = crate::application::test_provider::open(
        &service,
        grapt_store::EventStore::open_in_memory()?,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = application.create_session_record(&grapt_session::SessionSeed::new(
        ProjectId::new("worktree-project").ok_or("project")?,
        source.to_str().ok_or("source encoding")?,
        "worktree",
    )?)?;
    let query: ProjectCurrentLocationQueryDto =
        decode(json!({"session":session.as_str(),"location":{"directory":repo}}))?;
    Ok(Fixture {
        application,
        _driver: driver,
        session,
        query,
        repo,
        source,
        root,
    })
}

impl Fixture {
    /// Send `request` from the saved source; a transport refusal is an error
    /// labelled with `label`.
    async fn send(
        &self,
        label: &str,
        request: serde_json::Value,
    ) -> Result<WorkspaceWorktreeResponseDto, Box<dyn std::error::Error>> {
        Ok(response(
            self.application.as_ref().clone(),
            self.query.clone(),
            decode(request)?,
        )
        .await
        .map_err(|error| format!("{label}{}", error.message().get().as_str()))?)
    }
}

fn create_request() -> serde_json::Value {
    json!({"action":"create","destination":"../../checkout","setup_files":["nested/setup.local"]})
}

/// The source index no longer tracks this file, but HEAD still places it in
/// the new checkout. Its no-overwrite setup copy fails after checkout creation.
async fn assert_partial_create_may_have_changed(fixture: &Fixture) -> TestResult {
    git(&fixture.repo, &["rm", "--cached", "--", "nested/file.txt"])?;
    let partial = fixture
        .send(
            "",
            json!({"action":"create","destination":"../../partial","setup_files":["nested/file.txt"]}),
        )
        .await?;
    assert_eq!(
        *partial.data().get().effect().get(),
        WorkspaceWorktreeEffectDto::MayHaveChanged
    );
    assert_eq!(
        std::fs::canonicalize(partial.data().get().directory().get().as_str())?,
        std::fs::canonicalize(&fixture.source)?
    );
    assert!(fixture.root.0.join("partial/.git").is_file());
    git(&fixture.repo, &["add", "--", "nested/file.txt"])?;
    Ok(())
}

/// Create the checkout with an explicit setup copy, then commit a child change
/// in it. Returns the checkout's working directory.
async fn create_checkout(fixture: &Fixture) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let source = &fixture.source;
    std::fs::write(source.join("setup.local"), "explicit setup")?;
    let created = fixture.send("create: ", create_request()).await?;
    let created = serde_json::to_value(created)?;
    assert_eq!(created["data"]["effect"], "completed");
    let checkout_cwd = PathBuf::from(
        created["data"]["directory"]
            .as_str()
            .ok_or("created directory")?,
    );
    assert_eq!(
        std::fs::canonicalize(
            created["location"]["directory"]
                .as_str()
                .ok_or("source directory")?
        )?,
        std::fs::canonicalize(source)?
    );
    assert_eq!(
        std::fs::read(source.join("setup.local"))?,
        std::fs::read(checkout_cwd.join("setup.local"))?
    );
    std::fs::remove_file(source.join("setup.local"))?;
    std::fs::remove_file(checkout_cwd.join("setup.local"))?;
    std::fs::write(checkout_cwd.join("file.txt"), "committed child")?;
    git(&checkout_cwd, &["add", "file.txt"])?;
    git(&checkout_cwd, &["commit", "-qm", "child"])?;
    Ok(checkout_cwd)
}

/// Admitted work in either checkout refuses both merge and remove.
async fn assert_admitted_work_refuses(fixture: &Fixture, checkout_cwd: &Path) -> TestResult {
    for busy_directory in [fixture.source.as_path(), checkout_cwd] {
        let _busy = fixture
            .application
            .coordination
            .wake_slots
            .reserve_for_workspace(&fixture.session, busy_directory)?;
        for action in ["merge", "remove"] {
            let outcome = fixture
                .send("", json!({"action":action,"directory":"../../checkout"}))
                .await?;
            let data = outcome.data().get();
            assert_eq!(*data.effect().get(), WorkspaceWorktreeEffectDto::NotStarted);
            let message = data.message().get().as_str();
            assert!(
                message.contains("requires idle"),
                "{action} with admitted work at {} returned an unexpected refusal: {message}",
                busy_directory.display()
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn worktree_lifecycle_uses_saved_source_and_excludes_admitted_work_in_both_checkouts(
) -> TestResult {
    let fixture = fixture()?;
    assert!(response(
        fixture.application.as_ref().clone(),
        decode(json!({}))?,
        decode(create_request())?
    )
    .await
    .is_err());
    for request in [
        json!({"action":"create","destination":""}),
        json!({"action":"create","destination":"../../repo"}),
        json!({"action":"remove","directory":"../../missing"}),
        json!({"action":"create","destination":"../../unused","setup_files":vec!["file";33]}),
    ] {
        let outcome = fixture.send("", request).await?;
        assert_eq!(
            *outcome.data().get().effect().get(),
            WorkspaceWorktreeEffectDto::NotStarted
        );
        assert!(!outcome.data().get().message().get().as_str().is_empty());
    }
    assert_partial_create_may_have_changed(&fixture).await?;
    let checkout_cwd = create_checkout(&fixture).await?;
    assert_admitted_work_refuses(&fixture, &checkout_cwd).await?;
    for action in ["merge", "remove"] {
        let outcome = fixture
            .send(
                &format!("{action}: "),
                json!({"action":action,"directory":"../../checkout"}),
            )
            .await?;
        assert_eq!(
            *outcome.data().get().effect().get(),
            WorkspaceWorktreeEffectDto::Completed
        );
    }
    assert_eq!(
        std::fs::read_to_string(fixture.source.join("file.txt"))?,
        "committed child"
    );
    assert!(!fixture.root.0.join("checkout").exists());
    Ok(())
}
