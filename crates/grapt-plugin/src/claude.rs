//! Claude plugin packages are data; the product retains activation and effects.
//! Manifest path forms.
//! Copyright 2023-2026 SpaceXAI.
//! Apache-2.0 (licenses/xai-grok-build/). Modified for strict slice capabilities,
//! bounded input, namespaced identities and explicit failures.
mod manifest;
mod marketplace;
pub use grapt_types::command_template as prompt;
mod source;
pub use manifest::{CommandSource, HookSource, Manifest};
pub use marketplace::Marketplace;
pub use source::{GitSource, PluginSource};

use crate::error::ClaudeError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Component, Path, PathBuf};

pub const DOCUMENT_BYTES: usize = 1024 * 1024;

/// One namespace segment; never a filesystem path or an unvalidated registry key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Name(String);
impl Name {
    pub fn new(value: &str) -> Result<Self, ClaudeError> {
        if value.is_empty()
            || value.len() > 128
            || value.contains("..")
            || !value
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(ClaudeError::Name);
        }
        Ok(Self(value.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for Name {
    type Error = ClaudeError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(&value)
    }
}
impl From<Name> for String {
    fn from(value: Name) -> Self {
        value.0
    }
}

pub fn document(bytes: &[u8]) -> Result<Value, ClaudeError> {
    if bytes.len() > DOCUMENT_BYTES {
        return Err(ClaudeError::JsonTooLarge);
    }
    let value: Value = serde_json::from_slice(bytes).map_err(ClaudeError::JsonMalformed)?;
    if !value.is_object() {
        return Err(ClaudeError::JsonNotObject);
    }
    Ok(value)
}

pub fn relative(value: &str) -> Result<PathBuf, ClaudeError> {
    let value = if matches!(value, "." | "./") {
        return Ok(PathBuf::new());
    } else {
        value
            .strip_prefix("./")
            .ok_or(ClaudeError::PathMissingPrefix)?
    };
    if value.len() > 1024 || value.contains('\\') || value.contains(':') {
        return Err(ClaudeError::PathUnbounded);
    }
    let path = Path::new(value);
    if path
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(ClaudeError::PathEscapesTree);
    }
    Ok(path.to_path_buf())
}

fn fields(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), ClaudeError> {
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(ClaudeError::UnsupportedField(key.clone()));
    }
    Ok(())
}

/// Streaming domain-separated SHA-256 hasher for ordered plugin trees.
#[derive(Debug)]
pub struct TreeDigest {
    hasher: sha2::Sha256,
}

impl Default for TreeDigest {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeDigest {
    pub fn new() -> Self {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(b"secode.claude-plugin.tree.v1\0");
        Self { hasher }
    }

    pub fn begin_file(&mut self, path: &str, byte_len: u64) {
        use sha2::Digest;
        self.hasher.update((path.len() as u64).to_le_bytes());
        self.hasher.update(path.as_bytes());
        self.hasher.update(byte_len.to_le_bytes());
    }

    pub fn update_bytes(&mut self, bytes: &[u8]) {
        use sha2::Digest;
        self.hasher.update(bytes);
    }

    pub fn finish_file(&mut self, executable: bool) {
        use sha2::Digest;
        self.hasher.update([u8::from(executable)]);
    }

    pub fn finish(self) -> String {
        use sha2::Digest;
        format!("{:x}", self.hasher.finalize())
    }
}

/// A domain-separated digest of ordered paths, contents and owner executable bits.
pub fn tree_digest<'a>(files: impl Iterator<Item = (&'a str, &'a [u8], bool)>) -> String {
    let mut digest = TreeDigest::new();
    for (path, bytes, executable) in files {
        digest.begin_file(path, bytes.len() as u64);
        digest.update_bytes(bytes);
        digest.finish_file(executable);
    }
    digest.finish()
}

/// A marketplace-qualified installed identity. Equal names in two catalogs stay distinct.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PluginId {
    name: Name,
    marketplace: Name,
}
impl PluginId {
    pub fn new(value: &str) -> Result<Self, ClaudeError> {
        let (name, marketplace) = value.split_once('@').ok_or(ClaudeError::PluginIdShape)?;
        Ok(Self {
            name: Name::new(name)?,
            marketplace: Name::new(marketplace)?,
        })
    }
    pub fn name(&self) -> &Name {
        &self.name
    }
    pub fn marketplace(&self) -> &Name {
        &self.marketplace
    }
}
impl std::fmt::Display for PluginId {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            output,
            "{}@{}",
            self.name.as_str(),
            self.marketplace.as_str()
        )
    }
}
impl TryFrom<String> for PluginId {
    type Error = ClaudeError;
    fn try_from(value: String) -> Result<Self, ClaudeError> {
        Self::new(&value)
    }
}
impl From<PluginId> for String {
    fn from(value: PluginId) -> Self {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    #[test]
    fn marketplace_identity_and_manifest_capabilities_stay_distinct() -> Result<(), Box<dyn Error>>
    {
        let market=Marketplace::parse(br#"{"name":"team","owner":{"name":"team"},"plugins":[{"name":"listed","source":"./tools"},{"description":"incomplete"}]}"#)?;
        assert_eq!(market.refused.len(), 1);
        let entry = market
            .entries
            .get(&Name::new("listed")?)
            .ok_or("entry missing")?;
        let manifest = Manifest::parse(
            Some(br#"{"name":"runtime-name","commands":{"hello":{"content":"Hello"}}}"#),
            entry,
        )?;
        assert_eq!(manifest.name.as_str(), "runtime-name");
        assert!(PluginId::new("listed@team").is_ok());
        assert!(PluginId::new("listed@team@other").is_err());
        assert!(Manifest::parse(Some(br#"{"name":"x","userConfig":{}}"#), entry).is_err());
        for path in [
            "../outside",
            "./../outside",
            "/absolute",
            "./C:/outside",
            "./nested\\outside",
        ] {
            assert!(relative(path).is_err());
        }
        Ok(())
    }
}
