//! IAM Identity Center: the cached access token and the role credentials it
//! buys. Refreshing spends the cache's single-use refresh token, so every
//! refresh of one cache file is serialized across tasks and processes, and a
//! waiter first re-reads the cache another holder may already have renewed.
use super::{partition_domain, read_text, send, valid_region, Context, Credentials, Failure};
use crate::aws::profile::Sso;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::Zeroizing;

const SSO_REFRESH_WINDOW_SECONDS: i64 = 5 * 60;
/// The longest a refresh waits for another holder of the same cache.
const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(10);
/// A replaced cache file another reader holds open refuses a rename on
/// Windows for a moment; the rename is retried this many times.
const RENAME_ATTEMPTS: u32 = 8;

type Cache = serde_json::Map<String, serde_json::Value>;

pub(super) async fn from_sso(
    context: &Context<'_>,
    home: &Option<PathBuf>,
    sso: &Sso,
) -> Result<Credentials, Failure> {
    if !valid_region(&sso.region) {
        return Err(Failure::Configuration);
    }
    let token = sso_token(context, home, sso).await?;
    let mut url = reqwest::Url::parse(&format!(
        "https://portal.sso.{}.{}/federation/credentials",
        sso.region,
        partition_domain(&sso.region)
    ))
    .map_err(|_| Failure::Configuration)?;
    url.query_pairs_mut()
        .append_pair("account_id", &sso.account_id)
        .append_pair("role_name", &sso.role_name);
    let request = context
        .https
        .get(url)
        .header("x-amz-sso_bearer_token", token.as_str())
        .build()
        .map_err(|_| Failure::Unavailable)?;
    let text = Zeroizing::new(send(&context.https, request).await?);
    role_credentials(&text)
}

/// The `roleCredentials` object of a GetRoleCredentials response.
pub(super) fn role_credentials(text: &str) -> Result<Credentials, Failure> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| Failure::Unavailable)?;
    let role = &value["roleCredentials"];
    let field = |name: &str| role[name].as_str().filter(|value| !value.is_empty());
    match (
        field("accessKeyId"),
        field("secretAccessKey"),
        field("sessionToken"),
    ) {
        (Some(access_key_id), Some(secret), Some(token)) => {
            let expires_at = role["expiration"]
                .as_i64()
                .map(|millis| millis.div_euclid(1_000));
            Ok(Credentials::new(access_key_id, secret, Some(token)).expiring(expires_at))
        }
        _ => Err(Failure::Unavailable),
    }
}

pub(super) fn cache_path(home: &Path, sso: &Sso) -> PathBuf {
    let identity = sso.session_name.as_deref().unwrap_or(&sso.start_url);
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, identity.as_bytes());
    home.join(".aws")
        .join("sso")
        .join("cache")
        .join(format!("{}.json", crate::aws::sigv4::hex(digest.as_ref())))
}

/// What the cached token allows now.
enum Cached {
    /// Usable as is.
    Fresh(Zeroizing<String>),
    /// Inside the refresh window; `Some` while the old token still works.
    Refresh(Option<Zeroizing<String>>),
}

async fn read_cache(path: &Path, sso: &Sso, now: i64) -> Result<(Cache, Cached), Failure> {
    let text = Zeroizing::new(read_text(path).await.map_err(|_| Failure::Unavailable)?);
    let cached: Cache = serde_json::from_str(&text).map_err(|_| Failure::Unavailable)?;
    let text_field = |name: &str| cached.get(name).and_then(serde_json::Value::as_str);
    let access_token = Zeroizing::new(
        text_field("accessToken")
            .ok_or(Failure::Unavailable)?
            .to_owned(),
    );
    let expires_at = text_field("expiresAt")
        .and_then(crate::aws::time::parse_rfc3339)
        .ok_or(Failure::Unavailable)?;
    let expired = expires_at <= now;
    let refreshable = sso.session_name.is_some()
        && text_field("registrationExpiresAt")
            .and_then(crate::aws::time::parse_rfc3339)
            .is_some_and(|registration| registration > now);
    let state = if expires_at - SSO_REFRESH_WINDOW_SECONDS > now || !refreshable {
        if expired {
            return Err(Failure::Unavailable);
        }
        Cached::Fresh(access_token)
    } else {
        Cached::Refresh((!expired).then_some(access_token))
    };
    Ok((cached, state))
}

/// The cached IAM Identity Center access token, refreshed in place when an
/// `sso-session` token is within five minutes of expiry. A token that is
/// expired and cannot be refreshed asks the user to sign in again.
pub(super) async fn sso_token(
    context: &Context<'_>,
    home: &Option<PathBuf>,
    sso: &Sso,
) -> Result<Zeroizing<String>, Failure> {
    let home = home.as_ref().ok_or(Failure::Unavailable)?;
    let path = cache_path(home, sso);
    let now = context.now_seconds();
    if let (_, Cached::Fresh(token)) = read_cache(&path, sso, now).await? {
        return Ok(token);
    }
    let _held = RefreshLock::acquire(&path).await?;
    // Another holder may have spent the refresh token and renewed the cache.
    let (mut cached, state) = read_cache(&path, sso, now).await?;
    let current = match state {
        Cached::Fresh(token) => return Ok(token),
        Cached::Refresh(current) => current,
    };
    match refresh_sso_token(context, sso, &mut cached).await {
        Ok(token) => {
            // The refreshed token is already usable; a failed cache write only
            // means the next request refreshes again.
            let _ = write_sso_cache(&path, &cached).await;
            Ok(token)
        }
        Err(error) => current.ok_or(error),
    }
}

/// Holds one cache file's refresh: an in-process async lock, so tasks wait
/// without a worker blocking, then an exclusive lock on `<cache>.lock` shared
/// with every other process that follows this protocol.
pub(super) struct RefreshLock {
    _file: std::fs::File,
    _task: tokio::sync::OwnedMutexGuard<()>,
}

impl RefreshLock {
    pub(super) async fn acquire(cache: &Path) -> Result<Self, Failure> {
        type Held = std::collections::BTreeMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<()>>>;
        static HELD: std::sync::LazyLock<tokio::sync::Mutex<Held>> =
            std::sync::LazyLock::new(Default::default);
        let deadline = tokio::time::Instant::now() + REFRESH_LOCK_WAIT;
        let task = {
            let mut held = HELD.lock().await;
            // Only locks some task still holds or awaits stay registered.
            held.retain(|_, lock| std::sync::Arc::strong_count(lock) > 1);
            std::sync::Arc::clone(held.entry(cache.to_path_buf()).or_default())
        };
        let task = tokio::time::timeout_at(deadline, task.lock_owned())
            .await
            .map_err(|_| Failure::Transient)?;
        let path = cache.with_extension("json.lock");
        loop {
            let attempt = path.clone();
            let locked = tokio::task::spawn_blocking(move || try_lock(&attempt))
                .await
                .map_err(|_| Failure::Unavailable)??;
            if let Some(file) = locked {
                return Ok(Self {
                    _file: file,
                    _task: task,
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Failure::Transient);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// `Some` once this process holds the lock file; `None` while another does.
fn try_lock(path: &Path) -> Result<Option<std::fs::File>, Failure> {
    let file =
        crate::profile_security::open_private_lock(path).map_err(|_| Failure::Unavailable)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(_)) => Err(Failure::Unavailable),
    }
}

async fn refresh_sso_token(
    context: &Context<'_>,
    sso: &Sso,
    cached: &mut Cache,
) -> Result<Zeroizing<String>, Failure> {
    let field = |name: &str| {
        cached
            .get(name)
            .and_then(serde_json::Value::as_str)
            .ok_or(Failure::Unavailable)
    };
    let body = Zeroizing::new(
        serde_json::json!({
            "clientId": field("clientId")?,
            "clientSecret": field("clientSecret")?,
            "grantType": "refresh_token",
            "refreshToken": field("refreshToken")?,
        })
        .to_string(),
    );
    let request = context
        .https
        .post(format!(
            "https://oidc.{}.{}/token",
            sso.region,
            partition_domain(&sso.region)
        ))
        .header("content-type", "application/json")
        .body(body.as_bytes().to_vec())
        .build()
        .map_err(|_| Failure::Unavailable)?;
    let text = Zeroizing::new(send(&context.https, request).await?);
    let reply: serde_json::Value = serde_json::from_str(&text).map_err(|_| Failure::Unavailable)?;
    let access_token = reply["accessToken"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or(Failure::Unavailable)?;
    let expires_in = reply["expiresIn"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .ok_or(Failure::Unavailable)?;
    let expires_at = context.now_seconds().saturating_add(expires_in);
    let (year, month, day) = crate::aws::time::civil_from_days(expires_at.div_euclid(86_400));
    let second = expires_at.rem_euclid(86_400);
    let stamp = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second / 3_600,
        second % 3_600 / 60,
        second % 60
    );
    cached.insert("accessToken".into(), access_token.into());
    cached.insert("expiresAt".into(), stamp.into());
    if let Some(refresh) = reply["refreshToken"]
        .as_str()
        .filter(|token| !token.is_empty())
    {
        cached.insert("refreshToken".into(), refresh.into());
    }
    Ok(Zeroizing::new(access_token.to_owned()))
}

/// Replace the cache file atomically with a file only this user can read,
/// off the async workers.
pub(super) async fn write_sso_cache(path: &Path, cached: &Cache) -> std::io::Result<()> {
    let bytes = Zeroizing::new(serde_json::to_vec(cached).map_err(std::io::Error::other)?);
    if u64::try_from(bytes.len()).map_or(true, |length| length > super::MAX_FILE_BYTES) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "SSO cache exceeds the read bound",
        ));
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || replace_private(&path, &bytes))
        .await
        .map_err(std::io::Error::other)?
}

fn replace_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    static STAGING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // Each writer stages under its own name, and only a file this writer
    // created is ever removed, so concurrent refreshes cannot unlink each other.
    let mut attempt = 0;
    let (temporary, mut file) = loop {
        let sequence = STAGING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temporary = path.with_extension(format!("json.{}.{sequence}.tmp", std::process::id()));
        match options.open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 => {
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    };
    let written = (|| {
        crate::profile_security::protect_new_private_file(&temporary, &file)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        rename_retrying(&temporary, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Windows `ERROR_SHARING_VIOLATION` (32) and `ERROR_LOCK_VIOLATION` (33) map
/// to `ErrorKind::Uncategorized` in Rust's std, so check raw OS error codes
/// alongside `PermissionDenied`.
pub(super) fn is_retryable_windows_rename(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(32 | 33))
}

/// A rename refused while another reader has the target open (a Windows
/// sharing or lock violation) is retried briefly; any other failure is returned.
fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(error)
                if cfg!(windows)
                    && is_retryable_windows_rename(&error)
                    && attempt + 1 < RENAME_ATTEMPTS =>
            {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(25 * u64::from(attempt)));
            }
            other => return other,
        }
    }
}
