//! What this store itself records about each ChatGPT connection's current
//! sign-in: when it was published, and which models a later refresh of its
//! own listing retired.
//!
//! Only a [`Store`] writes this record, under its lock. A model listing,
//! whether fetched, imported or written by an earlier build, never supplies
//! either fact. Each entry is bound to the account and credential version it
//! was recorded for, so a reconnect, another build's sign-in or a copied
//! profile reads as no record at all, and nothing recovers across it.
use super::{install, invalid, AuthMethod, Connection, Connections, Family, Store};
use grapt_login::profile_security;
use grapt_types::{AccountId, CredentialVersion, ProviderId, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
};

/// The store-owned sign-in record, beside `connections.json`.
pub const SIGN_INS: &str = "connection-sign-ins.json";
const SCHEMA: &str = "grapt.connection-sign-ins.v1";
const CAP: usize = 256 * 1024;
/// The most retired models one sign-in keeps.
pub const RETIRED_CAP: usize = 256;

/// One connection's current sign-in, as this store recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    /// When the sign-in was published and live, in milliseconds. Taken after
    /// publication, so anything that began before it, or in the same
    /// millisecond, may have begun under the previous sign-in.
    pub signed_in_at_ms: i64,
    /// Models an earlier listing of this same sign-in offered and a later
    /// in-place refresh no longer did.
    pub retired: BTreeSet<String>,
}

/// Every recorded sign-in, read once.
#[derive(Debug, Default)]
pub struct SignIns(BTreeMap<String, Entry>);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: String,
    connections: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    account: String,
    credential_version: String,
    signed_in_at_ms: i64,
    #[serde(default)]
    retired_models: BTreeSet<String>,
}

impl Entry {
    fn binds(&self, account: &AccountId, version: &CredentialVersion) -> bool {
        self.account == account.as_str() && self.credential_version == version.as_str()
    }
}

impl SignIns {
    /// The profile's record. A missing, unreadable or malformed record reads
    /// as empty: no connection then recovers any model.
    pub fn read(profile: &Path) -> Self {
        profile_security::read_owner_only_file(&profile.join(SIGN_INS), CAP)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Document>(&bytes).ok())
            .filter(|document| document.schema == SCHEMA)
            .map(|document| Self(document.connections))
            .unwrap_or_default()
    }

    fn check_unowned(records: &Connections) -> io::Result<()> {
        if records.owns_file(SIGN_INS) || records.owns_file(&format!(".{SIGN_INS}.new")) {
            return Err(invalid(
                "sign-in record path is owned by an existing connection",
            ));
        }
        Ok(())
    }

    fn load_for_mutation(root: &Path, records: &Connections) -> io::Result<Self> {
        Self::check_unowned(records)?;
        match profile_security::read_owner_only_file(&root.join(SIGN_INS), CAP) {
            Ok(bytes) => {
                let document: Document = serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("connection sign-in record is unreadable"))?;
                if document.schema != SCHEMA {
                    return Err(invalid("connection sign-in record has an unknown schema"));
                }
                Ok(Self(document.connections))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    /// `connection`'s current sign-in, only when it was recorded for this
    /// same account and credential version.
    pub fn current(
        &self,
        connection: &ProviderId,
        account: &AccountId,
        version: &CredentialVersion,
    ) -> Option<SignIn> {
        self.0
            .get(connection.as_str())
            .filter(|entry| entry.binds(account, version))
            .map(|entry| SignIn {
                signed_in_at_ms: entry.signed_in_at_ms,
                retired: entry.retired_models.clone(),
            })
    }

    fn bound(&self, connection: &Connection) -> Option<&Entry> {
        self.0
            .get(connection.id.as_str())
            .filter(|entry| entry.binds(&connection.account, &connection.credential_version))
    }

    fn write(mut self, root: &Path, records: &Connections) -> io::Result<()> {
        Self::check_unowned(records)?;
        // Only connections that still exist keep a record.
        self.0.retain(|id, _| {
            records
                .connections
                .iter()
                .any(|record| record.id.as_str() == id)
        });
        let bytes = serde_json::to_vec(&Document {
            schema: SCHEMA.to_owned(),
            connections: self.0,
        })
        .map_err(|_| invalid("invalid connection sign-in record"))?;
        if bytes.len() > CAP {
            return Err(invalid("connection sign-in record exceeds its bound"));
        }
        install::discard(root, &format!(".{SIGN_INS}.new"), CAP)?;
        profile_security::replace_private_file(root, SIGN_INS, &bytes)?;
        install::sync_directory(root)
    }
}

impl Store {
    /// Record that `connection` was signed in at `now`, retiring nothing yet.
    /// Call only once its new sign-in is published and live, still holding
    /// this store, with a clock read taken then: a conversation that began no
    /// later than `now` may have begun under the previous sign-in.
    pub fn record_sign_in(&mut self, connection: &ProviderId, now: Timestamp) -> io::Result<()> {
        let records = self
            .load()?
            .ok_or_else(|| invalid("connection metadata is absent"))?;
        let record = records
            .connections
            .iter()
            .find(|record| &record.id == connection)
            .filter(|record| {
                record.family == Family::ChatgptCodex && record.method == AuthMethod::OauthDevice
            })
            .ok_or_else(|| invalid("signed-in connection is not a ChatGPT sign-in"))?;
        let mut recorded = SignIns::load_for_mutation(&self.root, &records)?;
        recorded.0.insert(
            connection.as_str().to_owned(),
            Entry {
                account: record.account.as_str().to_owned(),
                credential_version: record.credential_version.as_str().to_owned(),
                signed_in_at_ms: now.as_millis(),
                retired_models: BTreeSet::new(),
            },
        );
        recorded.write(&self.root, &records)
    }

    /// Drop `connection`'s record, so none of its models recovers until it is
    /// signed in again through the application.
    pub fn forget_sign_in(&mut self, connection: &ProviderId) -> io::Result<()> {
        let Some(records) = self.load()? else {
            return Ok(());
        };
        if SignIns::check_unowned(&records).is_err() {
            return Ok(());
        }
        let mut recorded = SignIns::load_for_mutation(&self.root, &records)?;
        if recorded.0.remove(connection.as_str()).is_none() {
            return Ok(());
        }
        recorded.write(&self.root, &records)
    }

    /// After an in-place refresh of `connection`'s listing: the models its
    /// previous listing offered, or this sign-in had already retired, that
    /// the stored `listing` no longer offers. Only the `models` rows count;
    /// whatever else either listing carries is never read. A connection with
    /// no record for its current sign-in gains none.
    pub(super) fn retire_models(
        &mut self,
        connection: &Connection,
        previous: Option<&[u8]>,
        listing: &[u8],
    ) -> io::Result<()> {
        let records = self
            .load()?
            .ok_or_else(|| invalid("connection metadata is absent"))?;
        let mut recorded = SignIns::load_for_mutation(&self.root, &records)?;
        let Some(entry) = recorded.bound(connection).cloned() else {
            return Ok(());
        };
        let offered: BTreeSet<String> = offered_slugs(Some(listing)).collect();
        let mut retired: BTreeSet<String> = entry
            .retired_models
            .iter()
            .cloned()
            .chain(offered_slugs(previous))
            .filter(|slug| !offered.contains(slug))
            .collect();
        while retired.len() > RETIRED_CAP {
            retired.pop_last();
        }
        if retired == entry.retired_models {
            return Ok(());
        }
        recorded.0.insert(
            connection.id.as_str().to_owned(),
            Entry {
                retired_models: retired,
                ..entry
            },
        );
        recorded.write(&self.root, &records)
    }
}

/// The slugs a stored listing's `models` rows offer.
fn offered_slugs(listing: Option<&[u8]>) -> impl Iterator<Item = String> {
    listing
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .and_then(|listing| match listing.get("models") {
            Some(Value::Array(rows)) => Some(rows.clone()),
            _ => None,
        })
        .into_iter()
        .flatten()
        .filter_map(|row| row.get("slug").and_then(Value::as_str).map(str::to_owned))
}
