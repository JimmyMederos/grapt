//! Shrink-only structural laws over the workspace's production code.
//!
//! - LAW-03 `allow_census`: no new `#[allow(..)]`.
//! - LAW-04 `super_census`: no new `super::super::`.
//! - LAW-05 `reachability`: no new code unreachable from the shipped `grapt`.
//! - LAW-06 `test_weight`: test lines per shipped production line only fall,
//!   and no new test doubles or fixtures in production `src/`.
//! - LAW-07 `string_errors`: no new `Result<_, String>`; a crate not listed
//!   is held at zero.
//! - LAW-08 `god_items`: no new production file above 700 lines, struct above
//!   25 fields or enum above 60 variants, no recorded one grows, and no crate
//!   gains production files of 1 to 25 lines.
//! - LAW-09 `module_cycles`: no new module dependency cycle at any depth;
//!   a crate not listed is held at none.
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
#[path = "structural_laws/god_items.rs"]
mod god_items;
#[path = "structural_laws/ledger.rs"]
mod ledger;
#[path = "structural_laws/line_weight.rs"]
mod line_weight;
#[path = "structural_laws/module_cycles.rs"]
mod module_cycles;
#[path = "structural_laws/module_tree.rs"]
mod module_tree;
#[path = "structural_laws/reachability.rs"]
mod reachability;
#[path = "structural_laws/shipped.rs"]
mod shipped;
#[path = "structural_laws/source_tree.rs"]
mod source_tree;
#[path = "structural_laws/string_errors.rs"]
mod string_errors;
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
    let (structs, enums) = god_items::items(workspace)?;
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
        Law {
            ledger: string_errors::LEDGER,
            comment: string_errors::COMMENT,
            remedy: string_errors::REMEDY,
            name: "production Result<_, String>",
            found: string_errors::inventory(workspace),
        },
        Law {
            ledger: god_items::FILE_LEDGER,
            comment: god_items::FILE_COMMENT,
            remedy: god_items::FILE_REMEDY,
            name: "production file above 700 lines",
            found: god_items::files(workspace),
        },
        Law {
            ledger: god_items::STRUCT_LEDGER,
            comment: god_items::STRUCT_COMMENT,
            remedy: god_items::STRUCT_REMEDY,
            name: "production struct above 25 fields",
            found: structs,
        },
        Law {
            ledger: god_items::ENUM_LEDGER,
            comment: god_items::ENUM_COMMENT,
            remedy: god_items::ENUM_REMEDY,
            name: "production enum above 60 variants",
            found: enums,
        },
        Law {
            ledger: god_items::MICRO_LEDGER,
            comment: god_items::MICRO_COMMENT,
            remedy: god_items::MICRO_REMEDY,
            name: "production micro file",
            found: god_items::micro_files(workspace),
        },
        Law {
            ledger: module_cycles::LEDGER,
            comment: module_cycles::COMMENT,
            remedy: module_cycles::REMEDY,
            name: "module dependency cycle",
            found: module_cycles::inventory(workspace),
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
        ledger::render_with(
            test_weight::COMMENT,
            &[("denominator", test_weight::DENOMINATOR)],
            &snapshot,
        )?,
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
    // `GRAPT_LAW_ROOT` weighs another tree by these laws, as the ratchet
    // check does with a base commit. It must lie outside this workspace, so
    // an in-repo `.cargo` `[env]` entry cannot swap in a forged tree; the
    // ratchet check matches the printed root against the tree it asked for.
    let own = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?;
    let root = match std::env::var_os("GRAPT_LAW_ROOT").map(PathBuf::from) {
        None => own,
        Some(tree) => match tree.canonicalize() {
            Ok(tree) if !tree.starts_with(&own) => tree,
            found => Err(format!(
                "GRAPT_LAW_ROOT {}: not a tree outside {}: {found:?}",
                tree.display(),
                own.display()
            ))?,
        },
    };
    println!("law root: {}", root.display());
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
    for (owner, weight) in &weights {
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
    let denominator = ledger::field(&root, test_weight::LEDGER, "denominator")?;
    failures.extend(test_weight::denominator(denominator.as_deref()));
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
    // The app ships `docs` too, so its doctests weigh against shipped code.
    let app = format!("[package]\nname = \"grapt-app\"\n{PACKAGE}[dependencies]\nlib-a = {{ path = \"../lib-a\" }}\ndocs = {{ path = \"../docs\" }}\n[lints]\nworkspace = true\n");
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
    let app = format!("[package]\nname = \"grapt-app\"\n{PACKAGE}[dependencies]\nlib-b = {{ path = \"../lib-b\" }}\ndocs = {{ path = \"../docs\" }}\n[lints]\nworkspace = true\n");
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

/// One breach of each newer law beside the near misses it must not count.
fn census_workspace() -> Result<Scratch, String> {
    let app = format!(
        "[package]\nname = \"grapt-app\"\n{PACKAGE}[dependencies]\nlib-c = {{ path = \"../lib-c\", features = [\"on\"] }}\n[lints]\nworkspace = true\n"
    );
    let lib = format!("[package]\nname = \"lib-c\"\n{PACKAGE}[features]\non = []\nkit = []\n[lints]\nworkspace = true\n");
    let tool = format!("[package]\nname = \"tool\"\n{PACKAGE}[lints]\nworkspace = true\n");
    let fields = |n: usize| (0..n).map(|i| format!("f{i}: u8,")).collect::<String>();
    let variants = |n: usize| (0..n).map(|i| format!("V{i},")).collect::<String>();
    let consts = |n: usize| {
        (0..n)
            .map(|i| format!("pub const C{i}: u8 = 0;\n"))
            .collect::<String>()
    };
    let lib_rs = format!(
        concat!(
            "pub mod big;\npub mod near;\npub mod fake_net;\n#[cfg(feature = \"kit\")]\npub mod kitfile;\n",
            "// Result<(), String> in a comment\n",
            "pub const TEXT: &str = \"Result<(), String>\";\n",
            "pub fn typed() -> Result<(), String> {{ Ok(()) }}\n",
            "pub type Alias = std::result::Result<u8, std::string::String>;\n",
            "pub fn other() -> Result<String, std::io::Error> {{ Ok(String::new()) }}\n",
            "macro_rules! hidden {{ () => {{ fn m() -> Result<fn() -> u8, String> {{ Err(String::new()) }} }}; }}\n",
            "#[cfg(test)]\nfn tested() -> Result<(), String> {{ Ok(()) }}\n",
            "pub struct Wide {{ {wide} }}\npub struct Fit {{ {fit} }}\n",
            "pub mod inner {{ pub struct Wide {{ {wide} }} }}\n",
            "pub fn local() {{ struct Wide {{ {wide} }} }}\n",
            "pub enum Many {{ {many} }}\npub enum Enough {{ {enough} }}\n",
            "#[cfg(feature = \"kit\")]\npub fn kit_only() {{\n    let _ = 1;\n}}\n",
            "#[cfg(any(test, feature = \"kit\"))]\npub fn kit_or_test() {{}}\n",
            "#[cfg(feature = \"on\")]\npub fn shipped_feature() {{}}\n",
            "#[cfg(not(feature = \"kit\"))]\npub fn without_kit() {{}}\n",
            "pub type E = String;\npub fn aliased() -> Result<(), E> {{ Ok(()) }}\n",
            "pub struct Parse;\n",
            "impl std::str::FromStr for Parse {{ type Err = String; fn from_str(_: &str) -> Result<Self, Self::Err> {{ Ok(Parse) }} }}\n",
            "impl TryFrom<u8> for Parse {{ type Error = String; fn try_from(_: u8) -> Result<Self, Self::Error> {{ Ok(Parse) }} }}\n",
            "pub fn fish() {{ let _ = Result::<(), String>::Ok(()); }}\n",
            "macro_rules! fishy {{ () => {{ let _ = Result::<u8, String>::Ok(1); }}; }}\n",
            "impl Parse {{ pub fn build() {{ struct Wide {{ {wide} }} }} }}\n",
            "pub trait Maker {{ fn make() {{ struct Wide {{ {wide} }} }} }}\n",
            "#[cfg(unix)]\npub struct Plat {{ {wide} }}\n#[cfg(windows)]\npub struct Plat {{ {wide} }}\n",
            "closed_object! {{ pub struct Dto => \"x\" {{ {dto} }} }}\n",
            "macro_rules! wide {{ () => {{ pub enum Hidden {{ {many} }} }}; }}\n",
        ),
        wide = fields(26),
        fit = fields(25),
        many = variants(61),
        enough = variants(60),
        dto = (0..26)
            .map(|i| format!("required f{i}: Vec<Option<u8>, u8> => \"f{i}\","))
            .collect::<String>(),
    );
    let near = format!(
        "{}#[cfg(test)]\nmod tests {{\n{}}}\n",
        consts(690),
        consts(40)
    );
    Scratch::new(
        "census",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/grapt-app\", \"crates/lib-c\", \"crates/tool\"]\n",
            ),
            ("crates/grapt-app/Cargo.toml", &app),
            ("crates/grapt-app/src/main.rs", "fn main() {}\n"),
            ("crates/lib-c/Cargo.toml", &lib),
            ("crates/lib-c/src/lib.rs", &lib_rs),
            ("crates/lib-c/src/big.rs", &consts(701)),
            ("crates/lib-c/src/near.rs", &near),
            ("crates/lib-c/src/fake_net.rs", "pub fn reply() {}\n"),
            ("crates/lib-c/src/kitfile.rs", "pub fn kit() {}\npub fn more() {}\n"),
            ("crates/tool/Cargo.toml", &tool),
            ("crates/tool/src/lib.rs", "pub fn tool() {}\n"),
        ],
    )
}

#[test]
fn newer_laws_refuse_synthetic_breaches_and_count_only_production() -> Result<(), Box<dyn Error>> {
    let scratch = census_workspace()?;
    let workspace = source_tree::load(&scratch.0)?;
    let lib = "crates/lib-c/src/lib.rs";
    let count = |found: &Inventory, owner: &str, key: &str| {
        found.get(owner).and_then(|counts| counts.get(key)).copied()
    };

    // The typed fn, the alias and the macro body; `type E = String` and its
    // use; `type Err` and `type Error = String`; a turbofish in code and in a
    // macro. Never the comment, the string, the test fn or an Ok String.
    let strings = string_errors::inventory(&workspace);
    assert_eq!(count(&strings, "lib-c", "Result<_, String>"), Some(9));
    assert!(
        !strings.contains_key("grapt-app"),
        "a clean crate is held at zero"
    );

    let files = god_items::files(&workspace);
    assert_eq!(
        count(&files, "crates/lib-c/src/big.rs", "production lines"),
        Some(701)
    );
    assert!(
        !files.contains_key("crates/lib-c/src/near.rs"),
        "test lines counted toward a file's size"
    );

    let (structs, enums) = god_items::items(&workspace)?;
    for key in [
        "struct impl Parse::build()::Wide",
        "struct trait Maker::make()::Wide",
        "struct Plat [cfg(unix)]",
        "struct Plat [cfg(windows)]",
        "struct Dto in closed_object!",
    ] {
        assert_eq!(count(&structs, lib, key), Some(26), "{key}: {structs:?}");
    }
    assert_eq!(count(&enums, lib, "enum Hidden in macro_rules!"), Some(61));
    let micro = god_items::micro_files(&workspace);
    assert_eq!(
        count(&micro, "lib-c", "files of 1 to 25 production lines"),
        Some(2),
        "fake_net.rs and kitfile.rs"
    );
    assert_eq!(count(&structs, lib, "struct Wide"), Some(26));
    assert_eq!(count(&structs, lib, "struct inner::Wide"), Some(26));
    assert_eq!(count(&structs, lib, "struct local()::Wide"), Some(26));
    assert_eq!(count(&structs, lib, "struct Fit"), None);
    assert_eq!(count(&enums, lib, "enum Many"), Some(61));
    assert_eq!(count(&enums, lib, "enum Enough"), None);

    // A breach the ledger does not hold is refused; a grown one too.
    let refused = ledger::compare("l.json", "struct", "fix", &structs, &Inventory::new());
    assert!(refused
        .iter()
        .any(|f| f.contains("new struct: struct Wide")));
    let mut grown = structs.clone();
    if let Some(counts) = grown.get_mut(lib) {
        counts.insert("struct Wide".into(), 27);
    }
    assert!(ledger::compare("l.json", "struct", "fix", &grown, &structs)
        .iter()
        .any(|f| f.contains("grew from 26 to 27")));

    // Test weight: unshipped features, double-named files and unshipped
    // crates weigh as test code; a shipped feature and `not(..)` do not.
    let testkit = |path: &str| {
        workspace
            .crates
            .iter()
            .flat_map(|c| &c.files)
            .find(|f| f.path == path)
            .map(|f| (f.testkit_lines, f.code_lines - f.test_lines))
    };
    // The gated `mod kitfile;` (2 lines), `kit_only` (4) and `kit_or_test` (2).
    assert_eq!(testkit(lib).map(|(kit, _)| kit), Some(8));
    assert_eq!(testkit("crates/lib-c/src/kitfile.rs"), Some((2, 2)));
    assert_eq!(testkit("crates/lib-c/src/fake_net.rs"), Some((1, 1)));
    assert_eq!(testkit("crates/tool/src/lib.rs"), Some((1, 1)));
    let weights = test_weight::weights(&workspace);
    assert!(
        !weights.iter().any(|(owner, _)| owner == "tool"),
        "a tooling crate weighs only in the workspace"
    );
    assert!(test_weight::denominator(Some(test_weight::DENOMINATOR)).is_empty());
    assert!(!test_weight::denominator(None).is_empty());
    Ok(())
}

#[test]
fn two_items_sharing_a_name_fail_the_census() -> Result<(), Box<dyn Error>> {
    let fields = (0..26).map(|i| format!("f{i}: u8,")).collect::<String>();
    let lib = format!("[package]\nname = \"twins\"\n{PACKAGE}[lints]\nworkspace = true\n");
    let text = format!(
        "pub fn twice() {{\n    {{ struct Wide {{ {fields} }} }}\n    {{ struct Wide {{ {fields} }} }}\n}}\n"
    );
    let scratch = Scratch::new(
        "twins",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/twins\"]\n"),
            ("crates/twins/Cargo.toml", &lib),
            ("crates/twins/src/lib.rs", &text),
        ],
    )?;
    let workspace = source_tree::load(&scratch.0)?;
    let refused = god_items::items(&workspace).err().unwrap_or_default();
    assert!(
        refused.contains("two items named struct twice()::Wide"),
        "{refused}"
    );
    Ok(())
}

/// Every cycle shape beside the near misses that only look cyclic.
fn cycle_workspace() -> Result<Scratch, String> {
    let manifest = format!("[package]\nname = \"cyc\"\n{PACKAGE}[lints]\nworkspace = true\n");
    let tree = "pub mod parent;\npub use h::*;\npub use self::Via as Alias;\npub fn root() {\n    parent::child::c();\n}\n";
    let mods = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n",
    ]
    .map(|m| format!("pub mod {m};\n"));
    let lib = format!("{}{tree}pub mod p {{\n    pub mod q {{\n        pub mod x;\n        pub mod y;\n    }}\n}}\n", mods.concat());
    let sources = [
        // (a) A depth-1 `use` cycle.
        ("a", "use crate::b::B;\npub struct A(pub Option<B>);\n"),
        ("b", "use crate::a::A;\npub struct B(pub Box<Option<A>>);\n"),
        // (b) Inline qualified paths only.
        ("c", "pub fn f() {\n    crate::d::g();\n}\n"),
        ("d", "pub fn g() -> Option<crate::c::C> {\n    None\n}\n"),
        // (d) The back edge exists only under #[cfg(test)].
        ("e", "pub fn e() {\n    crate::f::f();\n}\n"),
        (
            "f",
            "pub fn f() {}\n#[cfg(test)]\nfn t() {\n    crate::e::e();\n}\n",
        ),
        // A reference routed through an alias, re-exports and a glob.
        (
            "g",
            "use crate as root;\npub struct G(pub Option<root::Alias>);\n",
        ),
        (
            "h",
            "pub use self::H as Via;\npub struct H(pub Box<Option<crate::g::G>>);\n",
        ),
        // Back edges naming a sibling through a glob of their parent.
        ("i", "pub fn i() {\n    crate::j::j();\n}\n"),
        ("j", "use super::*;\npub fn j() {\n    i::i();\n}\n"),
        ("k", "pub fn k() {\n    crate::l::l();\n}\n"),
        ("l", "use crate::*;\npub fn l() {\n    k::k();\n}\n"),
        // A back edge only inside macro tokens.
        ("m", "pub fn m() {\n    crate::n::n();\n}\n"),
        (
            "n",
            "pub fn n() {\n    let _ = format!(\"{:?}\", crate::m::m());\n}\n",
        ),
        // (c) Two siblings two levels down under one parent.
        ("p/q/x", "pub fn x() {\n    super::y::y();\n}\n"),
        ("p/q/y", "pub fn y() {\n    super::x::x();\n}\n"),
        // A parent and child naming each other is the tree, not a cycle.
        (
            "parent",
            "pub mod child;\npub fn p() {\n    child::c();\n}\n",
        ),
        (
            "parent/child",
            "pub fn c() {\n    super::p();\n    crate::root();\n}\n",
        ),
        // A binary's own module tree is its own graph.
        ("main", "mod r;\nmod s;\nfn main() {}\n"),
        ("r", "pub fn r() {\n    crate::s::s();\n}\n"),
        ("s", "pub fn s() {\n    crate::r::r();\n}\n"),
    ];
    let mut files = vec![
        (
            "Cargo.toml".to_owned(),
            "[workspace]\nmembers = [\"crates/cyc\"]\n".to_owned(),
        ),
        ("crates/cyc/Cargo.toml".to_owned(), manifest),
        ("crates/cyc/src/lib.rs".to_owned(), lib),
    ];
    files.extend(sources.map(|(m, text)| (format!("crates/cyc/src/{m}.rs"), text.to_owned())));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    Scratch::new("cycles", &files)
}

#[test]
fn module_cycles_are_refused_at_every_depth_and_test_edges_are_not() -> Result<(), Box<dyn Error>> {
    let scratch = cycle_workspace()?;
    let workspace = source_tree::load(&scratch.0)?;
    let cycles = workspace.crates.iter().flat_map(module_cycles::cycles);
    let found: Vec<(String, Vec<Vec<String>>)> = cycles
        .map(|(target, cycles)| {
            let names = |c: &module_cycles::Cycle| c.modules.iter().map(|m| m.join("::")).collect();
            (target, cycles.iter().map(names).collect())
        })
        .collect();
    let pairs = |p: &[[&str; 2]]| p.iter().map(|p| p.map(str::to_owned).to_vec()).collect();
    let lib = [
        ["a", "b"],
        ["c", "d"],
        ["g", "h"],
        ["i", "j"],
        ["k", "l"],
        ["m", "n"],
        ["p::q::x", "p::q::y"],
    ];
    let want = vec![
        ("bin cyc".to_owned(), pairs(&[["r", "s"]])),
        ("lib".to_owned(), pairs(&lib)),
    ];
    assert_eq!(
        found, want,
        "(a)-(c), re-exports and macros are cycles; (d) and the tree are not"
    );
    let inventory = module_cycles::inventory(&workspace);
    let edges = |owner: &str| inventory.get(owner).map(|c| c.keys().cloned().collect());
    assert_eq!(
        edges("cyc (bin cyc)"),
        Some(vec!["r -> s".to_owned(), "s -> r".to_owned()])
    );
    assert_eq!(edges("cyc").map(|e: Vec<String>| e.len()), Some(14));
    // Breaking one cycle never pays for a new one of the same size.
    let mut traded = inventory.clone();
    if let Some(binary) = traded.get_mut("cyc (bin cyc)") {
        binary.remove("r -> s");
        binary.insert("s -> t".to_owned(), 1);
    }
    let refused = ledger::compare("l.json", "cycle", "fix", &inventory, &traded);
    assert!(
        refused
            .iter()
            .any(|f| f.starts_with("cyc (bin cyc): new cycle: r -> s")),
        "{refused:?}"
    );
    Ok(())
}
