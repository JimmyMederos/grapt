//! User-owned explicit HTTPS proxy configuration for outbound provider traffic.
//!
//! Only the user's own configuration documents (the profile directory and user
//! configuration directory, never workspace/repository files) may set
//! `https_proxy`. A symlinked user config file that omits `https_proxy` is
//! allowed; one that sets `https_proxy` is refused. If a profile or user
//! configuration directory lies inside a repository (for example `.git` in `~`)
//! and defines `https_proxy`, configuration fails closed rather than silently
//! falling back to a direct connection.

use grapt_extensions::{
    refusal_text, user_documents_for_key, user_owned, CatalogDocument, CatalogError,
};
use grapt_provider::{HttpsProxy, HttpsProxyError};
use std::path::Path;

const KEY: &str = "https_proxy";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ProxySettingError {
    #[error("https_proxy cannot be configured from a repository-scoped directory")]
    UntrustedOrigin,
    #[error("https_proxy must be a string URL using http:// or https://")]
    NotString,
    #[error("https_proxy {0}")]
    InvalidUrl(#[from] HttpsProxyError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HttpsProxyConfigError {
    #[error("{0}")]
    Catalog(#[from] CatalogError),
    #[error("{}", refusal_text(&source.to_string(), Path::new(path)))]
    Invalid {
        path: String,
        #[source]
        source: ProxySettingError,
    },
}

/// Read the user-owned `https_proxy` setting for `service_root`, if any.
///
/// Without a configured catalog home there is no user configuration, so no
/// proxy is configured.
pub(crate) fn read(service_root: &Path) -> Result<Option<HttpsProxy>, HttpsProxyConfigError> {
    match user_documents_for_key(service_root, KEY)? {
        Some(documents) => from_documents(&documents),
        None => Ok(None),
    }
}

/// Resolve `https_proxy` from profile/user documents.
///
/// Later user-owned documents override earlier ones; a non-user-owned document
/// inside profile/user directories that defines `https_proxy` fails closed
/// rather than silently dropping the proxy and connecting directly.
pub(crate) fn from_documents(
    documents: &[CatalogDocument],
) -> Result<Option<HttpsProxy>, HttpsProxyConfigError> {
    let mut selected = None;
    for document in documents {
        let Some(value) = document.value.get(KEY) else {
            continue;
        };
        if !user_owned(document.origin) {
            return Err(HttpsProxyConfigError::Invalid {
                path: document.source.clone(),
                source: ProxySettingError::UntrustedOrigin,
            });
        }
        let raw = value
            .value()
            .as_str()
            .ok_or_else(|| HttpsProxyConfigError::Invalid {
                path: document.source.clone(),
                source: ProxySettingError::NotString,
            })?;
        let parsed = HttpsProxy::parse(raw).map_err(|source| HttpsProxyConfigError::Invalid {
            path: document.source.clone(),
            source: ProxySettingError::InvalidUrl(source),
        })?;
        selected = Some(parsed);
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_extensions::{documents_in_for_key, CatalogEnvironment};

    #[test]
    fn user_only_proxy_handles_symlinks_git_dirs_and_redaction(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let r = root.path();
        let (svc, cfg, repo) = (r.join("service"), r.join("config"), r.join("repo"));
        let rdot = repo.join(".grapt");
        for d in [&svc, &cfg, &rdot] {
            std::fs::create_dir_all(d)?;
        }
        let load = || documents_in_for_key(&CatalogEnvironment::isolated(r), KEY);
        let read_env = || from_documents(&load()?);
        let put = |d: &Path, v: &str| {
            std::fs::write(d.join("grapt.json"), format!(r#"{{"https_proxy":{v}}}"#))
        };
        put(&repo, r#""http://127.0.0.1:18080""#)?;
        put(&rdot, r#""socks5://e:p@127.0.0.1:1""#)?;
        assert_eq!(read_env()?, None);
        put(&svc, r#""http://127.0.0.1:8080""#)?;
        assert_eq!(
            read_env()?.as_ref().map(HttpsProxy::redacted),
            Some("http://127.0.0.1:8080")
        );
        put(&cfg, r#""https://alice:pw99@p.test:8443""#)?;
        let c = read_env()?.ok_or("p")?;
        assert!(
            c.redacted() == "https://[redacted]@p.test:8443"
                && !format!("{c} {c:?}").contains("pw99")
        );
        std::fs::remove_file(cfg.join("grapt.json"))?;
        for b in [
            "null",
            "9",
            r#""socks5://alice:pw99@p.test:1080""#,
            r#""http://:pw99@p.test:80""#,
        ] {
            put(&svc, b)?;
            let m = read_env().err().ok_or("r")?.to_string();
            assert!(m.contains("grapt.json") && !m.contains("pw99") && !m.contains("alice"));
        }
        std::fs::remove_file(svc.join("grapt.json"))?;
        std::fs::create_dir(cfg.join(".git"))?;
        std::fs::write(cfg.join("grapt.json"), r#"{"prompt_cache_ttl":"1h"}"#)?;
        assert_eq!(read_env()?, None);
        put(&cfg, r#""http://alice:pw99@127.0.0.1:8080""#)?;
        let m = read_env().err().ok_or("g")?.to_string();
        assert!(
            m.contains("grapt.json") && !m.contains("pw99") && !m.contains("alice"),
            "{m}"
        );
        let _ = (
            std::fs::remove_dir(cfg.join(".git")),
            std::fs::remove_file(cfg.join("grapt.json")),
        );
        #[cfg(unix)]
        {
            let target = r.join("dotfiles.json");
            std::fs::write(&target, r#"{"prompt_cache_ttl":"1h"}"#)?;
            std::os::unix::fs::symlink(&target, cfg.join("grapt.json"))?;
            assert_eq!(read_env()?, None);
            std::fs::write(&target, r#"{"https_proxy":"http://127.0.0.1:9999"}"#)?;
            assert!(load().err().ok_or("l")?.to_string().contains("grapt.json"));
        }
        Ok(())
    }
}
