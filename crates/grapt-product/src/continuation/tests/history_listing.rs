//! Compare the tool's header-only view with the typed public page.
use super::*;
use crate::tools::read_history::{read, Request};
use grapt_session::shell::{self, ShellOutput, ShellResult, ShellStatus};

#[tokio::test]
async fn read_history_matches_public_metadata_across_rewind() -> Result<(), String> {
    let (mut fixture, app, _driver) = long_session("listing-parity").await?;
    bind_artifacts(&mut fixture, &app)?;
    compact(&fixture, 1)?;
    let session = fixture.session.clone();
    let clock = app.clock.clone();
    let ids = app.ids.clone();
    app.on_writer(move |held| -> Result<(), String> {
        let authorities = grapt_types::DeterministicAuthorities::new(&*clock, &*ids);
        let message = "msg_listing_shell"
            .parse::<MessageId>()
            .map_err(|e| e.to_string())?;
        let shell = shell::start(
            held.store_mut(),
            &authorities,
            &session,
            &message,
            "echo test",
            None,
        )
        .map_err(|e| e.to_string())?;
        let result = ShellResult {
            status: ShellStatus::Exited,
            exit: Some(0),
            output: Some(ShellOutput {
                text: "test".into(),
                size: 4,
                truncated: false,
            }),
            detail: None,
        };
        shell::end(held.store_mut(), &authorities, &session, &shell, &result)
            .map_err(|e| e.to_string())
    })??;
    let last = "msg_listing_rewind"
        .parse::<MessageId>()
        .map_err(|e| e.to_string())?;
    promote_test_input(&app.inbox_gateway(), &fixture.session, &last, "rewind this")?;
    for rewound in [false, true] {
        if rewound {
            rewind_before(&app, &fixture.session, last.clone())?;
        }
        let session = fixture.session.clone();
        let public = app.read_blocking(
            move |read| {
                let query =
                    crate::application::decode(json!({"limit":"16"})).map_err(|e| e.to_string())?;
                let page = crate::history::messages_get(
                    read,
                    &session,
                    query,
                    grapt_api::wire::MessageListView::Durable,
                )
                .map_err(|e| format!("{e:?}"))?;
                serde_json::to_value(page).map_err(|e| e.to_string())
            },
            std::convert::identity,
        )?;
        let expected = public["data"]
            .as_array()
            .ok_or("page")?
            .iter()
            .map(|row| json!({"id":row["id"],"type":row["type"],"time":row["time"]}))
            .collect::<Vec<_>>();
        let bytes = read(
            &app,
            &fixture.session,
            Request::List {
                cursor: None,
                max_bytes: None,
            },
        )
        .map_err(|e| e.to_string())?;
        let listing: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        assert_eq!(listing["messages"], json!(expected));
        assert_eq!(
            expected.iter().any(|row| row["id"] == last.as_str()),
            !rewound
        );
        for kind in ["assistant", "compaction", "shell"] {
            assert!(expected.iter().any(|row| row["type"] == kind), "{kind}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn read_history_checks_compaction_size_before_loading_the_summary() -> Result<(), String> {
    let (mut fixture, app, _driver) = long_session("listing-summary-size").await?;
    bind_artifacts(&mut fixture, &app)?;
    compact(&fixture, 1)?;
    let conn = rusqlite::Connection::open(&fixture.database).map_err(|e| e.to_string())?;
    // The stored length fits the DTO by itself. The public notice takes it one byte over.
    let changed = conn
        .execute(
            "UPDATE event SET data=json_set(data,'$.summary.artifact.length',262113)
         WHERE aggregate_id=?1 AND type='session.compaction.ended.2'",
            [fixture.session.as_str()],
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(changed, 1);
    let bytes = read(
        &app,
        &fixture.session,
        Request::List {
            cursor: None,
            max_bytes: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let listing: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let header = &listing["messages"][0];
    assert_eq!(header["type"], "system");
    assert_eq!(header["time"], json!({"created":0.0}));
    let id = header["id"]
        .as_str()
        .ok_or("missing id")?
        .parse::<MessageId>()
        .map_err(|e| e.to_string())?;
    let raw = message_json(&app, &fixture.session, &id)?.ok_or("missing compaction")?;
    let public: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    assert_eq!(public["data"]["metadata"]["unreadableMessage"], true);
    for key in ["type", "id", "time"] {
        assert_eq!(header[key], public["data"][key]);
    }
    Ok(())
}
