//! Bounded Markdown/frontmatter capture shared by command and skill catalogs.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::ScanError;
use yaml_rust2::{Yaml, YamlLoader};

const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_FRONTMATTER_BYTES: usize = 32 * 1024;
const MAX_SCAN_ENTRIES: usize = 8192;
const MAX_SCAN_DEPTH: usize = 16;

#[derive(Debug)]
pub struct Markdown {
    pub metadata: Yaml,
    pub content: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("catalog frontmatter exceeds 32 KiB")]
    ByteLimit,
    #[error("catalog frontmatter has no closing delimiter")]
    ClosingDelimiter,
    #[error("catalog frontmatter is malformed")]
    Events(#[source] ScanError),
    #[error("catalog frontmatter aliases are not admitted")]
    Alias,
    #[error("catalog frontmatter nesting exceeds 16")]
    Nesting,
    #[error("catalog frontmatter depth is invalid")]
    InvalidDepth,
    #[error("catalog frontmatter exceeds 2048 parser events")]
    EventLimit,
    #[error("catalog frontmatter is malformed or has duplicate keys")]
    Document(#[source] ScanError),
    #[error("catalog frontmatter must contain exactly one document")]
    DocumentCount,
    #[error("catalog frontmatter document is absent")]
    MissingDocument,
    #[error("catalog frontmatter root must be a mapping")]
    RootMapping,
}

/// Why a catalog Markdown file or its containment refused to be read.
#[derive(Debug, thiserror::Error)]
pub enum MarkdownError {
    #[error("catalog Markdown open failed: {0}")]
    Open(#[source] std::io::Error),
    #[cfg(target_os = "linux")]
    #[error("catalog Markdown open failed: {0}")]
    OpenBeneath(#[source] nix::errno::Errno),
    #[error("catalog Markdown read failed: {0}")]
    Read(#[source] std::io::Error),
    #[error("catalog Markdown exceeds 256 KiB")]
    Size,
    #[error("catalog Markdown is not UTF-8")]
    NotUtf8,
    #[error(transparent)]
    Parse(#[from] ParseError),
    #[error("{}", escaped(.0))]
    Escaped(PathBuf),
    #[cfg(unix)]
    #[error("catalog containment cannot be opened: {0}")]
    Containment(#[source] nix::errno::Errno),
    #[cfg(windows)]
    #[error("catalog containment cannot be opened: {0}")]
    Containment(#[source] std::io::Error),
    #[error("catalog containment cannot be resolved: {0}")]
    Unresolved(#[source] std::io::Error),
    #[error("catalog entry probe failed: {0}")]
    Probe(#[source] std::io::Error),
    #[error("catalog entry is not a regular file")]
    NotRegular,
    #[error(transparent)]
    Walk(#[from] CatalogWalkError),
}

/// Read one catalog Markdown file. With a `containment`, the file is opened
/// so that the bytes read are bound to a location inside it, whatever links
/// the path holds or gains between the scan and this read.
pub fn read(path: &Path, containment: Option<&Path>) -> Result<Markdown, MarkdownError> {
    let file = match containment {
        Some(root) => open_contained(path, root)?,
        None => File::open(path).map_err(MarkdownError::Open)?,
    };
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(MarkdownError::Read)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(MarkdownError::Size);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| MarkdownError::NotUtf8)?;
    Ok(parse(text)?)
}

fn escaped(path: &Path) -> String {
    format!(
        "catalog entry {} resolves outside its repository or through a link this platform cannot follow safely; use a relative link inside the repository or copy the file",
        path.display()
    )
}

/// The path below the containment as plain names; anything else refuses.
fn names(path: &Path, root: &Path) -> Result<Vec<std::ffi::OsString>, MarkdownError> {
    let escaped = || MarkdownError::Escaped(path.to_path_buf());
    let relative = path.strip_prefix(root).map_err(|_| escaped())?;
    relative
        .components()
        .filter(|part| !matches!(part, std::path::Component::CurDir))
        .map(|part| match part {
            std::path::Component::Normal(name) => Ok(name.to_os_string()),
            _ => Err(escaped()),
        })
        .collect()
}

/// Linux resolves the whole path beneath the containment directory in the
/// kernel, relative links included; absolute links and `..` escapes refuse.
#[cfg(target_os = "linux")]
fn open_contained(path: &Path, root: &Path) -> Result<File, MarkdownError> {
    use nix::errno::Errno;
    use nix::fcntl::{open, openat2, OFlag, OpenHow, ResolveFlag};
    use nix::sys::stat::Mode;
    let escaped = || MarkdownError::Escaped(path.to_path_buf());
    let relative = path.strip_prefix(root).map_err(|_| escaped())?;
    let directory = open(
        root,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(MarkdownError::Containment)?;
    let how = OpenHow::new()
        .flags(OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .resolve(ResolveFlag::RESOLVE_BENEATH | ResolveFlag::RESOLVE_NO_MAGICLINKS);
    match openat2(&directory, relative, how) {
        Ok(file) => regular(File::from(file)),
        Err(Errno::EXDEV | Errno::ELOOP) => Err(escaped()),
        // Kernels before 5.6 have no openat2; walk the held handles instead.
        Err(Errno::ENOSYS) => walk_contained(path, root),
        Err(error) => Err(MarkdownError::OpenBeneath(error)),
    }
}

#[cfg(not(target_os = "linux"))]
fn open_contained(path: &Path, root: &Path) -> Result<File, MarkdownError> {
    walk_contained(path, root)
}

/// Open each name relative to the directory handle already held, never
/// following a link: every byte read comes from inside the containment, and
/// any link below it is refused rather than resolved.
#[cfg(unix)]
fn walk_contained(path: &Path, root: &Path) -> Result<File, MarkdownError> {
    use nix::fcntl::{open, openat, OFlag};
    use nix::sys::stat::Mode;
    let escaped = || MarkdownError::Escaped(path.to_path_buf());
    let names = names(path, root)?;
    let (last, directories) = names.split_last().ok_or_else(escaped)?;
    let base = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let mut directory =
        open(root, base | OFlag::O_DIRECTORY, Mode::empty()).map_err(MarkdownError::Containment)?;
    for name in directories {
        directory = openat(
            &directory,
            name.as_os_str(),
            base | OFlag::O_DIRECTORY,
            Mode::empty(),
        )
        .map_err(|_| escaped())?;
    }
    let file = openat(
        &directory,
        last.as_os_str(),
        base | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| escaped())?;
    regular(File::from(file))
}

#[cfg(windows)]
fn walk_contained(path: &Path, root: &Path) -> Result<File, MarkdownError> {
    let escaped = || MarkdownError::Escaped(path.to_path_buf());
    let names = names(path, root)?;
    let (last, directories) = names.split_last().ok_or_else(escaped)?;
    let mut options = fs_at::OpenOptions::default();
    options.read(true).follow(false);
    let not_link = |file: File| -> Result<File, MarkdownError> {
        let metadata = file.metadata().map_err(|_| escaped())?;
        if metadata.file_type().is_symlink() {
            Err(escaped())
        } else {
            Ok(file)
        }
    };
    // Directories open only with backup semantics on Windows.
    let mut directory = std::os::windows::fs::OpenOptionsExt::custom_flags(
        std::fs::OpenOptions::new().read(true),
        0x0200_0000,
    )
    .open(root)
    .map_err(MarkdownError::Containment)?;
    for name in directories {
        directory = not_link(
            options
                .open_dir_at(&directory, name)
                .map_err(|_| escaped())?,
        )?;
    }
    regular(not_link(
        options.open_at(&directory, last).map_err(|_| escaped())?,
    )?)
}

fn regular(file: File) -> Result<File, MarkdownError> {
    let metadata = file.metadata().map_err(MarkdownError::Probe)?;
    if metadata.is_file() {
        Ok(file)
    } else {
        Err(MarkdownError::NotRegular)
    }
}

pub fn parse(text: &str) -> Result<Markdown, ParseError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or("");
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return Ok(Markdown {
            metadata: Yaml::Hash(Default::default()),
            content: text.to_owned(),
        });
    }
    let start = first.len();
    let mut end = start;
    let mut boundary = None;
    for line in lines {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            boundary = Some((end, end + line.len()));
            break;
        }
        end += line.len();
        if end - start > MAX_FRONTMATTER_BYTES {
            return Err(ParseError::ByteLimit);
        }
    }
    let (end, content) = boundary.ok_or(ParseError::ClosingDelimiter)?;
    let raw = &text[start..end];
    if raw.trim().is_empty() {
        return Ok(Markdown {
            metadata: Yaml::Hash(Default::default()),
            content: text[content..].to_owned(),
        });
    }
    // Check nesting and events before the allocating document loader. Alias
    // expansion is explicitly refused; it cannot multiply the capture bound.
    let mut parser = Parser::new_from_str(raw);
    let mut depth = 0usize;
    let mut ended = false;
    for _ in 0..2048 {
        let (event, _) = parser.next_token().map_err(ParseError::Events)?;
        match event {
            Event::StreamEnd => {
                ended = true;
                break;
            }
            Event::Alias(_) => return Err(ParseError::Alias),
            Event::MappingStart(_, _) | Event::SequenceStart(_, _) => {
                depth += 1;
                if depth > MAX_SCAN_DEPTH {
                    return Err(ParseError::Nesting);
                }
            }
            Event::MappingEnd | Event::SequenceEnd => {
                depth = depth.checked_sub(1).ok_or(ParseError::InvalidDepth)?;
            }
            _ => {}
        }
    }
    if !ended {
        return Err(ParseError::EventLimit);
    }
    let mut docs = YamlLoader::load_from_str(raw).map_err(ParseError::Document)?;
    if docs.len() != 1 {
        return Err(ParseError::DocumentCount);
    }
    let metadata = docs.pop().ok_or(ParseError::MissingDocument)?;
    if metadata.as_hash().is_none() {
        return Err(ParseError::RootMapping);
    }
    Ok(Markdown {
        metadata,
        content: text[content..].to_owned(),
    })
}

/// Catalog Markdown under `root`. With a `containment`, every directory and
/// file must resolve inside it: a repository link to a host file or directory
/// outside the repository refuses the scan instead of being read.
pub fn scan(
    root: &Path,
    skills: bool,
    containment: Option<&Path>,
) -> Result<Vec<PathBuf>, MarkdownError> {
    let containment = match containment.map(std::fs::canonicalize).transpose() {
        Ok(containment) => containment,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(root) {
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new())
                }
                _ => return Err(MarkdownError::Unresolved(error)),
            }
        }
        Err(error) => return Err(MarkdownError::Unresolved(error)),
    };
    Ok(scan_tree::<CatalogWalkError>(
        root,
        skills,
        containment.as_deref(),
        &mut |_| Ok(()),
    )?)
}

#[derive(Debug, thiserror::Error)]
pub enum CatalogWalkError {
    #[error("{}", escaped(.0))]
    Escaped(PathBuf),
    #[error("catalog directory resolution failed: {0}")]
    DirectoryResolution(#[source] std::io::Error),
    #[error("catalog directory scan failed: {0}")]
    DirectoryScan(#[source] std::io::Error),
    #[error("catalog directory entry unreadable: {0}")]
    DirectoryEntry(#[source] std::io::Error),
    #[error("catalog entry probe failed: {0}")]
    EntryProbe(#[source] std::io::Error),
    #[error("catalog entry resolution failed: {0}")]
    EntryResolution(#[source] std::io::Error),
    #[error("catalog scan exceeds 8192 entries")]
    EntryBudget,
    #[error("catalog scan path exceeds its bound")]
    PathBudget,
    #[error("catalog scan depth exceeds 16")]
    DepthBudget,
}

pub fn watch_directories<E: From<CatalogWalkError>>(
    root: &Path,
    before_scan: &mut impl FnMut(&Path) -> Result<(), E>,
) -> Result<(), E> {
    scan_tree(root, true, None, before_scan).map(|_| ())
}

/// Child entries skipped during catalog discovery (hidden tooling/staging
/// trees such as `.trash`, `.staging`, `.git`, `.venv`, and vendored package
/// caches such as `node_modules` and `__pycache__`). The catalog root itself
/// is never filtered, so roots like `~/.claude/skills` remain discoverable.
pub(crate) fn ignored_catalog_entry(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
        || name == std::ffi::OsStr::new("node_modules")
        || name == std::ffi::OsStr::new("__pycache__")
}

fn contained(
    path: &Path,
    canonical: &Path,
    containment: Option<&Path>,
) -> Result<(), CatalogWalkError> {
    match containment {
        Some(root) if !canonical.starts_with(root) => {
            Err(CatalogWalkError::Escaped(path.to_path_buf()))
        }
        _ => Ok(()),
    }
}

fn scan_tree<E: From<CatalogWalkError>>(
    root: &Path,
    skills: bool,
    containment: Option<&Path>,
    before_scan: &mut impl FnMut(&Path) -> Result<(), E>,
) -> Result<Vec<PathBuf>, E> {
    let mut pending = vec![(root.to_path_buf(), 0)];
    let mut visited = BTreeSet::new();
    let mut files = Vec::new();
    let mut entries = 0;
    while let Some((path, depth)) = pending.pop() {
        let canonical = match std::fs::canonicalize(&path) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && depth == 0 => continue,
            Err(error) => return Err(CatalogWalkError::DirectoryResolution(error).into()),
        };
        contained(&path, &canonical, containment)?;
        if !visited.insert(canonical.clone()) {
            continue;
        }
        // Install native coverage before enumerating. A child created during
        // registration is then either in this scan or in the watched events.
        before_scan(&canonical)?;
        let directory = std::fs::read_dir(&path).map_err(CatalogWalkError::DirectoryScan)?;
        let mut subdirs = Vec::new();
        let mut found_skill_manifest = false;
        for entry in directory {
            entries += 1;
            if entries > MAX_SCAN_ENTRIES {
                return Err(CatalogWalkError::EntryBudget.into());
            }
            let entry = entry.map_err(CatalogWalkError::DirectoryEntry)?;
            if ignored_catalog_entry(&entry.file_name()) {
                continue;
            }
            let child = entry.path();
            if child.as_os_str().len() > 4096 {
                return Err(CatalogWalkError::PathBudget.into());
            }
            let metadata = std::fs::metadata(&child).map_err(CatalogWalkError::EntryProbe)?;
            if metadata.is_dir() {
                subdirs.push(child);
            } else if metadata.is_file()
                && child.extension().is_some_and(|extension| extension == "md")
                && (!skills
                    || depth == 0
                    || child.file_name().is_some_and(|name| name == "SKILL.md"))
            {
                if containment.is_some() {
                    let canonical =
                        std::fs::canonicalize(&child).map_err(CatalogWalkError::EntryResolution)?;
                    contained(&child, &canonical, containment)?;
                }
                if skills && depth > 0 && child.file_name().is_some_and(|name| name == "SKILL.md") {
                    found_skill_manifest = true;
                }
                files.push(child);
            }
        }
        // Once a skill package directory (`depth > 0`) declares `SKILL.md`, its
        // subdirectories hold that skill's supporting scripts/references/assets
        // rather than nested skill roots.
        if !(skills && depth > 0 && found_skill_manifest) {
            for subdir in subdirs {
                if depth == MAX_SCAN_DEPTH {
                    return Err(CatalogWalkError::DepthBudget.into());
                }
                pending.push((subdir, depth + 1));
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_preserves_multiline_text_and_refuses_unbounded_or_ambiguous_input() {
        let doc = parse("---\nname: sample\ndescription: |\n  first line\n  second line\nmetadata:\n  grapt/slash: false\n---\nBody\ttext\n")
            .unwrap_or_else(|error| panic!("frontmatter decode failed: {error}"));
        assert_eq!(
            doc.metadata["description"].as_str(),
            Some("first line\nsecond line\n")
        );
        assert_eq!(
            doc.metadata["metadata"]["grapt/slash"].as_bool(),
            Some(false)
        );
        assert_eq!(doc.content, "Body\ttext\n");
        for text in [
            "---\nname: first\nname: second\n---\n",
            "---\na: &a [x]\nb: *a\n---\n",
            "---\nname: absent close\n",
        ] {
            assert!(
                parse(text).is_err(),
                "invalid frontmatter became a successful catalog entry"
            );
        }
        assert!(parse(&format!(
            "---\nx: {}0{}\n---\n",
            "[".repeat(17),
            "]".repeat(17)
        ))
        .is_err());
    }

    #[test]
    fn skill_scan_skips_hidden_staging_vendor_and_skill_asset_subtrees(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join(".claude/skills");
        // Deleted skills in `.trash` and atomic-sync scratch in `.staging` must
        // never be walked or surfaced as skills, even with huge file counts.
        std::fs::create_dir_all(root.join(".trash/deleted-skill"))?;
        std::fs::write(root.join(".trash/deleted-skill/SKILL.md"), "deleted")?;
        std::fs::create_dir_all(root.join("synced/profile-1/.staging/1234/.replaced"))?;
        std::fs::write(
            root.join("synced/profile-1/.staging/1234/.replaced/SKILL.md"),
            "staging",
        )?;
        std::fs::create_dir_all(root.join("node_modules/pkg"))?;
        std::fs::write(root.join("node_modules/pkg/SKILL.md"), "vendor")?;

        // Real nested synced skill with supporting `scripts/` + `references/` subdirs.
        let real_skill = root.join("synced/profile-1/docx");
        std::fs::create_dir_all(real_skill.join("scripts/deep"))?;
        std::fs::write(real_skill.join("SKILL.md"), "real docx skill")?;
        std::fs::write(
            real_skill.join("scripts/deep/SKILL.md"),
            "not a nested skill",
        )?;

        // Flat root-level skill alongside nested skills (`depth == 0` must still descend).
        let flat_skill = root.join("flat.md");
        std::fs::write(&flat_skill, "flat skill")?;

        // Direct skill under root.
        let direct_skill = root.join("impeccable");
        std::fs::create_dir_all(direct_skill.join("assets"))?;
        std::fs::write(direct_skill.join("SKILL.md"), "direct skill")?;
        std::fs::write(direct_skill.join("assets/SKILL.md"), "asset file")?;

        let mut watched = Vec::new();
        let found = scan(&root, true, None)?;
        assert_eq!(
            found,
            vec![
                flat_skill,
                direct_skill.join("SKILL.md"),
                real_skill.join("SKILL.md"),
            ]
        );

        watch_directories::<CatalogWalkError>(&root, &mut |path| {
            watched.push(path.to_path_buf());
            Ok(())
        })?;
        for expected in [&root, &direct_skill, &real_skill] {
            let canonical = std::fs::canonicalize(expected)?;
            assert!(
                watched.contains(&canonical),
                "expected watched directory {} in {watched:?}",
                canonical.display()
            );
        }
        assert!(
            watched.iter().all(|path| {
                let text = path.to_string_lossy();
                !text.contains(".trash")
                    && !text.contains(".staging")
                    && !text.contains("node_modules")
                    && !text.ends_with("scripts")
                    && !text.ends_with("assets")
            }),
            "unexpected watched directories: {watched:?}"
        );
        Ok(())
    }

    #[test]
    fn command_scan_preserves_nested_subdirectories_while_skipping_hidden_and_vendor(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join(".claude/commands");
        std::fs::create_dir_all(root.join("git"))?;
        std::fs::write(root.join("git/commit.md"), "commit")?;
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::write(root.join(".git/ignored.md"), "ignored")?;
        std::fs::create_dir_all(root.join("node_modules/pkg"))?;
        std::fs::write(root.join("node_modules/pkg/ignored.md"), "ignored")?;

        let found = scan(&root, false, None)?;
        assert_eq!(found, vec![root.join("git/commit.md")]);
        Ok(())
    }
}
