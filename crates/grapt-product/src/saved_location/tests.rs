use super::*;
use crate::application::support::decode;
use crate::application::test_provider::target;
use crate::tmp_guard::Dir;
use grapt_session::SessionSeed;
use grapt_types::*;
use serde_json::json;

#[tokio::test]
async fn canonical_session_location_refuses_foreign_checkout_without_running_git(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = Dir::new("saved-location")?;
    let result = check(&root).await;
    std::fs::remove_dir_all(&root)?;
    result
}

async fn check(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let repo = root.join("repo");
    let nested = repo.join("nested");
    let foreign = root.join("foreign");
    std::fs::create_dir(&repo)?;
    std::fs::create_dir(&nested)?;
    std::fs::create_dir(&foreign)?;
    // A marker is sufficient for the filesystem boundary; Git cannot resolve
    // this deliberately invalid repository. The Session remains authoritative.
    std::fs::write(repo.join(".git"), b"not a usable Git repository")?;
    let (app, _driver) = crate::application::test_provider::open(
        root,
        grapt_store::EventStore::open_in_memory()?,
        &target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let project = ProjectId::new("saved-project").ok_or("project")?;
    let directory = nested.to_str().ok_or("directory")?;
    let session =
        app.create_session_record(&SessionSeed::new(project.clone(), directory, "saved")?)?;
    for requested in [&nested, &repo] {
        let query = decode(json!({"session":session.as_str(),"location":{"directory":requested}}))?;
        let resolved = resolve_for(&app, &query).await?;
        assert_eq!(resolved.project, project);
        assert_eq!(resolved.directory, directory);
        assert_eq!(Path::new(&resolved.project_directory), repo);
    }
    for value in [
        json!({"session":session.as_str()}),
        json!({"session":session.as_str(),"location":{"directory":"relative"}}),
        json!({"session":session.as_str(),"location":{"directory":foreign}}),
        json!({"session":session.as_str(),"location":{"directory":root}}),
        json!({"session":session.as_str(),"location":{"directory":nested,"workspace":"wrk_foreign"}}),
        json!({"session":"ses_missing","location":{"directory":nested}}),
    ] {
        let query = decode(value)?;
        assert!(resolve_for(&app, &query).await.is_err());
    }
    // The unbound route must still report unreadable metadata, never global.
    let query = decode(json!({"location":{"directory":nested}}))?;
    assert!(resolve_for(&app, &query).await.is_err());
    Ok(())
}
