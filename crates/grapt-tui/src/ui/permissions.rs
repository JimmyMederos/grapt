//! The permission ask shown, every ask the client holds, and the policy
//! and bypass the footer reports. A different ask starts its panel fresh:
//! nothing typed, scrolled or expanded for one ask carries to the next.

use crossterm::event::KeyCode;
use grapt_client::PermissionAsk;
use ratatui::{layout::Rect, Frame};

pub struct Permissions {
    pub permission: Option<PermissionAsk>,
    /// Every permission ask the client holds, across helpers.
    pub asks: Vec<PermissionAsk>,
    pub permission_input: grapt_client::permission_input::PermissionInput,
    pub policy: Option<String>,
    pub bypass_permissions: bool,
    pub permission_scroll: usize,
    pub permission_details: bool,
    /// The connection status the panel last showed.
    permission_status: String,
    pub permission_page: usize,
}

impl Default for Permissions {
    fn default() -> Self {
        Self {
            permission: None,
            asks: Vec::new(),
            permission_input: Default::default(),
            policy: None,
            bypass_permissions: false,
            permission_scroll: 0,
            permission_details: false,
            permission_status: "Connecting…".into(),
            permission_page: 1,
        }
    }
}

impl Permissions {
    /// Show `permission`; true when the ask shown changed.
    pub(super) fn replace(&mut self, permission: Option<PermissionAsk>, status: &str) -> bool {
        let shown = self.permission.as_ref();
        let next = permission.as_ref();
        if shown.map(|ask| (&ask.session_id, &ask.request_id))
            != next.map(|ask| (&ask.session_id, &ask.request_id))
        {
            self.permission_input = Default::default();
            self.permission_scroll = 0;
            self.permission_details = false;
            status.clone_into(&mut self.permission_status);
        }
        let changed = self.permission != permission;
        self.permission = permission;
        changed
    }

    /// The policy line the banner shows, without the bypass prefix the
    /// footer already reports and never a bare preset name.
    pub fn policy_banner(&self) -> Option<&str> {
        self.policy.as_deref().and_then(|line| {
            let line = line
                .strip_prefix("Bypass permissions on | ")
                .or_else(|| line.strip_prefix("Bypass permissions on (last confirmed) | "))
                .unwrap_or(line);
            (!line.starts_with("Preset:")).then_some(line)
        })
    }

    /// The effective approval mode, as the footer names it.
    pub fn mode_label(&self) -> Option<String> {
        if self.bypass_permissions {
            return Some("bypass".to_owned());
        }
        let policy = self.policy.as_deref()?;
        let effective = policy
            .split(" | effective: ")
            .nth(1)?
            .split(" | ")
            .next()?
            .split_whitespace()
            .next()?;
        (!effective.is_empty()).then(|| {
            crate::transcript::markdown::literal(effective)
                .replace('\n', " ")
                .to_lowercase()
        })
    }

    /// Paint the open ask into `panel`. A connection that drops while it
    /// is shown scrolls it back to the top, where the notice is.
    /// Open, close and page the ask's details; true when `code` did only
    /// that and must not also answer the ask.
    pub fn details_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::F(4) => {
                self.permission_details = !self.permission_details;
                self.permission_scroll = 0;
                return true;
            }
            KeyCode::Esc if self.permission_details => {
                self.permission_details = false;
                self.permission_scroll = 0;
                return true;
            }
            KeyCode::PageUp => {
                self.permission_scroll = self.permission_scroll.saturating_sub(self.permission_page)
            }
            KeyCode::PageDown => {
                self.permission_scroll = self.permission_scroll.saturating_add(self.permission_page)
            }
            KeyCode::Home => self.permission_scroll = 0,
            KeyCode::End => self.permission_scroll = usize::MAX,
            _ => return false,
        }
        self.permission_details = true;
        false
    }

    pub(super) fn draw_panel(
        &mut self,
        frame: &mut Frame<'_>,
        panel: Option<Rect>,
        status: &str,
        palette: crate::transcript::palette::Palette,
    ) {
        let Some(ask) = &self.permission else {
            return;
        };
        if self.permission_status != status {
            if status != "Connected" {
                self.permission_scroll = 0;
            }
            status.clone_into(&mut self.permission_status);
        }
        let notice = (status != "Connected").then_some(status);
        if let Some(panel) = panel {
            self.permission_page = crate::permission::draw(
                frame,
                panel,
                ask,
                notice,
                &mut self.permission_scroll,
                self.permission_details,
                palette,
            );
        }
    }
}
