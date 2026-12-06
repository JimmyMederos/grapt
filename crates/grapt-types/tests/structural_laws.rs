//! Shrink-only structural laws over the workspace's production code.
//!
//! - LAW-03 `allow_census`: no new `#[allow(..)]`.
//! - LAW-04 `super_census`: no new `super::super::`.
//! - LAW-05 `reachability`: no new code unreachable from the shipped `grapt`.
//! - LAW-06 `test_weight`: test lines per production line only fall, and no
//!   new test doubles or fixtures in production `src/`.
//!
//! Each law compares the working tree with its ledger in `structural_laws/`
//! and never reads git history; `scripts/build/ratchet_monotonic.py` refuses
//! a ledger raised against the base commit. To regenerate the ledgers after
//! paying debt down, set `GRAPT_LAW_INVENTORY_DIR` to a scratch directory,
//! run this test, and copy the files you have reviewed. To see why an item
//! is live or dead, set `GRAPT_LAW_EXPLAIN` to part of its ledger label.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

#[path = "structural_laws/allow_census.rs"]
mod allow_census;
#[path = "structural_laws/cargo_targets.rs"]
mod cargo_targets;
#[path = "structural_laws/ledger.rs"]
mod ledger;
#[path = "structural_laws/line_weight.rs"]
mod line_weight;
#[path = "structural_laws/module_tree.rs"]
mod module_tree;
#[path = "structural_laws/reachability.rs"]
mod reachability;
#[path = "structural_laws/source_tree.rs"]
mod source_tree;
#[path = "structural_laws/super_census.rs"]
mod super_census;
#[path = "structural_laws/test_code.rs"]
mod test_code;
#[path = "structural_laws/test_doubles.rs"]
mod test_doubles;
#[path = "structural_laws/test_weight.rs"]
mod test_weight;

use ledger::Inventory;

struct Law {
    ledger: &'static str,
    comment: &'static str,
    name: &'static str,
    remedy: &'static str,
    found: Inventory,
}

fn laws(workspace: &source_tree::Workspace) -> Result<Vec<Law>, String> {
    Ok(vec![
        Law {
            ledger: allow_census::LEDGER,
            comment: allow_census::COMMENT,
            remedy: allow_census::REMEDY,
            name: "production #[allow]",
            found: allow_census::inventory(workspace),
        },
        Law {
            ledger: super_census::LEDGER,
            comment: super_census::COMMENT,
            remedy: super_census::REMEDY,
            name: "production super::super",
            found: super_census::inventory(workspace),
        },
        Law {
            ledger: reachability::LEDGER,
            comment: reachability::COMMENT,
            remedy: reachability::REMEDY,
            name: "unreachable production code",
            found: reachability::inventory(workspace, &reachability::SHIPPED)?,
        },
        Law {
            ledger: test_doubles::LEDGER,
            comment: test_doubles::COMMENT,
            remedy: test_doubles::REMEDY,
            name: "test double in production src",
            found: test_doubles::inventory(workspace),
        },
    ])
}

fn dump(dir: &Path, laws: &[Law], weights: &[(String, test_weight::Weight)]) -> Result<(), String> {
    let mut documents: Vec<(&str, String)> = Vec::new();
    for law in laws {
        documents.push((law.ledger, ledger::render(law.comment, &law.found)?));
    }
    let snapshot = test_weight::snapshot(weights);
    documents.push((
        test_weight::LEDGER,
        ledger::render(test_weight::COMMENT, &snapshot)?,
    ));
    fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    for (relpath, text) in documents {
        let name = Path::new(relpath)
            .file_name()
            .ok_or("ledger path has no file name")?;
        let out = dir.join(name);
        fs::write(&out, text).map_err(|error| format!("{}: {error}", out.display()))?;
    }
    Ok(())
}

#[test]
fn production_source_obeys_structural_laws() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workspace = source_tree::load(&root)?;
    let laws = laws(&workspace)?;
    let weights = test_weight::weights(&workspace);
    if let Some(dir) = std::env::var_os("GRAPT_LAW_INVENTORY_DIR") {
        dump(&PathBuf::from(dir), &laws, &weights)?;
    }
    if let Ok(needle) = std::env::var("GRAPT_LAW_EXPLAIN") {
        reachability::explain(&workspace, &needle)?
            .iter()
            .for_each(|chain| println!("{chain}"));
    }
    let mut failures = allow_census::manifest_failures(&workspace);
    for law in &laws {
        let total: usize = law.found.values().flat_map(|c| c.values()).sum();
        println!(
            "{}: {total} recorded across {} owners",
            law.name,
            law.found.len()
        );
        let recorded = ledger::read(&root, law.ledger)?;
        failures.extend(ledger::compare(
            law.ledger, law.name, law.remedy, &law.found, &recorded,
        ));
    }
    for (owner, weight) in weights
        .iter()
        .filter(|(o, _)| o == test_weight::WORKSPACE_KEY)
    {
        println!(
            "{owner}: {} test / {} production lines",
            weight.test, weight.production
        );
    }
    let packager = fs::read_to_string(root.join(reachability::PACKAGER))?;
    let shipped: Vec<(String, String)> = reachability::SHIPPED
        .iter()
        .map(|(p, b)| ((*p).to_owned(), (*b).to_owned()))
        .collect();
    if reachability::packaged(&packager) != shipped {
        failures.push(format!(
            "reachability::SHIPPED {shipped:?} differs from SHIPPED in {}",
            reachability::PACKAGER
        ));
    }
    let recorded = ledger::read(&root, test_weight::LEDGER)?;
    failures.extend(test_weight::evaluate(&weights, &recorded));
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n").into())
    }
}

/// A scratch workspace holding one violation of every law beside its
/// compliant twin, read through the same loader as the real tree.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str, files: &[(&str, &str)]) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!(
            "grapt-structural-laws-{name}-{}",
            std::process::id()
        ));
        let scratch = Self(dir);
        for (relpath, text) in files {
            let path = scratch.0.join(relpath);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            fs::write(&path, text).map_err(|error| error.to_string())?;
        }
        Ok(scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const PACKAGE: &str = "version = \"0.1.0\"\nedition = \"2021\"\n";

/// One violation of every law beside its compliant twin.
fn synthetic_workspace() -> Result<Scratch, String> {
    let app = format!("[package]\nname = \"grapt-app\"\n{PACKAGE}[dependencies]\nlib-a = {{ path = \"../lib-a\" }}\n[lints]\nworkspace = true\n");
    let lib = format!("[package]\nname = \"lib-a\"\n{PACKAGE}[lints]\nworkspace = true\n");
    let loner = format!("[package]\nname = \"loner\"\n{PACKAGE}");
    let docs = format!("[package]\nname = \"docs\"\n{PACKAGE}[lints]\nworkspace = true\n");
    let heavy_test = "#[test]\nfn heavy() {\n    let _ = 1;\n    let _ = 2;\n    let _ = 3;\n}\n";
    Scratch::new("synthetic", &[
        (
            "Cargo.toml",
            concat!(
                "[workspace]\nmembers = [\"crates/grapt-app\", \"crates/lib-a\", \"crates/loner\", \"crates/docs\"]\n",
                "[workspace.lints.clippy]\nall = \"allow\"\n",
            ),
        ),
        ("crates/grapt-app/Cargo.toml", &app),
        (
            "crates/grapt-app/src/main.rs",
            "fn main() {\n    lib_a::used();\n}\n",
        ),
        ("crates/lib-a/Cargo.toml", &lib),
        (
            "crates/lib-a/src/lib.rs",
            concat!(
                "pub mod deep;\npub mod fake_clock;\npub mod gated;\npub const LIMIT: u8 = 1;\n",
                "#[allow(dead_code)]\npub fn used() {\n    deep::inner::helper();\n    let _ = format!(\"{LIMIT:?}\");\n}\n",
                "#[allow(unused_mut)]\n#[x::test]\npub fn passthrough() {}\n",
                "pub fn unused() {}\n#[cfg(test)]\nmod tests;\n",
                "#[cfg(test)]\n#[allow(unused)]\nfn twin() { let _ = super::super::x; }\n",
            ),
        ),
        ("crates/lib-a/src/deep.rs", "pub mod inner;\n"),
        (
            "crates/lib-a/src/deep/inner.rs",
            "pub fn helper() {\n    super::super::used();\n}\n",
        ),
        ("crates/lib-a/src/fake_clock.rs", "pub struct FakeClock;\n"),
        (
            "crates/lib-a/src/gated.rs",
            "#![cfg(test)]\n#[allow(unreachable_code)]\nfn gated() {}\n",
        ),
        ("crates/docs/Cargo.toml", &docs),
        (
            "crates/docs/src/lib.rs",
            "/// ```\n/// let a = 1;\n/// let b = 2;\n/// ```\npub fn f() {}\n",
        ),
        ("crates/lib-a/src/orphan.rs", "pub fn lost() {}\n"),
        ("crates/lib-a/src/tests.rs", heavy_test),
        ("crates/lib-a/tests/more.rs", heavy_test),
        ("crates/lib-a/tests/again.rs", heavy_test),
        ("crates/loner/Cargo.toml", &loner),
        ("crates/loner/src/lib.rs", "pub fn alone() {}\n"),
    ])
}

#[test]
fn every_law_refuses_a_synthetic_violation() -> Result<(), Box<dyn Error>> {
    let scratch = synthetic_workspace()?;
    let workspace = source_tree::load(&scratch.0)?;
    let owner = |path: &str, key: &str, found: &Inventory| {
        found
            .get(path)
            .is_some_and(|counts| counts.contains_key(key))
    };

    let allows = allow_census::inventory(&workspace);
    assert!(owner("crates/lib-a/src/lib.rs", "dead_code", &allows));
    assert!(
        !owner("crates/lib-a/src/lib.rs", "unused", &allows),
        "a #[cfg(test)] allow counted"
    );
    assert!(
        owner("crates/lib-a/src/lib.rs", "unused_mut", &allows),
        "#[x::test] hid code"
    );
    assert!(
        !allows.contains_key("crates/lib-a/src/gated.rs"),
        "#![cfg(test)] file counted"
    );
    assert!(owner("Cargo.toml", "clippy::all", &allows));
    assert_eq!(allow_census::manifest_failures(&workspace).len(), 1);

    let climbs = super_census::inventory(&workspace);
    assert_eq!(
        climbs.keys().collect::<Vec<_>>(),
        ["crates/lib-a/src/deep/inner.rs"]
    );

    let dead = reachability::inventory(&workspace, &[("grapt-app", "grapt-app")])?;
    assert!(owner("crates/lib-a/src/lib.rs", "fn unused", &dead));
    assert!(!owner("crates/lib-a/src/lib.rs", "fn used", &dead));
    assert!(
        !owner("crates/lib-a/src/lib.rs", "const LIMIT", &dead),
        "format argument missed"
    );
    assert!(!dead.contains_key("crates/lib-a/src/deep/inner.rs"));
    assert!(owner(
        "crates/lib-a/src/fake_clock.rs",
        "struct FakeClock",
        &dead
    ));
    assert!(owner(
        "crates/lib-a/src/orphan.rs",
        "file no target compiles",
        &dead
    ));
    assert!(dead.contains_key("crates/loner"));

    let weights = test_weight::weights(&workspace);
    let failures = test_weight::evaluate(&weights, &Inventory::new());
    assert!(failures
        .iter()
        .any(|f| f.starts_with("lib-a: ") && f.contains("exceeds 1000")));
    assert!(!failures.iter().any(|f| f.starts_with("loner: ")));
    assert!(
        failures.iter().any(|f| f.starts_with("docs: ")),
        "doctests weighed nothing"
    );
    let doubles = test_doubles::inventory(&workspace);
    assert!(owner(
        "crates/lib-a/src/fake_clock.rs",
        "named fake",
        &doubles
    ));
    Ok(())
}

#[test]
fn ledgers_refuse_new_and_grown_debt_and_demand_paid_debt_be_recorded() -> Result<(), Box<dyn Error>>
{
    let ledger = ledger::parse("l.json", r#"{"entries": {"a.rs": {"dead_code": 2}}}"#)?;
    let at =
        |n: usize| Inventory::from([("a.rs".to_owned(), [("dead_code".to_owned(), n)].into())]);
    assert!(ledger::compare("l.json", "allow", "fix", &at(2), &ledger).is_empty());
    assert!(
        ledger::compare("l.json", "allow", "fix", &at(3), &ledger)[0].contains("grew from 2 to 3")
    );
    assert!(ledger::compare("l.json", "allow", "fix", &at(1), &ledger)[0].contains("lower it"));
    assert!(
        ledger::compare("l.json", "allow", "fix", &Inventory::new(), &ledger)[0]
            .contains("is gone")
    );
    let other = Inventory::from([("b.rs".to_owned(), [("x".to_owned(), 1)].into())]);
    assert!(ledger::compare("l.json", "allow", "fix", &other, &ledger)[0].contains("new allow"));
    assert!(ledger::parse("l.json", r#"{"entries": {"a.rs": {"x": 0}}}"#).is_err());
    Ok(())
}

#[test]
fn packager_table_parses_package_and_binary_pairs() {
    let source = concat!(
        "SHIPPED: dict = {\n    \"a\": {\n        \"package\": \"pkg-a\",\n        \"bin\": \"a\",\n    },\n",
        "    \"b\": {\n        \"package\": \"pkg-b\",\n        \"bin\": \"b\",\n    },\n}\n",
        "EXCLUDED = {\n    \"package\": \"no\",\n    \"bin\": \"no\",\n}\n",
    );
    assert_eq!(
        reachability::packaged(source),
        [
            ("pkg-a".to_owned(), "a".to_owned()),
            ("pkg-b".to_owned(), "b".to_owned())
        ]
    );
}

/// Red-team evasions: each must still be recorded.
fn evasion_workspace() -> Result<Scratch, String> {
    let app = format!("[package]\nname = \"grapt-app\"\n{PACKAGE}[dependencies]\nlib-b = {{ path = \"../lib-b\" }}\n[lints]\nworkspace = true\n");
    let docs = format!("[package]\nname = \"docs\"\n{PACKAGE}[lints]\nworkspace = true\n");
    let lib = format!("[package]\nname = \"lib-b\"\n{PACKAGE}[lints]\nworkspace = true\n");
    Scratch::new("evasion", &[
        ("Cargo.toml", "[workspace]\nmembers = [\"crates/grapt-app\", \"crates/lib-b\", \"crates/docs\"]\n"),
        ("crates/grapt-app/Cargo.toml", &app),
        ("crates/grapt-app/src/main.rs", "fn main() {\n    lib_b::live();\n}\n"),
        ("crates/lib-b/Cargo.toml", &lib),
        (
            "crates/lib-b/src/lib.rs",
            concat!(
                "pub mod deep;\n#[path = \"../extra/up.rs\"]\npub mod up;\n",
                "#[cfg_attr(windows, path = \"plat_win.rs\")]\n#[cfg_attr(not(windows), path = \"plat_unix.rs\")]\npub mod plat;\n",
                "macro_rules! level { ($l:ident) => { #[$l(dead_code)] fn hidden() {} }; }\nlevel!(allow);\n",
                "#[expect(dead_code)]\nfn unexplained() {}\n",
                "pub struct MockClock;\npub struct HTTPMock;\npub fn shadowed() {}\n",
                "pub fn ptr_target() {}\npub fn closure_twin() {}\npub fn else_target() {}\n",
                "#[cfg_attr(all(), path = \"actual.rs\")]\nmod leaf;\n",
                "#[expect(unused, reason = \"  \")]\nfn blank() {}\n",
                "macro_rules! wrap { ($m:meta) => { #[$m] fn wrapped() {} }; }\n",
                "#[cfg_attr(windows, path = \"win\")]\n#[cfg_attr(not(windows), path = \"nix\")]\nmod alt {\n    pub mod imp;\n}\n",
                "pub fn live() {\n    let shadowed = 1;\n    let _ = shadowed;\n    deep::inner::helper();\n",
                "    {\n        let ptr_target = 1;\n        let _ = ptr_target;\n    }\n    let _f: fn() = ptr_target;\n",
                "    let closure_twin = || ();\n    closure_twin();\n",
                "    if let Some(else_target) = Some(1) {\n        let _ = else_target;\n    } else {\n        else_target();\n    }\n}\n",
            ),
        ),
        ("crates/lib-b/src/deep.rs", "pub mod inner;\npub mod nested;\npub mod passed;\n"),
        (
            "crates/lib-b/src/deep/passed.rs",
            "macro_rules! take { ($($p:tt)*) => { use $($p)*; }; }\ntake!(super::{inner, super::{live}});\n",
        ),
        ("crates/lib-b/src/actual.rs", ""),
        (
            "crates/lib-b/src/deep/nested.rs",
            "macro_rules! up2 { () => { use super::{inner, super::{live, live as again}}; }; }\n",
        ),
        ("crates/lib-b/src/win/imp.rs", ""),
        ("crates/lib-b/src/nix/imp.rs", ""),
        (
            "crates/lib-b/src/deep/inner.rs",
            "macro_rules! up { () => { use super::{super::live as again}; }; }\npub fn helper() {}\n",
        ),
        ("crates/docs/Cargo.toml", &docs),
        (
            "crates/docs/src/lib.rs",
            "/// ~~~\n/// let a = 1;\n/// let b = 2;\n/// ~~~\npub fn f() {}\n",
        ),
        ("crates/lib-b/extra/up.rs", ""),
        ("crates/lib-b/src/plat_win.rs", ""),
        ("crates/lib-b/src/plat_unix.rs", ""),
    ])
}

#[test]
fn red_team_evasions_are_recorded() -> Result<(), Box<dyn Error>> {
    let scratch = evasion_workspace()?;
    let workspace = source_tree::load(&scratch.0)?;
    let has = |found: &Inventory, path: &str, key: &str| {
        found
            .get(path)
            .is_some_and(|counts| counts.keys().any(|k| k.starts_with(key)))
    };
    let lib = "crates/lib-b/src/lib.rs";
    let allows = allow_census::inventory(&workspace);
    assert!(has(&allows, lib, "lint level from a macro variable"));
    assert!(has(&allows, lib, "expect without reason: dead_code"));
    assert!(
        has(&allows, lib, "expect without reason: unused"),
        "a blank reason passed"
    );
    assert!(has(&allows, lib, "attribute from a macro variable"));
    let climbs = super_census::inventory(&workspace);
    assert!(has(
        &climbs,
        "crates/lib-b/src/deep/inner.rs",
        "super::super"
    ));
    assert!(has(&climbs, lib, "upward #[path"));
    assert!(
        has(&climbs, "crates/lib-b/src/deep/nested.rs", "super::super"),
        "nested macro use group"
    );
    assert!(
        has(&climbs, "crates/lib-b/src/deep/passed.rs", "super::super"),
        "a use tree passed to a macro"
    );
    let dead = reachability::inventory(&workspace, &[("grapt-app", "grapt-app")])?;
    assert!(
        has(&dead, lib, "fn shadowed"),
        "a local binding kept a dead fn alive"
    );
    assert!(
        !dead.contains_key("crates/lib-b/src/plat_win.rs"),
        "a cfg_attr path was orphaned"
    );
    assert!(
        has(&dead, lib, "fn closure_twin"),
        "a local closure call kept a dead fn alive"
    );
    assert!(
        !has(&dead, lib, "fn ptr_target"),
        "an out-of-scope binding hid a fn pointer use"
    );
    assert!(
        !dead.contains_key("crates/lib-b/src/win/imp.rs"),
        "an inline cfg_attr alternative was orphaned"
    );
    assert!(!dead.contains_key("crates/lib-b/src/nix/imp.rs"));
    assert!(
        !has(&dead, lib, "fn else_target"),
        "an if-let binding leaked into else"
    );
    assert!(
        !dead.contains_key("crates/lib-b/src/actual.rs"),
        "a cfg_attr(all()) path was orphaned"
    );
    let doubles = test_doubles::inventory(&workspace);
    assert!(has(&doubles, lib, "inline struct MockClock"));
    assert!(
        has(&doubles, lib, "inline struct HTTPMock"),
        "an acronym hid a double"
    );
    let failures = test_weight::evaluate(&test_weight::weights(&workspace), &Inventory::new());
    assert!(
        failures
            .iter()
            .any(|f| f.starts_with("docs: ") && f.contains("trim")),
        "tilde doctests weighed nothing: {failures:?}"
    );
    Ok(())
}

#[test]
fn a_one_sided_conditional_module_path_needs_its_default() -> Result<(), Box<dyn Error>> {
    let lib = format!("[package]\nname = \"lone\"\n{PACKAGE}[lints]\nworkspace = true\n");
    let scratch = Scratch::new(
        "one-sided",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/lone\"]\n"),
            ("crates/lone/Cargo.toml", &lib),
            (
                "crates/lone/src/lib.rs",
                "#[cfg_attr(unix, path = \"only_unix.rs\")]\nmod lonely;\n",
            ),
            ("crates/lone/src/only_unix.rs", ""),
        ],
    )?;
    let refused = source_tree::load(&scratch.0).err().unwrap_or_default();
    assert!(refused.contains("module lonely has no file"), "{refused}");
    Ok(())
}
