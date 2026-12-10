// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// . Modified for bounded native JSON
// preferences and commit-after-persist state, separate from engine settings.
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Values {
    pub light: bool,
    pub notifications: bool,
    pub copy_on_select: bool,
    pub wheel_rows: u8,
    /// Kept in `input.json`: builds that predate it refuse unknown
    /// `display.json` fields, so a rollback still opens the profile.
    #[serde(skip)]
    pub input_mode: InputMode,
}
/// Unknown fields are tolerated, so a later preference added here never
/// stops an earlier build from opening the profile.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Input {
    input_mode: InputMode,
}
/// How the composer reads keys: ordinary editing, or Vim's modal keys.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InputMode {
    #[default]
    Standard,
    Vim,
}
impl InputMode {
    pub fn toggled(self) -> Self {
        match self {
            Self::Standard => Self::Vim,
            Self::Vim => Self::Standard,
        }
    }
}
impl Default for Values {
    fn default() -> Self {
        Self {
            light: false,
            notifications: true,
            copy_on_select: true,
            wheel_rows: 3,
            input_mode: InputMode::Standard,
        }
    }
}
/// One of the two settings files.
#[derive(Clone, Copy, Debug)]
pub enum SettingsFile {
    Display,
    Input,
}
impl SettingsFile {
    fn name(self) -> &'static str {
        match self {
            Self::Display => "display",
            Self::Input => "input",
        }
    }
}
impl std::fmt::Display for SettingsFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}
/// Why the display or input settings could not be read or saved.
#[derive(Debug, thiserror::Error)]
pub enum PreferencesError {
    #[error("Invalid display settings: {0}")]
    Invalid(#[source] serde_json::Error),
    #[error("Invalid input settings: {0}")]
    InvalidInput(#[source] serde_json::Error),
    #[error("Cannot read {0} settings: {1}")]
    Read(SettingsFile, #[source] crate::record::RecordError),
    #[error("Mouse wheel speed must be between 1 and 12 rows")]
    WheelRows,
    #[error("Display preferences are unavailable")]
    Unavailable,
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
    #[error("{1}")]
    Stage(SettingsFile, #[source] std::io::Error),
    #[error("Cannot save {0} settings: {1}")]
    Save(SettingsFile, #[source] std::io::Error),
}

#[derive(Default)]
pub struct Preferences {
    root: Option<PathBuf>,
    pub values: Values,
}
impl Preferences {
    pub fn load(root: &Path) -> Result<Self, PreferencesError> {
        let mut values = match read(root, SettingsFile::Display)? {
            Some(text) => {
                serde_json::from_str::<Values>(&text).map_err(PreferencesError::Invalid)?
            }
            None => Values::default(),
        };
        if let Some(text) = read(root, SettingsFile::Input)? {
            let input: Input =
                serde_json::from_str(&text).map_err(PreferencesError::InvalidInput)?;
            values.input_mode = input.input_mode;
        }
        if !(1..=12).contains(&values.wheel_rows) {
            return Err(PreferencesError::WheelRows);
        }
        Ok(Self {
            root: Some(root.to_owned()),
            values,
        })
    }
    /// Replace each file whose part of `values` changed.
    pub fn save(&mut self, values: Values) -> Result<(), PreferencesError> {
        let root = self.root.as_ref().ok_or(PreferencesError::Unavailable)?;
        let input_mode = self.values.input_mode;
        if (Values {
            input_mode,
            ..values
        }) != self.values
        {
            let bytes = serde_json::to_vec_pretty(&values).map_err(PreferencesError::Encode)?;
            replace(root, SettingsFile::Display, &bytes)?;
            // The display half is durable even if the input half fails.
            self.values = Values {
                input_mode,
                ..values
            };
        }
        if values.input_mode != input_mode {
            let input = Input {
                input_mode: values.input_mode,
            };
            let bytes = serde_json::to_vec_pretty(&input).map_err(PreferencesError::Encode)?;
            replace(root, SettingsFile::Input, &bytes)?;
        }
        self.values = values;
        Ok(())
    }
}

/// A bounded settings file, or `None` when it does not exist.
fn read(root: &Path, file: SettingsFile) -> Result<Option<String>, PreferencesError> {
    let path = root.join(format!("{file}.json"));
    match crate::record::read(&path, 4096) {
        Ok(text) => Ok(Some(text)),
        Err(error) => match fs::symlink_metadata(&path) {
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(PreferencesError::Read(file, error)),
        },
    }
}

/// Atomically replace `root/<file>.json` with `bytes`.
fn replace(root: &Path, file: SettingsFile, bytes: &[u8]) -> Result<(), PreferencesError> {
    let name = file.name();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temporary = root.join(format!(
        ".{name}-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut staged = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| PreferencesError::Stage(file, error))?;
    let result = (|| {
        staged.write_all(bytes)?;
        staged.sync_all()?;
        drop(staged);
        fs::rename(&temporary, root.join(format!("{name}.json")))
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(PreferencesError::Save(file, error));
    }
    Ok(())
}
