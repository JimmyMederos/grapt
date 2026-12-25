//! Extension configuration inputs, locked user-configuration publishing,
//! catalog YAML parsing, hook decisions and matchers, and shared built-in
//! tool names for retained frontends. Domain metadata folds consume these
//! ordered documents; this crate does not mint policy authority.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub use origin::source_origin;

pub mod agent_spec;
pub mod authority_path;
pub mod catalog_markdown;
pub mod catalog_yaml;
pub mod claude_plugin;
pub mod command_catalog;
pub mod compaction_config;
pub mod instructions;
pub mod legacy_names;
pub mod mcp;
pub mod plugin_materialize;
pub mod server_log;
pub mod source_cache;
pub mod source_file;
pub mod tool_names;
/// User-owned configuration on disk: edits that keep comments, and bounded
/// publication serialized across service processes. MCP declarations, hook
/// imports and plugin installs all write through it.
pub mod user_config {
    pub mod edit;
    pub mod file;
}

/// Hook-output decisions, tool-name matchers, bounded hook settings, and
/// turn lifecycle planning, with no process execution.
pub mod hooks {
    pub mod config;
    pub mod decision;
    pub mod matcher;
    pub mod plan;
    mod plugin;
}

/// Configured diagnostics (LSP) and formatting tool settings folded from
/// ordered catalog documents, with no process execution.
pub mod tool_config {
    pub mod diagnostics;
    pub mod formatting;
}

use grapt_config::{
    ConfigBounds, ConfigSourcePath, ConfigValue, MaxAncestorDepth, MaxDocumentBytes,
    MaxDocumentNodes, MaxDocuments, MaxPathBytes, MaxValueDepth,
};
use grapt_types::profile_names::Spelling;
use serde_json::Value;

pub const MAX_ANCESTORS: usize = 64;

#[cfg(test)]
mod boundary_tests;
mod error;
pub use error::CatalogError;
#[cfg(test)]
#[path = "../tests/support/catalog_boundary.rs"]
pub mod fixture_diagnostics;
pub mod origin;
mod owned;
#[cfg(all(windows, test))]
#[path = "../tests/support/short_name.rs"]
mod short_name;
#[cfg(any(test, feature = "testkit"))]
pub use owned::{documents_in, documents_in_for_key};
pub use owned::{user_documents, user_documents_for_key};
const MAX_DOCUMENTS: usize = 256;
pub const DOCUMENT_BYTES: usize = 64 * 1024;
const TOTAL_BYTES: usize = 4 * 1024 * 1024;
const PATH_BYTES: usize = 4096;

#[derive(Clone, Debug)]
pub struct CatalogEnvironment {
    pub home: PathBuf,
    pub config: PathBuf,
    pub repositories: PathBuf,
    /// The profile's own `grapt.jsonc` (or its legacy name), which every
    /// reader includes first.
    service_root: PathBuf,
    explicit: Option<PathBuf>,
    inline: Option<InlineConfig>,
    #[cfg(any(test, feature = "testkit", feature = "loopback-provider-testkit"))]
    isolation_ceiling: Option<PathBuf>,
}

/// The current inline configuration variable.
const INLINE_CONTENT: &str = "GRAPT_CONFIG_CONTENT";
/// The acquired repository cache below the product data directory.
const REPOS: &str = "repos";

/// Configuration content given inline in the launch environment, and the
/// variable that carried it.
#[derive(Clone)]
pub struct InlineConfig {
    text: String,
    variable: &'static str,
}

/// Names the variable and the size, never the content.
impl std::fmt::Debug for InlineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InlineConfig")
            .field("variable", &self.variable)
            .field("bytes", &self.text.len())
            .finish()
    }
}

impl From<&str> for InlineConfig {
    /// Content as if carried by the current variable.
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            variable: INLINE_CONTENT,
        }
    }
}

/// Configuration the user wrote for themselves, rather than a repository's:
/// the only documents that may widen what a Session may do (decision
/// of 2026-10-07, project config is narrow-only). Every reader that must tell
/// the two apart asks this.
/// It is the plugin gate's own test, so the two cannot drift apart.
pub fn user_owned(origin: grapt_plugin::PluginOrigin) -> bool {
    origin.permits_executable()
}

impl CatalogEnvironment {
    pub fn clear_explicit(&mut self) {
        self.explicit = None;
        self.inline = None;
    }
    pub fn service_root(&self) -> &Path {
        &self.service_root
    }

    #[cfg(any(test, feature = "testkit"))]
    pub fn isolated(root: &Path) -> Self {
        Self::isolated_launch(root, None)
    }

    /// An environment confined to `root`, launched with `explicit` as its
    /// launch document when one is given.
    #[cfg(any(test, feature = "testkit"))]
    pub fn isolated_launch(root: &Path, explicit: Option<PathBuf>) -> Self {
        Self {
            home: root.join("home"),
            config: root.join("config"),
            repositories: root.join("repos"),
            service_root: root.join("service"),
            explicit,
            inline: None,
            isolation_ceiling: Some(root.to_path_buf()),
        }
    }

    /// The process environment's sources, under the profile at `service_root`.
    pub fn read(service_root: &Path) -> Result<Self, CatalogError> {
        Self::configured(service_root)?.ok_or(CatalogError::HomeUnset)
    }

    /// Startup can remain available without a catalog home; execution still
    /// requires it through `read`. Invalid configured sources remain errors.
    pub fn configured(service_root: &Path) -> Result<Option<Self>, CatalogError> {
        #[cfg(any(test, feature = "testkit"))]
        if let Some(environment) = test_isolation::environment(service_root) {
            return Ok(Some(environment));
        }
        let Some(home) = renamed("GRAPT_TEST_HOME", legacy_names::LEGACY_TEST_HOME)?.or(
            environment(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?,
        ) else {
            return Ok(None);
        };
        let home = PathBuf::from(home);
        // An explicit root is used as given; otherwise the XDG (or home)
        // configuration base holds the current or the legacy product
        // directory.
        let config = match renamed("GRAPT_CONFIG_DIR", legacy_names::LEGACY_CONFIG_DIR)? {
            Some(path) => PathBuf::from(path),
            None => legacy_names::directory(
                &environment("XDG_CONFIG_HOME")?
                    .map_or_else(|| home.join(".config"), PathBuf::from),
                Spelling::profiles_dir,
                None,
            ),
        };
        let data = environment("XDG_DATA_HOME")?
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        // The data directory also holds an install; only the cache itself
        // decides whether a legacy one is still in use.
        let repositories =
            legacy_names::directory(&data, Spelling::profiles_dir, Some(REPOS)).join(REPOS);
        // A refusal names the variable the content actually came from.
        let variable = if environment(INLINE_CONTENT)?.is_some() {
            INLINE_CONTENT
        } else {
            legacy_names::LEGACY_CONFIG_CONTENT
        };
        let inline = renamed(INLINE_CONTENT, legacy_names::LEGACY_CONFIG_CONTENT)?
            .map(|text| InlineConfig { text, variable });
        let value = Self {
            home,
            config,
            repositories,
            service_root: service_root.to_path_buf(),
            explicit: renamed("GRAPT_CONFIG", legacy_names::LEGACY_CONFIG)?.map(PathBuf::from),
            inline,
            #[cfg(any(test, feature = "testkit", feature = "loopback-provider-testkit"))]
            isolation_ceiling: origin::catalog_ceiling(service_root)?,
        };
        for path in [
            &value.home,
            &value.config,
            &value.repositories,
            &value.service_root,
        ] {
            checked_path(path)?;
        }
        Ok(Some(value))
    }

    pub fn isolation_ceiling(&self) -> Option<&Path> {
        #[cfg(any(test, feature = "testkit", feature = "loopback-provider-testkit"))]
        {
            self.isolation_ceiling.as_deref()
        }
        #[cfg(not(any(test, feature = "testkit", feature = "loopback-provider-testkit")))]
        {
            None
        }
    }
}

#[derive(Debug)]
pub struct CatalogDocument {
    pub directory: PathBuf,
    pub source: String,
    pub origin: grapt_plugin::PluginOrigin,
    pub value: ConfigValue,
}

impl CatalogDocument {
    /// `reason`, naming this document as every document refusal does:
    /// "<reason>: <directories>/<file>" ([`refusal_text`]).
    pub fn refusal(&self, reason: &str) -> String {
        refusal_text(reason, Path::new(&self.source))
    }
}

#[derive(Debug)]
pub struct CatalogSources {
    pub directory: PathBuf,
    pub documents: Vec<CatalogDocument>,
    pub document_paths: Vec<PathBuf>,
    pub command_sources: Vec<CommandSource>,
    pub skill_directories: Vec<PathBuf>,
    pub environment: CatalogEnvironment,
}

#[derive(Debug)]
pub enum CommandSource {
    Document(usize),
    Directory(PathBuf),
}

enum Input {
    Document {
        path: PathBuf,
        origin: grapt_plugin::PluginOrigin,
    },
    Directory(PathBuf),
}

impl CatalogSources {
    /// The sources that apply in `directory` for the service rooted at `service`.
    pub fn discover(
        service: impl AsRef<Path>,
        directory: impl AsRef<Path>,
    ) -> Result<Self, CatalogError> {
        Self::read(
            directory.as_ref(),
            CatalogEnvironment::read(service.as_ref())?,
        )
    }

    pub fn read(directory: &Path, environment: CatalogEnvironment) -> Result<Self, CatalogError> {
        checked_path(directory)?;
        let ancestors = ancestors(directory, &environment)?;
        Self::collect(directory, environment, &ancestors)
    }

    /// Service-wide configuration has no project ancestors. Keep the real
    /// service path for launch-relative files and origin checks.
    pub fn global(environment: CatalogEnvironment) -> Result<Self, CatalogError> {
        let directory = environment.service_root.clone();
        checked_path(&directory)?;
        Self::collect(&directory, environment, &[])
    }

    fn collect(
        directory: &Path,
        environment: CatalogEnvironment,
        ancestors: &[PathBuf],
    ) -> Result<Self, CatalogError> {
        let mut directories = vec![environment.config.clone()];
        if directory != environment.config {
            directories.extend(
                ancestors
                    .iter()
                    .rev()
                    .map(|path| legacy_names::project_directory(path)),
            );
        }
        let files = census(directory, &environment, ancestors, &directories)?;
        let bounds = bounds()?;
        let mut total = 0;
        let mut seen = BTreeSet::new();
        let mut documents = Vec::new();
        let mut document_paths = Vec::new();
        let mut command_sources = Vec::new();
        for input in files {
            match input {
                Input::Directory(path) => {
                    command_sources.push(CommandSource::Directory(path));
                }
                Input::Document { path, origin } => {
                    let source = path.to_string_lossy().into_owned();
                    if !seen.insert(document_identity(&path).map_err(|e| e.in_document(&path))?) {
                        continue;
                    }
                    document_paths.push(path.clone());
                    // A refusal names its source after its reason, never its
                    // contents.
                    let named = |error: CatalogError| error.in_document(&path);
                    let Some((size, value)) = read_document(&path, bounds).map_err(named)? else {
                        continue;
                    };
                    total += size;
                    if total > TOTAL_BYTES {
                        return Err(CatalogError::AggregateBound);
                    }
                    let origin = origin::source_origin_below(
                        &path,
                        origin,
                        directory,
                        &environment.service_root,
                        environment.isolation_ceiling(),
                    )
                    .map_err(named)?;
                    if ancestors.is_empty() && !user_owned(origin) {
                        continue;
                    }
                    let parent = path.parent().ok_or(CatalogError::NoParent)?;
                    command_sources.push(CommandSource::Document(documents.len()));
                    documents.push(CatalogDocument {
                        directory: parent.to_path_buf(),
                        source,
                        origin,
                        value,
                    });
                }
            }
        }
        if let Some(inline) = &environment.inline {
            if total + inline.text.len() > TOTAL_BYTES {
                return Err(CatalogError::InlineAggregateBound);
            }
            command_sources.push(CommandSource::Document(documents.len()));
            documents.push(CatalogDocument {
                directory: directory.to_path_buf(),
                source: inline.variable.to_owned(),
                origin: grapt_plugin::PluginOrigin::LaunchExplicit,
                value: decode(inline.text.as_bytes(), bounds)
                    .map_err(|error| error.in_document(inline.variable))?,
            });
        }
        let skill_directories = skill_directories(&environment, ancestors, &directories)?;
        Ok(Self {
            directory: directory.to_path_buf(),
            documents,
            document_paths,
            command_sources,
            skill_directories,
            environment,
        })
    }
}

/// The directory and its ancestors, nearest first, stopping at a fixture
/// root when one is configured.
fn ancestors(
    directory: &Path,
    environment: &CatalogEnvironment,
) -> Result<Vec<PathBuf>, CatalogError> {
    let mut ancestors = Vec::new();
    for path in directory.ancestors() {
        if ancestors.len() == MAX_ANCESTORS {
            return Err(CatalogError::AncestorWalk);
        }
        ancestors.push(path.to_path_buf());
        if let Some(root) = environment.isolation_ceiling() {
            let unresolved = |what| {
                move |error: std::io::Error| CatalogError::Unresolved {
                    what,
                    kind: error.kind(),
                }
            };
            let canonical = std::fs::canonicalize(path).map_err(unresolved("fixture ancestor"))?;
            let root = std::fs::canonicalize(root).map_err(unresolved("fixture root"))?;
            if canonical == root {
                break;
            }
        }
    }
    Ok(ancestors)
}

/// Every configuration document and command directory to read, in fold
/// order: the profile, an explicit launch document, then project ancestors.
fn census(
    directory: &Path,
    environment: &CatalogEnvironment,
    ancestors: &[PathBuf],
    directories: &[PathBuf],
) -> Result<Vec<Input>, CatalogError> {
    let mut files = Vec::new();
    // The profile's own document first: every later one folds over it,
    // and when the service root is also a project ancestor it keeps this
    // class (a path is read once, where it is first named).
    append_documents(
        &mut files,
        &environment.service_root,
        grapt_plugin::PluginOrigin::UserGlobal,
    )?;
    append_documents(
        &mut files,
        &environment.config,
        grapt_plugin::PluginOrigin::UserGlobal,
    )?;
    files.push(Input::Directory(environment.config.clone()));
    if let Some(path) = &environment.explicit {
        let path = if path.is_absolute() {
            path.clone()
        } else {
            directory.join(path)
        };
        checked_path(&path)?;
        files.push(Input::Document {
            path,
            origin: grapt_plugin::PluginOrigin::LaunchExplicit,
        });
    }
    if directory != environment.config {
        for ancestor in ancestors.iter().rev() {
            append_documents(&mut files, ancestor, grapt_plugin::PluginOrigin::Project)?;
        }
        for path in directories.iter().skip(1) {
            append_documents(&mut files, path, grapt_plugin::PluginOrigin::Project)?;
            files.push(Input::Directory(path.clone()));
        }
    }
    if files
        .iter()
        .filter(|entry| matches!(entry, Input::Document { .. }))
        .count()
        > MAX_DOCUMENTS
    {
        return Err(CatalogError::Census);
    }
    Ok(files)
}

/// User and project skill directories, each checked as a catalog path.
fn skill_directories(
    environment: &CatalogEnvironment,
    ancestors: &[PathBuf],
    directories: &[PathBuf],
) -> Result<Vec<PathBuf>, CatalogError> {
    let families = [".claude", ".agents"];
    let mut skill_directories = Vec::new();
    skill_directories.extend(families.map(|family| environment.home.join(family).join("skills")));
    skill_directories.extend([
        environment.config.join("skill"),
        environment.config.join("skills"),
    ]);
    for path in ancestors.iter().rev() {
        skill_directories.extend(families.map(|family| path.join(family).join("skills")));
        let native = legacy_names::project_directory(path);
        if directories
            .iter()
            .skip(1)
            .any(|directory| directory == &native)
        {
            skill_directories.extend([native.join("skill"), native.join("skills")]);
        }
    }
    for path in &skill_directories {
        checked_path(path)?;
    }
    Ok(skill_directories)
}

/// The variable `current`, else the pre-rename `legacy` one, both bounded.
fn renamed(current: &str, legacy: &str) -> Result<Option<String>, CatalogError> {
    legacy_names::environment(current, legacy, environment)
}

fn environment(name: &str) -> Result<Option<String>, CatalogError> {
    let name_owned = || name.to_owned();
    match std::env::var(name) {
        Ok(value) if value.len() > DOCUMENT_BYTES => {
            Err(CatalogError::EnvironmentBound { name: name_owned() })
        }
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(CatalogError::EnvironmentNotUtf8 { name: name_owned() })
        }
    }
}

fn append_documents(
    files: &mut Vec<Input>,
    directory: &Path,
    origin: grapt_plugin::PluginOrigin,
) -> Result<(), CatalogError> {
    // Each directory is read under one spelling: the current names, else the
    // legacy ones when only those exist.
    for path in legacy_names::config_files(directory) {
        checked_path(&path)?;
        files.push(Input::Document { path, origin });
    }
    Ok(())
}

/// The longest prefix a Session notice puts before a refusal ("they could
/// not be refreshed: "); every notice caller's prefix fits it.
pub const NOTICE_PREFIX_BYTES: usize = 32;
/// A refusal's whole text: with any notice prefix it stays inside the
/// notice's 256-byte reason, so the notice never cuts it.
pub const REFUSAL_BYTES: usize = grapt_session::notice::MAX_NOTICE_TEXT_BYTES - NOTICE_PREFIX_BYTES;

/// A document refusal, "<reason>: <directories>/<file>", within
/// [`REFUSAL_BYTES`]. Priority: the file name is always
/// shown in full form ([`file_name_shown`]); the reason then keeps all the room left, cut behind "…" only past
/// it (so always well above 40 bytes); the directories are elided from the
/// middle, kept nearest-first, and give way first. No character is ever
/// split.
pub fn refusal_text(reason: &str, path: &Path) -> String {
    let file = file_name_shown(
        &path
            .file_name()
            .map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy()),
        path,
    );
    let directories = path
        .parent()
        .filter(|parent| path.file_name().is_some() && !parent.as_os_str().is_empty())
        .map(|parent| {
            let shown = parent.to_string_lossy();
            // Windows paths accept both separators; render one kind before
            // selecting the nearest directories. Unix backslashes are names.
            let shown = if cfg!(windows) {
                shown.replace('\\', "/")
            } else {
                shown.into_owned()
            };
            format!("{shown}/")
        })
        .unwrap_or_default();
    let fixed = ": ".len() + file.len();
    if reason.len() + directories.len() + fixed <= REFUSAL_BYTES {
        return format!("{reason}: {directories}{file}");
    }
    // The reason outranks the directories: it keeps all the room the file
    // name leaves (far above any floor), and the directories take the rest.
    let reason = cut_with_ellipsis(reason, REFUSAL_BYTES.saturating_sub(fixed));
    let directories = elide_directories(
        &directories,
        REFUSAL_BYTES.saturating_sub(fixed + reason.len()),
    );
    format!("{reason}: {directories}{file}")
}

/// The longest file name a refusal shows whole.
const FILE_NAME_BYTES: usize = 96;
/// The ends a longer file name keeps.
const FILE_NAME_END_BYTES: usize = 40;

/// A file name as a refusal shows it: whole up to [`FILE_NAME_BYTES`], else
/// "<first 40>…<last 40>#<8 hex>", the hex a stable FNV-1a of the full path,
/// so two long names that share both ends still read apart.
/// Character-safe and deterministic; the extension stays in
/// the tail.
fn file_name_shown(file: &str, path: &Path) -> String {
    if file.len() <= FILE_NAME_BYTES {
        return file.to_owned();
    }
    let mut head = FILE_NAME_END_BYTES;
    while !file.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = file.len() - FILE_NAME_END_BYTES;
    while !file.is_char_boundary(tail) {
        tail += 1;
    }
    let hash = path_hash(path.to_string_lossy().as_bytes());
    format!("{}…{}#{hash:08x}", &file[..head], &file[tail..])
}

/// 32-bit FNV-1a: stable across builds and platforms, so a path always
/// shows the same tag; identity, not security.
fn path_hash(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |hash: u32, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

/// `directories` within `budget`: whole, else "…/" and the nearest
/// components that fit, else nothing.
fn elide_directories(directories: &str, budget: usize) -> String {
    if directories.len() <= budget {
        return directories.to_owned();
    }
    let mut kept = String::new();
    for component in directories.trim_end_matches('/').rsplit('/') {
        let next = format!("{component}/{kept}");
        if "…/".len() + next.len() > budget {
            break;
        }
        kept = next;
    }
    if "…/".len() + kept.len() <= budget {
        format!("…/{kept}")
    } else {
        String::new()
    }
}

/// `text` within `budget`, cut on a character boundary behind "…".
fn cut_with_ellipsis(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    let mut end = budget.saturating_sub("…".len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn checked_path(path: &Path) -> Result<ConfigSourcePath, CatalogError> {
    let bound = MaxPathBytes::try_new(PATH_BYTES)?;
    Ok(ConfigSourcePath::new(path, bound)?)
}

/// Captured documents keep their logical identity after replacement or removal.
/// Only live documents follow the current filesystem for alias deduplication.
fn document_identity(path: &Path) -> Result<(bool, String), CatalogError> {
    let captured =
        grapt_platform::profile_configuration::captured_identity(path).map_err(|error| {
            CatalogError::Approval {
                what: "catalog identity",
                kind: error.kind(),
            }
        })?;
    let (captured, identity) = match captured {
        Some(identity) => (
            true,
            identity
                .to_str()
                .ok_or(CatalogError::NotUtf8 {
                    what: "catalog identity",
                })?
                .to_owned(),
        ),
        None => (false, crate::authority_path::resolve(path)?),
    };
    Ok((captured, grapt_types::path::comparison_key(&identity)))
}

fn read_document(
    path: &Path,
    bounds: ConfigBounds,
) -> Result<Option<(usize, ConfigValue)>, CatalogError> {
    let source = checked_path(path)?;
    // Approval owns immutable bytes (including absence), not a mutable path's
    // metadata stamp. Only unbound documents may use the live source cache.
    use grapt_platform::profile_configuration::{frozen, FrozenRead};
    match frozen(source.as_path(), bounds.document_bytes().value()).map_err(|error| {
        CatalogError::Approval {
            what: "catalog capture",
            kind: error.kind(),
        }
    })? {
        FrozenRead::Missing => return Ok(None),
        FrozenRead::Bytes(bytes) => {
            return decode(&bytes, bounds).map(|value| Some((bytes.len(), value)));
        }
        FrozenRead::Unbound => {}
    }
    let value = crate::source_cache::document(source.as_path(), bounds).map_err(|reason| {
        // Preserve the catalog's actionable diagnostic without another stat on cache hits.
        if std::fs::metadata(source.as_path()).is_ok_and(|metadata| !metadata.is_file()) {
            CatalogError::NotRegular
        } else {
            CatalogError::Cache(reason)
        }
    })?;
    if value
        .as_ref()
        .is_some_and(|(_, value)| value.as_object().is_none())
    {
        return Err(CatalogError::NotObject);
    }
    Ok(value)
}

fn decode(bytes: &[u8], bounds: ConfigBounds) -> Result<ConfigValue, CatalogError> {
    let value = grapt_config::decode(bytes, bounds)?.into_value();
    if value.as_object().is_none() {
        return Err(CatalogError::NotObject);
    }
    Ok(value)
}

pub fn bounds() -> Result<ConfigBounds, CatalogError> {
    Ok(ConfigBounds::new(
        MaxDocumentBytes::try_new(DOCUMENT_BYTES)?,
        MaxAncestorDepth::try_new(MAX_ANCESTORS)?,
        MaxDocuments::try_new(MAX_DOCUMENTS)?,
        MaxValueDepth::try_new(16)?,
        MaxDocumentNodes::try_new(8192)?,
    ))
}

#[cfg(test)]
mod sources_tests;

pub fn config_json(value: &ConfigValue) -> Result<Value, CatalogError> {
    match value {
        ConfigValue::Null => Ok(Value::Null),
        ConfigValue::Bool(value) => Ok(Value::Bool(*value)),
        ConfigValue::String(value) => Ok(Value::String(value.clone())),
        ConfigValue::Number(value) => {
            serde_json::from_str(value.literal()).map_err(|_| CatalogError::Number)
        }
        ConfigValue::Array(values) => values
            .iter()
            .map(|value| config_json(value.value()))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        ConfigValue::Object(entries) => entries
            .iter()
            .map(|(key, value)| Ok((key.value().as_str().to_owned(), config_json(value.value())?)))
            .collect::<Result<serde_json::Map<_, _>, CatalogError>>()
            .map(Value::Object),
    }
}

#[cfg(any(test, feature = "testkit"))]
pub mod test_isolation {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    static ISOLATED_SERVICES: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();

    #[derive(Debug)]
    pub struct IsolatedServiceGuard {
        keys: Vec<PathBuf>,
    }

    impl Drop for IsolatedServiceGuard {
        fn drop(&mut self) {
            if let Ok(mut map) = ISOLATED_SERVICES.get_or_init(Default::default).lock() {
                for key in &self.keys {
                    map.remove(key);
                }
            }
        }
    }

    /// Isolate `service_root` to [`super::CatalogEnvironment::isolated`]
    /// under `root` for the life of the returned guard, so in-process tests
    /// never inherit host `~/.config` or `XDG_CONFIG_HOME` without mutating
    /// process-wide environment variables.
    pub fn register(service_root: &Path, root: &Path) -> IsolatedServiceGuard {
        let mut keys = vec![service_root.to_path_buf()];
        if let Ok(canonical) = std::fs::canonicalize(service_root) {
            if canonical != service_root {
                keys.push(canonical);
            }
        }
        if let Ok(mut map) = ISOLATED_SERVICES.get_or_init(Default::default).lock() {
            for key in &keys {
                map.insert(key.clone(), root.to_path_buf());
            }
        }
        IsolatedServiceGuard { keys }
    }

    pub fn environment(service_root: &Path) -> Option<super::CatalogEnvironment> {
        let map = ISOLATED_SERVICES.get()?.lock().ok()?;
        let root = map.get(service_root).cloned().or_else(|| {
            std::fs::canonicalize(service_root)
                .ok()
                .and_then(|p| map.get(&p).cloned())
        })?;
        Some(super::CatalogEnvironment::isolated(&root))
    }
}
