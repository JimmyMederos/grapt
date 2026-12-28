//! What a Session's configured MCP servers publish to a model.
//!
//! Split out of `execution.rs` under the workspace god-file ceiling. It sits
//! beside `registry_location` deliberately: publication and dispatch must key
//! the registry identically, and keeping the derivation next to its only
//! non-dispatch caller is what makes a divergence visible.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use grapt_session::notice::Unavailable;
use grapt_types::SessionId;

use super::{registry_location, LiveExecutor};
use crate::application::{connections, session_config};
use crate::tools;
use grapt_extensions::mcp;

#[derive(Debug, thiserror::Error)]
enum CapabilityReadError {
    #[error("{0}")]
    Revision(String),
    #[error("capability custody is poisoned")]
    Poisoned,
}

/// The notice prefixes before a source refusal; each fits
/// grapt_extensions::NOTICE_PREFIX_BYTES, so the refusal is never cut.
const PLUGINS_REFUSED: &str = "they could not be refreshed: ";
const CONFIG_UNREADABLE: &str = "it could not be read: ";
const CONFIG_REFUSED: &str = "it was refused: ";

#[derive(Debug)]
pub(crate) struct PublicationLedger {
    refusals: Mutex<HashMap<SessionId, String>>,
}

impl PublicationLedger {
    pub(crate) fn new() -> Self {
        Self {
            refusals: Mutex::new(HashMap::new()),
        }
    }
    pub(crate) fn refuse(&self, session: SessionId, reason: String) {
        let mut refusals = match self.refusals.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if refusals.contains_key(&session) || refusals.len() < super::MAX_PUBLICATION_REFUSALS {
            refusals.entry(session).or_insert(reason);
        }
    }
    pub(crate) fn take(&self, session: &SessionId) -> Option<String> {
        match self.refusals.lock() {
            Ok(mut guard) => guard.remove(session),
            Err(poisoned) => poisoned.into_inner().remove(session),
        }
    }
}

impl LiveExecutor {
    pub(crate) fn invalidate_config(&self, session: &SessionId) {
        self.published.clear(session);
    }
    /// Publish healthy servers after a bounded wait for discovery.
    /// Individual failures appear in connection status. An unreadable
    /// configuration yields no tools. Only current routes authorize calls,
    /// even when the Session journal retains older definitions.
    ///
    /// Returns the MCP sources this turn cannot use, each with a
    /// product-authored reason, or `None` when that could not be read at all.
    pub(super) async fn refresh_published_tools(
        &self,
        session: &SessionId,
    ) -> Option<Vec<Unavailable>> {
        if self.location.ephemeral {
            // Never ensure MCP or refresh a plugin generation in this mode.
            // Configuration errors also refuse open_chain at its preflight.
            self.published.clear(session);
            return self.location.preflight(session).err().map(|reason| {
                vec![Unavailable::new(
                    "ephemeral integrations",
                    &reason.to_string(),
                )]
            });
        }
        let owner = session.clone();
        let revision = self
            .location
            .access
            .read(move |inbox| {
                session_config::revision(inbox, &owner)
                    .map_err(|error| CapabilityReadError::Revision(error.to_string()))
            })
            .await
            .ok();
        let Some(revision) = revision else {
            return Some(vec![Unavailable::new(
                "MCP configuration",
                "Session config cannot be read",
            )]);
        };
        // A plugin refresh that fails, or a plugin left out of the running
        // generation, is named; MCP discovery below goes on either way.
        let mut plugins = Vec::new();
        if let Err(refusal) = self.plugins.refresh().await {
            plugins.push(Unavailable::new(
                "plugins",
                &format!("{PLUGINS_REFUSED}{refusal}"),
            ));
        }
        plugins.extend(self.plugins.skipped().iter().map(|skipped| {
            Unavailable::new(&format!("plugin {}", skipped.target), &skipped.reason)
        }));
        let (published, unavailable) = self.published_tools_for(session, revision).await;
        // An unreadable MCP state stays unknown: plugins alone cannot say
        // every other source is usable.
        let unavailable = unavailable.map(|mut sources| {
            sources.extend(plugins);
            sources
        });
        let (owner, snapshots, published) =
            (session.clone(), self.published.clone(), Arc::new(published));
        let accepted = session_config::publish_current(
            &self.location.access.gateway(),
            session,
            revision,
            move || snapshots.set(&owner, published),
        )
        .await;
        if let Err(reason) = accepted {
            return Some(vec![Unavailable::new(
                "MCP configuration",
                &reason.to_string(),
            )]);
        }
        unavailable
    }

    async fn published_tools_for(
        &self,
        session: &SessionId,
        revision: session_config::Revision,
    ) -> (mcp::PublishedTools, Option<Vec<Unavailable>>) {
        // Everything that reads configuration is done and DROPPED before the
        // await. `with_status` may start a child process, so this future
        // crosses threads, and holding a session record or a config source
        // across that point would make it unable to.
        let roots_revision = match self.mcp.roots_revision() {
            Ok(revision) => revision,
            Err(reason) => {
                return refused(Some(vec![Unavailable::new(
                    "MCP roots",
                    &reason.to_string(),
                )]))
            }
        };
        let Ok(record) = self.location.access.record(session).await else {
            return refused(None);
        };
        let continuity = continuity_pairing(
            &self.location.access,
            Arc::clone(&self.location.governance.session_capabilities),
            session,
            revision,
        )
        .await;
        let Some((required_continuity, producer)) = continuity else {
            return refused(None);
        };
        let directory = registry_location(&record.placement);
        let (
            connections::McpSnapshot {
                declared,
                bundled_stateengine,
                roots,
                codemode_servers,
                blocked,
                ..
            },
            invalid,
        ) = match self.read_snapshot(session, &directory, revision) {
            Ok(read) => read,
            Err(source) => return refused(Some(vec![source])),
        };
        let location = revision.location(&self.mcp, session, &directory);
        if let Err(reason) = self
            .mcp
            .configure_roots(&location, &roots, &declared, roots_revision)
            .await
        {
            return refused(Some(vec![Unavailable::new(
                "MCP roots",
                &reason.to_string(),
            )]));
        }
        let project = |entries: &BTreeMap<String, mcp::ServerEntry>, pending: &[String]| {
            project_catalog(
                entries,
                pending,
                required_continuity,
                bundled_stateengine.as_ref(),
            )
        };
        let (mut published, mut unavailable) = if required_continuity {
            self.mcp
                .with_continuity_status_at(
                    &location,
                    &directory,
                    &declared,
                    producer.as_ref(),
                    |status| project(status, status.pending),
                )
                .await
        } else {
            self.mcp
                .with_tool_catalog_at(&location, &directory, &declared, false, None, project)
                .await
        };
        published.codemode_servers = codemode_servers;
        published.refresh_failed |=
            published.routes.is_empty() && (!invalid.is_empty() || !blocked.is_empty());
        unavailable.extend(invalid);
        unavailable.extend(
            blocked
                .iter()
                .map(|name| Unavailable::new(name, connections::PROJECT_LOCAL_BLOCKED)),
        );
        published.blocked_servers = blocked;
        if self.plugins.contribute_tools(&mut published).is_err() {
            return refused(Some(unavailable));
        }
        (published, Some(unavailable))
    }

    /// Read the Session's MCP declarations for one registry directory, with
    /// each server whose own declaration refused, or the source that refused
    /// as a whole, worded for the Session's unavailable notice.
    fn read_snapshot(
        &self,
        session: &SessionId,
        directory: &str,
        revision: session_config::Revision,
    ) -> Result<(connections::McpSnapshot, Vec<Unavailable>), Unavailable> {
        // A source that cannot be read refuses, as every other reader
        // does: publishing nothing silently looked like no MCP at all.
        // The binding is read on the writer: a held reader pool must not
        // fail the turn's MCP refresh.
        let gateway = self.location.access.gateway();
        let sources = crate::application::read_projection::blocking(|| {
            if session_config::revision_via_writer(&gateway, session)? != revision {
                return Err(session_config::SessionConfigError::ChangedDuringPublication);
            }
            session_config::sources_with(
                || session_config::current_via_writer(&gateway, session),
                session,
                &self.location.service_root,
                Path::new(directory),
            )
        })
        .map_err(|refusal| {
            Unavailable::new(
                "MCP configuration",
                &format!("{CONFIG_UNREADABLE}{refusal}"),
            )
        })?;
        // The refusal is this product's own wording, which names config
        // keys and server names but never a configured value.
        let (snapshot, invalid) =
            connections::McpSnapshot::read_with(&sources, directory, revision.resolver(&self.mcp))
                .map_err(|refusal| {
                    Unavailable::new("MCP configuration", &format!("{CONFIG_REFUSED}{refusal}"))
                })?;
        let invalid = invalid
            .into_iter()
            .map(|server| {
                Unavailable::new(&server.name, &format!("{CONFIG_REFUSED}{}", server.refusal))
            })
            .collect();
        Ok((snapshot, invalid))
    }
}

/// Publishing a healthy sibling is a successful refresh even if another
/// server is still starting or relisting. A settled empty catalog also counts.
pub(crate) fn project_catalog(
    entries: &BTreeMap<String, mcp::ServerEntry>,
    pending: &[String],
    required_continuity: bool,
    bundled_stateengine: Option<&mcp::Declaration>,
) -> (mcp::PublishedTools, Vec<Unavailable>) {
    let mut published = mcp::tool_definitions_for_session(
        entries,
        tools::BUILTIN_TOOL_NAMES,
        required_continuity,
        bundled_stateengine,
    );
    let mut unavailable = Vec::new();
    let mut settled = !published.routes.is_empty();
    for (name, entry) in entries {
        if pending.contains(name) {
            continue;
        }
        if let Some(reason) = entry.unavailable_reason() {
            unavailable.push(Unavailable::new(name, &reason));
        } else if matches!(entry, mcp::ServerEntry::Live(_)) {
            settled = true;
        }
    }
    unavailable.extend(
        pending
            .iter()
            .map(|name| Unavailable::new(name, "MCP discovery has not completed")),
    );
    published.refresh_failed = !settled && !unavailable.is_empty();
    (published, unavailable)
}

/// A refresh that publishes no tools, with the sources it could name as
/// unavailable, or `None` when that could not be read at all.
fn refused(
    unavailable: Option<Vec<Unavailable>>,
) -> (mcp::PublishedTools, Option<Vec<Unavailable>>) {
    (
        mcp::PublishedTools {
            refresh_failed: true,
            ..Default::default()
        },
        unavailable,
    )
}

#[cfg(test)]
mod tests {
    //! WHAT THESE CANNOT WITNESS, said plainly rather than left implied.
    //!
    //! The original defect was at the DISPATCH CALL SITE, which derived its own
    //! key instead of calling this helper. A mutation there -- restoring
    //! `fs::canonicalize` around `record.placement.directory()` in
    //! `execution.rs` -- reintroduces the exact failure and passes everything
    //! below, because these call the helper directly.
    //!
    //! Closing that seam needs publication and dispatch observed together
    //! against one running product, which is the live journey. This note exists
    //! so the helper test is not mistaken for the whole regression witness.

    use super::registry_location;

    /// THE REGISTRY KEY IS THE PLACEMENT DIRECTORY, UNMODIFIED.
    ///
    /// Dispatch used to canonicalize it while publication did not, so on
    /// Windows the two keys were `E:/project` and `\?\E:\project` and an
    /// approved MCP call could never find its connection. This pins the
    /// property that was violated: the key is carried through, not resolved.
    ///
    /// A test that handed one identical key to both sides could not have
    /// caught that, which is why this asserts against the SPELLING rather than
    /// comparing two callers.
    #[test]
    fn the_registry_key_is_the_placement_directory_unmodified() {
        // A spelling GUARANTEED to differ from its canonical form on every
        // platform: a trailing `/.` names the same directory and is not what
        // `canonicalize` returns anywhere. The first version of this witness
        // only compared against the canonical form WHEN it happened to differ,
        // so on a host where the temp path is already canonical it asserted
        // nothing about the property it exists to pin.
        let temp = std::env::temp_dir();
        let given = format!("{}/.", temp.to_string_lossy().replace('\\', "/"));
        let placement = match grapt_types::LocationRef::new(&given, None) {
            Ok(placement) => placement,
            Err(error) => panic!("the witness needs a usable location: {error}"),
        };

        assert_eq!(
            registry_location(&placement),
            given,
            "the registry key must be the directory as given"
        );

        let canonical = match std::fs::canonicalize(&given) {
            Ok(canonical) => canonical.to_string_lossy().into_owned(),
            Err(error) => panic!("the temp directory must resolve: {error}"),
        };
        assert_ne!(
            canonical, given,
            "this witness needs a spelling that differs from its canonical form"
        );
        assert_ne!(
            registry_location(&placement),
            canonical,
            "the key must not be the canonical form: that is the defect"
        );
    }
}

/// The MCP catalog each running Session planned against, keyed BY SESSION.
///
/// The planning seam is synchronous and belongs to `grapt-runtime`, while
/// reading the registry may START a server and is not. So the snapshot is
/// taken in the async run that precedes planning and read at plan time.
///
/// It is keyed by Session because executions run CONCURRENTLY — the prompt
/// driver spawns jobs and up to `MAX_ACTIVE_EXECUTIONS` may be live at once.
/// A single latest-wins slot would let one Session publish its catalog, a
/// second overwrite it, and the first then plan against the second's tools:
/// a model offered a server the user never configured for that project, and a
/// call bound to the wrong authority. Cloning the Arc afterwards would only
/// hold the wrong catalog steady.
///
/// One snapshot per Session for the life of its execution is also what keeps
/// a model's attempts consistent: a catalog that changed between a first and
/// second attempt would let it call a tool it was never shown.
#[derive(Debug, Clone, Default)]
pub(super) struct PublishedSnapshots(Arc<Mutex<BTreeMap<SessionId, Arc<mcp::PublishedTools>>>>);

impl PublishedSnapshots {
    pub(super) fn set(&self, session: &SessionId, published: Arc<mcp::PublishedTools>) {
        let mut slots = match self.0.lock() {
            Ok(slots) => slots,
            Err(poisoned) => poisoned.into_inner(),
        };
        slots.insert(session.clone(), published);
    }

    /// The catalog this Session planned against. A Session with no snapshot
    /// publishes NO tools rather than borrowing another's.
    pub(super) fn get(&self, session: &SessionId) -> Arc<mcp::PublishedTools> {
        let slots = match self.0.lock() {
            Ok(slots) => slots,
            Err(poisoned) => poisoned.into_inner(),
        };
        slots
            .get(session)
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::new(mcp::PublishedTools::default()))
    }

    pub(super) fn clear(&self, session: &SessionId) {
        let mut slots = match self.0.lock() {
            Ok(slots) => slots,
            Err(poisoned) => poisoned.into_inner(),
        };
        slots.remove(session);
    }
}

/// Removes a Session's snapshot however its execution ends, including a panic
/// or an early return. A snapshot outliving its execution is a catalog a later
/// run could inherit without having taken it.
#[derive(Debug)]
pub(super) struct PublishedSnapshotGuard {
    pub(super) snapshots: PublishedSnapshots,
    pub(super) session: SessionId,
}

impl Drop for PublishedSnapshotGuard {
    fn drop(&mut self) {
        self.snapshots.clear(&self.session);
    }
}

#[cfg(test)]
mod prefix_tests {
    /// Every notice prefix before a source refusal fits the budget the
    /// shared reader leaves it, so a notice never cuts the refusal.
    #[test]
    fn every_refusal_prefix_fits_the_reader_budget() {
        for prefix in [
            super::PLUGINS_REFUSED,
            super::CONFIG_UNREADABLE,
            super::CONFIG_REFUSED,
        ] {
            assert!(
                prefix.len() <= grapt_extensions::NOTICE_PREFIX_BYTES,
                "{prefix:?}"
            );
        }
    }
}

/// Whether the Session requires continuity, with its live producer token,
/// read in ONE writer job. Provisioning replaces the identity binding and the
/// token together while it holds the writer, so the pair is never an old
/// requirement with a new token, whether or not a config path is selected.
/// `None` when the config moved since `revision` or either half is unreadable.
pub(super) async fn continuity_pairing(
    access: &super::InboxAccess,
    custody: Arc<std::sync::Mutex<crate::application::session_capabilities::SessionCapabilities>>,
    session: &SessionId,
    revision: session_config::Revision,
) -> Option<(bool, Option<Arc<std::sync::atomic::AtomicBool>>)> {
    let session = session.clone();
    access
        .read::<_, CapabilityReadError>(move |inbox| {
            if session_config::revision(inbox, &session)
                .map_err(|error| CapabilityReadError::Revision(error.to_string()))?
                != revision
            {
                return Ok(None);
            }
            let Ok(required) = crate::application::stateengine_resume::is_required(inbox, &session)
            else {
                return Ok(None);
            };
            let custody = custody.lock().map_err(|_| CapabilityReadError::Poisoned)?;
            Ok(Some((
                required,
                custody.producer_bindings.get(&session).cloned(),
            )))
        })
        .await
        .ok()
        .flatten()
}
