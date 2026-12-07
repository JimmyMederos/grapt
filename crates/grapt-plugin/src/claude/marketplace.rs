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
            // diagnostic. The name check can only refuse with
            // `ClaudeError::Name` — `Name::new`'s one refusal — so it
            // narrows to an `Option` here: no `ClaudeError` variant can
            // reach a wildcard, and the admission match below is
            // exhaustive over both axes.
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .and_then(|value| Name::new(value).ok());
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
