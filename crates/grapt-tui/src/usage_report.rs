//! Totals for F4. A session's replies count once each, with the usage their
//! own footers carry; usage history across sessions arrives as day × model
//! rows. Unknown usage and unpriced calls are counted as such, never as zero.
use crate::transcript::turn_footer::CacheShare;
use chrono::NaiveDate;
use grapt_client::wire::AssistantFooter;
use std::collections::BTreeMap;

/// One reply, and whether a finished compaction came just before it.
#[derive(Clone, Copy)]
pub(crate) struct Reply<'a> {
    pub after_compaction: bool,
    pub footer: &'a AssistantFooter,
}

/// A session's replies, summed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Totals {
    pub replies: usize,
    /// Replies that reported both input and output.
    pub reported: usize,
    pub input: u64,
    pub output: u64,
    /// Cache reads and the inclusive input they were measured against.
    pub read: u64,
    pub measured_input: u64,
    pub measured: usize,
    pub no_input: usize,
    /// Replies whose provider reported more reads than input.
    pub inconsistent: usize,
    pub priced: usize,
    pub usd: f64,
}

impl Totals {
    pub(crate) fn add(&mut self, footer: &AssistantFooter) {
        self.replies += 1;
        self.input += footer.input.unwrap_or(0);
        self.output += footer.output.unwrap_or(0);
        if footer.input.is_some() && footer.output.is_some() {
            self.reported += 1;
        }
        match CacheShare::of(footer) {
            CacheShare::Measured { read, input } => {
                self.measured += 1;
                self.read += read;
                self.measured_input += input;
            }
            CacheShare::NoInput => self.no_input += 1,
            CacheShare::Inconsistent { .. } => self.inconsistent += 1,
            CacheShare::Unreported => {}
        }
        if let Some(usd) = footer
            .estimated_usd
            .filter(|usd| usd.is_finite() && *usd >= 0.0)
        {
            self.priced += 1;
            self.usd += usd;
        }
    }

    /// The share over the replies that measured one: a measured zero, no
    /// input at all, or nothing reported are different answers.
    pub(crate) fn share(&self) -> CacheShare {
        if self.measured > 0 && self.measured_input > 0 {
            CacheShare::Measured {
                read: self.read,
                input: self.measured_input,
            }
        } else if self.no_input > 0 && self.no_input + self.measured == self.replies {
            CacheShare::NoInput
        } else {
            CacheShare::Unreported
        }
    }

    pub(crate) fn cost(&self) -> String {
        cost(self.usd, self.priced as u64, self.replies as u64, "replies")
    }

    /// Input tokens not read from cache, over the measured replies.
    pub(crate) fn other_input(&self) -> u64 {
        self.measured_input.saturating_sub(self.read)
    }
}

/// `$1.42 estimated`, a labelled subtotal with its coverage such as
/// `$1.42 estimated · 19/24 calls priced`, or `Cost unavailable`.
pub(crate) fn cost(usd: f64, priced: u64, of: u64, unit: &str) -> String {
    if priced == 0 {
        return "Cost unavailable".into();
    }
    let amount = format!("{} estimated", dollars(usd));
    if priced >= of {
        amount
    } else {
        format!("{amount} · {priced}/{of} {unit} priced")
    }
}

pub(crate) fn dollars(amount: f64) -> String {
    if amount >= 1.0 {
        format!("${amount:.2}")
    } else if amount >= 0.0001 {
        format!("${amount:.4}")
    } else if amount > 0.0 {
        "<$0.0001".into()
    } else {
        "$0.00".into()
    }
}

pub(crate) fn total(replies: &[Reply<'_>]) -> Totals {
    let mut totals = Totals::default();
    for reply in replies {
        totals.add(reply.footer);
    }
    totals
}

/// One model's calls on one day, as the usage history reports them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelDay {
    /// `provider/model`.
    pub model: String,
    pub calls: u64,
    /// Calls with an estimated price; the rest are unpriced.
    pub priced: u64,
    /// Calls that reported no usage; their tokens are not in these counts.
    pub missing_usage: u64,
    pub cache_read: u64,
    /// Cache writes, when the provider prices them separately.
    pub cache_write: Option<u64>,
    /// Input that was neither read from nor written to the cache.
    pub other_input: u64,
    pub output: u64,
    /// The estimate over the priced calls, in USD.
    pub estimated_usd: f64,
}

/// Usage recorded on this device across sessions, by day and model. A day
/// present with no rows is a quiet day; a day absent was not recorded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageHistory {
    pub days: BTreeMap<NaiveDate, Vec<ModelDay>>,
    /// What the read could not see, said beside its days.
    pub coverage: Coverage,
}

/// The gaps in one usage read. Days are UTC calendar days.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Sessions the read looked at.
    pub sessions: u64,
    /// Sessions it could not read in full; no quiet day is claimed then.
    pub unreadable: u64,
    /// Calls with no recorded time, on no day.
    pub undated: u64,
    /// The read stopped at its Session bound.
    pub truncated: bool,
}

impl Coverage {
    /// Each gap, in words; empty when the read saw everything.
    pub(crate) fn gaps(&self) -> Vec<String> {
        let mut gaps = Vec::new();
        if self.unreadable > 0 {
            gaps.push(format!("{} sessions could not be read", self.unreadable));
        }
        if self.truncated {
            gaps.push(format!(
                "only the newest {} sessions were read",
                self.sessions
            ));
        }
        if self.undated > 0 {
            gaps.push(format!("{} calls have no recorded time", self.undated));
        }
        gaps
    }
}

/// Where the usage read for the open F4 hub stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Reading {
    /// None asked for since the hub last opened.
    #[default]
    Idle,
    Pending,
    Read,
    /// The service could not answer; the reason, as it said it.
    Failed(String),
}

/// What F4 reports: the shown Session's usage, and the days recorded across
/// Sessions, read afresh each time the hub opens so it never shows an
/// answer from an earlier opening as current.
#[derive(Default)]
pub struct Usage {
    pub snapshot: grapt_client::view::status::Snapshot,
    /// Usage recorded across sessions, by day and model, once a source for
    /// it is connected; F4 shows that none is rather than guessing.
    pub history: Option<UsageHistory>,
    pub reading: Reading,
}

impl Usage {
    /// Ask once for the recorded days as the hub opens, through `ask`, and
    /// forget the answer's standing once it closes. True when what the open
    /// hub shows changed.
    pub(crate) fn follow_hub<E: std::fmt::Display>(
        &mut self,
        open: bool,
        ask: impl FnOnce() -> Result<(), E>,
    ) -> bool {
        match (&self.reading, open) {
            (Reading::Idle, true) => {
                self.reading = match ask() {
                    Ok(()) => Reading::Pending,
                    Err(error) => Reading::Failed(error.to_string()),
                };
                true
            }
            (Reading::Read | Reading::Failed(_), false) => {
                self.reading = Reading::Idle;
                false
            }
            _ => false,
        }
    }

    /// A read settled: its days replace the last ones, and a failure leaves
    /// no stale days behind to pass for current ones.
    pub(crate) fn settle(&mut self, read: Result<UsageHistory, UsageReadError>) {
        match read {
            Ok(history) => {
                self.history = Some(history);
                self.reading = Reading::Read;
            }
            Err(reason) => {
                self.history = None;
                self.reading = Reading::Failed(reason.to_string());
            }
        }
    }
}

/// Why a usage read gave no days.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum UsageReadError {
    /// The service or the connection refused the read, in its own words.
    #[error("{0}")]
    Refused(String),
    #[error("the read settled without its days")]
    NoDays,
    #[error("the service sent an unreadable day: {0}")]
    UnreadableDay(String),
}

impl UsageHistory {
    /// The days a read returned. A date the service could not spell is a
    /// malformed answer, not a day to drop.
    pub(crate) fn from_wire(wire: &grapt_client::wire::UsageDays) -> Result<Self, UsageReadError> {
        let mut days = BTreeMap::new();
        for day in &wire.days {
            let date = NaiveDate::parse_from_str(&day.date, "%Y-%m-%d")
                .map_err(|_| UsageReadError::UnreadableDay(day.date.clone()))?;
            let rows = day
                .models
                .iter()
                .map(|row| ModelDay {
                    model: row.model.clone(),
                    calls: row.calls,
                    priced: row.priced,
                    missing_usage: row.missing_usage,
                    cache_read: row.cache_read,
                    cache_write: row.cache_write,
                    other_input: row.other_input,
                    output: row.output,
                    estimated_usd: row.estimated_usd,
                })
                .collect();
            days.insert(date, rows);
        }
        Ok(Self {
            days,
            coverage: Coverage {
                sessions: wire.sessions,
                unreadable: wire.unreadable,
                undated: wire.undated,
                truncated: wire.truncated,
            },
        })
    }
}

/// Day × model rows, summed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Calls {
    pub calls: u64,
    pub priced: u64,
    pub missing_usage: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub other_input: u64,
    pub output: u64,
    pub usd: f64,
}

impl Calls {
    pub(crate) fn add(&mut self, row: &ModelDay) {
        self.calls += row.calls;
        self.priced += row.priced.min(row.calls);
        self.missing_usage += row.missing_usage.min(row.calls);
        self.cache_read += row.cache_read;
        self.cache_write += row.cache_write.unwrap_or(0);
        self.other_input += row.other_input;
        self.output += row.output;
        if row.estimated_usd.is_finite() && row.estimated_usd >= 0.0 {
            self.usd += row.estimated_usd;
        }
    }

    /// All input: cache reads, cache writes and the rest.
    pub(crate) fn input(&self) -> u64 {
        self.cache_read + self.cache_write + self.other_input
    }

    pub(crate) fn share(&self) -> CacheShare {
        if self.calls == self.missing_usage {
            CacheShare::Unreported
        } else if self.input() == 0 {
            CacheShare::NoInput
        } else {
            CacheShare::Measured {
                read: self.cache_read,
                input: self.input(),
            }
        }
    }

    pub(crate) fn cost(&self) -> String {
        cost(self.usd, self.priced, self.calls, "calls")
    }
}

/// What a day in range holds: its totals, a quiet day, or no records.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Day {
    Recorded(Calls),
    Quiet,
    NoRecords,
}

impl UsageHistory {
    /// The newest recorded day: ranges end there, never at a guessed today.
    pub(crate) fn last(&self) -> Option<NaiveDate> {
        self.days.keys().next_back().copied()
    }

    pub(crate) fn day(&self, date: NaiveDate) -> Day {
        match self.days.get(&date) {
            None => Day::NoRecords,
            Some(rows) if rows.iter().all(|row| row.calls == 0) => Day::Quiet,
            Some(rows) => {
                let mut calls = Calls::default();
                rows.iter().for_each(|row| calls.add(row));
                Day::Recorded(calls)
            }
        }
    }

    /// The `count` days ending at the newest recorded one, oldest first.
    pub(crate) fn range(&self, count: u32) -> Vec<(NaiveDate, Day)> {
        let Some(last) = self.last() else {
            return Vec::new();
        };
        (0..count)
            .rev()
            .filter_map(|back| last.checked_sub_days(chrono::Days::new(u64::from(back))))
            .map(|date| (date, self.day(date)))
            .collect()
    }

    /// Each model's calls over the `count` days ending at the newest.
    pub(crate) fn models(&self, count: u32) -> BTreeMap<String, Calls> {
        let mut models = BTreeMap::<String, Calls>::new();
        for (date, _) in self.range(count) {
            for row in self.days.get(&date).into_iter().flatten() {
                models.entry(row.model.clone()).or_default().add(row);
            }
        }
        models
    }
}

/// Days in `span`, summed.
pub(crate) fn sum(span: &[(NaiveDate, Day)]) -> Calls {
    let mut total = Calls::default();
    for (_, day) in span {
        if let Day::Recorded(calls) = day {
            total.calls += calls.calls;
            total.priced += calls.priced;
            total.missing_usage += calls.missing_usage;
            total.cache_read += calls.cache_read;
            total.cache_write += calls.cache_write;
            total.other_input += calls.other_input;
            total.output += calls.output;
            total.usd += calls.usd;
        }
    }
    total
}

/// The report's sections, each a tab of the usage pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Status,
    Usage,
    Cache,
    Stats,
    Config,
}

impl Tab {
    pub(crate) const ALL: [Self; 5] = [
        Self::Status,
        Self::Usage,
        Self::Cache,
        Self::Stats,
        Self::Config,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Usage => "Usage",
            Self::Cache => "Cache",
            Self::Stats => "Stats",
            Self::Config => "Config",
        }
    }

    pub(crate) fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0)
    }

    pub(crate) fn step(self, forward: bool) -> Self {
        let next = if forward {
            (self.index() + 1) % Self::ALL.len()
        } else {
            (self.index() + Self::ALL.len() - 1) % Self::ALL.len()
        };
        Self::ALL[next]
    }
}
