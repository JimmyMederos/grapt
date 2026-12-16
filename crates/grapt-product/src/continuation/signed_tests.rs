use super::*;
use grapt_provider::BlockOrdinal;

fn replay() -> String {
    serde_json::json!({"kind":"anthropic-thinking-v1","thinking":"inspect the file","signature":"PC_SIGNATURE_NEVER_PROSE","binding":vec![0u8;32]}).to_string()
}

#[tokio::test]
async fn pc_public_hydration_never_reads_or_displays_private_replay_artifacts() -> Result<(), String>
{
    let mut fixture = Fixture::new("pc-public-replay")?;
    fixture.close();
    let store =
        EventStore::open(&fixture.database, "pc-public").map_err(|error| error.to_string())?;
    let target = crate::production::tests::projection_target()?;
    let hub = crate::application::event_hub()?;
    let (app, _driver) = crate::application::test_provider::open(
        &fixture._scratch.0,
        store,
        &target,
        hub,
        crate::plugin_runtime::PluginRuntime::empty(),
    )
    .map_err(|error| error.to_string())?;
    let artifacts = FilesystemArtifactStore::open(
        fixture._scratch.0.join("dogfood-artifacts"),
        crate::application::PRODUCTION_ARTIFACT_KEY.to_vec(),
        Box::new(FixedClock),
    )
    .map_err(|error| error.to_string())?;
    let mut owner = DurableAttemptOwner::elect_owned(
        app.inbox_gateway(),
        artifacts,
        Arc::new(FixedClock),
        Arc::new(CountingIds::default()),
        NoLiveSubscribers,
        fixture.session.clone(),
        StepNumber::new(1).ok_or("step")?,
        None,
    )
    .await
    .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new("pat_pc_private").ok_or("attempt")?,
        })
        .await
        .map_err(|error| error.to_string())?;
    let block = BlockOrdinal::new(0);
    for fragment in [
        AttemptFragment::ReasoningOpened {
            block,
            state: AdapterState::none(),
        },
        AttemptFragment::ReasoningClosed {
            block,
            state: AdapterState::retain(replay()).map_err(|error| error.to_string())?,
        },
    ] {
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(fragment),
            })
            .await
            .map_err(|error| error.to_string())?;
    }
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::Stop,
        })
        .await
        .map_err(|error| error.to_string())?;
    drop(owner);
    let session = fixture.session.clone();
    let message = app.on_writer(move |inbox| {
        let history = SessionHistoryStore::over(inbox.store())
            .fold(&session)
            .map_err(|error| error.to_string())?;
        history
            .messages()
            .map_err(|error| error.to_string())?
            .into_iter()
            .next()
            .ok_or_else(|| "message".to_owned())
    })??;
    let before = app.assistant_json(&fixture.session, &message)?;
    assert!(!before.contains("PC_SIGNATURE_NEVER_PROSE"));
    let content = message.content.as_ref().ok_or("content")?;
    let reference = content.items().first().ok_or("opaque item")?.item.payload();
    let identity = reference.id().as_str();
    std::fs::remove_file(
        fixture
            ._scratch
            .0
            .join("dogfood-artifacts")
            .join("objects")
            .join(identity.get(..2).ok_or("shard")?)
            .join(identity),
    )
    .map_err(|error| error.to_string())?;
    assert_eq!(
        app.assistant_json(&fixture.session, &message)?,
        before,
        "public hydration must not materialize private replay bytes"
    );
    Ok(())
}
