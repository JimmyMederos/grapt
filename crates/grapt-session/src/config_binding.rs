//! Audited per-Session configuration selection, without storing credentials.
#[derive(Debug, thiserror::Error)]
pub enum ConfigBindingError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Write(#[from] grapt_store::WriteError),
    #[error("{0}")]
    Session(#[from] crate::SessionStoreError),
    #[error("{0}")]
    Identity(#[from] grapt_types::IdError),
    #[error("{0}")]
    MailIdentity(#[from] grapt_types::remote_mail::IdentityError),
    #[error("Session config binding cannot be read")]
    Read(#[source] rusqlite::Error),
    #[error("Session config binding is corrupt")]
    Decode(#[source] serde_json::Error),
    #[error("Session config binding cannot be encoded")]
    Encode(#[source] serde_json::Error),
    #[error("Session config binding exceeds its identity or path bound")]
    BindingBound,
    #[error("Session config binding version is unsupported")]
    UnsupportedVersion,
    #[error("Session config binding exceeds its byte bound")]
    ReadBound,
    #[error("Session config binding identity differs")]
    IdentityMismatch,
    #[error("Session config sequence is negative")]
    NegativeSequence,
    #[error("Session config version refused")]
    VersionRefused,
    #[error("Session config event identity repeated")]
    DuplicateEvent,
}

use grapt_store::{AggregateId, AppendInput, Appended, EventStore};
use grapt_types::remote_mail::{SourcePrincipalId, SourceProjectId};
use grapt_types::{DeterministicAuthorities, EventId, EventVersion, SessionId};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawBinding", into = "RawBinding")]
pub struct ConfigBinding {
    pub path: String,
    pub project: SourceProjectId,
    pub agent: SourcePrincipalId,
}
#[derive(Serialize, Deserialize)]
struct RawBinding {
    path: String,
    project: String,
    agent: String,
}
impl TryFrom<RawBinding> for ConfigBinding {
    type Error = ConfigBindingError;
    fn try_from(raw: RawBinding) -> Result<Self, Self::Error> {
        let binding = Self {
            path: raw.path,
            project: SourceProjectId::try_new(raw.project)?,
            agent: SourcePrincipalId::try_new(raw.agent)?,
        };
        binding.validate()?;
        Ok(binding)
    }
}
impl From<ConfigBinding> for RawBinding {
    fn from(binding: ConfigBinding) -> Self {
        Self {
            path: binding.path,
            project: binding.project.as_str().into(),
            agent: binding.agent.as_str().into(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub binding: ConfigBinding,
    pub sequence: u64,
}
impl ConfigBinding {
    fn validate(&self) -> Result<(), ConfigBindingError> {
        if self.path.is_empty()
            || self.path.len() > 4096
            || self.path.chars().any(char::is_control)
            || ![grapt_types::Platform::Posix, grapt_types::Platform::Windows]
                .into_iter()
                .any(|platform| grapt_types::LocationRef::on(platform, &self.path, None).is_ok())
            || [self.project.as_str(), self.agent.as_str()]
                .iter()
                .any(|value| {
                    value.is_empty() || value.len() > 256 || value.chars().any(char::is_control)
                })
        {
            return Err(ConfigBindingError::BindingBound);
        }
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
struct Data {
    #[serde(rename = "sessionID")]
    session: String,
    binding: ConfigBinding,
}

pub fn read(
    connection: &Connection,
    session: &SessionId,
) -> Result<Option<Selection>, ConfigBindingError> {
    let row: Option<(String, Option<String>, i64)> = connection
        .query_row(
            "SELECT type, CASE WHEN length(CAST(data AS BLOB)) <= 32768 THEN data END, seq
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
         AND type GLOB 'session.config.bound.*' ORDER BY +seq DESC LIMIT 1",
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(ConfigBindingError::Read)?;
    let Some((kind, raw, sequence)) = row else {
        return Ok(None);
    };
    if kind != "session.config.bound.1" {
        return Err(ConfigBindingError::UnsupportedVersion);
    }
    let data: Data = serde_json::from_str(&raw.ok_or(ConfigBindingError::ReadBound)?)
        .map_err(ConfigBindingError::Decode)?;
    if data.session != session.as_str() {
        return Err(ConfigBindingError::IdentityMismatch);
    }
    data.binding.validate()?;
    Ok(Some(Selection {
        binding: data.binding,
        sequence: u64::try_from(sequence).map_err(|_| ConfigBindingError::NegativeSequence)?,
    }))
}

/// Each accepted replacement is a fenced event, retaining the prior audit row.
pub fn bind(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    binding: ConfigBinding,
) -> Result<(), ConfigBindingError> {
    binding.validate()?;
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let tx = store.governed_transaction()?;
    crate::SessionStore::new(&tx).record(session)?;
    let event: EventId = format!("evt_{}", authorities.mint().as_str()).parse()?;
    let data = serde_json::to_value(Data {
        session: session.as_str().into(),
        binding,
    })
    .map_err(ConfigBindingError::Encode)?;
    let appended = EventStore::append_within(
        &tx,
        AppendInput {
            id: &event,
            aggregate,
            writer,
            kind_name: "session.config.bound",
            version: EventVersion::new(1).ok_or(ConfigBindingError::VersionRefused)?,
            created_ms: authorities.now().as_millis(),
            data: &data,
        },
        &mut [],
    )?;
    if !matches!(appended, Appended::Committed { .. }) {
        return Err(ConfigBindingError::DuplicateEvent);
    }
    tx.commit()?.discard();
    Ok(())
}
