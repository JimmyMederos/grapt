use super::*;
use std::fs;

struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new(label: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "grapt-child-budget-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir(&root)?;
        for child in ["config", "work", "service"] {
            fs::create_dir(root.join(child))?;
        }
        Ok(Self(root))
    }
    fn read(&self) -> Result<CatalogSources, grapt_extensions::CatalogError> {
        CatalogSources::read(&self.0.join("work"), CatalogEnvironment::isolated(&self.0))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn defaults_are_unlimited_roots_and_three_child_executions(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Scratch::new("default")?;
    let cap = resolve(&fixture.read()?, true)?;
    assert_eq!(cap.roots.get(), MAX_ROOTS);
    assert_eq!(cap.children.get(), 3);
    Ok(())
}

#[test]
fn project_narrows_children_only_and_never_overrides_user_roots(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Scratch::new("narrow")?;
    fs::write(
        fixture.0.join("config/grapt.json"),
        r#"{"provider_capacity":{"roots":5,"children":7}}"#,
    )?;
    fs::write(
        fixture.0.join("work/grapt.json"),
        r#"{"provider_capacity":{"roots":1,"children":2}}"#,
    )?;
    let global = resolve(&fixture.read()?, false)?;
    assert_eq!((global.roots.get(), global.children.get()), (5, 7));
    let narrowed = resolve(&fixture.read()?, true)?;
    assert_eq!((narrowed.roots.get(), narrowed.children.get()), (5, 2));
    fs::write(
        fixture.0.join("work/grapt.json"),
        r#"{"provider_capacity":{"children":64}}"#,
    )?;
    let capped = resolve(&fixture.read()?, true)?;
    assert_eq!((capped.roots.get(), capped.children.get()), (5, 7));
    Ok(())
}

#[test]
fn invalid_budgets_are_errors_instead_of_defaults() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Scratch::new("invalid")?;
    for key in ["roots", "children"] {
        for value in ["0", "65", "-1", "1.5", r#""three""#] {
            fs::write(
                fixture.0.join("config/grapt.json"),
                format!(r#"{{"provider_capacity":{{"{key}":{value}}}}}"#),
            )?;
            assert!(
                resolve(&fixture.read()?, true).is_err(),
                "accepted {key}={value}"
            );
        }
    }
    Ok(())
}
