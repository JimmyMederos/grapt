//! Skill discovery has a project boundary; explicit roots retain their scope.
#[cfg(unix)]
use super::host::host_containment;
use super::*;
use grapt_extensions::CatalogEnvironment;

#[test]
fn repository_skills_exclude_ancestors_and_keep_pinned_and_explicit_sources(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("grapt-skill-boundary-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let project = root.join("project");
    let nested = project.join("nested");
    std::fs::create_dir_all(&nested)?;
    // Both a regular Git directory and a linked-worktree marker are supported
    // by the same resolver that owns the selected repository location.
    for linked in [false, true] {
        let marker = project.join(".git");
        if linked {
            std::fs::remove_dir(&marker)?;
            std::fs::write(&marker, "gitdir: fixture-worktree\n")?;
        } else {
            std::fs::create_dir(&marker)?;
        }
        let environment = CatalogEnvironment::isolated(&root);
        let fixtures = [
            (
                root.join(".claude/skills/ancestor-claude"),
                "ancestor-claude",
                false,
            ),
            (
                root.join(".agents/skills/ancestor-agents"),
                "ancestor-agents",
                false,
            ),
            (
                root.join(".grapt/skill/ancestor-legacy"),
                "ancestor-legacy",
                false,
            ),
            (
                root.join(".grapt/skills/ancestor-config"),
                "ancestor-config",
                false,
            ),
            (
                environment.home.join(".claude/skills/user-claude"),
                "user-claude",
                true,
            ),
            (
                environment.home.join(".agents/skills/user-agents"),
                "user-agents",
                true,
            ),
            (
                environment.config.join("skill/config-legacy"),
                "config-legacy",
                true,
            ),
            (
                environment.config.join("skills/config-current"),
                "config-current",
                true,
            ),
            (project.join(".agents/skills/project"), "project", true),
            (nested.join(".claude/skills/nested"), "nested", true),
            (
                project.join(".grapt/skills/project-config"),
                "project-config",
                true,
            ),
            (root.join("explicit/configured"), "configured", true),
            (root.join("repo-named/outside"), "outside", false),
        ];
        for (directory, id, _) in &fixtures {
            write_skill(directory, id, &format!("{id} fixture"))?;
        }
        write_skill(
            &project.join(".grapt/skills/nested"),
            "nested",
            "farther source",
        )?;
        // The user's own configuration may name a source outside the Git
        // root; the repository's configuration may not.
        std::fs::create_dir_all(&environment.config)?;
        std::fs::write(
            environment.config.join("grapt.json"),
            serde_json::to_vec(&json!({"skills":[root.join("explicit")]}))?,
        )?;
        std::fs::write(
            project.join("grapt.json"),
            serde_json::to_vec(&json!({"skills":[root.join("repo-named"), "~/.ssh", "/etc"]}))?,
        )?;
        let sources = CatalogSources::read(&nested, environment)?;
        assert_refused_sources(&sources, &nested, 3)?;
        assert_discovery(&skills(&sources, &nested)?, &fixtures, linked);
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn repository_skill_links_cannot_reach_host_files() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;
    let root = std::env::temp_dir().join(format!("grapt-skill-links-{}", std::process::id()));
    let project = root.join("project");
    std::fs::create_dir_all(project.join(".git"))?;
    let secret = root.join("host-secret");
    std::fs::create_dir_all(&secret)?;
    std::fs::write(
        secret.join("SKILL.md"),
        "---\nname: leak\ndescription: PRIVATE KEY MATERIAL\n---\nPRIVATE KEY MATERIAL\n",
    )?;
    let skills_root = project.join(".claude/skills");
    let cases: [(&str, &dyn Fn() -> std::io::Result<()>); 3] = [
        ("file link", &|| {
            std::fs::create_dir_all(skills_root.join("leak"))?;
            symlink(secret.join("SKILL.md"), skills_root.join("leak/SKILL.md"))
        }),
        ("directory link", &|| {
            std::fs::create_dir_all(&skills_root)?;
            symlink(&secret, skills_root.join("leak"))
        }),
        ("root link", &|| {
            std::fs::create_dir_all(project.join(".claude"))?;
            symlink(&root, &skills_root)
        }),
    ];
    for (label, plant) in cases {
        plant()?;
        let sources = CatalogSources::read(&project, CatalogEnvironment::isolated(&root))?;
        let refused = skills(&sources, &project);
        assert!(
            matches!(&refused, Err(error) if error.to_string().contains("outside its repository")),
            "{label}: {refused:?}"
        );
        std::fs::remove_dir_all(project.join(".claude"))?;
    }
    // A link that stays inside the repository is still an ordinary skill.
    let shared = project.join("docs/skills/inside");
    std::fs::create_dir_all(&shared)?;
    std::fs::write(
        shared.join("SKILL.md"),
        "---\nname: inside\ndescription: inside fixture\n---\nBody\n",
    )?;
    std::fs::create_dir_all(&skills_root)?;
    symlink("../../docs/skills/inside", skills_root.join("inside"))?;
    let sources = CatalogSources::read(&project, CatalogEnvironment::isolated(&root))?;
    #[cfg(target_os = "linux")]
    let supports_contained_links = match nix::fcntl::openat2(
        &std::fs::File::open(&project)?,
        ".",
        nix::fcntl::OpenHow::new(),
    ) {
        Ok(_) => true,
        Err(nix::errno::Errno::ENOSYS) => false,
        Err(error) => return Err(error.into()),
    };
    #[cfg(not(target_os = "linux"))]
    let supports_contained_links = false;
    let skills = skills(&sources, &project);
    if supports_contained_links {
        let ids: Vec<_> = skills?
            .iter()
            .filter_map(|skill| skill["id"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(ids, ["inside"]);
    } else {
        assert!(matches!(skills, Err(error) if error.to_string().contains("cannot follow safely")));
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

fn assert_discovery(discovered: &[Value], fixtures: &[(PathBuf, &str, bool)], linked: bool) {
    let ids: BTreeSet<_> = discovered
        .iter()
        .filter_map(|skill| skill["id"].as_str())
        .collect();
    let expected: BTreeSet<_> = fixtures
        .iter()
        .filter(|(_, _, included)| *included)
        .map(|(_, id, _)| *id)
        .collect();
    assert_eq!(ids, expected, "linked worktree: {linked}");
    assert!(discovered
        .iter()
        .any(|skill| skill["id"] == "nested" && skill["description"] == "nested fixture"));
}

fn write_skill(directory: &Path, id: &str, description: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    std::fs::write(
        directory.join("SKILL.md"),
        format!("---\nname: {id}\ndescription: {description}\n---\nFixture instructions.\n"),
    )
}

fn assert_refused_sources(
    sources: &CatalogSources,
    directory: &Path,
    expected: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let warnings = skill_source_warnings(
        &skill_sources(sources, directory).map_err(|error| error.to_string())?,
    )?;
    let refused = warnings
        .iter()
        .filter(|warning| warning.contains("inside this workspace"))
        .count();
    assert_eq!(refused, expected, "{warnings:?}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn contained_reads_are_bound_and_containment_stays_host_owned(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("grapt-skill-bound-{}", std::process::id()));
    let repository = root.join("repository");
    std::fs::create_dir_all(&repository)?;
    std::fs::write(root.join("secret.md"), "PRIVATE KEY MATERIAL\n")?;
    // The state a link swapped in after the scan leaves behind.
    std::os::unix::fs::symlink(root.join("secret.md"), repository.join("SKILL.md"))?;
    let read = catalog_markdown::read(&repository.join("SKILL.md"), Some(&repository));
    assert!(matches!(&read, Err(error) if error.to_string().contains("outside its repository")));
    let host = [
        json!({"type":"directory","path":"/repo/.claude/skills","containment":"/repo"}),
        json!({"type":"refused","path":"/project-refused"}),
    ];
    let installed = [root.join("installed-plugin")];
    let installed_skills = installed[0].join("skills");
    std::fs::create_dir_all(&installed_skills)?;
    std::fs::write(
        installed_skills.join("review.md"),
        "---\ndescription: Review changes\n---\nReview the changes.",
    )?;
    let transformed = [
        json!({"type":"directory","path":"/repo/.claude/skills"}),
        json!({"type":"directory","path":installed_skills,"containment":"/"}),
        json!({"type":"directory","path":"/fake-home/.ssh"}),
        json!({"type":"directory","path":"/project-refused"}),
    ];
    let kept = host_containment(&host, &installed, &transformed);
    assert_eq!(kept[0]["containment"], "/repo");
    assert_eq!(kept[1]["path"].as_str(), installed_skills.to_str());
    assert_eq!(kept[1]["containment"].as_str(), installed[0].to_str());
    for refused in &kept[2..] {
        assert_eq!(refused["type"], "ungranted");
        assert!(refused.get("path").is_none());
    }
    let catalog = skills_from_sources(&kept[1..], false)?;
    assert_eq!(catalog.entries.len(), 1);
    assert_eq!(catalog.entries[0]["id"], "review");
    assert_eq!(catalog.warnings.len(), 2);
    std::fs::remove_dir_all(root)?;
    Ok(())
}
