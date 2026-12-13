//! Temporary AWS credentials kept per selection until shortly before they
//! expire, so each Bedrock request does not repeat the STS, SSO, container or
//! instance-metadata calls behind them.
//!
//! An entry is keyed by the region, the profile, the AWS environment and the
//! bytes of the shared `config` and `credentials` files, so an edited file or
//! a changed variable resolves afresh. Keys that never expire (static or
//! environment keys) are not kept. Concurrent requests for one selection wait
//! for a single resolution instead of each repeating it.
//!
//! A kept credential is not revoked by signing out elsewhere: role
//! credentials obtained before `aws sso logout` stay in use until five
//! minutes before their own expiry.
use super::source::{self, Context, Credentials, Failure};
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use tokio::sync::Mutex;

/// Credentials are renewed this long before their stated expiry.
const EXPIRY_SKEW_SECONDS: i64 = 5 * 60;
/// The most selections kept at once.
const MAX_ENTRIES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    region: String,
    profile: Option<String>,
    inputs: [u8; 32],
}

type Slot = Arc<Mutex<Option<Credentials>>>;

static ENTRIES: LazyLock<Mutex<BTreeMap<Key, Slot>>> = LazyLock::new(Default::default);

/// Credentials for the selection, reused while they stay valid past the skew.
pub(crate) async fn resolve(
    context: &Context<'_>,
    profile: Option<&str>,
) -> Result<Credentials, Failure> {
    // Inputs that cannot be read are not a key; resolution alone decides
    // whether it needs them (environment keys never read the shared files).
    let Ok(inputs) = source::inputs_digest(context).await else {
        return source::resolve(context, profile).await;
    };
    let key = Key {
        region: context.region.to_owned(),
        profile: profile.map(str::to_owned),
        inputs,
    };
    let now = context.now_millis.div_euclid(1_000);
    let slot = {
        let mut entries = ENTRIES.lock().await;
        if !entries.contains_key(&key) && entries.len() >= MAX_ENTRIES {
            evict(&mut entries, now);
        }
        Arc::clone(entries.entry(key).or_default())
    };
    let mut held = slot.lock().await;
    if let Some(credentials) = held.as_ref().filter(|held| usable(held, now)) {
        return Ok(credentials.clone());
    }
    *held = None;
    let resolved = source::resolve(context, profile).await?;
    if usable(&resolved, now) {
        *held = Some(resolved.clone());
    }
    Ok(resolved)
}

fn usable(credentials: &Credentials, now: i64) -> bool {
    credentials
        .expires_at
        .is_some_and(|expires_at| expires_at.saturating_sub(EXPIRY_SKEW_SECONDS) > now)
}

/// Drop entries no request is using and whose credentials are spent; if all
/// are still valid, drop the idle ones. In-use entries always stay.
fn evict(entries: &mut BTreeMap<Key, Slot>, now: i64) {
    let idle = |slot: &Slot| Arc::strong_count(slot) == 1;
    entries.retain(|_, slot| {
        !idle(slot)
            || slot
                .try_lock()
                .is_ok_and(|held| held.as_ref().is_some_and(|held| usable(held, now)))
    });
    if entries.len() >= MAX_ENTRIES {
        entries.retain(|_, slot| !idle(slot));
    }
}
