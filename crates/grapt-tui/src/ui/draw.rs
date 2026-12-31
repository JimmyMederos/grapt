//! Painting a whole frame: the conversation or a viewed seat, the bands
//! above the composer, the footer, and the one open overlay over all of it.

use super::{draft, ActiveModal, Ui};
use crate::transcript::markdown::literal;
use ratatui::{
    layout::Rect,
    widgets::{Block, Paragraph},
    Frame,
};

impl Ui {
    /// Returns whether the transcript's own damage is everything written; a
    /// hero, a held selection or a second layout may write anywhere in the
    /// viewport.
    fn paint_conversation_with_hero(
        &mut self,
        frame: &mut Frame<'_>,
        viewport: Rect,
        retained: bool,
        previous: Option<&ratatui::buffer::Buffer>,
    ) -> bool {
        let from_top = self.transcript.from_top;
        let tracked = self.paint_viewport(frame, viewport, retained, previous);
        if self.transcript.from_top != from_top {
            // The paint settled the transcript at its other edge, which
            // places the hero anew: lay the viewport out once more.
            frame.render_widget(ratatui::widgets::Clear, viewport);
            frame.render_widget(Block::default().style(self.palette.normal()), viewport);
            self.paint_viewport(frame, viewport, false, None);
            return false;
        }
        tracked
    }

    /// The hero rows this scroll position shows, and the transcript below.
    fn paint_viewport(
        &mut self,
        frame: &mut Frame<'_>,
        viewport: Rect,
        retained: bool,
        previous: Option<&ratatui::buffer::Buffer>,
    ) -> bool {
        let p = self.palette;
        let (hero_lines, fit) = self.hero_fit(viewport);
        let (first, visible_hero) = self.navigation.hero.shown(fit, &self.transcript);
        let hero_rect = Rect {
            height: visible_hero as u16,
            ..viewport
        };
        let body_rect = Rect {
            y: viewport.y.saturating_add(visible_hero as u16),
            height: viewport.height.saturating_sub(visible_hero as u16),
            ..viewport
        };
        self.layout.transcript_area = body_rect;
        let held = self.selection.hold(frame.buffer_mut(), body_rect);
        if !held {
            if visible_hero > 0 {
                let rows = hero_lines.into_iter().skip(first).take(visible_hero);
                crate::ui::hero::draw_slice(rows.collect(), frame, hero_rect, p);
            }
            if retained {
                self.transcript.paint_changed(frame, body_rect, p, previous);
            } else {
                self.transcript.paint(frame, body_rect, p);
            }
        }
        self.navigation
            .hero
            .painted(fit, visible_hero, &self.transcript);
        retained && !held && visible_hero == 0
    }

    /// Repaint what streaming changes over the retained canvas `previous`,
    /// naming in `damage` every rect that may now differ from it.
    pub fn draw_stream(
        &mut self,
        frame: &mut Frame<'_>,
        previous: Option<&ratatui::buffer::Buffer>,
        damage: &mut Vec<Rect>,
    ) {
        let viewport = self.layout.transcript_viewport;
        damage.clear();
        if self.paint_conversation_with_hero(frame, viewport, true, previous) {
            damage.extend_from_slice(self.transcript.damage());
        } else {
            damage.push(viewport);
        }
        damage.extend([
            self.layout.scrollbar_area,
            self.layout.activity_area,
            self.layout.footer_area,
        ]);
        self.transcript
            .draw_scrollbar(frame, self.layout.scrollbar_area, self.palette);
        // The canvas still holds the previous label; a reserved row with no
        // label now is painted blank rather than left showing it.
        let label = self.activity_label();
        crate::composer::status(
            frame,
            self.layout.activity_area,
            label.as_deref().or(self.activity.active().then_some("")),
            self.activity.phase(),
            self.palette,
        );
        self.draw_footer(frame, self.layout.footer_area);
        self.palette.ground(frame.buffer_mut());
    }

    /// Paint the whole frame, every cell on the theme's own canvas.
    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        self.draw_frame(frame);
        self.palette.ground(frame.buffer_mut());
    }

    fn draw_frame(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let p = self.palette;
        self.forms.unpainted();
        frame.render_widget(Block::default().style(p.normal()), area);
        if self.connect.visible()
            && self.permissions.permission.is_none()
            && !self.session.agents.iter().any(|agent| agent.current)
        {
            self.connect.draw(frame, center_compact(area, 72, 22), p);
            crate::ui::chrome::draw_bypass(
                self,
                frame,
                Rect {
                    y: area
                        .bottom()
                        .saturating_sub(crate::ui::chrome::footer_height(self, area.width)),
                    height: crate::ui::chrome::footer_height(self, area.width).min(area.height),
                    ..area
                },
            );
            return;
        }
        let (composer_rows, cursor_row) =
            crate::forms::editor::rows(&self.input.composer, area.width.saturating_sub(4), p);
        let recovery =
            crate::ui::recovery::rows(self, usize::from(crate::ui::chrome::inner(area).width));
        let policy = self.permissions.policy_banner();
        let policy_rows = usize::from(policy.is_some());
        let shown_seats = crate::subagents::seats::shown(&self.workspace.stateengine);
        let switcher_rows = self
            .switcher
            .height(&self.session.agents, &shown_seats, area.height);
        let regions = crate::composer::layout(
            area,
            composer_rows.len() + self.input.images.len(),
            recovery.len() + policy_rows,
            switcher_rows,
            self.activity.active(),
            self.question_band_height(area),
            crate::ui::chrome::footer_height(self, area.width),
        );
        if let Some(policy) = policy {
            frame.render_widget(
                Paragraph::new(grapt_client::cells::cut(
                    &literal(policy).replace('\n', " "),
                    usize::from(crate::ui::chrome::inner(area).width),
                ))
                .style(p.normal().fg(if policy.starts_with("BYPASS") {
                    p.bad
                } else {
                    p.accent
                })),
                Rect {
                    y: area.y,
                    height: regions.banner.height.min(1),
                    ..crate::ui::chrome::inner(regions.banner)
                },
            );
        }
        if !recovery.is_empty() {
            frame.render_widget(
                Paragraph::new(recovery.join("\n")).style(
                    p.normal()
                        .fg(
                            if self.notices.command_notice.is_some()
                                && self.session.feedback.is_none()
                                && matches!(self.status.as_str(), "Connected" | "Connecting…")
                            {
                                p.accent
                            } else {
                                p.bad
                            },
                        )
                        .bg(p.panel),
                ),
                Rect {
                    y: area.y.saturating_add(policy_rows as u16),
                    height: regions.banner.height.saturating_sub(policy_rows as u16),
                    ..crate::ui::chrome::inner(regions.banner)
                },
            );
        }
        let permission_area = self.draw_conversation(frame, regions, (composer_rows, cursor_row));
        self.draw_overlays(frame, area, permission_area);
    }

    fn queued_band_lines(&self, width: usize) -> Vec<String> {
        let mut queued = grapt_client::view::queued_input_lines(&self.session.queued, width);
        queued.extend(self.input.sending.lines(width));
        queued.extend(self.input.followups.lines(width));
        queued
    }

    /// The local transcript, or a viewed StateEngine seat's in its place.
    fn paint_body(&mut self, frame: &mut Frame<'_>, transcript: Rect) {
        if self.workspace.seat_view.is_some() {
            // The local transcript is hidden: nothing there takes clicks.
            self.layout.hide_transcript();
            let workspace = self.workspace.edit();
            if let Some(view) = &mut workspace.seat_view {
                view.paint(frame, transcript, &workspace.stateengine, self.palette);
            }
        } else {
            self.paint_conversation_with_hero(frame, transcript, false, None);
        }
    }

    /// The local transcript's scrollbar; a seat view scrolls by keys and wheel.
    fn draw_body_scrollbar(&self, frame: &mut Frame<'_>) {
        if self.workspace.seat_view.is_none() {
            self.transcript
                .draw_scrollbar(frame, self.layout.scrollbar_area, self.palette);
        }
    }

    fn carve_helper_header(
        &mut self,
        buf: &mut ratatui::buffer::Buffer,
        mut conversation: Rect,
        viewing_helper: bool,
        active_agent: Option<&str>,
    ) -> Rect {
        let header =
            if (viewing_helper || self.workspace.seat_view.is_some()) && conversation.height >= 2 {
                let bar = Rect {
                    height: 1,
                    ..conversation
                };
                conversation.y = conversation.y.saturating_add(1);
                conversation.height = conversation.height.saturating_sub(1);
                bar
            } else {
                Rect::default()
            };
        if let Some(view) = &self.workspace.seat_view {
            let lead = crate::subagents::lead_name(&self.session.agents, active_agent);
            self.switcher
                .draw_seat_header(buf, header, view, &lead, self.palette);
        } else {
            self.switcher.draw_helper_header(
                buf,
                header,
                &self.session.agents,
                active_agent,
                self.palette,
            );
        }
        conversation
    }

    /// The questions nobody waits for take the line above the composer.
    fn carve_questions_row(&mut self, frame: &mut Frame<'_>, conversation: &mut Rect) {
        if self.forms.waiting() == 0 || conversation.height <= 1 {
            self.forms.hide_row();
            return;
        }
        conversation.height -= 1;
        let row = Rect {
            x: conversation.x.saturating_add(2),
            y: conversation.bottom(),
            width: conversation.width.saturating_sub(4),
            height: 1,
        };
        let shortcut = self.bindings.shortcut(crate::actions::Action::Questions);
        let shortcut = shortcut.as_deref().unwrap_or("/palette");
        self.forms.draw_row(frame, row, shortcut, self.palette);
    }

    fn draw_conversation(
        &mut self,
        frame: &mut Frame<'_>,
        regions: crate::composer::Regions,
        composer: (Vec<ratatui::text::Line<'static>>, usize),
    ) -> Option<Rect> {
        let p = self.palette;
        let (composer_rows, cursor_row) = composer;
        let active_agent = self.session.active_agent_name();
        let helper_of =
            crate::subagents::viewing_helper(&self.session.agents, active_agent.as_deref());
        self.layout.settle_regions(&regions);
        let mut conversation = self.carve_helper_header(
            frame.buffer_mut(),
            regions.transcript,
            helper_of.is_some(),
            active_agent.as_deref(),
        );
        let permission_area = self.permissions.permission.as_ref().map(|ask| {
            let width = conversation.width.saturating_sub(4);
            let height = crate::permission::height(
                ask,
                (self.status != "Connected").then_some(self.status.as_str()),
                width,
                self.permissions.permission_details,
            )
            .min(conversation.height.saturating_sub(1));
            conversation.height = conversation.height.saturating_sub(height);
            Rect::new(
                conversation.x.saturating_add(2),
                conversation.bottom(),
                width,
                height,
            )
        });
        self.carve_questions_row(frame, &mut conversation);
        let queued = self.queued_band_lines(usize::from(conversation.width.saturating_sub(4)));
        let queued_height = (queued.len() as u16).min(conversation.height.saturating_sub(1));
        let transcript = Rect {
            x: conversation.x.saturating_add(2),
            width: conversation.width.saturating_sub(4),
            height: conversation.height.saturating_sub(queued_height),
            ..conversation
        };
        self.layout.frame_conversation(conversation, transcript);
        self.paint_body(frame, transcript);
        frame.render_widget(
            Paragraph::new(queued.join("\n")).style(p.normal().fg(p.muted)),
            Rect {
                y: conversation.bottom().saturating_sub(queued_height),
                height: queued_height,
                ..transcript
            },
        );
        self.draw_body_scrollbar(frame);
        crate::composer::status(
            frame,
            regions.activity,
            self.activity_label().as_deref(),
            self.activity.phase(),
            p,
        );
        self.switcher.draw_strip(
            frame.buffer_mut(),
            regions.strip,
            &self.session.agents,
            &crate::subagents::seats::shown(&self.workspace.stateengine),
            active_agent.as_deref(),
            p,
        );
        self.layout
            .frame_composer(regions.composer, self.input.images.len(), cursor_row);
        crate::composer::paint(
            frame,
            regions.composer,
            composer_rows,
            cursor_row,
            p,
            crate::composer::Labels {
                mode: self.vim_label(),
                empty: draft(self).is_empty(),
                agent: active_agent.as_deref(),
                helper_of: helper_of.as_ref().map(|(h, l)| (h.as_str(), l.as_str())),
                seat: self
                    .workspace
                    .seat_view
                    .as_ref()
                    .map(|view| (view.name.as_str(), view.provider.as_str())),
                has_folded_paste: self.input.pastes.has_chips(&draft(self)),
                running: self.running(),
                bypass: self.permissions.bypass_permissions,
                mentions: self.input.mentions.inserted(),
            },
            &mut self.input.images,
        );
        if self.mentions_enabled() && !self.forms.input_band() {
            self.input.mentions.draw(frame, regions.composer, p);
        }
        self.draw_footer(frame, regions.footer);
        permission_area
    }

    fn draw_overlays(&mut self, frame: &mut Frame<'_>, area: Rect, permission_area: Option<Rect>) {
        let p = self.palette;
        if self.permissions.permission.is_some() {
            let status = &self.status;
            self.permissions
                .edit()
                .draw_panel(frame, permission_area, status, p);
            return;
        }
        if !self.forms.input_band() {
            self.input.slash.draw(frame, self.layout.composer_area, p);
        }
        self.draw_active_modal(frame, area);
        // A focused question paints only while no modal takes the screen;
        // a modal open over it hides the form, exactly as the old priority
        // order hid it.
        if self.forms.focused && self.modal.is_none() {
            if self.forms.input_band() {
                self.forms.draw_ask(frame, self.layout.composer_area, p);
            } else {
                self.forms.draw(frame, center(area, 94, 90), p);
            }
        }
        self.connect.draw(frame, center_compact(area, 72, 22), p);
        crate::ui::chrome::draw_bypass(self, frame, self.layout.footer_area);
    }

    fn draw_active_modal(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let p = self.palette;
        // At most one modal is open, so exactly this one paints; the keys
        // routed to it are the keys its variant handles below.
        if let Some(ActiveModal::Palette(picker)) = &self.modal {
            let rows = self.palette_entries(picker.query());
            dim_buffer(frame.buffer_mut(), area);
            if let Some(ActiveModal::Palette(picker)) = &mut self.modal {
                picker.draw(
                    frame,
                    center_compact(area, 76, 22),
                    &rows,
                    &self.bindings,
                    p,
                );
            }
        } else if let Some(ActiveModal::Shortcuts(pane)) = &self.modal {
            let dim_region = self.layout.above_composer();
            pane.draw(
                frame,
                dim_region,
                self.layout.composer_area,
                &self.bindings,
                p,
            );
        } else if let Some(ActiveModal::Settings(picker)) = &self.modal {
            let mut values = self.preferences.values;
            values.light = self.palette.light;
            picker.draw(frame, center(area, 80, 65), values, p);
        } else if let Some(ActiveModal::Grants(pane)) = &mut self.modal {
            pane.draw(frame, center(area, 94, 90), p);
        } else if let Some(ActiveModal::Usage(pane)) = &mut self.modal {
            let mut values = self.preferences.values;
            values.light = self.palette.light;
            let context = crate::usage::Context::of(
                super::status::rows(&self.session, &self.workspace, &self.permissions),
                self.permissions.policy.as_deref(),
                &self.usage,
                &self.transcript,
                values,
            );
            pane.draw(frame, center(area, 94, 90), &context, p);
        } else if let Some(ActiveModal::Crew(pane)) = &mut self.modal {
            // The hub reads the live roster as it draws.
            let (session, workspace) = (&self.session, &self.workspace);
            pane.refresh(super::workspace::roster(
                session,
                workspace,
                &self.permissions,
                &self.switcher,
            ));
            pane.draw(
                frame,
                center(area, 94, 90),
                &super::workspace::recipient(session, workspace),
                p,
            );
        } else if let Some(ActiveModal::Command { pane, .. }) = &mut self.modal {
            pane.draw(frame, center(area, 94, 90), p);
        } else if let Some(ActiveModal::Agents(picker)) = &mut self.modal {
            picker.draw(frame, center_compact(area, 66, 18), p);
        } else if let Some(ActiveModal::Checkpoints(picker)) = &mut self.modal {
            picker.draw(frame, center_compact(area, 78, 22), p);
        } else if let Some(ActiveModal::Models(picker)) = &mut self.modal {
            picker.draw(
                frame,
                center_compact(area, 76, 22),
                self.session.model.as_ref(),
                p,
            );
        } else if let Some(ActiveModal::Projects(picker)) = &mut self.modal {
            dim_buffer(frame.buffer_mut(), area);
            picker.draw(
                frame,
                center_compact(area, 84, 20),
                &self.workspace.stateengine,
                p,
            );
        } else if let Some(ActiveModal::Sessions(picker)) = &mut self.modal {
            let (agents, pins) = (&self.session.agents, &self.session.session_pins);
            picker.draw(
                frame,
                center_compact(area, 72, 20),
                agents,
                pins,
                self.session.catalog,
                p,
            );
        }
    }

    fn draw_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        crate::ui::chrome::draw_footer(self, frame, area);
    }
}

fn dim_buffer(buf: &mut ratatui::buffer::Buffer, area: Rect) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_style(cell.style().add_modifier(ratatui::style::Modifier::DIM));
            }
        }
    }
}

fn center(area: Rect, width: u16, height: u16) -> Rect {
    let w = area.width.saturating_mul(width) / 100;
    let h = area.height.saturating_mul(height) / 100;
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn center_compact(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let w = max_width
        .min(area.width.saturating_sub(4))
        .max(area.width.min(20));
    let h = max_height
        .min(area.height.saturating_sub(2))
        .max(area.height.min(8));
    Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    }
}
