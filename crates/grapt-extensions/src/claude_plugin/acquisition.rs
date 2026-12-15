//! Remote acquisition produces captured bytes; only the existing publisher activates them.
use super::destination::Parent;
use super::git_tree::Inventory;
pub use super::git_tree::InventoryError;
use super::snapshot::{Snapshot, SnapshotError};
use grapt_plugin::claude::GitSource;
use std::ffi::OsStr;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Error reported by a contained Git subprocess runner.
pub trait GitError: std::error::Error + Send + Sync + 'static {
    fn unreaped(&self) -> bool;
}

/// Boxed error returned by [`GitRunner`].
#[derive(Debug)]
pub struct GitCommandError(Box<dyn GitError>);

impl GitCommandError {
    pub fn new(error: impl GitError) -> Self {
        Self(Box::new(error))
    }

    pub(crate) fn unreaped(&self) -> bool {
        self.0.unreaped()
    }
}

impl std::fmt::Display for GitCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&*self.0, f)
    }
}

impl std::error::Error for GitCommandError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Process runner injected by the product layer so acquisition stays decoupled
/// from service launcher scrubbing and OS process containment.
pub trait GitRunner: Sync {
    fn run<'a>(
        &'a self,
        program: &'a OsStr,
        scratch: &'a Path,
        arguments: &'a [&'a str],
        output_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, GitCommandError>> + Send + 'a>>;
}

#[derive(Debug)]
pub enum Selection {
    Marketplace,
    Plugin,
}
#[derive(Debug)]
pub struct Acquired {
    pub snapshot: Snapshot,
    pub commit: String,
}
/// Call only after the user-config authority preflight has succeeded.
/// Cancellation retains the private scratch rather than racing a dropped process
/// with deletion. Published trees are never cleanup targets.
pub async fn git<R: GitRunner>(
    runner: &R,
    scratch: PathBuf,
    source: &GitSource,
    selection: Selection,
) -> Result<Acquired, AcquisitionError> {
    validate(source)?;
    let guard = super::acquisition_guard::Guard::open(&scratch).map_err(SnapshotError::Io)?;
    let result = tokio::time::timeout(
        Duration::from_secs(240),
        acquire(runner, guard.path(), source, selection),
    )
    .await;
    // Every normal subprocess return has stopped its group and joined its leader.
    // A dropped outer deadline has only requested cleanup, so preserve that scratch.
    let result = result.map_err(AcquisitionError::Deadline)?;
    if result.as_ref().is_err_and(AcquisitionError::unreaped) {
        return result;
    }
    guard.cleanup(&scratch).map_err(SnapshotError::Io)?;
    result
}

pub fn validate(source: &GitSource) -> Result<(), AcquisitionError> {
    if !cfg!(any(windows, target_os = "linux", target_os = "android")) {
        return Err(AcquisitionError::UnsupportedPlatform);
    }
    let url = url::Url::parse(&source.url).map_err(AcquisitionError::Url)?;
    if source.url.len() > 4096
        || source.url.chars().any(char::is_control)
        || url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(AcquisitionError::HttpsOnly);
    }
    grapt_tools::web::validate_public_host(&url, false)
        .map_err(|source| AcquisitionError::PublicHost(Some(source)))?;
    if let Some(revision) = &source.git_ref {
        if revision.is_empty()
            || revision.len() > 4096
            || revision.starts_with('-')
            || revision.chars().any(char::is_control)
        {
            return Err(AcquisitionError::RefBound);
        }
    }
    if let Some(sha) = &source.git_sha {
        if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AcquisitionError::ShaInvalid);
        }
    }
    let subdir = source
        .subdir
        .to_str()
        .ok_or(AcquisitionError::DirectoryEncoding)?;
    if subdir.chars().any(char::is_control) {
        return Err(AcquisitionError::DirectoryControls);
    }
    grapt_plugin::claude::relative(&format!("./{subdir}"))?;
    Ok(())
}

/// Resolve the host once, refuse any non-public answer, and pin Git's
/// connections to those addresses so a later DNS answer cannot redirect the
/// fetch to an internal service. Each pin names ONE address: older libcurl
/// silently skips a multi-address entry, which would leave the host unpinned.
async fn public_resolution(
    source: &GitSource,
    curl: Option<(u32, u32)>,
) -> Result<Vec<String>, AcquisitionError> {
    let url = grapt_tools::web::WebUrl::parse(&source.url)
        .map_err(|source| AcquisitionError::PublicHost(Some(source)))?;
    let addresses = url
        .resolve()
        .await
        .map_err(|source| AcquisitionError::PublicHost(Some(source)))?;
    let pins = resolve_pins(url.host(), url.port(), &addresses, curl);
    if pins.is_empty() {
        return Err(AcquisitionError::AddressPin);
    }
    Ok(pins)
}

const MAX_PINNED_ATTEMPTS: usize = 4;

/// One `http.curloptResolve` entry per attempt: `host:port:addr`.
fn resolve_pins(
    host: &str,
    port: u16,
    addresses: &[SocketAddr],
    curl: Option<(u32, u32)>,
) -> Vec<String> {
    // libcurl added bracketed addresses in 7.57 and bracketed host keys in 8.13.
    let ipv6_minimum = if host.starts_with('[') {
        (8, 13)
    } else {
        (7, 57)
    };
    let ipv6 = curl.is_some_and(|version| version >= ipv6_minimum);
    addresses
        .iter()
        .filter_map(|address| match address.ip() {
            IpAddr::V4(ip) => Some(format!("http.curloptResolve={host}:{port}:{ip}")),
            IpAddr::V6(ip) if ipv6 => Some(format!("http.curloptResolve={host}:{port}:[{ip}]")),
            IpAddr::V6(_) => None,
        })
        .take(MAX_PINNED_ATTEMPTS)
        .collect()
}

/// Run one network Git command pinned to each validated address in turn,
/// as separate attempts, until one succeeds.
async fn pinned<R: GitRunner>(
    runner: &R,
    program: &OsStr,
    scratch: &Path,
    pins: &[String],
    arguments: &[&str],
    output_bytes: usize,
) -> Result<Vec<u8>, AcquisitionError> {
    let mut failure = AcquisitionError::PublicHost(None);
    for pin in pins {
        let mut pinned_arguments = vec!["-c", pin.as_str()];
        pinned_arguments.extend_from_slice(arguments);
        match runner
            .run(program, scratch, &pinned_arguments, output_bytes)
            .await
        {
            Ok(output) => return Ok(output),
            Err(error) if error.unreaped() => return Err(AcquisitionError::Git(error)),
            Err(error) => failure = AcquisitionError::Git(error),
        }
    }
    Err(failure)
}

pub fn scratch(config: &Path) -> Result<PathBuf, AcquisitionError> {
    let staging = config.join("claude-plugins/acquisition");
    Parent::open(&staging.join(".probe"), true).map_err(SnapshotError::Io)?;
    // This check is under the installer's existing publication lock. Four retained
    // attempts bound cancellation/crash residue; cleanup is an explicit later action.
    let retained = std::fs::read_dir(&staging)
        .map_err(SnapshotError::Io)?
        .take(5)
        .try_fold(0usize, |count, entry| {
            entry.map_err(SnapshotError::Io).map(|_| count + 1)
        })?;
    if retained >= 4 {
        return Err(AcquisitionError::ScratchLimit);
    }
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = staging.join(format!("{}-{serial}", std::process::id()));
    Parent::open(&root, false)
        .map_err(SnapshotError::Io)?
        .create_directory()
        .map_err(SnapshotError::Io)?;
    Ok(root)
}
async fn acquire<R: GitRunner>(
    runner: &R,
    scratch: &Path,
    source: &GitSource,
    selection: Selection,
) -> Result<Acquired, AcquisitionError> {
    let program = OsStr::new("git");
    let mut init = vec!["init", "--bare", "--quiet"];
    if source.git_sha.as_ref().is_some_and(|sha| sha.len() == 64) {
        init.push("--object-format=sha256");
    }
    runner.run(program, scratch, &init, 4096).await?;
    literal_reference(runner, program, scratch, source).await?;
    let curl = pinning_supported(runner, program, scratch).await?;
    // Resolve after every local refusal and before the first network command.
    let pins = public_resolution(source, curl).await?;
    let revision = revision(runner, program, scratch, source, &pins).await?;
    pinned(
        runner,
        program,
        scratch,
        &pins,
        &[
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--no-recurse-submodules",
            "--",
            &source.url,
            &revision,
        ],
        4096,
    )
    .await?;
    let commit = runner
        .run(
            program,
            scratch,
            &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
            128,
        )
        .await?;
    let commit = std::str::from_utf8(&commit)
        .map_err(AcquisitionError::CommitEncoding)?
        .trim()
        .to_owned();
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AcquisitionError::CommitInvalid);
    }
    if source
        .git_sha
        .as_ref()
        .is_some_and(|sha| !sha.eq_ignore_ascii_case(&commit))
    {
        return Err(AcquisitionError::CommitMismatch);
    }
    let subdir = source
        .subdir
        .to_str()
        .ok_or(AcquisitionError::DirectoryEncoding)?
        .replace('\\', "/");
    let tree = if subdir.is_empty() {
        format!("{commit}^{{tree}}")
    } else {
        format!("{commit}:{subdir}")
    };
    if runner
        .run(program, scratch, &["cat-file", "-t", &tree], 16)
        .await?
        != b"tree\n"
    {
        return Err(AcquisitionError::DirectoryType);
    }
    let mut arguments = vec!["ls-tree", "-r", "-l", "-z", &tree, "--"];
    if matches!(selection, Selection::Marketplace) {
        arguments.push(".claude-plugin/marketplace.json");
    }
    let output = runner
        .run(program, scratch, &arguments, 5 * 1024 * 1024)
        .await?;
    let inventory = Inventory::parse(&output)?;
    let mut contents = Vec::with_capacity(inventory.blobs.len());
    for blob in &inventory.blobs {
        contents.push(
            runner
                .run(
                    program,
                    scratch,
                    &["cat-file", "blob", &blob.oid],
                    blob.bytes,
                )
                .await?,
        );
    }
    Ok(Acquired {
        snapshot: inventory.finish(contents)?,
        commit,
    })
}

/// `http.curloptResolve` is ignored by Git before 2.37, which would leave the
/// fetch free to re-resolve the host; refuse rather than fetch unpinned.
async fn pinning_supported<R: GitRunner>(
    runner: &R,
    program: &OsStr,
    scratch: &Path,
) -> Result<Option<(u32, u32)>, AcquisitionError> {
    let output = runner
        .run(program, scratch, &["version", "--build-options"], 4096)
        .await?;
    let text = std::str::from_utf8(&output).map_err(AcquisitionError::VersionEncoding)?;
    if pins_addresses(text) {
        Ok(curl_version(text))
    } else {
        Err(AcquisitionError::GitVersion)
    }
}

/// Whether Git reports version 2.37 or newer.
fn pins_addresses(version: &str) -> bool {
    version
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("git version "))
        .and_then(major_minor)
        .is_some_and(|version| version >= (2, 37))
}

fn curl_version(build_options: &str) -> Option<(u32, u32)> {
    build_options
        .lines()
        .find_map(|line| line.strip_prefix("libcurl: "))
        .and_then(major_minor)
}

fn major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.trim().split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Refuse a fetch refspec locally, before any name resolution or network use.
async fn literal_reference<R: GitRunner>(
    runner: &R,
    program: &OsStr,
    scratch: &Path,
    source: &GitSource,
) -> Result<(), AcquisitionError> {
    let Some(reference) = source.git_ref.as_deref() else {
        return Ok(());
    };
    runner
        .run(
            program,
            scratch,
            &["check-ref-format", "--allow-onelevel", reference],
            4096,
        )
        .await
        .map_err(|source| {
            if source.unreaped() {
                AcquisitionError::Git(source)
            } else {
                AcquisitionError::LiteralRef(source)
            }
        })?;
    Ok(())
}

/// A manifest ref is a literal branch/tag, never a fetch refspec. Resolve it
/// first, then fetch only that object; a moved branch cannot change the selection.
async fn revision<R: GitRunner>(
    runner: &R,
    program: &OsStr,
    scratch: &Path,
    source: &GitSource,
    pins: &[String],
) -> Result<String, AcquisitionError> {
    let Some(reference) = source.git_ref.as_deref() else {
        return Ok(source.git_sha.as_deref().unwrap_or("HEAD").to_owned());
    };
    if reference == "HEAD" {
        return Ok("HEAD".into());
    }
    let names = if reference.starts_with("refs/") {
        vec![reference.to_owned()]
    } else {
        vec![
            format!("refs/heads/{reference}"),
            format!("refs/tags/{reference}"),
        ]
    };
    let mut arguments = vec!["ls-remote", "--refs", "--", source.url.as_str()];
    arguments.extend(names.iter().map(String::as_str));
    let output = pinned(runner, program, scratch, pins, &arguments, 16 * 1024).await?;
    let output = std::str::from_utf8(&output).map_err(AcquisitionError::RefEncoding)?;
    let mut found = std::collections::BTreeMap::new();
    for line in output.lines() {
        let (oid, name) = line.split_once('\t').ok_or(AcquisitionError::RefIdentity)?;
        if !matches!(oid.len(), 40 | 64)
            || !oid.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !names.iter().any(|expected| expected == name)
            || found.insert(name, oid).is_some()
        {
            return Err(AcquisitionError::MalformedRef);
        }
    }
    for name in names {
        if let Some(oid) = found.get(name.as_str()) {
            return Ok((*oid).to_owned());
        }
    }
    if matches!(reference.len(), 40 | 64) && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Ok(reference.to_owned());
    }
    Err(AcquisitionError::RefMissing)
}

#[derive(Debug, thiserror::Error)]
pub enum AcquisitionError {
    #[error("plugin acquisition exceeded 240 seconds; private scratch retained")]
    Deadline(#[source] tokio::time::error::Elapsed),
    #[error("{}{}", .0, if .0.unreaped() { "; private scratch retained" } else { "" })]
    Git(#[from] GitCommandError),
    #[error("{0}")]
    Snapshot(#[from] SnapshotError),
    #[error("{0}")]
    Inventory(#[from] super::git_tree::InventoryError),
    #[error("{0}")]
    Claude(#[from] grapt_plugin::ClaudeError),
    #[error("plugin Git URL is malformed")]
    Url(#[source] url::ParseError),
    #[error("plugin Git acquisition requires a public HTTPS host; loopback, private, link-local and reserved addresses are refused")]
    PublicHost(#[source] Option<grapt_tools::web::FetchError>),
    #[error("plugin Git commit is not UTF-8")]
    CommitEncoding(#[source] std::str::Utf8Error),
    #[error("plugin Git version is not UTF-8")]
    VersionEncoding(#[source] std::str::Utf8Error),
    #[error("plugin Git refs are not UTF-8")]
    RefEncoding(#[source] std::str::Utf8Error),
    #[error("plugin Git ref must be a literal branch or tag, not a fetch refspec")]
    LiteralRef(#[source] GitCommandError),
    #[error("anchored plugin Git acquisition is not supported on this platform yet")]
    UnsupportedPlatform,
    #[error("plugin Git acquisition requires an HTTPS URL without embedded credentials, query or fragment")]
    HttpsOnly,
    #[error("plugin Git ref must be a bounded operand")]
    RefBound,
    #[error("plugin Git sha must be a complete commit identity")]
    ShaInvalid,
    #[error("plugin Git subdirectory is not UTF-8")]
    DirectoryEncoding,
    #[error("plugin Git subdirectory contains a control character")]
    DirectoryControls,
    #[error("Git could not pin an IPv6 address for this source; use an IPv4-capable source or upgrade Git and libcurl")]
    AddressPin,
    #[error("plugin acquisition has four retained attempts; restart the service to release retained handles, then remove only abandoned private acquisition directories before retrying")]
    ScratchLimit,
    #[error("plugin Git did not resolve one complete commit identity")]
    CommitInvalid,
    #[error("plugin Git revision does not match its declared commit identity")]
    CommitMismatch,
    #[error("plugin Git subdirectory must be a tree, not a file or submodule")]
    DirectoryType,
    #[error("plugin Git acquisition requires Git 2.37 or newer to pin the resolved address; upgrade Git and retry")]
    GitVersion,
    #[error("plugin Git ref has no identity")]
    RefIdentity,
    #[error("plugin Git advertised a malformed or duplicate ref")]
    MalformedRef,
    #[error("plugin Git branch or tag was not found")]
    RefMissing,
}

impl AcquisitionError {
    fn unreaped(&self) -> bool {
        match self {
            Self::Git(source) => source.unreaped(),
            Self::Deadline(_)
            | Self::Snapshot(_)
            | Self::Inventory(_)
            | Self::Claude(_)
            | Self::Url(_)
            | Self::PublicHost(_)
            | Self::CommitEncoding(_)
            | Self::VersionEncoding(_)
            | Self::RefEncoding(_)
            | Self::LiteralRef(_)
            | Self::UnsupportedPlatform
            | Self::HttpsOnly
            | Self::RefBound
            | Self::ShaInvalid
            | Self::DirectoryEncoding
            | Self::DirectoryControls
            | Self::AddressPin
            | Self::ScratchLimit
            | Self::CommitInvalid
            | Self::CommitMismatch
            | Self::DirectoryType
            | Self::GitVersion
            | Self::RefIdentity
            | Self::MalformedRef
            | Self::RefMissing => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{curl_version, pins_addresses, resolve_pins};

    #[test]
    fn git_connections_are_pinned_to_one_validated_address_per_entry() {
        let v4 = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 443));
        let v6 = std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 443));
        let ipv4 = "http.curloptResolve=plugins.example.test:443:127.0.0.1";
        let ipv6 = "http.curloptResolve=plugins.example.test:443:[::1]";
        for version in ["libcurl: 7.56.1", "cpu: x86_64", "libcurl: unknown"] {
            let curl = curl_version(version);
            assert_eq!(
                resolve_pins("plugins.example.test", 443, &[v6, v4], curl),
                [ipv4],
                "{version}"
            );
            assert!(resolve_pins("plugins.example.test", 443, &[v6], curl).is_empty());
        }
        for version in ["libcurl: 7.57.0", "libcurl: 8.18.0"] {
            let curl = curl_version(version);
            assert_eq!(
                resolve_pins("plugins.example.test", 443, &[v6, v4], curl),
                [ipv6, ipv4],
                "{version}"
            );
        }
        assert!(resolve_pins("[::1]", 443, &[v6], Some((8, 12))).is_empty());
        assert_eq!(
            resolve_pins("[::1]", 443, &[v6], Some((8, 13))),
            ["http.curloptResolve=[::1]:443:[::1]"]
        );
    }

    #[test]
    fn unpinnable_git_versions_are_refused() {
        for (version, pins) in [
            ("git version 2.53.0\n", true),
            ("git version 2.37.0.windows.1\n", true),
            ("git version 3.0\n", true),
            ("git version 2.36.6\n", false),
            ("git version 1.99.9\n", false),
            ("not git\n", false),
        ] {
            assert_eq!(pins_addresses(version), pins, "{version}");
        }
    }
}
