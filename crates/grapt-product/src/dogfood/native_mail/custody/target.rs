//! The bounded connection registry owns one authenticated target per seat scope.
use super::*;
use grapt_store::gateway::GatewayError;

/// Why a target was not selected. Only `Refused` proves nothing committed,
/// so only it lets the caller drop the owner it just registered.
#[derive(Debug)]
pub(super) enum TargetFailure {
    Refused(String),
    /// The commit may have landed: the owner stays registered, unselected,
    /// and the next plan selects it again.
    Unconfirmed(String),
}

impl From<&str> for TargetFailure {
    fn from(cause: &str) -> Self {
        Self::Refused(cause.to_owned())
    }
}

impl From<TargetFailure> for String {
    fn from(failure: TargetFailure) -> Self {
        match failure {
            TargetFailure::Refused(cause) | TargetFailure::Unconfirmed(cause) => cause,
        }
    }
}

impl NativeMailOwners {
    pub(super) fn select_target(
        &self,
        owners: &BTreeMap<SessionId, Arc<Owner>>,
        session: &SessionId,
        owner: &Arc<Owner>,
        binding: (RemoteMailboxScope, String, Arc<Secret<String>>),
    ) -> Result<(), TargetFailure> {
        let (scope, raw, capability) = binding;
        let fingerprint = MailBindingExpectation::new(
            InstructionKey::new("stateengine-identity").ok_or("native identity key")?,
            raw,
        )
        .map_err(|_| "native target binding is unavailable")?
        .fingerprint();
        // Obtain every fallible bookkeeping guard before the durable commit.
        let mut current_scope = owner
            .target_scope
            .lock()
            .map_err(|_| "native target scope unavailable")?;
        let mut superseded = Vec::new();
        for (old_session, old) in owners.iter() {
            if old_session != session
                && !old.superseded.load(Ordering::SeqCst)
                && old
                    .target_scope
                    .lock()
                    .map_err(|_| "native target scope unavailable")?
                    .as_ref()
                    == Some(&scope)
            {
                superseded.push(old_session.clone());
            }
        }
        let event: EventId = format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(|_| "native target event identity")?;
        let created_ms = self.clock.now().as_millis();
        let custody = self.custody.clone();
        let target = session.clone();
        let revoked = superseded.clone();
        let selected = event.clone();
        // Inbox then custody, the service's order: custody is checked and
        // the revoked capabilities dropped under the same exclusive commit.
        let committed = crate::dogfood::read_projection::blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                let mut custody = custody
                    .lock()
                    .map_err(|_| "native target capability unavailable")?;
                if !custody.native_principals.contains_key(&target) {
                    return Ok(false);
                }
                if custody
                    .values
                    .get(&target)
                    .is_none_or(|current| !Arc::ptr_eq(current, &capability))
                {
                    return Err("native target capability changed");
                }
                inbox
                    .select_native_mail_target(
                        &target,
                        &revoked,
                        &fingerprint,
                        &selected,
                        created_ms,
                    )
                    .map_err(|_| "native target transition refused")?;
                for old_session in &revoked {
                    custody.remove(old_session);
                }
                Ok(true)
            })
        })
        .or_else(|error| self.reconcile_selection(&error, session, &event, superseded.clone()))??;
        if !committed {
            return Ok(());
        }
        *current_scope = Some(scope);
        owner.superseded.store(false, Ordering::SeqCst);
        owner.selection_unconfirmed.store(false, Ordering::SeqCst);
        owner.target_registered.store(true, Ordering::SeqCst);
        for old_session in superseded {
            if let Some(old) = owners.get(&old_session) {
                // Revocation is already committed. Cleanup cannot undo the
                // new target or prevent its registry metadata being recorded.
                self.retire_owner(old);
            }
        }
        Ok(())
    }

    /// Answer a selection whose outcome is unknown in one writer turn:
    /// whether this exact transition committed, whatever came after it, and
    /// which revoked targets nothing has reprovisioned since. Only those lose
    /// their capability; an unreadable answer stays unconfirmed.
    pub(super) fn reconcile_selection(
        &self,
        error: &GatewayError,
        session: &SessionId,
        event: &EventId,
        superseded: Vec<SessionId>,
    ) -> Result<Result<bool, &'static str>, TargetFailure> {
        if error.nothing_committed() {
            return Err("native target inbox unavailable".into());
        }
        let (session, event, custody) = (session.clone(), event.clone(), self.custody.clone());
        let recorded = crate::dogfood::read_projection::blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                if !inbox
                    .native_mail_transition_recorded(&session, &event)
                    .ok()?
                {
                    return Some(false);
                }
                // Inbox, then custody: the service's order. A reprovision
                // appends its own state under the inbox before its custody put.
                let mut custody = custody.lock().ok()?;
                for old in &superseded {
                    if inbox.native_mail_still_revoked_by(old, &event).ok()? {
                        custody.remove(old);
                    }
                }
                Some(true)
            })
        });
        match recorded {
            Ok(Some(true)) => Ok(Ok(true)),
            Ok(Some(false)) => Err("native target transition refused".into()),
            Ok(None) | Err(_) => Err(TargetFailure::Unconfirmed(
                "native target selection is unconfirmed; retry the binding".into(),
            )),
        }
    }
}

impl Owner {
    /// Retirement does not depend on a usable old revision or retry timer.
    pub(super) async fn retire_if_superseded(&self) -> bool {
        if !self.superseded.load(Ordering::SeqCst) {
            return false;
        }
        let mut context = self.context.clone().lock_owned().await;
        if context.owns_runtime() && !context.close_pending {
            context.close_pending = true;
            self.changed.notify_one();
        }
        true
    }
}
