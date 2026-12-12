//! Format public server timestamps into concise local time; never read an ambient wall clock.
// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Duration formatting.
// Modified by Grapt: public outcome, typed timestamps, local 12-hour display, and unknown-start handling.
#[cfg(test)]
use chrono::FixedOffset;
use chrono::{DateTime, Local, Timelike};

pub(super) fn summary(
    started_ms: Option<u64>,
    completed_ms: Option<u64>,
    outcome: Option<&grapt_client::Outcome>,
) -> Option<String> {
    let completed = completed_ms?;
    let time = format_local_time(completed);
    format_summary(started_ms, completed, outcome?, &time)
}

#[cfg(test)]
pub(super) fn summary_at_offset(
    started_ms: Option<u64>,
    completed_ms: Option<u64>,
    outcome: Option<&grapt_client::Outcome>,
    offset_secs: i32,
) -> Option<String> {
    let completed = completed_ms?;
    let time = format_time_with_offset(completed, offset_secs);
    format_summary(started_ms, completed, outcome?, &time)
}

fn format_local_time(completed_ms: u64) -> String {
    let Some(utc) = i64::try_from(completed_ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
    else {
        return format_utc_fallback(completed_ms);
    };
    let local = utc.with_timezone(&Local);
    format_12h(local.hour(), local.minute())
}

#[cfg(test)]
fn format_time_with_offset(completed_ms: u64, offset_secs: i32) -> String {
    let Some(utc) = i64::try_from(completed_ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
    else {
        return format_utc_fallback(completed_ms);
    };
    let Some(offset) = FixedOffset::east_opt(offset_secs) else {
        return format_utc_fallback(completed_ms);
    };
    let dt = utc.with_timezone(&offset);
    format_12h(dt.hour(), dt.minute())
}

fn format_utc_fallback(completed_ms: u64) -> String {
    let minute = completed_ms / 60_000 % 1_440;
    format_12h((minute / 60) as u32, (minute % 60) as u32)
}

fn format_12h(hour24: u32, minute: u32) -> String {
    let (pm, hour12) = match hour24 {
        0 => (false, 12),
        1..=11 => (false, hour24),
        12 => (true, 12),
        13..=23 => (true, hour24 - 12),
        _ => (false, 12),
    };
    let suffix = if pm { "PM" } else { "AM" };
    format!("{hour12}:{minute:02} {suffix}")
}

fn format_summary(
    started_ms: Option<u64>,
    completed: u64,
    outcome: &grapt_client::Outcome,
    time: &str,
) -> Option<String> {
    let terminal = match outcome {
        grapt_client::Outcome::Succeeded => time.to_owned(),
        grapt_client::Outcome::Failed => format!("failed {time}"),
        grapt_client::Outcome::Interrupted => format!("interrupted {time}"),
    };
    let Some(elapsed) = started_ms.and_then(|started| completed.checked_sub(started)) else {
        return Some(terminal);
    };
    let seconds = elapsed / 1_000;
    let hours = seconds / 3_600;
    let minutes = seconds % 3_600 / 60;
    let seconds = seconds % 60;
    let duration = if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else if seconds == 0 {
        "<1s".to_owned()
    } else {
        format!("{seconds}s")
    };
    Some(format!("Worked for {duration} · {terminal}"))
}

#[cfg(test)]
mod tests {
    fn summary_utc(started: Option<u64>, completed: Option<u64>) -> Option<String> {
        super::summary_at_offset(
            started,
            completed,
            Some(&grapt_client::Outcome::Succeeded),
            0,
        )
    }

    #[test]
    fn unknown_start_omits_duration_without_hiding_known_completion() {
        assert_eq!(summary_utc(None, Some(60_000)).as_deref(), Some("12:01 AM"));
        assert_eq!(summary_utc(Some(0), None), None);
        assert_eq!(
            summary_utc(Some(60_001), Some(60_000)).as_deref(),
            Some("12:01 AM")
        );
        assert_eq!(
            summary_utc(Some(0), Some(0)).as_deref(),
            Some("Worked for <1s · 12:00 AM")
        );
    }

    #[test]
    fn durations_and_local_offsets_format_concisely() {
        assert_eq!(
            summary_utc(Some(0), Some(1_390_000)).as_deref(),
            Some("Worked for 23m 10s · 12:23 AM")
        );
        assert_eq!(
            summary_utc(Some(86_399_999), Some(86_400_001)).as_deref(),
            Some("Worked for <1s · 12:00 AM")
        );
        assert_eq!(
            summary_utc(Some(0), Some(3_661_000)).as_deref(),
            Some("Worked for 1h 1m · 1:01 AM")
        );
        // 00:57 UTC -> 7:57 PM at UTC-5
        let utc_0057 = 57 * 60_000;
        assert_eq!(
            super::summary_at_offset(
                Some(1_000),
                Some(utc_0057),
                Some(&grapt_client::Outcome::Succeeded),
                -5 * 3600,
            )
            .as_deref(),
            Some("Worked for 56m 59s · 7:57 PM")
        );
        assert_eq!(
            super::summary_at_offset(
                Some(0),
                Some(1_000),
                Some(&grapt_client::Outcome::Interrupted),
                0,
            )
            .as_deref(),
            Some("Worked for 1s · interrupted 12:00 AM")
        );
    }
}
