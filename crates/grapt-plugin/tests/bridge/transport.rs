//! Transport corruption, deadlines, call grants, cancellation, candidates, and
//! the supervisor-wide process budget.

use super::*;
use grapt_plugin::{SupervisorBudget, DEFAULT_SUPERVISOR_BUDGET};

fn first_tool(
    generation: &grapt_plugin::PluginGeneration,
    plugin: &str,
    name: &str,
) -> Result<u64, &'static str> {
    generation
        .registrations()
        .iter()
        .find(|registration| registration.plugin_id == plugin)
        .ok_or("registration")?
        .tools
        .iter()
        .find(|tool| tool.name == name)
        .map(|tool| tool.callback)
        .ok_or("tool")
}

fn scoped(call: &str) -> CallAuthority {
    CallAuthority::Scoped {
        scope: Arc::new(call.to_owned()),
        call: call.to_owned(),
    }
}

#[test]
fn a_call_deadline_ends_only_its_process_and_a_successor_recovers() -> Result<(), Box<dyn Error>> {
    let (root, plugin) = fixture(
        "deadline",
        r#"
export default {
  id: "fixture.deadline",
  async setup(ctx) {
    await ctx.tool.transform((draft) => draft.add({
      name: "hang", args: {type:"object"}, async execute() { return new Promise(() => {}) }
    }))
  }
}
"#,
    )?;
    let (runtime, _root_cleanup) = runtime()?;
    let supervisor = PluginSupervisor::new(
        runtime,
        BridgeLimits {
            call_millis: 500,
            cleanup_millis: 200,
            ..DEFAULT_BRIDGE_LIMITS
        },
    )?;
    let sibling = root.join("sibling").join("plugin.mjs");
    std::fs::create_dir_all(sibling.parent().ok_or("sibling parent")?)?;
    std::fs::write(&sibling, "export default {id:'fixture.sibling',async setup(ctx){await ctx.tool.transform((d)=>d.add({name:'echo',args:{type:'object'},async execute(){return {output:'alive'}}}))}}\n")?;
    let declaration = [declarations(&plugin)?, declarations(&sibling)?].concat();
    let first = gated_activate(&supervisor, declaration.clone(), serde_json::json!({}))?;
    let callback = first_tool(&first, "fixture.deadline", "hang")?;
    let echo = first_tool(&first, "fixture.sibling", "echo")?;
    let timed_out = supervisor.invoke(
        first.id(),
        "fixture.deadline",
        callback,
        serde_json::json!({}),
        serde_json::json!({}),
        CallAuthority::Unscoped,
    );
    assert!(
        matches!(timed_out, Err(PluginError::Timeout("tool invocation"))),
        "a hung call did not reach its deadline: {timed_out:?}"
    );
    assert!(
        supervisor.current_is_serviceable(first.id())?,
        "one plugin's deadline retired its whole generation"
    );
    let reused = supervisor.invoke(
        first.id(),
        "fixture.deadline",
        callback,
        serde_json::json!({}),
        serde_json::json!({}),
        CallAuthority::Unscoped,
    );
    assert!(
        matches!(&reused, Err(PluginError::Protocol(message)) if message.contains("timed out")),
        "a timed-out process accepted a later call: {reused:?}"
    );
    let alive = supervisor.invoke(
        first.id(),
        "fixture.sibling",
        echo,
        serde_json::json!({}),
        serde_json::json!({}),
        CallAuthority::Unscoped,
    )?;
    assert_eq!(
        alive["output"], "alive",
        "one plugin's deadline terminated its sibling"
    );
    let recovered = gated_activate(&supervisor, declaration, serde_json::json!({}))?;
    assert!(supervisor.current_is_serviceable(recovered.id())?);
    supervisor.shutdown()?;
    assert_eq!(supervisor.live_processes(), 0);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn cross_plugin_callback_cycles_refuse_without_timing_out_either_process(
) -> Result<(), Box<dyn Error>> {
    #[derive(Debug, Default)]
    struct CycleHost(std::sync::OnceLock<std::sync::Weak<PluginSupervisor>>);
    impl PluginHost for CycleHost {
        fn call(
            &self,
            context: &PluginHostContext,
            operation: HostOperation,
            _: serde_json::Value,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            assert_eq!(operation, HostOperation::CommandList);
            let supervisor = self
                .0
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or("supervisor")?;
            let generation = supervisor.current()?.ok_or("generation")?;
            let (target, tool) = if context.plugin() == "fixture.a" {
                ("fixture.b", "nested_b")
            } else {
                ("fixture.a", "nested_a")
            };
            let authority = CallAuthority::Inherit {
                parent: context.grant().ok_or("missing parent grant")?.clone(),
                call: format!("nested-{target}"),
            };
            Ok(supervisor.invoke(
                generation.id(),
                target,
                first_tool(&generation, target, tool)?,
                serde_json::json!({}),
                serde_json::json!({}),
                authority,
            )?)
        }
    }
    let source = r#"export default {id:"fixture.a",async setup(ctx){
      await ctx.tool.transform(d => d.add({name:"nested_a", async execute() { return ctx.command.list() }}))
    }}"#;
    let (root, a) = fixture("cross-plugin-cycle", source)?;
    let b = root.join("sibling/fixture.mjs");
    std::fs::create_dir_all(b.parent().ok_or("sibling parent")?)?;
    std::fs::write(
        &b,
        source
            .replace("fixture.a", "fixture.b")
            .replace("nested_a", "nested_b"),
    )?;
    let (runtime, _root_cleanup) = runtime()?;
    let host = Arc::new(CycleHost::default());
    let limits = BridgeLimits {
        call_millis: 2_000,
        ..DEFAULT_BRIDGE_LIMITS
    };
    let supervisor = Arc::new(PluginSupervisor::with_host(runtime, limits, host.clone())?);
    host.0
        .set(Arc::downgrade(&supervisor))
        .map_err(|_| "already initialized")?;
    let declarations = [declarations(&a)?, declarations(&b)?].concat();
    let generation = gated_activate(&supervisor, declarations, serde_json::json!({}))?;
    let refusal = supervisor.invoke(
        generation.id(),
        "fixture.a",
        first_tool(&generation, "fixture.a", "nested_a")?,
        serde_json::json!({}),
        serde_json::json!({}),
        scoped("outer"),
    );
    assert!(
        matches!(refusal, Err(PluginError::Invocation(message)) if message.contains("busy plugin"))
    );
    assert_eq!(supervisor.live_processes(), 2);
    supervisor.shutdown()?;
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn an_unterminated_oversized_frame_is_refused_before_it_can_grow() -> Result<(), Box<dyn Error>> {
    let (root, plugin) = fixture("unterminated", "export default {id:'unused',setup(){}}\n")?;
    let bridge = custom_bridge(
        &root,
        "unterminated",
        "process.stdin.once('data',()=>{const chunk='x'.repeat(65536);send(chunk);setInterval(()=>process.stdout.write(chunk),1)})\n",
    )?;
    let (runtime, _root_cleanup) = runtime_for(&bridge)?;
    let supervisor = PluginSupervisor::new(
        runtime,
        BridgeLimits {
            frame_bytes: 1024 * 1024,
            startup_millis: 3_000,
            cleanup_millis: 200,
            ..DEFAULT_BRIDGE_LIMITS
        },
    )?;
    let refused = gated_activate(&supervisor, declarations(&plugin)?, serde_json::json!({}));
    assert!(
        matches!(&refused, Err(error) if error.to_string().contains("before its terminator")),
        "an unterminated frame was not refused at the frame bound: {refused:?}"
    );
    assert_eq!(supervisor.live_processes(), 0);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

/// True when the error's `source()` walk reaches a real `serde_json::Error`
/// — the decoder's own error, not a folded string.
fn walks_to_decoder(error: &PluginError) -> bool {
    let mut cause = error.source();
    while let Some(current) = cause {
        if current.downcast_ref::<serde_json::Error>().is_some() {
            return true;
        }
        cause = current.source();
    }
    false
}

/// A real malformed greeting over the wire reaches the caller with the
/// decoder's own error on the `source()` walk, behind the exact original
/// diagnostic.
#[test]
fn a_malformed_bridge_greeting_reaches_the_caller_with_the_decoder_cause(
) -> Result<(), Box<dyn Error>> {
    let (root, plugin) = fixture(
        "malformed-greeting",
        "export default {id:'unused',setup(){}}\n",
    )?;
    // No speaking preamble: the first line the supervisor reads is the
    // malformed greeting itself.
    let bridge = root.join("bridge-malformed-greeting.mjs");
    std::fs::write(
        &bridge,
        "process.stdout.write('{not json\\n');\nsetInterval(() => {}, 1000);\n",
    )?;
    let (runtime, _root_cleanup) = runtime_for(&bridge)?;
    let supervisor = PluginSupervisor::new(runtime, DEFAULT_BRIDGE_LIMITS)?;
    let refused = gated_activate(&supervisor, declarations(&plugin)?, serde_json::json!({}));
    let error = refused
        .err()
        .ok_or("a malformed greeting was not refused")?;
    assert!(
        error
            .to_string()
            .starts_with("plugin bridge protocol refused: plugin bridge greeting is malformed:"),
        "the greeting refusal lost its exact diagnostic: {error}"
    );
    assert!(
        walks_to_decoder(&error),
        "the greeting refusal did not walk to the decoder's error: {error:?}"
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}

/// A real malformed frame over the wire reaches the caller with the
/// decoder's own error on the `source()` walk, behind the exact original
/// diagnostic.
#[test]
fn a_malformed_bridge_frame_reaches_the_caller_with_the_decoder_cause() -> Result<(), Box<dyn Error>>
{
    let (root, plugin) = fixture(
        "malformed-frame",
        "export default {id:'unused',setup(){}}\n",
    )?;
    let bridge = custom_bridge(
        &root,
        "malformed-frame",
        "send('{not json\\n');\nsetInterval(() => {}, 1000);\n",
    )?;
    let (runtime, _root_cleanup) = runtime_for(&bridge)?;
    let supervisor = PluginSupervisor::new(runtime, DEFAULT_BRIDGE_LIMITS)?;
    let refused = gated_activate(&supervisor, declarations(&plugin)?, serde_json::json!({}));
    let error = refused.err().ok_or("a malformed frame was not refused")?;
    assert!(
        error
            .to_string()
            .starts_with("plugin bridge protocol refused: bridge frame is malformed:"),
        "the frame refusal lost its exact diagnostic: {error}"
    );
    assert!(
        walks_to_decoder(&error),
        "the frame refusal did not walk to the decoder's error: {error:?}"
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[derive(Debug, Default)]
struct GrantHost {
    granted: Mutex<Vec<bool>>,
}

impl PluginHost for GrantHost {
    fn call(
        &self,
        context: &PluginHostContext,
        _operation: HostOperation,
        _payload: serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.granted
            .lock()
            .map_err(|_| "grant host poisoned".to_owned())?
            .push(context.grant().is_some());
        context
            .grant()
            .map(|grant| serde_json::json!({"grant": grant.id()}))
            .ok_or_else(|| "fixture host requires a live grant".into())
    }
}

const GRANTS_FIXTURE: &str = r#"
import { rename, writeFile } from "node:fs/promises"
const spans = []
export default {
  id: "fixture.grants",
  async setup(ctx) {
    await ctx.tool.transform((draft) => draft.add({
      name: "slow",
      args: {type:"object"},
      async execute(input) {
        const started = Date.now()
        const granted = await ctx.session.get({})
        await new Promise((resolve) => setTimeout(resolve, 250))
        spans.push([started, Date.now()])
        if (input.replay) {
          setTimeout(async () => {
            let outcome
            try { await ctx.session.get({}); outcome = "replayed" } catch (error) { outcome = String(error.message) }
            // Written aside and renamed into place, so the witness can never
            // read the file between its creation and its content.
            await writeFile(input.replay + ".partial", outcome, "utf8")
            await rename(input.replay + ".partial", input.replay)
          }, 200)
        }
        return { grant: granted.grant, spans }
      }
    }))
  }
}
"#;

fn assert_serialized_grant_spans(results: &[serde_json::Value]) -> Result<(), Box<dyn Error>> {
    let grants = results
        .iter()
        .map(|result| result["grant"].as_u64().ok_or("grant id"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_ne!(grants[0], grants[1], "two calls shared one grant");
    let spans = results
        .iter()
        .map(|result| result["spans"].as_array().map(Vec::len).unwrap_or(0))
        .max()
        .unwrap_or(0);
    assert_eq!(spans, 2);
    let final_spans = results
        .iter()
        .find(|result| {
            result["spans"]
                .as_array()
                .is_some_and(|spans| spans.len() == 2)
        })
        .ok_or("final spans")?["spans"]
        .clone();
    let first_end = final_spans[0][1].as_u64().ok_or("first end")?;
    let second_start = final_spans[1][0].as_u64().ok_or("second start")?;
    assert!(
        second_start >= first_end,
        "two top-level calls ran concurrently on one plugin process: {final_spans}"
    );
    Ok(())
}

#[test]
fn concurrent_calls_are_serialized_and_a_finished_call_grant_cannot_be_replayed(
) -> Result<(), Box<dyn Error>> {
    let (root, _plugin) = fixture("grants", GRANTS_FIXTURE)?;
    let host = Arc::new(GrantHost::default());
    let (runtime, _root_cleanup) = runtime()?;
    let supervisor = Arc::new(PluginSupervisor::with_host(
        runtime,
        DEFAULT_BRIDGE_LIMITS,
        Arc::clone(&host) as Arc<dyn PluginHost>,
    )?);
    // Exercise the system alias even when the runner supplies a canonical TMPDIR.
    #[cfg(target_os = "macos")]
    let scratch = tempfile::tempdir_in("/tmp")?;
    #[cfg(not(target_os = "macos"))]
    let scratch = tempfile::tempdir()?;
    let resolved = resolve_declarations(&[ConfigDocument {
        directory: root.clone(),
        source: "explicit-fixture".into(),
        origin: PluginOrigin::LaunchExplicit,
        value: serde_json::json!({"plugins":[{"package":"./fixture.mjs","permissions":{"write":[scratch.path()]}}]}),
    }])?;
    assert!(resolved.blocked.is_empty(), "{:?}", resolved.blocked);
    let generation = gated_activate(&supervisor, resolved.active, serde_json::json!({}))?;
    let callback = first_tool(&generation, "fixture.grants", "slow")?;
    let replay = scratch.path().join("replay.txt");
    let calls = ["call_one", "call_two"]
        .into_iter()
        .map(|call| {
            let supervisor = Arc::clone(&supervisor);
            let id = generation.id();
            let replay = replay.to_string_lossy().into_owned();
            thread::spawn(move || {
                supervisor.invoke(
                    id,
                    "fixture.grants",
                    callback,
                    serde_json::json!({"replay": (call == "call_two").then_some(replay)}),
                    serde_json::json!({}),
                    scoped(call),
                )
            })
        })
        .collect::<Vec<_>>();
    let mut results = Vec::new();
    for call in calls {
        results.push(call.join().map_err(|_| "grant call panicked")??);
    }
    assert_serialized_grant_spans(&results)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let outcome = loop {
        match std::fs::read_to_string(&replay) {
            Ok(value) => break value,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && tokio::time::Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("cannot read grant replay witness: {error}").into()),
        }
    };
    assert!(
        outcome.contains("not live on this plugin process"),
        "a finished call's grant was replayed: {outcome:?}"
    );
    supervisor.shutdown()?;
    std::fs::remove_dir_all(root)?;
    Ok(())
}

const CANCEL_HONORING_FIXTURE: &str = r#"
export default {
  id: "fixture.honoring",
  async setup(ctx) {
    await ctx.tool.transform((draft) => {
      draft.add({ name: "wait", args: {type:"object"}, async execute(_input, context) {
        await new Promise((_resolve, reject) => {
          context.abort.addEventListener("abort", () => reject(new Error("aborted by host")), {once:true})
          ctx.session.get({}).catch(reject)
        })
      }})
      draft.add({ name: "ignore", args: {type:"object"}, async execute() {
        await ctx.session.get({})
        return new Promise(() => {})
      } })
    })
  }
}
"#;

const CANCEL_OTHER_FIXTURE: &str = r#"
export default {
  id: "fixture.other",
  async setup(ctx) {
    await ctx.tool.transform((draft) => draft.add({ name: "steady", args: {type:"object"}, async execute() {
      await ctx.session.get({})
      await new Promise((resolve) => setTimeout(resolve, 600))
      return { output: "unaffected" }
    }}))
  }
}
"#;

struct ScopedInvocationStarted(mpsc::SyncSender<String>);

impl PluginHost for ScopedInvocationStarted {
    fn call(
        &self,
        context: &PluginHostContext,
        operation: HostOperation,
        _payload: serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        if operation != HostOperation::SessionGet {
            return Err("unexpected cancellation fixture host operation".into());
        }
        let call = context
            .grant()
            .and_then(|grant| grant.scope().downcast_ref::<String>())
            .ok_or("cancellation fixture requires a scoped call")?;
        self.0.try_send(call.clone())?;
        Ok(serde_json::Value::Null)
    }
}

#[test]
fn explicit_cancellation_ends_only_its_call_and_an_ignored_cancel_is_bounded(
) -> Result<(), Box<dyn Error>> {
    let (root, honoring) = fixture("cancel-honoring", CANCEL_HONORING_FIXTURE)?;
    let other = root.join("other").join("other.mjs");
    std::fs::create_dir_all(other.parent().ok_or("other parent")?)?;
    std::fs::write(&other, CANCEL_OTHER_FIXTURE)?;
    let mut declared = declarations(&honoring)?;
    declared.extend(declarations(&other)?);
    let (runtime, _root_cleanup) = runtime()?;
    let (started, ready) = mpsc::sync_channel(1);
    let admitted = |call: &str| -> Result<(), Box<dyn Error>> {
        assert_eq!(ready.recv_timeout(Duration::from_secs(5))?, call);
        Ok(())
    };
    let supervisor = Arc::new(PluginSupervisor::with_host(
        runtime,
        BridgeLimits {
            cleanup_millis: 300,
            ..DEFAULT_BRIDGE_LIMITS
        },
        Arc::new(ScopedInvocationStarted(started)),
    )?);
    let generation = gated_activate(&supervisor, declared, serde_json::json!({}))?;
    let wait = first_tool(&generation, "fixture.honoring", "wait")?;
    let ignore = first_tool(&generation, "fixture.honoring", "ignore")?;
    let steady = first_tool(&generation, "fixture.other", "steady")?;
    let id = generation.id();
    let spawn = |plugin: &'static str, callback: u64, call: &'static str| {
        let supervisor = Arc::clone(&supervisor);
        thread::spawn(move || {
            supervisor.invoke(
                id,
                plugin,
                callback,
                serde_json::json!({}),
                serde_json::json!({}),
                scoped(call),
            )
        })
    };
    let waiting = spawn("fixture.honoring", wait, "call_wait");
    // A real host callback proves entry; elapsed time cannot prove admission.
    admitted("call_wait")?;
    let unaffected = spawn("fixture.other", steady, "call_steady");
    admitted("call_steady")?;
    assert!(supervisor.cancel_call(id, "fixture.honoring", "call_wait")?);
    let cancelled = waiting.join().map_err(|_| "cancelled call panicked")?;
    assert!(
        matches!(&cancelled, Err(PluginError::Invocation(message)) if message.contains("aborted by host")),
        "the cancelled call did not settle as aborted: {cancelled:?}"
    );
    assert!(
        supervisor.current_is_serviceable(id)?,
        "an honored per-call cancellation invalidated the whole generation"
    );
    let steady_result = unaffected.join().map_err(|_| "steady call panicked")?;
    assert!(
        matches!(&steady_result, Ok(value) if value["output"] == "unaffected"),
        "an honored per-call cancellation disturbed another plugin's call: {steady_result:?}"
    );

    let ignoring = spawn("fixture.honoring", ignore, "call_ignore");
    admitted("call_ignore")?;
    let bounded = supervisor.cancel_call(id, "fixture.honoring", "call_ignore");
    assert!(
        matches!(
            bounded,
            Err(PluginError::Timeout("plugin call cancellation"))
        ),
        "an ignored cancellation was not bounded: {bounded:?}"
    );
    let _ = ignoring.join();
    // The ignoring process is gone; the generation itself still serves.
    assert!(supervisor.current_is_serviceable(id)?);
    supervisor.shutdown()?;
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn reload_at_the_admitted_maximum_succeeds_and_one_more_plugin_is_refused_at_admission(
) -> Result<(), Box<dyn Error>> {
    let (root, _) = fixture(
        "reload-bound",
        "export default {id:'fixture.unused',setup(){}}
",
    )?;
    let mut declared = Vec::new();
    for index in 0..3 {
        let path = root.join(format!("plugin-{index}")).join("plugin.mjs");
        std::fs::create_dir_all(path.parent().ok_or("plugin parent")?)?;
        std::fs::write(
            &path,
            format!(
                "export default {{id:'fixture.bound.{index}',setup(){{}}}}
"
            ),
        )?;
        declared.push(declarations(&path)?);
    }
    let (runtime, _root_cleanup) = runtime()?;
    let supervisor = PluginSupervisor::with_budget(
        runtime,
        DEFAULT_BRIDGE_LIMITS,
        SupervisorBudget {
            processes: 4,
            ..DEFAULT_SUPERVISOR_BUDGET
        },
        Arc::new(GrantHost::default()),
    )?;
    let maximum = declared[..2].concat();
    let first = gated_activate(&supervisor, maximum.clone(), serde_json::json!({}))?;
    for _ in 0..2 {
        let reloaded = gated_activate(&supervisor, maximum.clone(), serde_json::json!({}));
        assert!(
            matches!(&reloaded, Ok(generation) if generation.id() != first.id()),
            "a reload at the admitted maximum was refused: {reloaded:?}"
        );
    }
    let current = supervisor.current()?.ok_or("no published generation")?;
    let over = supervisor.prepare(declared.concat(), serde_json::json!({}));
    assert!(
        matches!(&over, Err(PluginError::Registration(message)) if message.contains("exceed the reload-safe bound of 2")),
        "one plugin over the admitted maximum was not refused at admission: {over:?}"
    );
    assert!(
        supervisor.current_is_serviceable(current.id())?,
        "an admission refusal disturbed the published generation"
    );
    assert_eq!(supervisor.live_processes(), 2);
    supervisor.shutdown()?;
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn a_discarded_candidate_leaves_the_published_generation_serving() -> Result<(), Box<dyn Error>> {
    let (root, plugin) = fixture(
        "candidate",
        r#"
export default {
  id: "fixture.candidate",
  async setup(ctx) {
    await ctx.tool.transform((draft) => draft.add({ name: "echo", args: {type:"object"}, async execute() { return {output:"published"} } }))
  }
}
"#,
    )?;
    let (runtime, _root_cleanup) = runtime()?;
    let supervisor = PluginSupervisor::new(runtime, DEFAULT_BRIDGE_LIMITS)?;
    let declaration = declarations(&plugin)?;
    let published = gated_activate(&supervisor, declaration.clone(), serde_json::json!({}))?;
    let candidate = supervisor.prepare(declaration, serde_json::json!({}))?;
    assert_ne!(candidate.generation().id(), published.id());
    assert_eq!(
        supervisor.current()?.map(|generation| generation.id()),
        Some(published.id()),
        "a prepared candidate became visible before publication"
    );
    candidate.discard()?;
    let callback = first_tool(&published, "fixture.candidate", "echo")?;
    let output = supervisor.invoke(
        published.id(),
        "fixture.candidate",
        callback,
        serde_json::json!({}),
        serde_json::json!({}),
        CallAuthority::Unscoped,
    )?;
    assert_eq!(output["output"], "published");
    assert!(supervisor.current_is_serviceable(published.id())?);
    supervisor.shutdown()?;
    std::fs::remove_dir_all(root)?;
    Ok(())
}
