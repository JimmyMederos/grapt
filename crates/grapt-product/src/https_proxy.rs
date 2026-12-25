//! User-owned explicit HTTPS proxy configuration for outbound provider traffic.
//!
//! Only the user's own configuration documents (the profile directory and user
//! configuration directory, opened directly without following links) may set
//! `https_proxy`. Repository configuration and ambient proxy environment
//! variables are never consulted for provider egress.

use grapt_extensions::{refusal_text, user_documents, user_owned, CatalogDocument, CatalogError};
use grapt_provider::{HttpsProxy, HttpsProxyError};
use std::path::Path;

const KEY: &str = "https_proxy";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ProxySettingError {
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
    match user_documents(service_root)? {
        Some(documents) => from_documents(&documents),
        None => Ok(None),
    }
}

/// Resolve `https_proxy` from `documents`, consulting only user-owned ones.
///
/// Later user-owned documents override earlier ones; non-user-owned documents
/// (such as repository configuration) are ignored and cannot hijack outbound
/// traffic or refuse a session.
pub(crate) fn from_documents(
    documents: &[CatalogDocument],
) -> Result<Option<HttpsProxy>, HttpsProxyConfigError> {
    let mut selected = None;
    for document in documents.iter().filter(|doc| user_owned(doc.origin)) {
        let Some(value) = document.value.get(KEY) else {
            continue;
        };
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
    use grapt_extensions::{documents_in, CatalogEnvironment, CatalogSources};

    #[test]
    fn user_only_proxy_ignores_repo_refuses_invalid_without_leaking_creds(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let r = root.path();
        let (svc, cfg, repo) = (r.join("service"), r.join("config"), r.join("repo"));
        for d in [&svc, &cfg, &repo.join(".grapt")] {
            std::fs::create_dir_all(d)?;
        }
        let env = || CatalogEnvironment::isolated(r);
        let read = || from_documents(&documents_in(&env())?);
        let put =
            |p: std::path::PathBuf, v: &str| std::fs::write(p, format!(r#"{{"https_proxy":{v}}}"#));
        for h in [
            r#""http://127.0.0.1:18080""#,
            r#""socks5://e:p@127.0.0.1:1""#,
            "7",
        ] {
            put(repo.join("grapt.json"), h)?;
            put(repo.join(".grapt/grapt.json"), h)?;
            let all = from_documents(&CatalogSources::read(&repo, env())?.documents)?;
            assert_eq!((read()?, all), (None, None));
        }
        put(svc.join("grapt.json"), r#""http://127.0.0.1:8080""#)?;
        assert_eq!(
            read()?.as_ref().map(HttpsProxy::redacted),
            Some("http://127.0.0.1:8080")
        );
        put(
            cfg.join("grapt.json"),
            r#""https://alice:pw99@p.test:8443""#,
        )?;
        let c = read()?.ok_or("proxy")?;
        assert!(
            c.redacted() == "https://[redacted]@p.test:8443"
                && !format!("{c} {c:?}").contains("pw99")
        );
        std::fs::remove_file(cfg.join("grapt.json"))?;
        for bad in [
            "null",
            "9",
            r#""socks5://alice:pw99@p.test:1080""#,
            r#""http://:pw99@p.test:80""#,
        ] {
            put(svc.join("grapt.json"), bad)?;
            let msg = read().err().ok_or("refuse")?.to_string();
            assert!(msg.contains("grapt.json") && !msg.contains("pw99") && !msg.contains("alice"));
        }
        #[cfg(unix)]
        {
            std::fs::remove_file(svc.join("grapt.json"))?;
            std::os::unix::fs::symlink(repo.join("grapt.json"), svc.join("grapt.json"))?;
            assert!(documents_in(&env()).is_err());
        }
        Ok(())
    }
}
