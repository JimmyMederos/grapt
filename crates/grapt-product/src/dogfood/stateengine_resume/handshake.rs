//! The resume handshake: `stateengine_resume` and the reads it names, until
//! the server reports ready. Every reply must come from one principal, and
//! the context it yields is kept redacted of the capability and cursors.
use grapt_types::Secret;
use serde_json::{json, Value};

use super::{
    append_context, needs_read_admitted, protocol, ready_admitted, reply, reply_reads,
    required_reads, Checkpoint, ContinuityUnavailable, ResumeContext, MAX_REPLY,
};
use crate::dogfood::continuity_packet::Verified;
use crate::dogfood::continuity_principal::{bounded_string, Principal};

/// What one handshake is bound to.
pub(super) struct Peer<'a> {
    pub(super) capability: &'a Secret<String>,
    pub(super) packet: Option<&'a Verified>,
    pub(super) project: &'a str,
    pub(super) external_agent: &'a str,
}

/// A handshake's progress, and once done, what it learned.
pub(super) struct Handshake {
    /// The next `stateengine_resume` call's arguments.
    arguments: Value,
    pub(super) cursor: Option<Secret<String>>,
    /// Every cursor seen, redacted from the context.
    pub(super) private_cursors: Vec<Secret<String>>,
    pub(super) principal: Option<Principal>,
    pub(super) context: String,
    calls: usize,
    resumed_cold: bool,
}

impl Handshake {
    /// Resume from `prior`'s cursor, or deliver `packet`, or start cold.
    pub(super) fn new(
        prior: Option<&Checkpoint>,
        packet: Option<&Verified>,
        boot_fingerprint: Option<&str>,
    ) -> Self {
        let mut arguments = json!({"byte_budget": MAX_REPLY});
        if let Some(prior) = prior {
            arguments["since"] = json!(prior.cursor.expose());
        } else if let Some(id) = packet.and_then(Verified::id) {
            arguments["packet_id"] = json!(id);
        }
        Self {
            arguments,
            cursor: None,
            private_cursors: prior
                .iter()
                .map(|old| Secret::new(old.cursor.expose().clone()))
                .collect(),
            principal: prior
                .map(|prior| prior.principal.clone())
                .or_else(|| boot_fingerprint.map(Principal::from_fingerprint)),
            context: String::new(),
            calls: 0,
            resumed_cold: false,
        }
    }
}

impl ResumeContext {
    /// Run `state` to a ready reply.
    pub(super) async fn handshake(
        &self,
        peer: &Peer<'_>,
        mut state: Handshake,
    ) -> Result<Handshake, ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        loop {
            let requested_packet = state.arguments.get("packet_id").is_some();
            if requested_packet
                && state.arguments.get("packet_id").and_then(Value::as_str)
                    != peer.packet.and_then(Verified::id)
            {
                return Err(E::PacketAcknowledgement);
            }
            let sent_cursor = state.arguments.get("since").is_some();
            let arguments = std::mem::take(&mut state.arguments);
            let outcome = self
                .call_outcome(
                    "stateengine_resume",
                    arguments,
                    peer.capability,
                    &mut state.calls,
                )
                .await?;
            // A restarted server may no longer hold this cursor. Take the
            // recovery it names once, before any context has been accepted.
            if sent_cursor
                && !state.resumed_cold
                && state.context.is_empty()
                && reply::names_cold_resume(&outcome)
            {
                self.completed_preparation_call();
                state.resumed_cold = true;
                state.arguments = json!({"byte_budget": MAX_REPLY});
                continue;
            }
            let reply = reply::decode(&outcome)?;
            if self
                .admit(peer, &mut state, requested_packet, reply)
                .await?
            {
                return Ok(state);
            }
        }
    }

    /// Admit one reply into `state`. Returns whether the handshake is done;
    /// otherwise the reads it named were made and the next call is set.
    async fn admit(
        &self,
        peer: &Peer<'_>,
        state: &mut Handshake,
        requested_packet: bool,
        reply: Value,
    ) -> Result<bool, ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        let current = Principal::read(&reply, peer.project, peer.external_agent)?;
        if state
            .principal
            .as_ref()
            .is_some_and(|prior| prior != &current)
        {
            return Err(E::Principal);
        }
        let rust = current.is_rust();
        state.principal = Some(current);
        self.completed_preparation_call();
        if requested_packet {
            peer.packet
                .ok_or(E::PacketAcknowledgement)?
                .require_acknowledgement(
                    &reply,
                    peer.project,
                    peer.external_agent,
                    &self.session,
                )?;
        }
        let cursor = bounded_string(&reply, "cursor", if rust { 4096 } else { 1024 })?;
        state.private_cursors.push(Secret::new(cursor.to_owned()));
        state.cursor = Some(Secret::new(cursor.to_owned()));
        if rust {
            protocol::admit_rust(&reply)?;
            state.context.push_str(protocol::READ_GUIDANCE);
            // Rust recovery commands carry opaque read positions. Keep
            // those usable while still redacting the Session credential.
            append_context(&mut state.context, reply, peer.capability.expose(), &[])?;
            return Ok(true);
        }
        let status = reply
            .get("resume_status")
            .and_then(Value::as_str)
            .ok_or(E::Incomplete)?;
        let reads = reply_reads(&reply)?;
        if status == "ready" {
            ready_admitted(&reply, reads)?;
            append_context(
                &mut state.context,
                reply.clone(),
                peer.capability.expose(),
                &state.private_cursors,
            )?;
            return Ok(true);
        }
        needs_read_admitted(status, reads)?;
        let Some(reads) = reads else {
            return Err(E::Incomplete);
        };
        self.read_required(peer, state, reads).await?;
        Ok(false)
    }

    /// Make the reads a `needs_read` reply names, and set the next resume
    /// call: the continuation it names, or this cursor's.
    async fn read_required(
        &self,
        peer: &Peer<'_>,
        state: &mut Handshake,
        reads: &[Value],
    ) -> Result<(), ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        let mut continuation = None;
        for read in reads {
            let tool = bounded_string(read, "tool", 128)?;
            let args = read
                .get("arguments")
                .filter(|v| v.is_object())
                .ok_or(E::Contract)?
                .clone();
            if tool == "stateengine_resume" {
                if args.get("since").and_then(Value::as_str)
                    != state.cursor.as_ref().map(|v| v.expose().as_str())
                {
                    return Err(E::Principal);
                }
                continuation = Some(args);
            } else if tool == "stateengine_msg_list" {
                required_reads::inbox_arguments(&args)?;
                let read_reply = self
                    .call(tool, args, peer.capability, &mut state.calls)
                    .await?;
                append_context(
                    &mut state.context,
                    read_reply,
                    peer.capability.expose(),
                    &state.private_cursors,
                )?;
            } else {
                return Err(E::Contract);
            }
        }
        state.arguments = continuation.unwrap_or_else(|| {
            json!({"since": state.cursor.as_ref().map(|v| v.expose()), "byte_budget": MAX_REPLY})
        });
        Ok(())
    }
}
