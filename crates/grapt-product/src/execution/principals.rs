//! Authenticated prompt custody: the principal, agent and start
//! acknowledgement of each Session's live prompt, held until its run ends.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use grapt_api::SealedPrincipal;
use grapt_types::{AgentId, ExecutionId, MessageId, SessionId};

use super::{ExecutionRefusal, LiveExecutor};

const MAX_LIVE_PROMPT_PRINCIPALS: usize = 64;

#[derive(Debug, Clone)]
pub(super) struct PromptPrincipal {
    pub(super) started: crate::execution_started::Started,
    pub(super) execution: ExecutionId,
    pub(super) input: MessageId,
    pub(super) external_notice:
        Option<crate::stateengine::native_notice_fence::ExternalNoticeFence>,
    pub(super) spend_scope: grapt_runtime::SpendBudgetScope,
    /// The request its turn sent last, kept cached while nothing extends it.
    pub(super) prompt: crate::background_shell::TurnPrompt,
    pub(super) observed: Arc<std::sync::atomic::AtomicBool>,
    pub(super) principal: SealedPrincipal,
    pub(super) agent: AgentId,
    pub(super) workspace: std::path::PathBuf,
    pub(super) instruction_roots: crate::instructions::InstructionRoots,
    /// The MCP sources this turn's refresh found unusable, held until the
    /// chain opens after the promotion, so its notice follows the user's
    /// message in history.
    pub(super) mcp_notice: Option<Vec<grapt_session::notice::Unavailable>>,
}

#[derive(Debug, Default)]
struct Entries {
    live: HashMap<SessionId, PromptPrincipal>,
    /// What each Session's last budgeted run spent from, while a child still
    /// does: a turn that continues that run joins the same allowance.
    ended: HashMap<SessionId, grapt_runtime::EndedSpendBudget>,
}

impl Entries {
    fn end(&mut self, session: &SessionId) {
        let ended = self.live.remove(session);
        if let Some(budget) = ended.and_then(|entry| entry.spend_scope.active()) {
            self.ended.retain(|_, budget| budget.rejoin().is_some());
            self.ended.insert(session.clone(), budget.ended());
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct PromptPrincipals {
    entries: Mutex<Entries>,
}

pub(super) struct PromptRegistration {
    pub(super) started: crate::execution_started::Started,
    pub(super) execution: ExecutionId,
    pub(super) observed: Arc<std::sync::atomic::AtomicBool>,
    pub(super) workspace: std::path::PathBuf,
    pub(super) input: MessageId,
    pub(super) external_notice:
        Option<crate::stateengine::native_notice_fence::ExternalNoticeFence>,
    pub(super) inherited_spend: Option<grapt_runtime::SpendBudget>,
    pub(super) cached_catalog: Option<Arc<grapt_connections::catalog::refresh::Cached>>,
}

impl PromptPrincipals {
    pub(super) fn register(
        self: &Arc<Self>,
        session: SessionId,
        principal: SealedPrincipal,
        agent: AgentId,
        instruction_roots: crate::instructions::InstructionRoots,
        startup: PromptRegistration,
    ) -> Result<PromptPrincipalCustody, ExecutionRefusal> {
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if entries.live.contains_key(&session) {
            return Err(ExecutionRefusal::Run(format!(
                "session {} already has authenticated prompt custody",
                session.as_str()
            )));
        }
        if entries.live.len() >= MAX_LIVE_PROMPT_PRINCIPALS {
            return Err(ExecutionRefusal::Run(
                "authenticated prompt custody bound is exhausted".to_owned(),
            ));
        }
        let PromptRegistration {
            started,
            execution,
            observed,
            workspace,
            input,
            external_notice,
            inherited_spend,
            cached_catalog,
        } = startup;
        entries.live.insert(
            session.clone(),
            PromptPrincipal {
                started,
                execution,
                input,
                external_notice,
                spend_scope: grapt_runtime::SpendBudgetScope::new(inherited_spend)
                    .with_catalog(cached_catalog),
                prompt: crate::background_shell::TurnPrompt::default(),
                observed,
                workspace,
                principal,
                agent,
                instruction_roots,
                mcp_notice: None,
            },
        );
        Ok(PromptPrincipalCustody {
            principals: Arc::clone(self),
            session,
        })
    }

    fn read<T>(&self, read: impl FnOnce(&Entries) -> T) -> T {
        match self.entries.lock() {
            Ok(entries) => read(&entries),
            Err(poisoned) => read(&poisoned.into_inner()),
        }
    }

    pub(super) fn get(&self, session: &SessionId) -> Option<PromptPrincipal> {
        self.read(|entries| entries.live.get(session).cloned())
    }

    pub(super) fn prompt(
        &self,
        session: &SessionId,
    ) -> Option<crate::background_shell::TurnPrompt> {
        self.read(|entries| Some(entries.live.get(session)?.prompt.clone()))
    }

    /// Hold `unavailable` for the chain this Session's prompt opens.
    pub(super) fn hold_mcp_notice(
        &self,
        session: &SessionId,
        unavailable: Vec<grapt_session::notice::Unavailable>,
    ) {
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(entry) = entries.live.get_mut(session) {
            entry.mcp_notice = Some(unavailable);
        }
    }

    /// The held MCP notice, once.
    pub(super) fn take_mcp_notice(
        &self,
        session: &SessionId,
    ) -> Option<Vec<grapt_session::notice::Unavailable>> {
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        entries.live.get_mut(session)?.mcp_notice.take()
    }

    pub(super) fn remove(&self, session: &SessionId) {
        match self.entries.lock() {
            Ok(mut entries) => {
                entries.end(session);
            }
            Err(poisoned) => {
                poisoned.into_inner().end(session);
            }
        }
    }
}

impl LiveExecutor {
    pub(crate) fn active_spend_budget(
        &self,
        session: &SessionId,
    ) -> Option<grapt_runtime::SpendBudget> {
        self.principals.get(session)?.spend_scope.active()
    }

    pub(crate) fn ended_spend_budget(
        &self,
        session: &SessionId,
    ) -> Option<grapt_runtime::SpendBudget> {
        self.principals
            .read(|entries| entries.ended.get(session)?.rejoin())
    }
}

pub(super) struct PromptPrincipalCustody {
    principals: Arc<PromptPrincipals>,
    session: SessionId,
}

impl Drop for PromptPrincipalCustody {
    fn drop(&mut self) {
        self.principals.remove(&self.session);
    }
}
