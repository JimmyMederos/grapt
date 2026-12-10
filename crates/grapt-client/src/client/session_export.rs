//! A Session's exported history and the paged read that collects it: the
//! data both the export steps and their answers carry.
use crate::wire::{MessageWireId, SessionWireId};
use grapt_api::wire::SessionMessageInfoDto;
use std::collections::BTreeSet;

/// Public DTO rows in source order. No projection or retention truncation.
#[derive(Debug, serde::Serialize)]
pub struct SessionExport {
    #[serde(rename = "sessionID")]
    pub session: SessionWireId,
    pub data: Vec<SessionMessageInfoDto>,
}

/// An export in progress: the rows read so far and what each next page
/// must not repeat.
#[derive(Debug)]
pub(super) struct Reading {
    pub(super) export: SessionExport,
    pub(super) cursor: Option<String>,
    pub(super) cursors: BTreeSet<String>,
    pub(super) ids: BTreeSet<MessageWireId>,
    pub(super) bytes_read: usize,
    pub(super) pages: usize,
}
