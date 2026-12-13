use super::*;

struct Profile(std::path::PathBuf);
impl Profile {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "grapt-session-pins-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&root)?;
        Ok(Self(root))
    }
}
impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn saved_pins_quick_slots_and_delayed_server_search_preserve_the_composer(
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile::new()?;
    let rows = agents()?;
    let pins = assert_pin_persistence(&profile, &rows)?;
    let (backend, commands, _) = backend();
    let mut ui = Ui::new(false);
    ui.session.edit().agents = rows.into_iter().take(3).collect();
    for (index, row) in ui.session.edit().agents.iter_mut().enumerate() {
        row.row.detail.updated_ms = Some((index as u64 + 1) * 86_400_000);
        row.row.detail.directory = Some(if index == 1 { "/a" } else { "/z" }.into());
    }
    ui.input.composer.insert_str("unchanged draft");
    ui.modal = Some(ActiveModal::Sessions(Picker::new(&ui.session.agents)));
    let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
    handle_key(
        KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert_eq!(
        open_picker(&ui).and_then(|p| p.selected(&ui.session.agents, &ui.session.session_pins)),
        Some(&ui.session.agents[2].row.id)
    );
    handle_key(ctrl('g'), &mut ui, &backend)?;
    handle_key(
        KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert_eq!(
        open_picker(&ui).and_then(|p| p.selected(&ui.session.agents, &ui.session.session_pins)),
        Some(&ui.session.agents[1].row.id)
    );
    ui.session.edit().session_pins = pins;
    assert_eq!(crate::draft(&ui), "unchanged draft");
    crate::keys::handle_at(ctrl('x'), &mut ui, &backend, std::time::Duration::ZERO)?;
    crate::keys::handle_at(
        KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
        &mut ui,
        &backend,
        std::time::Duration::from_millis(10),
    )?;
    assert!(
        matches!(commands.try_recv()?, Command::Select(request) if request.id == ui.session.agents[1].row.id)
    );
    assert_delayed_session_search(&mut ui, &backend, &commands)?;
    std::fs::write(
        profile.0.join("tui.json"),
        r#"{"keybindings":{"bindings":{"models":"leader 1"}}}"#,
    )?;
    ui.bindings = crate::keybindings::Bindings::load(&profile.0)?;
    assert!(ui
        .bindings
        .shortcut(crate::actions::Action::SessionSlot(1))
        .is_none());
    crate::keys::handle_at(ctrl('x'), &mut ui, &backend, std::time::Duration::ZERO)?;
    crate::keys::handle_at(
        KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
        &mut ui,
        &backend,
        std::time::Duration::from_millis(10),
    )?;
    assert!(matches!(commands.try_recv()?, Command::Models));
    assert!(matches!(ui.modal, Some(ActiveModal::Models(_))));
    assert_eq!(crate::draft(&ui), "unchanged draft");
    Ok(())
}

fn assert_pin_persistence(
    profile: &Profile,
    rows: &[Agent],
) -> Result<Pins, Box<dyn std::error::Error>> {
    let mut pins = Pins::load(&profile.0)?;
    for row in rows.iter().take(10) {
        pins.toggle(row.row.id.clone())?;
    }
    let mut pins = Pins::load(&profile.0)?;
    assert_eq!(pins.slot(9), Some(&rows[8].row.id));
    assert!(pins.slot(10).is_none());
    pins.toggle(rows[0].row.id.clone())?;
    assert_eq!(Pins::load(&profile.0)?.slot(1), Some(&rows[1].row.id));
    let path = profile.0.join("session-pins.json");
    std::fs::rename(&path, profile.0.join("saved-pins.json"))?;
    std::fs::create_dir(&path)?;
    assert!(
        Pins::load(&profile.0).is_err(),
        "unreadable preferences cannot become absent preferences"
    );
    assert!(pins.toggle(rows[1].row.id.clone()).is_err());
    assert_eq!(
        pins.slot(1),
        Some(&rows[1].row.id),
        "failed saves retain the previous pins"
    );
    std::fs::remove_dir(&path)?;
    std::fs::rename(profile.0.join("saved-pins.json"), &path)?;
    Ok(pins)
}

fn assert_delayed_session_search(
    ui: &mut Ui,
    backend: &crate::backend::Backend,
    commands: &crate::Commands,
) -> Result<(), Box<dyn std::error::Error>> {
    ui.modal = Some(ActiveModal::Sessions(Picker::new(&ui.session.agents)));
    crate::keys::paste("Remote", ui);
    crate::ui_ops::sessions::poll_search(ui, backend, std::time::Duration::from_millis(149));
    assert!(commands.try_recv().is_err());
    crate::ui_ops::sessions::poll_search(ui, backend, std::time::Duration::from_millis(150));
    assert!(matches!(commands.try_recv()?, Command::SessionSearch(query) if query == "Remote"));
    let mut remote = ui.session.agents[0].clone();
    remote.row.id = session_id("ses_remote_search")?;
    remote.row.title = "Remote match".into();
    crate::ui_ops::sessions::session_message(
        ui,
        Message::Search(Search {
            query: "Old".into(),
            result: Ok(vec![remote.clone()]),
            reach: grapt_client::CatalogReach::Read,
        }),
    );
    assert!(open_picker(ui)
        .and_then(|p| p.selected(&ui.session.agents, &ui.session.session_pins))
        .is_none());
    crate::ui_ops::sessions::session_message(
        ui,
        Message::Search(Search {
            query: "Remote".into(),
            result: Ok(vec![remote.clone()]),
            reach: grapt_client::CatalogReach::Read,
        }),
    );
    handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ui,
        backend,
    )?;
    assert!(
        matches!(commands.try_recv()?, Command::Select(request) if request.id == remote.row.id)
    );
    assert_eq!(crate::draft(ui), "unchanged draft");
    Ok(())
}

#[test]
fn kss_picker_management_requires_confirmation_and_keeps_the_draft_on_refusal(
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile::new()?;
    let (backend, commands, _) = backend();
    let mut ui = Ui::new(false);
    ui.session.edit().session_pins = Pins::load(&profile.0)?;
    ui.session.edit().agents = agents()?.into_iter().take(2).collect();
    let id = ui.session.agents[0].row.id.clone();
    ui.session.edit().session_pins.toggle(id.clone())?;
    ui.modal = Some(ActiveModal::Sessions(Picker::new(&ui.session.agents)));
    ui.input.composer.insert_str("human draft");
    let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
    let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);
    handle_key(ctrl('d'), &mut ui, &backend)?;
    assert!(commands.try_recv().is_err());
    handle_key(plain(KeyCode::Esc), &mut ui, &backend)?;
    handle_key(ctrl('r'), &mut ui, &backend)?;
    crate::keys::paste("Renamed", &mut ui);
    handle_key(plain(KeyCode::Enter), &mut ui, &backend)?;
    let Command::ManageSession(request) = commands.try_recv()? else {
        return Err("rename request missing".into());
    };
    assert!(
        matches!(&request, Request::Rename { id: target, title } if target == &id && title == "Renamed")
    );
    crate::ui_ops::sessions::session_message(
        &mut ui,
        Message::Managed {
            request,
            result: Err(grapt_client::ClientError::InvalidInput("refused").into()),
            refresh_error: None,
        },
    );
    assert!(
        ui.session.session_pins.contains(&id)
            && ui.session.agents.iter().any(|row| row.row.id == id)
    );
    handle_key(plain(KeyCode::Esc), &mut ui, &backend)?;
    handle_key(ctrl('d'), &mut ui, &backend)?;
    handle_key(plain(KeyCode::Enter), &mut ui, &backend)?;
    let Command::ManageSession(request) = commands.try_recv()? else {
        return Err("delete request missing".into());
    };
    assert!(matches!(&request, Request::Delete { id: target } if target == &id));
    handle_key(plain(KeyCode::Enter), &mut ui, &backend)?;
    assert!(
        commands.try_recv().is_err(),
        "pending confirmation cannot duplicate deletion"
    );
    let second_id = ui.session.agents[1].row.id.clone();
    crate::ui_ops::views::select_view(&mut ui, &backend, second_id)?;
    let Command::Select(_) = commands.try_recv()? else {
        return Err("newer view missing".into());
    };
    assert!(!ui.accept_selection_update(Some(crate::backend::CommandId::TEST), &mut []));
    crate::ui_ops::sessions::session_message(
        &mut ui,
        Message::Managed {
            request,
            result: Ok(()),
            refresh_error: None,
        },
    );
    assert!(!ui.session.session_pins.contains(&id));
    assert!(ui.session.agents.iter().all(|row| row.row.id != id));
    let missing = ui.session.agents[0].clone();
    ui.session
        .edit()
        .session_pins
        .toggle(missing.row.id.clone())?;
    ui.modal = Some(ActiveModal::Sessions(Picker::new(&ui.session.agents)));
    crate::keys::paste(&missing.row.title, &mut ui);
    crate::ui_ops::sessions::session_message(
        &mut ui,
        Message::Search(Search {
            query: missing.row.title.clone(),
            result: Ok(vec![missing.clone()]),
            reach: grapt_client::CatalogReach::Read,
        }),
    );
    crate::ui_ops::sessions::session_message(
        &mut ui,
        Message::Unavailable {
            id: missing.row.id.clone(),
        },
    );
    assert!(!ui.session.session_pins.contains(&missing.row.id));
    assert!(open_picker(&ui).is_some_and(|picker| picker
        .selected(&ui.session.agents, &ui.session.session_pins)
        .is_none()));
    assert_eq!(crate::draft(&ui), "human draft");
    Ok(())
}

/// A checkpoint's follow-up hint belongs to the Session it ran in: switching
/// drops it, so a rewind settling in the next Session never shows it.
#[test]
fn a_session_switch_drops_a_pending_checkpoint_hint() -> Result<(), Box<dyn std::error::Error>> {
    let (backend, commands, _) = backend();
    let mut ui = Ui::new(false);
    ui.session.edit().agents = agents()?.into_iter().take(2).collect();
    ui.session.edit().checkpoint_next = Some("Conversation rewound. Run /undo to review.");
    let second = ui.session.agents[1].row.id.clone();
    crate::ui_ops::views::select_view(&mut ui, &backend, second)?;
    assert!(matches!(commands.try_recv()?, Command::Select(_)));
    assert!(ui.session.checkpoint_next.is_none());
    Ok(())
}

/// A rewind's completion, as the backend settles it.
fn rewound(effect: crate::backend::commands::Effect) -> crate::backend::commands::Completion {
    let notice = "Conversation rewound; files unchanged.".to_owned();
    crate::backend::commands::Completion {
        prepared_prompt: None,
        prepared_files: Vec::new(),
        text: "/rewind 1".into(),
        session: None,
        consume: false,
        replacement: Some("reopened".into()),
        view: Some(crate::backend::commands::View::Notice(notice.clone())),
        notice,
        sent: false,
        read: None,
        change: None,
        setting: None,
        content: None,
        effect,
        shell: None,
    }
}

/// A rewind-then-undo's pointer to `/undo` leads the rewind's own notice,
/// which stays shown, and is spent once the rewind settles.
#[test]
fn a_checkpoint_hint_leads_the_notice_of_the_rewind_it_follows() {
    let mut ui = Ui::new(false);
    ui.session.edit().checkpoint_next = Some("Conversation rewound. Run /undo to review.");
    ui.command_update(rewound(crate::backend::commands::Effect::Reopened));
    assert!(ui.session.checkpoint_next.is_none());
    let shown = ui.notices.command_notice.clone().unwrap_or_default();
    assert!(
        shown.starts_with("Conversation rewound. Run /undo"),
        "{shown}"
    );
    // Nothing reopened: the hint is dropped, not shown.
    ui.session.edit().checkpoint_next = Some("Conversation rewound. Run /undo to review.");
    ui.command_update(rewound(crate::backend::commands::Effect::None));
    assert!(ui.session.checkpoint_next.is_none());
    assert!(!ui
        .notices
        .command_notice
        .clone()
        .unwrap_or_default()
        .contains("/undo"));
}
