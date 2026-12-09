//! Opt-in formatter declarations. Repository documents can only disable them.
use crate::dogfood::catalog_config::{
    user_owned, CatalogDocument, CatalogEnvironment, CatalogSources,
};
use grapt_config::ConfigValue;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Name(String);
impl Name {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Default)]
pub(super) struct Entry {
    pub disabled: bool,
    pub command: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub extensions: Vec<String>,
}

#[derive(Default)]
pub(in crate::dogfood::tools) struct Settings(pub(super) BTreeMap<Name, Entry>);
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

    pub(super) fn from_sources(documents: &[CatalogDocument]) -> Result<Self, SettingsError> {
        let mut settings = Self::default();
        for document in documents.iter().filter(|d| user_owned(d.origin)) {
            if let Some(value) = document.value.get("formatter") {
                settings
                    .apply(value.value())
                    .map_err(|e| SettingsError::at(document, e))?;
            }
        }
        // Repository input never declares argv, environment or extension bindings,
        // even when it precedes a user document in catalog order.
        for document in documents.iter().filter(|d| !user_owned(d.origin)) {
            let Some(value) = document.value.get("formatter") else {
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
                if let Some(entry) = settings.0.get_mut(&Name(name.value().as_str().into())) {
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
            }
            return Ok(());
        }
        let entries = value.as_object().ok_or(ValidationError::RegistryKind)?;
        // An object enables the built-in registry on the first declaration.
        if self.0.is_empty() {
            self.builtins();
        }
        for (name, value) in entries {
            let name = name.value().as_str();
            if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
                return Err(ValidationError::InvalidName);
            }
            let fields = value
                .value()
                .as_object()
                .ok_or(ValidationError::EntryNotObject)?;
            let entry = self.0.entry(Name(name.into())).or_default();
            for (key, value) in fields {
                let value = value.value();
                match key.value().as_str() {
                    "disabled" => {
                        entry.disabled =
                            value.as_bool().ok_or(ValidationError::DisabledNotBoolean)?
                    }
                    "command" => {
                        entry.command = strings(value, 128)?;
                        if entry.command.is_empty()
                            || entry.command.iter().map(String::len).sum::<usize>() > 8192
                            || entry.command[0].contains("$FILE")
                        {
                            return Err(ValidationError::InvalidCommand.into());
                        }
                    }
                    "extensions" => {
                        entry.extensions = strings(value, 64)?;
                        if entry
                            .extensions
                            .iter()
                            .any(|s| !s.starts_with('.') || s.len() > 64 || s.contains(['/', '\\']))
                        {
                            return Err(ValidationError::InvalidExtension);
                        }
                    }
                    "environment" => {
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
                                entry
                                    .environment
                                    .retain(|key, _| !key.eq_ignore_ascii_case(name));
                            }
                            entry.environment.insert(name.into(), value.into());
                        }
                        if entry.environment.len() > 128
                            || entry
                                .environment
                                .iter()
                                .map(|(k, v)| k.len() + v.len())
                                .sum::<usize>()
                                > 65536
                        {
                            return Err(ValidationError::EnvironmentBound);
                        }
                    }
                    _ => return Err(ValidationError::UnknownField),
                }
            }
        }
        if self.0.len() > 32 {
            return Err(ValidationError::RegistryBound);
        }
        Ok(())
    }

    fn builtins(&mut self) {
        for (name, extension, args) in [
            ("gofmt", ".go", vec!["gofmt", "-w", "$FILE"]),
            (
                "rustfmt",
                ".rs",
                vec!["rustfmt", "--config", "skip_children=true", "$FILE"],
            ),
        ] {
            self.0.insert(
                Name(name.into()),
                Entry {
                    command: args.into_iter().map(str::to_owned).collect(),
                    extensions: vec![extension.into()],
                    ..Entry::default()
                },
            );
        }
    }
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
    #[error("formatter entry must be an object")]
    EntryNotObject,
    #[error("formatter must be a boolean or named object")]
    RegistryKind,
    #[error("formatter name must have 1..128 bytes without controls")]
    InvalidName,
    #[error("formatter disabled must be boolean")]
    DisabledNotBoolean,
    #[error("formatter command requires bounded argv and a fixed executable")]
    InvalidCommand,
    #[error("formatter extensions must be dot-prefixed suffixes")]
    InvalidExtension,
    #[error("unknown formatter entry field")]
    UnknownField,
    #[error("formatter registry exceeds 32 entries")]
    RegistryBound,
    #[error("formatter field must be a string array")]
    ArrayKind,
    #[error("formatter array exceeds its bound")]
    ArrayBound,
    #[error("formatter array element must be a string")]
    ElementNotString,
    #[error("formatter array element is empty or invalid")]
    InvalidElement,
    #[error("project formatter configuration may only disable user formatters")]
    ProjectDeclaration,
    #[error("project formatter configuration may only set disabled: true")]
    ProjectField,
    #[error("formatter environment must be a string object")]
    EnvironmentNotObject,
    #[error("formatter environment values must be strings")]
    EnvironmentValueNotString,
    #[error("formatter environment name or value is invalid")]
    InvalidEnvironmentVariable,
    #[error("formatter environment exceeds its bound")]
    EnvironmentBound,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum SettingsError {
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
