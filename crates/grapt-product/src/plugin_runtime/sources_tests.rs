//! Plugin resolution over one catalog source set: a project's plugin stays
//! blocked beside the service root and is listed as blocked once.
use std::path::{Path, PathBuf};

use grapt_extensions::{CatalogEnvironment, CatalogSources};
use grapt_plugin::PluginOrigin;

fn scratch(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "grapt-sources-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn write(path: &Path, body: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(path, body).map_err(|error| error.to_string())
}

/// The plugins of that layout: the service root's own plugin resolves; the
/// project's is blocked, by the executable gate, and is listed as blocked.
#[test]
fn a_project_plugin_beside_a_service_root_stays_blocked() -> Result<(), String> {
    let root = scratch("plugins");
    let service = root.join("service");
    write(&service.join("plugin.js"), "export default {}\n")?;
    write(
        &service.join("grapt.jsonc"),
        r#"{"plugins":["./plugin.js"]}"#,
    )?;
    write(&root.join("plugin.js"), "export default {}\n")?;
    write(&root.join("grapt.json"), r#"{"plugins":["./plugin.js"]}"#)?;
    let resolved = CatalogSources::read(&service, CatalogEnvironment::isolated(&root))
        .map_err(|error| error.to_string())
        .and_then(|sources| super::resolve_sources(&sources).map_err(|error| error.to_string()));
    let _ = std::fs::remove_dir_all(&root);
    let resolved = resolved?;
    assert_eq!(resolved.active.len(), 1, "{resolved:?}");
    assert_eq!(resolved.active[0].origin, PluginOrigin::UserGlobal);
    assert_eq!(resolved.blocked.len(), 1, "{resolved:?}");
    assert_eq!(resolved.blocked[0].origin, PluginOrigin::Project);
    assert!(
        resolved.blocked[0]
            .reason
            .contains("user-global or launch-explicit"),
        "{}",
        resolved.blocked[0].reason
    );
    Ok(())
}

/// A Session's plugin list: the project's blocked declaration is added to
/// the service's own list once; the profile's plugin is never among them.
#[test]
fn a_project_plugin_is_listed_as_blocked_once() -> Result<(), String> {
    let root = scratch("listed");
    let project = root.join("repos").join("work");
    write(
        &root.join("service").join("plugin.js"),
        "export default {}\n",
    )?;
    write(
        &root.join("service").join("grapt.jsonc"),
        r#"{"plugins":["./plugin.js"]}"#,
    )?;
    write(&project.join("plugin.js"), "export default {}\n")?;
    write(
        &project.join("grapt.json"),
        r#"{"plugins":["./plugin.js"]}"#,
    )?;
    let resolved = CatalogSources::read(&project, CatalogEnvironment::isolated(&root))
        .map_err(|error| error.to_string())
        .and_then(|sources| super::resolve_sources(&sources).map_err(|error| error.to_string()));
    let _ = std::fs::remove_dir_all(&root);
    let resolved = resolved?;
    assert_eq!(resolved.active.len(), 1, "{resolved:?}");
    let listed = super::project_blocked(&resolved, &[]).map_err(|error| error.to_string())?;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(
        listed[0]["source"]
            .as_str()
            .is_some_and(|source| Path::new(source).starts_with(&project)),
        "{listed:?}"
    );
    assert!(super::project_blocked(&resolved, &listed)
        .map_err(|error| error.to_string())?
        .is_empty());
    Ok(())
}

/// Only the exact `domain.name` a plugin registered counts, whichever plugin
/// of the generation registered it.
#[test]
fn has_callback_finds_only_a_registered_domain_and_name() {
    let plugin = |id: &str, callbacks: &[(&str, &str)]| grapt_plugin::PluginRegistration {
        plugin_id: id.into(),
        tools: Vec::new(),
        callbacks: callbacks
            .iter()
            .map(|(domain, name)| grapt_plugin::PluginCallback {
                domain: (*domain).into(),
                name: (*name).into(),
                callback: 1,
            })
            .collect(),
        capabilities: Vec::new(),
    };
    let registered = ("tool", "hook.execute.after");
    let plugins = [plugin("quiet", &[]), plugin("after", &[registered])];
    for (domain, name) in [
        registered,
        ("tool", "hook.execute.before"),
        ("session", "hook.execute.after"),
        ("session", "hook.context"),
    ] {
        let found = super::PluginRuntime::has_callback_in(&plugins, domain, name);
        assert_eq!(found, (domain, name) == registered, "{domain}.{name}");
        assert!(!super::PluginRuntime::has_callback_in(
            &plugins[..1],
            domain,
            name
        ));
    }
}
