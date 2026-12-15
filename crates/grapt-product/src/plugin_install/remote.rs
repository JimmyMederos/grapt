//! User-config preflight and immutable provenance for remote installation.
use std::path::{Path, PathBuf};

use grapt_extensions::CatalogEnvironment;
use grapt_plugin::claude::PluginId;

use super::{decode_registry, InstallError};
use grapt_api::wire::ClaudePluginRequestDto;
use grapt_extensions::claude_plugin::{
    acquisition, parse_market, read_market, snapshot::SnapshotError, Market, Registry, RemoteMarket,
};
use grapt_plugin::claude::{GitSource, PluginSource};

pub(crate) enum Kind {
    Marketplace(GitSource),
    Plugin(Market),
}
pub(crate) struct Plan {
    source: GitSource,
    scratch: PathBuf,
    kind: Kind,
}
pub(crate) struct Prepared {
    pub kind: Kind,
    pub acquired: acquisition::Acquired,
}
impl Plan {
    pub async fn acquire(self) -> Result<Prepared, InstallError> {
        let selection = match &self.kind {
            Kind::Marketplace(_) => acquisition::Selection::Marketplace,
            Kind::Plugin(_) => acquisition::Selection::Plugin,
        };
        let acquired =
            crate::plugins::claude::acquire_git(self.scratch, &self.source, selection).await?;
        Ok(Prepared {
            kind: self.kind,
            acquired,
        })
    }
}
pub(crate) fn preflight(
    environment: CatalogEnvironment,
    directory: &str,
    request: &ClaudePluginRequestDto,
) -> Result<Option<Plan>, InstallError> {
    crate::hook_import::check_origin(&environment, directory).map_err(InstallError::Origin)?;
    grapt_extensions::user_config::file::publish_typed(environment, |before, _, environment| {
        let registry = decode_registry(before)?;
        let candidate = match request {
            ClaudePluginRequestDto::MarketplaceAdd { source } => {
                if local_source(directory, source.as_str())?.is_some() {
                    None
                } else {
                    let source = GitSource::marketplace(source.as_str())?;
                    Some((source.clone(), Kind::Marketplace(source)))
                }
            }
            ClaudePluginRequestDto::Install { plugin } => {
                let id = PluginId::new(plugin.as_str())?;
                if registry.installed.contains_key(&id) {
                    None
                } else {
                    let market = registry
                        .marketplaces
                        .get(id.marketplace())
                        .ok_or(InstallError::MarketplaceMissing)?;
                    let (catalog, digest) = read_market(&market.root)?;
                    if digest != market.digest || &catalog.name != id.marketplace() {
                        return Err(InstallError::PreflightChanged);
                    }
                    let source = match catalog.source(id.name())? {
                        PluginSource::Git(source) => Some(source),
                        PluginSource::Relative(path) => {
                            market.remote.as_ref().map(|remote| GitSource {
                                url: remote.source.url.clone(),
                                git_ref: None,
                                git_sha: Some(remote.commit.clone()),
                                subdir: remote.source.subdir.join(path),
                            })
                        }
                    };
                    source.map(|source| (source, Kind::Plugin(market.clone())))
                }
            }
        };
        let plan = match candidate {
            None => None,
            Some((source, kind)) => {
                acquisition::validate(&source)?;
                Some(Plan {
                    source,
                    scratch: acquisition::scratch(&environment.config)?,
                    kind,
                })
            }
        };
        Ok((before.to_vec(), plan))
    })
    .map_err(InstallError::Publication)?
}
/// Existing explicit paths remain local. A missing relative directory is local
/// only when the user made the path intent explicit, so owner/repo works as-is.
pub(crate) fn local_source(directory: &str, source: &str) -> Result<Option<PathBuf>, InstallError> {
    if source.contains("://") || source.starts_with("git@") {
        return Ok(None);
    }
    let path = Path::new(source);
    if path.is_absolute() {
        return Ok(Some(path.to_owned()));
    }
    let relative = Path::new(directory).join(path);
    if source.starts_with('.') {
        return Ok(Some(relative));
    }
    match std::fs::symlink_metadata(&relative) {
        Ok(_) => Ok(Some(relative)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SnapshotError::Io(error).into()),
    }
}
pub(crate) fn add_market(
    registry: &mut Registry,
    config: &Path,
    prepared: Prepared,
) -> Result<String, InstallError> {
    let Kind::Marketplace(source) = prepared.kind else {
        return Err(InstallError::UnexpectedPreparedPlugin);
    };
    let snapshot = prepared.acquired.snapshot;
    let (catalog, digest) = parse_market(
        snapshot
            .bytes(".claude-plugin/marketplace.json")
            .ok_or(InstallError::MissingMarketplaceCatalog)?,
    )?;
    let remote = RemoteMarket {
        source,
        commit: prepared.acquired.commit,
    };
    let previous = registry.marketplaces.get(&catalog.name);
    if let Some(previous) = previous {
        if previous.digest != digest || previous.remote.as_ref() != Some(&remote) {
            return Err(InstallError::RemoteMarketplaceReplacement);
        }
        let (retained, retained_digest) = read_market(&previous.root)?;
        if retained.name != catalog.name || retained_digest != digest {
            return Err(InstallError::RetainedMarketplaceChanged);
        }
    } else {
        if registry.marketplaces.len() >= 64 {
            return Err(InstallError::MarketplaceLimit);
        }
        let root = snapshot.publish(config)?;
        registry.marketplaces.insert(
            catalog.name.clone(),
            Market {
                root,
                digest,
                remote: Some(remote),
            },
        );
    }
    Ok(format!(
        "Marketplace {} added ({} plugins, {} invalid entries)",
        catalog.name.as_str(),
        catalog.entries.len(),
        catalog.refused.len()
    ))
}
