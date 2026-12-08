//! Remote acquisition produces captured bytes; only the existing publisher activates them.
use super::destination::Parent;
use super::git_command;
use super::git_tree::Inventory;
use super::snapshot::{io, Snapshot};
use grapt_plugin::claude::GitSource;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT: AtomicU64 = AtomicU64::new(0);

pub(super) enum Selection {
    Marketplace,
    Plugin,
}
pub(super) struct Acquired {
    pub snapshot: Snapshot,
    pub commit: String,
}
/// Call only after the user-config authority preflight has succeeded.
/// Cancellation retains the private scratch rather than racing a dropped process
/// with deletion. Published trees are never cleanup targets.
pub(super) async fn git(
    scratch: PathBuf,
    source: &GitSource,
    selection: Selection,
) -> Result<Acquired, String> {
    validate(source)?;
    let guard = super::acquisition_guard::Guard::open(&scratch).map_err(io)?;
    let result = tokio::time::timeout(
        Duration::from_secs(240),
        acquire(guard.path(), source, selection),
    )
    .await;
    // Every normal subprocess return has stopped its group and joined its leader.
    // A dropped outer deadline has only requested cleanup, so preserve that scratch.
    let result = match result {
        Ok(result) => result,
        Err(_) => {
            return Err("plugin acquisition exceeded 240 seconds; private scratch retained".into())
        }
    };
    if result.as_ref().is_err_and(|error| error.unreaped) {
        return result.map_err(|error| format!("{}; private scratch retained", error.message));
    }
    guard.cleanup(&scratch).map_err(io)?;
    result.map_err(|error| error.message)
}

pub(super) fn validate(source: &GitSource) -> Result<(), String> {
    if !cfg!(any(windows, target_os = "linux", target_os = "android")) {
        return Err("anchored plugin Git acquisition is not supported on this platform yet".into());
    }
    let url = url::Url::parse(&source.url).map_err(|_| "plugin Git URL is malformed")?;
    if source.url.len() > 4096
        || source.url.chars().any(char::is_control)
        || url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("plugin Git acquisition requires an HTTPS URL without embedded credentials, query or fragment".into());
    }
    grapt_tools::web::validate_public_host(&url, false).map_err(|_| PRIVATE_HOST)?;
    if let Some(revision) = &source.git_ref {
        if revision.is_empty()
            || revision.len() > 4096
            || revision.starts_with('-')
            || revision.chars().any(char::is_control)
        {
            return Err("plugin Git ref must be a bounded operand".into());
        }
    }
    if let Some(sha) = &source.git_sha {
        if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("plugin Git sha must be a complete commit identity".into());
        }
    }
    let subdir = source
        .subdir
        .to_str()
        .ok_or("plugin Git subdirectory is not UTF-8")?;
    if subdir.chars().any(char::is_control) {
        return Err("plugin Git subdirectory contains a control character".into());
    }
    grapt_plugin::claude::relative(&format!("./{subdir}")).map_err(|error| error.to_string())?;
    Ok(())
}
const PRIVATE_HOST: &str = "plugin Git acquisition requires a public HTTPS host; loopback, private, link-local and reserved addresses are refused";

/// Resolve the host once, refuse any non-public answer, and pin Git's
/// connections to those addresses so a later DNS answer cannot redirect the
/// fetch to an internal service. Each pin names ONE address: older libcurl
/// silently skips a multi-address entry, which would leave the host unpinned.
async fn public_resolution(
    source: &GitSource,
    curl: Option<(u32, u32)>,
) -> Result<Vec<String>, String> {
    let url = grapt_tools::web::WebUrl::parse(&source.url).map_err(|_| PRIVATE_HOST)?;
    let addresses = url.resolve().await.map_err(|_| PRIVATE_HOST)?;
    let pins = resolve_pins(url.host(), url.port(), &addresses, curl);
    if pins.is_empty() {
        return Err("Git could not pin an IPv6 address for this source; use an IPv4-capable source or upgrade Git and libcurl".into());
    }
    Ok(pins)
}

const MAX_PINNED_ATTEMPTS: usize = 4;

/// One `http.curloptResolve` entry per attempt: `host:port:addr`.
pub(super) fn resolve_pins(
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
async fn pinned(
    program: &std::ffi::OsStr,
    scratch: &Path,
    pins: &[String],
    arguments: &[&str],
    output_bytes: usize,
) -> Result<Vec<u8>, git_command::Error> {
    let mut failure = git_command::Error::from(PRIVATE_HOST);
    for pin in pins {
        let mut pinned_arguments = vec!["-c", pin.as_str()];
        pinned_arguments.extend_from_slice(arguments);
        match git_command::run(program, scratch, &pinned_arguments, output_bytes).await {
            Ok(output) => return Ok(output),
            Err(error) if error.unreaped => return Err(error),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

pub(super) fn scratch(config: &Path) -> Result<PathBuf, String> {
    let staging = config.join("claude-plugins/acquisition");
    Parent::open(&staging.join(".probe"), true).map_err(io)?;
    // This check is under the installer's existing publication lock. Four retained
    // attempts bound cancellation/crash residue; cleanup is an explicit later action.
    let retained = std::fs::read_dir(&staging)
        .map_err(io)?
        .take(5)
        .try_fold(0usize, |count, entry| entry.map_err(io).map(|_| count + 1))?;
    if retained >= 4 {
        return Err("plugin acquisition has four retained attempts; restart the service to release retained handles, then remove only abandoned private acquisition directories before retrying".into());
    }
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = staging.join(format!("{}-{serial}", std::process::id()));
    Parent::open(&root, false)
        .map_err(io)?
        .create_directory()
        .map_err(io)?;
    Ok(root)
}
async fn acquire(
    scratch: &Path,
    source: &GitSource,
    selection: Selection,
) -> Result<Acquired, git_command::Error> {
    let program = std::ffi::OsStr::new("git");
    let mut init = vec!["init", "--bare", "--quiet"];
    if source.git_sha.as_ref().is_some_and(|sha| sha.len() == 64) {
        init.push("--object-format=sha256");
    }
    git_command::run(program, scratch, &init, 4096).await?;
    literal_reference(program, scratch, source).await?;
    let curl = pinning_supported(program, scratch).await?;
    // Resolve after every local refusal and before the first network command.
    let pins = public_resolution(source, curl).await?;
    let revision = revision(program, scratch, source, &pins).await?;
    pinned(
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
    let commit = git_command::run(
        program,
        scratch,
        &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
        128,
    )
    .await?;
    let commit = std::str::from_utf8(&commit)
        .map_err(|_| "plugin Git commit is not UTF-8")?
        .trim()
        .to_owned();
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("plugin Git did not resolve one complete commit identity".into());
    }
    if source
        .git_sha
        .as_ref()
        .is_some_and(|sha| !sha.eq_ignore_ascii_case(&commit))
    {
        return Err("plugin Git revision does not match its declared commit identity".into());
    }
    let subdir = source
        .subdir
        .to_str()
        .ok_or("plugin Git subdirectory is not UTF-8")?
        .replace('\\', "/");
    let tree = if subdir.is_empty() {
        format!("{commit}^{{tree}}")
    } else {
        format!("{commit}:{subdir}")
    };
    if git_command::run(program, scratch, &["cat-file", "-t", &tree], 16).await? != b"tree\n" {
        return Err("plugin Git subdirectory must be a tree, not a file or submodule".into());
    }
    let mut arguments = vec!["ls-tree", "-r", "-l", "-z", &tree, "--"];
    if matches!(selection, Selection::Marketplace) {
        arguments.push(".claude-plugin/marketplace.json");
    }
    let output = git_command::run(program, scratch, &arguments, 5 * 1024 * 1024).await?;
    let inventory = Inventory::parse(&output)?;
    let mut contents = Vec::with_capacity(inventory.blobs.len());
    for blob in &inventory.blobs {
        contents.push(
            git_command::run(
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
async fn pinning_supported(
    program: &std::ffi::OsStr,
    scratch: &Path,
) -> Result<Option<(u32, u32)>, git_command::Error> {
    let output = git_command::run(program, scratch, &["version", "--build-options"], 4096).await?;
    let text = std::str::from_utf8(&output).map_err(|_| "plugin Git version is not UTF-8")?;
    if pins_addresses(text) {
        Ok(curl_version(text))
    } else {
        Err("plugin Git acquisition requires Git 2.37 or newer to pin the resolved address; upgrade Git and retry".into())
    }
}

/// Whether Git reports version 2.37 or newer.
pub(super) fn pins_addresses(version: &str) -> bool {
    version
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("git version "))
        .and_then(major_minor)
        .is_some_and(|version| version >= (2, 37))
}

pub(super) fn curl_version(build_options: &str) -> Option<(u32, u32)> {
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
async fn literal_reference(
    program: &std::ffi::OsStr,
    scratch: &Path,
    source: &GitSource,
) -> Result<(), git_command::Error> {
    let Some(reference) = source.git_ref.as_deref() else {
        return Ok(());
    };
    git_command::run(
        program,
        scratch,
        &["check-ref-format", "--allow-onelevel", reference],
        4096,
    )
    .await
    .map_err(|mut error| {
        if !error.unreaped {
            error.message =
                "plugin Git ref must be a literal branch or tag, not a fetch refspec".into();
        }
        error
    })?;
    Ok(())
}

/// A manifest ref is a literal branch/tag, never a fetch refspec. Resolve it
/// first, then fetch only that object; a moved branch cannot change the selection.
async fn revision(
    program: &std::ffi::OsStr,
    scratch: &Path,
    source: &GitSource,
    pins: &[String],
) -> Result<String, git_command::Error> {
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
    let output = pinned(program, scratch, pins, &arguments, 16 * 1024).await?;
    let output = std::str::from_utf8(&output).map_err(|_| "plugin Git refs are not UTF-8")?;
    let mut found = std::collections::BTreeMap::new();
    for line in output.lines() {
        let (oid, name) = line
            .split_once('\t')
            .ok_or("plugin Git ref has no identity")?;
        if !matches!(oid.len(), 40 | 64)
            || !oid.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !names.iter().any(|expected| expected == name)
            || found.insert(name, oid).is_some()
        {
            return Err("plugin Git advertised a malformed or duplicate ref".into());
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
    Err("plugin Git branch or tag was not found".into())
}
