//! Usage by day: the backend's bounded DTO checks the answer, then its plain
//! numbers are read back for the terminal.
use super::*;

/// The usage this device recorded, by UTC day and model.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDays {
    pub from: String,
    pub to: String,
    pub sessions: u64,
    pub unreadable: u64,
    pub undated: u64,
    pub truncated: bool,
    pub days: Vec<UsageDay>,
}

/// One UTC day; no models means a quiet day.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct UsageDay {
    pub date: String,
    pub models: Vec<UsageModelDay>,
}

/// One model's calls on one day.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageModelDay {
    pub model: String,
    pub calls: u64,
    pub priced: u64,
    pub missing_usage: u64,
    pub cache_read: u64,
    pub cache_write: Option<u64>,
    pub other_input: u64,
    pub output: u64,
    pub estimated_usd: f64,
}

pub fn decode_usage_days(bytes: &[u8]) -> Result<UsageDays, WireError> {
    let _checked: grapt_api::wire::UsageDaysResponseDto = decode_page(bytes, limits()?)?;
    serde_json::from_slice(bytes).map_err(|error| WireError::Codec {
        reason: error.to_string(),
    })
}
