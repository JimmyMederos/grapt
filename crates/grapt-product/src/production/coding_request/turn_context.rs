//! Capture the current sources once for both the next-epoch envelope and
//! this request. Only the delta to the visible epoch needs a durable write.
use super::{Pending, PlanRefusal, ProductPlan};
pub(super) use grapt_engine::continuation::request_context::turn_context::Live;
use grapt_provider::{CodexInputItem, MessageRole};
use grapt_session::notice::turn_context;
use grapt_types::DeterministicAuthorities;

impl ProductPlan {
    pub(super) fn live_turn_context(
        &mut self,
        instructions: Option<&crate::instructions::PreparedInstructions>,
    ) -> Result<Live, PlanRefusal> {
        let mut notices = Vec::new();
        let frozen = self
            .prompt_context
            .standing_notices(instructions.map_or(&[], |prepared| prepared.notices.as_slice()));
        let budget = (24 * 1024) / frozen.len().max(1);
        for item in frozen {
            notices.push(turn_context::bounded(
                &text(item, MessageRole::System)?,
                budget,
            ));
        }
        let hooks = self
            .lifecycle
            .as_ref()
            .map(|hooks| hooks.turn_context())
            .transpose()
            .map_err(PlanRefusal::from_source)?
            .unwrap_or_default()
            .map(|note| note.map(|text| turn_context::bounded(&text, 30 * 1024)));
        let continuity = self
            .prompt_context
            .continuity_resume
            .as_ref()
            .map(|resume| resume.prepared_input())
            .transpose()
            .map_err(|error| PlanRefusal::new(error.to_string(), None))?
            .flatten()
            .map(|item| text(item, MessageRole::User))
            .transpose()?;
        Ok(Live {
            notices,
            hooks,
            continuity,
        })
    }

    pub(in crate::production) fn record_turn_context(
        &self,
        (prompt, delta): Pending,
    ) -> Result<(), PlanRefusal> {
        let instructions = self.prompt_context.instructions.as_ref().ok_or_else(|| {
            PlanRefusal::new(
                "turn context has no durable instruction owner".to_owned(),
                None,
            )
        })?;
        let ids = instructions.ids.clone();
        let clock = instructions.clock.clone();
        let session = instructions.session.clone();
        crate::application::read_projection::blocking(|| {
            instructions.gateway.exclusive_blocking(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                turn_context::record(inbox.store_mut(), &authorities, &session, prompt, delta)
            })
        })
        .map_err(PlanRefusal::from_source)?
        .map_err(PlanRefusal::from_source)
    }
}

fn text(item: &CodexInputItem, role: MessageRole) -> Result<String, PlanRefusal> {
    match item {
        CodexInputItem::Message(message) if message.role == role => Ok(message.content.clone()),
        _ => Err(PlanRefusal::new(
            "invalid turn annotation role".to_owned(),
            None,
        )),
    }
}
