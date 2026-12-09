//! A create that fails after opening its file makes the turn's undo unavailable.
use super::*;
use grapt_runtime::BoundedToolInput;
use grapt_session::inbox::InboxGatewayOwner;
use grapt_store::{EventStore, OsRandomIds, SystemClock};
use std::path::PathBuf;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn prepared(
    root: &Path,
    input: &BoundedToolInput,
    text: bool,
) -> Result<patch::PatchPlan, Box<dyn std::error::Error>> {
    let prepared = if text {
        patch::apply_patch::prepare(root, input)?
    } else {
        patch::prepare(root, input)?
    };
    let crate::dogfood::tools::EffectTarget::Coding(super::super::CodingTarget::Patch(plan)) =
        prepared.target
    else {
        return Err("fixture did not prepare a patch".into());
    };
    Ok(plan)
}

/// A fresh workspace, profile and session whose turn the test fills.
struct Turn {
    service: PathBuf,
    root: PathBuf,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
    artifacts: Arc<FilesystemArtifactStore>,
    owner: InboxGatewayOwner,
    session: SessionId,
    // Declared last so the directory outlives every handle into it.
    _scratch: Scratch,
}

fn open_turn() -> Result<Turn, Box<dyn std::error::Error>> {
    let ids = Arc::new(OsRandomIds::seed()?);
    let clock = Arc::new(SystemClock);
    let scratch =
        Scratch(std::env::temp_dir().join(format!("undo-uncertain-{}", ids.mint().as_str())));
    let service = scratch.0.join("profile");
    let root = scratch.0.join("workspace");
    std::fs::create_dir_all(&service)?;
    std::fs::create_dir(&root)?;
    let root = std::fs::canonicalize(root)?;
    let artifacts = Arc::new(FilesystemArtifactStore::open(
        service.join("artifacts"),
        vec![7; 32],
        Box::new(SystemClock),
    )?);
    let mut store = EventStore::open_in_memory()?;
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_uncertain_fixture").ok_or("project")?,
        "/fixture",
        "uncertain create",
    )?;
    let authorities = grapt_types::DeterministicAuthorities::new(&*clock, &*ids);
    let session: SessionId =
        grapt_session::create_session(&mut store, &authorities, &seed, &mut [])?.session;
    let owner = InboxGatewayOwner::start(store, grapt_store::gateway::GatewayConfig::default())?;
    Ok(Turn {
        service,
        root,
        ids,
        clock,
        artifacts,
        owner,
        session,
        _scratch: scratch,
    })
}

/// The create that fails after opening `created.txt`, in the ordinary write,
/// text patch or structured patch input shape.
fn failing_create(
    text: bool,
    ordinary: bool,
) -> Result<BoundedToolInput, Box<dyn std::error::Error>> {
    let failing = if ordinary {
        serde_json::json!({"path":"created.txt","content":"bytes"})
    } else if text {
        serde_json::json!({"input":"*** Begin Patch\n*** Add File: created.txt\n+bytes\n*** End Patch"})
    } else {
        serde_json::json!({"operations":[{"op":"create","path":"created.txt","content":"bytes"}]})
    };
    Ok(BoundedToolInput::new(serde_json::to_vec(&failing)?)?)
}

#[tokio::test]
async fn pu_incomplete_creates_make_prompt_undo_unavailable(
) -> Result<(), Box<dyn std::error::Error>> {
    for format in 0..3 {
        let text = format == 1;
        let ordinary = format == 2;
        // Bound first so the scratch directory is removed last.
        let Turn {
            _scratch,
            service,
            root,
            ids,
            clock,
            artifacts,
            owner,
            session,
        } = open_turn()?;
        let gateway = owner.handle();
        let input: MessageId = "msg_uncertain".parse()?;
        let call = |name: &str| ToolCallId::new(name).ok_or("call identity");
        let context = |call| FileContext {
            service: &service,
            artifacts: &artifacts,
            gateway: &gateway,
            clock: clock.clone(),
            ids: ids.clone(),
            session: &session,
            input: &input,
            call,
        };
        // An earlier complete patch in the same turn would otherwise be the
        // whole undo proposal, silently leaving the uncertain file behind.
        let first = BoundedToolInput::new(serde_json::to_vec(&serde_json::json!({"operations":[
            {"op":"create","path":"a.txt","content":"complete agent create"}
        ]}))?)?;
        let first_call = call("call_complete")?;
        run(
            context(&first_call),
            &root,
            &prepared(&root, &first, false)?,
            &first,
        )
        .await
        .map_err(|failure| failure.detail)?;
        let failing = failing_create(text, ordinary)?;
        let plan = if ordinary {
            None
        } else {
            Some(prepared(&root, &failing, text)?)
        };
        let failing_call = call("call_uncertain")?;
        super::super::patch::CREATE_WRITE_FAULT.with(|fault| fault.set(true));
        let result = if let Some(plan) = plan {
            run(context(&failing_call), &root, &plan, &failing).await
        } else {
            let crate::dogfood::tools::EffectTarget::Coding(target) =
                super::super::prepare(&root, crate::dogfood::tools::WRITE_TOOL, &failing)?.target
            else {
                return Err("fixture did not prepare an ordinary write".into());
            };
            run_file(
                context(&failing_call),
                &root,
                super::super::file_effects::prepare_write(&root, &target, &failing)?,
            )
            .await
        };
        let failure = result.err().ok_or("the injected create failure applied")?;
        assert!(
            failure.detail.contains("injected create write failure"),
            "{}",
            failure.detail
        );
        assert!(
            root.join("created.txt").try_exists()?,
            "the fault must fire after the create opened its file"
        );
        let workspace = Workspace::open(
            &service,
            &root,
            Arc::clone(&artifacts),
            clock.clone(),
            ids.clone(),
        )?;
        let store = owner.close().await?;
        let selection = workspace.select(&store, &session);
        let refusal = selection
            .err()
            .ok_or("undo selected a turn whose create left uncertain bytes")?;
        assert!(
            refusal.to_string().contains("file undo is unavailable")
                && refusal.to_string().contains("uncertain"),
            "text={text}, ordinary={ordinary}: {refusal}"
        );
    }
    Ok(())
}
