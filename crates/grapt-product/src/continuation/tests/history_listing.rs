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
