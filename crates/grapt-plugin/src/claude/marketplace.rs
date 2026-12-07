use super::*;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct Marketplace {
    pub name: Name,
    pub entries: BTreeMap<Name, Value>,
    pub refused: Vec<String>,
}
impl Marketplace {
    pub fn parse(bytes: &[u8]) -> Result<Self, ClaudeError> {
        let value = document(bytes)?;
        let name = Name::new(
            value["name"]
                .as_str()
                .ok_or(ClaudeError::MarketplaceMissingName)?,
        )?;
        if !value["owner"]["name"]
            .as_str()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return Err(ClaudeError::MarketplaceMissingOwner);
        }
        let entries = value["plugins"]
            .as_array()
            .ok_or(ClaudeError::MarketplaceMissingPlugins)?;
        if entries.len() > 1024 {
            return Err(ClaudeError::TooManyMarketplaceEntries);
        }
        let mut marketplace = Self {
            name,
            entries: BTreeMap::new(),
            refused: Vec::new(),
        };
        for (index, entry) in entries.iter().enumerate() {
            // An entry is admitted only with a bounded name and a source;
            // every other entry is refused with the exact original
            // diagnostic. The name check's refusal is matched exhaustively
            // over `ClaudeError`: `Name::new` refuses only
            // `ClaudeError::Name`, and every other variant is listed so a
            // future addition fails here with E0004 until its admission
            // policy is decided — never swallowed by an `.ok()`.
            let name = match entry.get("name").and_then(Value::as_str) {
                Some(value) =>
                {
                    #[expect(
                        clippy::manual_ok_err,
                        reason = "the exhaustive refusal enumeration is the admission contract; collapsing it to .ok() would swallow future variants"
                    )]
                    match Name::new(value) {
                        Ok(name) => Some(name),
                        Err(
                            ClaudeError::JsonMalformed(_)
                            | ClaudeError::Name
                            | ClaudeError::PluginIdShape
                            | ClaudeError::MissingName
                            | ClaudeError::MarketplaceMissingName
                            | ClaudeError::MarketplaceMissingOwner
                            | ClaudeError::EntryMissingName
                            | ClaudeError::JsonTooLarge
                            | ClaudeError::JsonNotObject
                            | ClaudeError::EntryNotObject
                            | ClaudeError::UnsupportedField(_)
                            | ClaudeError::StrictNotBoolean
                            | ClaudeError::ManifestConflict
                            | ClaudeError::DisabledByDefaultUnsupported
                            | ClaudeError::MarketplaceMissingPlugins
                            | ClaudeError::TooManyMarketplaceEntries
                            | ClaudeError::DuplicatePluginIdentity
                            | ClaudeError::PathMissingPrefix
                            | ClaudeError::PathUnbounded
                            | ClaudeError::PathEscapesTree
                            | ClaudeError::TooManyCommands
                            | ClaudeError::TooManyCommandSources
                            | ClaudeError::InlineCommandNotObject
                            | ClaudeError::InlineCommandSourceConflict
                            | ClaudeError::ComponentPathsShape
                            | ClaudeError::ComponentPathNotText
                            | ClaudeError::CommandFieldNotText { .. }
                            | ClaudeError::TooManyHookSources
                            | ClaudeError::TooManyDeclaredHookSources
                            | ClaudeError::HookNotJsonFile
                            | ClaudeError::HookNotPathOrObject
                            | ClaudeError::AgentNotMarkdown
                            | ClaudeError::PluginNotListed
                            | ClaudeError::GitSourceUnsupported
                            | ClaudeError::SourceNotPathOrObject
                            | ClaudeError::SourceMissingKind
                            | ClaudeError::SourceTypeUnsupported
                            | ClaudeError::SourceRequiresKey { .. }
                            | ClaudeError::MultipleRefFragments
                            | ClaudeError::MarketplaceProtocolUnsupported
                            | ClaudeError::GitProtocolUnsupported
                            | ClaudeError::GitRefNotText
                            | ClaudeError::GitShaNotText
                            | ClaudeError::GitShaIncomplete
                            | ClaudeError::GitSubdirNotRelative
                            | ClaudeError::OperandNotBounded { .. }
                            | ClaudeError::GitHubRepositoryShape,
                        ) => None,
                    }
                }
                None => None,
            };
            match (name, entry.get("source")) {
                (Some(name), Some(_)) => {
                    if marketplace.entries.insert(name, entry.clone()).is_some() {
                        return Err(ClaudeError::DuplicatePluginIdentity);
                    }
                }
                (None, _) | (_, None) => marketplace
                    .refused
                    .push(format!("entry {index} requires a valid name and source")),
            }
        }
        Ok(marketplace)
    }
    pub fn local_source(&self, name: &Name) -> Result<PathBuf, ClaudeError> {
        match self.source(name)? {
            PluginSource::Relative(path) => Ok(path),
            PluginSource::Git(_) => Err(ClaudeError::GitSourceUnsupported),
        }
    }
    pub fn source(&self, name: &Name) -> Result<PluginSource, ClaudeError> {
        let entry = self.entries.get(name).ok_or(ClaudeError::PluginNotListed)?;
        PluginSource::parse(&entry["source"])
    }
}
