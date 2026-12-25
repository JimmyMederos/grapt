//! The last request of each Session, held so that its provider can be asked to
//! keep it cached until the next one extends it.
//!
//! [`TurnPrompt`] holds it through a turn, from the moment it is sent until the
//! next is prepared: its own answer and the calls that answer makes may each
//! outlast the cache. [`ParkedShells`] holds it on for a Session parked on a
//! background command, until its next turn starts, nothing it waits for is left
//! or its history is rewritten. Both count the same reads.
use std::sync::{Arc, Mutex, MutexGuard};

use grapt_engine::continuation::admission::DiagnosisSlot;
use grapt_provider::{
    AnthropicMessagesRequest, AnthropicPromptCache, ProviderRequest, ReportedUsage,
};
use grapt_runtime::SpendBudget;
use grapt_types::request_cache::RequestCacheFingerprint;
use grapt_types::{MoneyUsd, PromptCacheTtl, SessionId};
use tokio::sync::watch;

use super::ParkedShells;

/// The reads made to keep one prompt cached.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reads {
    /// When the last request that read or wrote it began.
    pub(crate) last_ms: i64,
    pub(crate) count: usize,
    /// What they billed, one that is out or was cut at the most it can.
    pub(crate) spent: MoneyUsd,
    /// Whether no other is to follow.
    pub(crate) over: bool,
}

/// Where the request is read from when it is due.
#[derive(Debug)]
enum Source {
    /// The running turn's own record of what it sent last.
    Turn(DiagnosisSlot),
    Held(Box<AnthropicMessagesRequest>),
}

/// The request a Session sent last, exactly as it was sent.
#[derive(Debug)]
pub(crate) struct KeptPrompt {
    source: Source,
    pub(crate) fingerprint: RequestCacheFingerprint,
    /// Empty until its provider has said what of it is cached.
    pub(crate) usage: ReportedUsage,
    /// The lifetime its conversation breakpoints asked for.
    pub(crate) ttl: PromptCacheTtl,
    /// What its turn spends from. Held, so that the turn a parked command
    /// wakes spends from the same allowance.
    pub(crate) spend: Option<SpendBudget>,
    reads: Mutex<Reads>,
}

impl KeptPrompt {
    /// `sent` holds the request, which is sent at `now_ms`.
    pub(crate) fn sent(
        sent: DiagnosisSlot,
        (fingerprint, usage): (RequestCacheFingerprint, ReportedUsage),
        ttl: PromptCacheTtl,
        spend: Option<SpendBudget>,
        now_ms: i64,
    ) -> Self {
        Self {
            source: Source::Turn(sent),
            fingerprint,
            usage,
            ttl,
            spend,
            reads: Mutex::new(Reads {
                last_ms: now_ms,
                count: 0,
                spent: MoneyUsd::ZERO,
                over: false,
            }),
        }
    }

    /// The same prompt, for when its turn no longer keeps the request.
    pub(crate) fn outliving_its_turn(&self) -> Option<Self> {
        Some(Self {
            source: Source::Held(Box::new(self.request()?)),
            fingerprint: self.fingerprint.clone(),
            usage: self.usage.clone(),
            ttl: self.ttl,
            spend: self.spend.clone(),
            reads: Mutex::new(*self.reads()),
        })
    }

    /// The request, when it cached its conversation on Anthropic's own route.
    pub(crate) fn request(&self) -> Option<AnthropicMessagesRequest> {
        let request = match &self.source {
            Source::Held(request) => request.as_ref().clone(),
            Source::Turn(sent) => {
                let Some(ProviderRequest::AnthropicMessages(request)) = sent.sent_request() else {
                    return None;
                };
                request
            }
        };
        let cached = AnthropicPromptCache::StablePrefix {
            conversation: self.ttl,
        };
        (request.prompt_cache == cached).then_some(request)
    }

    /// Never held across a wait.
    pub(crate) fn reads(&self) -> MutexGuard<'_, Reads> {
        crate::process_control::lock(&self.reads)
    }
}

/// The prompt a running turn sent last, until it prepares its next request.
#[derive(Debug, Clone)]
pub(crate) struct TurnPrompt(Arc<watch::Sender<Option<Arc<KeptPrompt>>>>);

impl Default for TurnPrompt {
    fn default() -> Self {
        Self(Arc::new(watch::channel(None).0))
    }
}

impl TurnPrompt {
    pub(crate) fn set(&self, prompt: KeptPrompt) {
        self.0.send_replace(Some(Arc::new(prompt)));
    }

    /// The turn is about to read the prompt itself, or ends.
    pub(crate) fn take(&self) -> Option<Arc<KeptPrompt>> {
        self.0.send_replace(None)
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<Arc<KeptPrompt>>> {
        self.0.subscribe()
    }
}

pub(super) struct Kept {
    prompt: Arc<KeptPrompt>,
    followed: bool,
}

impl ParkedShells {
    fn kept(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<SessionId, Kept>> {
        crate::process_control::lock(&self.prompts)
    }

    /// Hold `prompt` for as long as `session` stays parked. Nothing is held
    /// for a Session that is not.
    pub(crate) fn keep(&self, session: &SessionId, prompt: KeptPrompt) {
        let mut kept = self.kept();
        if self.holds(session) {
            let entry = Kept {
                prompt: Arc::new(prompt),
                followed: false,
            };
            kept.insert(session.clone(), entry);
        }
    }

    /// The prompt held for `session`, given to one follower.
    pub(crate) fn follow(&self, session: &SessionId) -> Option<Arc<KeptPrompt>> {
        let mut kept = self.kept();
        let entry = kept.get_mut(session).filter(|entry| !entry.followed)?;
        entry.followed = true;
        Some(Arc::clone(&entry.prompt))
    }

    /// `session` will not send this prompt again as it is.
    pub(crate) fn forget(&self, session: &SessionId) {
        if self.kept().remove(session).is_some() {
            self.nudge();
        }
    }

    pub(super) fn forget_unparked(&self, session: &SessionId) {
        let mut kept = self.kept();
        if !self.holds(session) {
            kept.remove(session);
        }
    }

    /// Resolves once `session` no longer waits with `prompt` as its last.
    pub(crate) async fn resumed(&self, session: &SessionId, prompt: &Arc<KeptPrompt>) {
        let mut changed = self.changed.subscribe();
        let waits = || {
            let kept = self.kept();
            let same = kept
                .get(session)
                .is_some_and(|entry| Arc::ptr_eq(&entry.prompt, prompt));
            same && self.waits(session)
        };
        while waits() {
            if changed.changed().await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::request_cache::RequestComponents;
    use std::time::Duration;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn prompt() -> Result<KeptPrompt, &'static str> {
        let part = [0; 32];
        let components = RequestComponents {
            target: part,
            cache_key: part,
            routing: part,
            options: part,
            tools: part,
            instructions: part,
            input: part,
        };
        let sent = RequestCacheFingerprint::new(components, Vec::new(), 0).ok_or("fingerprint")?;
        Ok(KeptPrompt::sent(
            DiagnosisSlot::default(),
            (sent, ReportedUsage::default()),
            PromptCacheTtl::FiveMinutes,
            None,
            1_000,
        ))
    }

    /// One follower is given the prompt a Session parked with, and is told when
    /// a turn starts, a newer one replaces it or nothing is waited for.
    #[tokio::test]
    async fn a_parked_prompt_lasts_until_its_session_goes_on() -> TestResult {
        let shells = Arc::new(ParkedShells::default());
        let session: SessionId = "ses_one".parse()?;
        shells.keep(&session, prompt()?);
        assert!(shells.follow(&session).is_none(), "nothing is parked");
        for how in ["turn", "newer", "ended", "waking", "stopped"] {
            let task = grapt_types::OperationId::new("op_one").ok_or("task")?;
            let held = shells.hold(session.clone(), task);
            shells.keep(&session, prompt()?);
            let kept = shells.follow(&session).ok_or("prompt")?;
            assert!(shells.follow(&session).is_none(), "a second follower");
            let mut resumed = std::pin::pin!(shells.resumed(&session, &kept));
            let early = tokio::time::timeout(Duration::from_millis(20), &mut resumed).await;
            assert!(early.is_err(), "{how}: over too soon");
            match how {
                "turn" => shells.forget(&session),
                "newer" => {
                    shells.keep(&session, prompt()?);
                    shells.nudge();
                }
                "waking" => {
                    held.waking();
                    shells.nudge();
                }
                "stopped" => shells.abandon(&session),
                _ => {}
            }
            if how == "ended" {
                drop(held);
                tokio::time::timeout(Duration::from_secs(5), resumed).await?;
                continue;
            }
            tokio::time::timeout(Duration::from_secs(5), resumed).await?;
            drop(held);
            assert!(shells.follow(&session).is_none(), "{how}: still kept");
        }
        Ok(())
    }

    /// Preparing the next request takes the prompt back from its follower.
    #[tokio::test]
    async fn a_turn_takes_its_prompt_back() -> TestResult {
        let turn = TurnPrompt::default();
        let mut follower = turn.subscribe();
        turn.set(prompt()?);
        follower.changed().await?;
        let kept = follower.borrow_and_update().clone().ok_or("prompt")?;
        kept.reads().count = 3;
        assert_eq!(turn.take().ok_or("prompt")?.reads().count, 3);
        follower.changed().await?;
        assert!(follower.borrow().is_none() && turn.take().is_none());
        Ok(())
    }
}
