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
    /// Written only when Vim, so standard profiles stay readable by builds
    /// that predate the field.
    #[serde(skip_serializing_if = "InputMode::is_standard")]
    pub input_mode: InputMode,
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
    fn is_standard(&self) -> bool {
        *self == Self::Standard
    }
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
        let path = root.join("display.json");
        let values = match crate::record::read(&path, 4096) {
            Ok(text) => serde_json::from_str::<Values>(&text).map_err(PreferencesError::Invalid)?,
            Err(error) => match fs::symlink_metadata(&path) {
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => Values::default(),
                _ => return Err(PreferencesError::Read(error)),
            },
        };
        if !(1..=12).contains(&values.wheel_rows) {
            return Err(PreferencesError::WheelRows);
        }
        Ok(Self {
            root: Some(root.to_owned()),
            values,
        })
    }
    pub fn save(&mut self, values: Values) -> Result<(), PreferencesError> {
        let root = self.root.as_ref().ok_or(PreferencesError::Unavailable)?;
        let bytes = serde_json::to_vec_pretty(&values).map_err(PreferencesError::Encode)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temporary = root.join(format!(
            ".display-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(PreferencesError::Stage)?;
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, root.join("display.json"))
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            return Err(PreferencesError::Save(error));
        }
        self.values = values;
        Ok(())
    }
}
