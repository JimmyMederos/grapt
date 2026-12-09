//! Installed language-server declarations. Repository documents can only disable them.
use crate::dogfood::catalog_config::config_json;
use crate::dogfood::catalog_config::{
    user_owned, CatalogDocument, CatalogEnvironment, CatalogSources,
};
use grapt_config::ConfigValue;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Name(String);
impl Name {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone)]
pub(super) struct Entry {
    pub disabled: bool,
    pub command: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub extensions: Vec<String>,
    pub initialization: Value,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            disabled: false,
            command: Vec::new(),
            environment: BTreeMap::new(),
            extensions: Vec::new(),
            initialization: Value::Object(Default::default()),
        }
    }
}

impl Entry {
    pub(super) fn language_id<'a>(&self, path: &'a Path) -> &'a str {
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        match extension {
            "rs" => "rust",
            "go" => "go",
            "ts" => "typescript",
            "tsx" => "typescriptreact",
            "js" => "javascript",
            "jsx" => "javascriptreact",
            "py" => "python",
            "c" | "h" => "c",
            "C" | "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => "cpp",
            "zig" => "zig",
            other => other,
        }
    }
}

impl Entry {
    /// Apply one user-owned field of an `lsp` entry, refusing unknown or unbounded values.
    fn apply_field(&mut self, key: &str, value: &ConfigValue) -> Result<(), ValidationError> {
        match key {
            "disabled" => {
                self.disabled = value.as_bool().ok_or(ValidationError::DisabledNotBoolean)?;
                Ok(())
            }
            "command" => self.set_command(value),
            "extensions" => self.set_extensions(value),
            "env" => self.merge_environment(value),
            "initialization" => self.set_initialization(value),
            _ => Err(ValidationError::UnknownField),
        }
    }

    fn set_command(&mut self, value: &ConfigValue) -> Result<(), ValidationError> {
        self.command = strings(value, 128)?;
        if self.command.is_empty()
            || self.command.iter().map(String::len).sum::<usize>() > 8192
            || self.command[0].contains("$FILE")
        {
            return Err(ValidationError::InvalidCommand);
        }
        Ok(())
    }

    fn set_extensions(&mut self, value: &ConfigValue) -> Result<(), ValidationError> {
        self.extensions = strings(value, 64)?;
        if self
            .extensions
            .iter()
            .any(|s| !s.starts_with('.') || s.len() > 64 || s.contains(['/', '\\']))
        {
            return Err(ValidationError::InvalidExtension);
        }
        Ok(())
    }

    fn merge_environment(&mut self, value: &ConfigValue) -> Result<(), ValidationError> {
        let variables = value
            .as_object()
            .ok_or(ValidationError::EnvironmentNotObject)?;
        for (key, value) in variables {
            let name = key.value().as_str();
            let value = value
                .value()
                .as_str()
                .ok_or(ValidationError::EnvironmentValueNotString)?;
            if name.is_empty()
                || name.len() > 256
                || name.contains(['=', '\0'])
                || value.len() > 32768
                || value.contains('\0')
            {
                return Err(ValidationError::InvalidEnvironmentVariable);
            }
            if cfg!(windows) {
                self.environment
                    .retain(|key, _| !key.eq_ignore_ascii_case(name));
            }
            self.environment.insert(name.into(), value.into());
        }
        if self.environment.len() > 128
            || self
                .environment
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>()
                > 65536
        {
            return Err(ValidationError::EnvironmentBound);
        }
        Ok(())
    }

    fn set_initialization(&mut self, value: &ConfigValue) -> Result<(), ValidationError> {
        if value.as_object().is_none() {
            return Err(ValidationError::InitializationNotObject);
        }
        let initialization =
            config_json(value).map_err(ValidationError::InitializationConversion)?;
        let encoded =
            serde_json::to_vec(&initialization).map_err(ValidationError::InitializationEncoding)?;
        if encoded.len() > 16 * 1024 {
            return Err(ValidationError::InitializationBound);
        }
        self.initialization = initialization;
        Ok(())
    }
}

pub(in crate::dogfood::tools) struct Settings(pub(super) BTreeMap<Name, Entry>);
impl Default for Settings {
    fn default() -> Self {
        let mut settings = Self(BTreeMap::new());
        settings.builtins();
        settings
    }
}

impl Settings {
    pub(in crate::dogfood::tools) fn load(
        root: &Path,
        service: &Path,
    ) -> Result<Self, SettingsError> {
        let sources = CatalogSources::read(
            root,
            CatalogEnvironment::read(service).map_err(SettingsError::Catalog)?,
        )
        .map_err(SettingsError::Catalog)?;
        Self::from_sources(&sources.documents)
    }

    pub(in crate::dogfood::tools) async fn load_async(
        root: &Path,
        service: &Path,
    ) -> Result<Self, SettingsError> {
        let root = root.to_path_buf();
        let service = service.to_path_buf();
        tokio::task::spawn_blocking(move || Self::load(&root, &service))
            .await
            .map_err(SettingsError::ReadTask)?
    }

    pub(super) fn from_sources(documents: &[CatalogDocument]) -> Result<Self, SettingsError> {
        let mut settings = Self::default();
        for document in documents.iter().filter(|d| user_owned(d.origin)) {
            if let Some(value) = document.value.get("lsp") {
                settings
                    .apply(value.value())
                    .map_err(|e| SettingsError::at(document, e))?;
            }
        }
        // Apply repository restrictions last so a later user document cannot undo them.
        for document in documents.iter().filter(|d| !user_owned(d.origin)) {
            let Some(value) = document.value.get("lsp") else {
                continue;
            };
            let value = value.value();
            if value.as_bool() == Some(false) {
                settings.0.clear();
                continue;
            }
            let entries = value
                .as_object()
                .ok_or_else(|| SettingsError::at(document, ValidationError::ProjectDeclaration))?;
            for (name, value) in entries {
                let name = name.value().as_str();
                validate_name(name).map_err(|e| SettingsError::at(document, e))?;
                let fields = value
                    .value()
                    .as_object()
                    .ok_or_else(|| SettingsError::at(document, ValidationError::EntryNotObject))?;
                if fields.len() != 1
                    || value
                        .value()
                        .get("disabled")
                        .and_then(|v| v.value().as_bool())
                        != Some(true)
                {
                    return Err(SettingsError::at(document, ValidationError::ProjectField));
                }
                if let Some(entry) = settings.0.get_mut(&Name(name.into())) {
                    entry.disabled = true;
                }
            }
        }
        Ok(settings)
    }

    fn apply(&mut self, value: &ConfigValue) -> Result<(), ValidationError> {
        if let Some(enabled) = value.as_bool() {
            self.0.clear();
            if enabled {
                self.builtins();
                for entry in self.0.values_mut() {
                    entry.disabled = false;
                }
            }
            return Ok(());
        }
        let entries = value.as_object().ok_or(ValidationError::RegistryKind)?;
        if self.0.is_empty() {
            self.builtins();
        }
        for (name, value) in entries {
            let name = name.value().as_str();
            validate_name(name)?;
            let fields = value
                .value()
                .as_object()
                .ok_or(ValidationError::EntryNotObject)?;
            let name = Name(name.into());
            if !self.0.contains_key(&name) && self.0.len() == 32 {
                return Err(ValidationError::RegistryBound);
            }
            let entry = self.0.entry(name).or_default();
            for (key, value) in fields {
                entry.apply_field(key.value().as_str(), value.value())?;
            }
        }
        Ok(())
    }

    fn builtins(&mut self) {
        for (name, extensions, args) in [
            ("rust-analyzer", vec![".rs"], vec!["rust-analyzer"]),
            ("gopls", vec![".go"], vec!["gopls"]),
            (
                "typescript-language-server",
                vec![".ts", ".tsx", ".js", ".jsx"],
                vec!["typescript-language-server", "--stdio"],
            ),
            (
                "pyright-langserver",
                vec![".py"],
                vec!["pyright-langserver", "--stdio"],
            ),
            (
                "clangd",
                vec![
                    ".c", ".h", ".C", ".cc", ".cpp", ".cxx", ".hh", ".hpp", ".hxx",
                ],
                vec!["clangd"],
            ),
            ("zls", vec![".zig"], vec!["zls"]),
        ] {
            self.0.insert(
                Name(name.into()),
                Entry {
                    // Installed servers may execute project build scripts or plugins.
                    // Availability is not user authority to run project-controlled code.
                    disabled: true,
                    command: args.into_iter().map(str::to_owned).collect(),
                    extensions: extensions.into_iter().map(str::to_owned).collect(),
                    ..Entry::default()
                },
            );
        }
    }
}

fn validate_name(name: &str) -> Result<(), ValidationError> {
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(ValidationError::InvalidName);
    }
    Ok(())
}

fn strings(value: &ConfigValue, maximum: usize) -> Result<Vec<String>, ValidationError> {
    let values = value.as_array().ok_or(ValidationError::ArrayKind)?;
    if values.len() > maximum {
        return Err(ValidationError::ArrayBound);
    }
    values
        .iter()
        .map(|v| {
            let s = v
                .value()
                .as_str()
                .ok_or(ValidationError::ElementNotString)?;
            if s.is_empty() || s.len() > 8192 || s.contains('\0') {
                return Err(ValidationError::InvalidElement);
            }
            Ok(s.into())
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum ValidationError {
    #[error("lsp entry must be an object")]
    EntryNotObject,
    #[error("lsp must be a boolean or named object")]
    RegistryKind,
    #[error("lsp name must have 1..128 bytes without controls")]
    InvalidName,
    #[error("lsp disabled must be boolean")]
    DisabledNotBoolean,
    #[error("lsp command requires bounded argv and a fixed executable")]
    InvalidCommand,
    #[error("lsp extensions must be dot-prefixed suffixes")]
    InvalidExtension,
    #[error("unknown lsp entry field")]
    UnknownField,
    #[error("lsp registry exceeds 32 entries")]
    RegistryBound,
    #[error("lsp field must be a string array")]
    ArrayKind,
    #[error("lsp array exceeds its bound")]
    ArrayBound,
    #[error("lsp array element must be a string")]
    ElementNotString,
    #[error("lsp array element is empty or invalid")]
    InvalidElement,
    #[error("project lsp configuration may only disable language servers")]
    ProjectDeclaration,
    #[error("project lsp configuration may only set disabled: true")]
    ProjectField,
    #[error("lsp env must be a string object")]
    EnvironmentNotObject,
    #[error("lsp env values must be strings")]
    EnvironmentValueNotString,
    #[error("lsp env name or value is invalid")]
    InvalidEnvironmentVariable,
    #[error("lsp env exceeds its bound")]
    EnvironmentBound,
    #[error("lsp initialization must be an object")]
    InitializationNotObject,
    #[error("lsp initialization exceeds 16 KiB")]
    InitializationBound,
    #[error("{0}")]
    InitializationConversion(String),
    #[error("lsp initialization cannot be serialized")]
    InitializationEncoding(#[source] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum SettingsError {
    #[error("LSP configuration reader stopped")]
    ReadTask(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Catalog(String),
    #[error("{message}")]
    Document {
        message: String,
        #[source]
        source: ValidationError,
    },
}

impl SettingsError {
    fn at(document: &CatalogDocument, error: ValidationError) -> Self {
        Self::Document {
            message: document.refusal(&error.to_string()),
            source: error,
        }
    }
}
