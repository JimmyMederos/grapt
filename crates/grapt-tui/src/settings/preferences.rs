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
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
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
/// Why the display settings could not be read or saved.
#[derive(Debug, thiserror::Error)]
pub enum PreferencesError {
    #[error("Invalid display settings: {0}")]
    Invalid(#[source] serde_json::Error),
    #[error("Invalid input settings: {0}")]
    InvalidInput(#[source] serde_json::Error),
    #[error("Cannot read display settings: {0}")]
    Read(#[source] crate::record::RecordError),
    #[error("Mouse wheel speed must be between 1 and 12 rows")]
    WheelRows,
    #[error("Display preferences are unavailable")]
    Unavailable,
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
    #[error("{0}")]
    Stage(#[source] std::io::Error),
    #[error("Cannot save display settings: {0}")]
    Save(#[source] std::io::Error),
}

#[derive(Default)]
pub struct Preferences {
    root: Option<PathBuf>,
    pub values: Values,
}
impl Preferences {
    pub fn load(root: &Path) -> Result<Self, PreferencesError> {
        let mut values = match read(&root.join("display.json"))? {
            Some(text) => {
                serde_json::from_str::<Values>(&text).map_err(PreferencesError::Invalid)?
            }
            None => Values::default(),
        };
        if let Some(text) = read(&root.join("input.json"))? {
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
            replace(root, "display", &bytes)?;
        }
        if values.input_mode != input_mode {
            let input = Input {
                input_mode: values.input_mode,
            };
            let bytes = serde_json::to_vec_pretty(&input).map_err(PreferencesError::Encode)?;
            replace(root, "input", &bytes)?;
        }
        self.values = values;
        Ok(())
    }
}

/// A bounded settings file, or `None` when it does not exist.
fn read(path: &Path) -> Result<Option<String>, PreferencesError> {
    match crate::record::read(path, 4096) {
        Ok(text) => Ok(Some(text)),
        Err(error) => match fs::symlink_metadata(path) {
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(PreferencesError::Read(error)),
        },
    }
}

/// Atomically replace `root/<name>.json` with `bytes`.
fn replace(root: &Path, name: &str, bytes: &[u8]) -> Result<(), PreferencesError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temporary = root.join(format!(
        ".{name}-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(PreferencesError::Stage)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, root.join(format!("{name}.json")))
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(PreferencesError::Save(error));
    }
    Ok(())
}
