//! Accumulates matching rows from a bounded tool-history walk.
use crate::{bounds::Bounds, wire::SessionWireId};
use std::collections::BTreeSet;

#[derive(Debug)]
pub(super) struct Walk {
    pub(super) session: SessionWireId,
    pub(super) calls: BTreeSet<crate::wire::ToolCallWireId>,
    pub(super) follow_up: BTreeSet<crate::wire::ToolCallWireId>,
    pub(super) inputs: BTreeSet<crate::wire::MessageWireId>,
    pub(super) follow_up_inputs: BTreeSet<crate::wire::MessageWireId>,
    pub(super) found_inputs: Vec<(crate::wire::MessageWireId, crate::wire::DurableMessage)>,
    pub(super) cursor: Option<String>,
    pub(super) found: Vec<(crate::wire::DurableTool, bool)>,
    pub(super) cache: crate::cache::CacheSummary,
    pub(super) slices: usize,
    pub(super) pages: usize,
    pub(super) pending: bool,
}

impl Walk {
    pub(super) fn new(
        session: SessionWireId,
        calls: BTreeSet<crate::wire::ToolCallWireId>,
    ) -> Self {
        Self {
            session,
            calls,
            follow_up: BTreeSet::new(),
            inputs: BTreeSet::new(),
            follow_up_inputs: BTreeSet::new(),
            found_inputs: Vec::new(),
            cursor: None,
            found: Vec::new(),
            cache: crate::cache::CacheSummary::default(),
            slices: 0,
            pages: 0,
            pending: false,
        }
    }

    pub(super) fn record_page(&mut self, page: &crate::wire::MessagePage, bounds: Bounds) {
        let mut window = crate::cache::CacheSummary::default();
        for message in page.messages.iter().rev() {
            if let Some(usage) = message.cache_usage() {
                window.observe(usage);
            }
        }
        self.cache.prepend(window);
        for (message, id) in page.messages.iter().zip(&page.ids) {
            if self.inputs.contains(id) && !self.found_inputs.iter().any(|(held, _)| held == id) {
                self.found_inputs.push((id.clone(), message.clone()));
            }
        }
        'rows: for message in &page.messages {
            let items = match message {
                crate::wire::DurableMessage::Assistant { items, .. } => items.as_slice(),
                _ => {
                    if self.slices >= bounds.max_retained_slices {
                        break 'rows;
                    }
                    self.slices += 1;
                    continue;
                }
            };
            for item in items.iter().rev() {
                if self.slices >= bounds.max_retained_slices {
                    break 'rows;
                }
                self.slices += 1;
                if let crate::wire::MessageItem::Tool(tool) = item {
                    if self.calls.contains(&tool.id)
                        && !self.found.iter().any(|(held, _)| held.id == tool.id)
                    {
                        self.found.push((tool.clone(), self.cursor.is_none()));
                    }
                }
            }
        }
    }
}
