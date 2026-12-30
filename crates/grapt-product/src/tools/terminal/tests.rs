use super::*;

mod interrupt;
mod login;
#[cfg(target_os = "macos")]
mod macos;
mod observed;
#[cfg(unix)]
mod recovery;
#[cfg(unix)]
mod running;
#[cfg(windows)]
mod windows_spawn;

fn session(value: &str) -> Result<SessionId, String> {
    value
        .parse()
        .map_err(|error| format!("test Session identity: {error}"))
}
fn operation(value: &str) -> Result<OperationId, String> {
    OperationId::new(value).ok_or_else(|| "test operation identity".into())
}
pub(super) fn spec(root: &Path, command: &str, tty: bool) -> Result<ExecSpec, String> {
    let environment = shell_environment::Environment::parent()?;
    let (program, arguments, cmd_shell) =
        super::command::resolve(None, command, false, &environment)
            .map_err(|error| error.to_string())?;
    Ok(ExecSpec {
        origin: None,
        grant: None,
        command: command.into(),
        cwd: root.to_owned(),
        program,
        arguments,
        environment,
        cmd_shell,
        login: false,
        tty,
        wait_ms: 250,
        timeout_ms: 10_000,
        page_bytes: 40_000,
    })
}
fn stdin_spec(operation: OperationId, chars: &str, wait_ms: u64, cursor: Option<u64>) -> StdinSpec {
    StdinSpec {
        operation,
        chars: chars.into(),
        return_on_output: false,
        wait_ms,
        page_bytes: 40_000,
        cursor,
        line: None,
        resolved: None,
        shell_containment: grapt_permission::preset::ShellContainment::Uncontained,
    }
}

fn json(bytes: &[u8]) -> Result<serde_json::Value, String> {
    serde_json::from_slice(bytes).map_err(|error| error.to_string())
}
#[cfg(unix)]
fn failure(error: mcp_call::EffectFailure) -> String {
    error.detail
}

#[cfg(unix)]
async fn await_output(entry: &Entry, expected: &str) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let changed = entry.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let data = lock(&entry.observation);
                let page = data.output.page(0, 40_000, data.pipe.is_settled())?;
                if String::from_utf8_lossy(&page.bytes).contains(expected) {
                    return Ok(());
                }
                if data.exit.is_some() && data.pipe.is_settled() {
                    return Err(format!("fixture ended without {expected:?}"));
                }
            }
            changed.await;
        }
    })
    .await
    .map_err(|_| format!("fixture output {expected:?} was not observed within five seconds"))?
}

/// Wait for the child's marker without acknowledging the initial page.
#[cfg(unix)]
async fn start_ready(
    registry: &TerminalRegistry,
    owner: &SessionId,
    id: &OperationId,
    request: ExecSpec,
    marker: &str,
) -> Result<Delivery, Box<dyn std::error::Error>> {
    let (bytes, delivery) = registry
        .exec(owner, id.clone(), request)
        .await
        .map_err(failure)?;
    let first = json(&bytes)?;
    assert_eq!(first["status"], "running", "{first}");
    assert_eq!(first["done"], false);
    let entry = registry.lookup(owner, id).await?;
    await_output(&entry, marker).await?;
    Ok(delivery)
}

#[cfg(unix)]
async fn settled_report(entry: &Entry) -> Result<serde_json::Value, String> {
    let wait = observe(entry, 30_000, 40_000, Some(0), false);
    if let Ok(result) = tokio::time::timeout(Duration::from_secs(30), wait).await {
        let (bytes, _) = result.map_err(|error| error.to_string())?;
        let report = json(&bytes)?;
        if report["done"] == true {
            return Ok(report);
        }
    }
    entry.cancel();
    Err("shell fixture did not settle within thirty seconds; cancelled owned entry".into())
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn shell_fixture_completion_deadline_cancels_its_owned_entry(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let entry = waiting_entry(&registry, &scratch.0)?;
    let error = settled_report(&entry)
        .await
        .err()
        .ok_or("an unsettled shell fixture passed its completion deadline")?;
    assert!(error.contains("did not settle within thirty seconds"));
    assert!(
        supervise::start(Arc::clone(&entry), entry.spec.clone()).is_err(),
        "an expired shell fixture could still start its child"
    );
    assert!(lock(&entry.control).is_none());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn named_bash_and_login_false_reach_the_actual_child() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_shell_choice")?;
    let script = "test -n \"$BASH_VERSION\" || exit 23; if shopt -q login_shell; then printf grapt-fixture-login=yes; else printf grapt-fixture-login=no; fi";
    for (ordinal, (login, expected)) in [
        (None, "grapt-fixture-login=no"),
        (Some(false), "grapt-fixture-login=no"),
        (Some(true), "grapt-fixture-login=yes"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut args = serde_json::json!({
            "cmd":script, "shell":"bash", "yield_time_ms":5000,
        });
        if let Some(login) = login {
            args["login"] = login.into();
        }
        let input =
            BoundedToolInput::new(serde_json::to_vec(&args).map_err(|error| error.to_string())?)
                .map_err(|error| error.to_string())?;
        let mut request = arguments::decode_exec(
            &scratch.0,
            &input,
            shell_environment::Environment::parent()?,
        )
        .map_err(|error| error.to_string())?;
        // A poll may report a running child. Shell selection does not promise
        // completion within that poll, so force an immediate observation.
        request.wait_ms = 0;
        let id = operation(&format!("op_shell_choice_{ordinal}"))?;
        let (_, delivery) = registry
            .exec(&owner, id.clone(), request)
            .await
            .map_err(failure)?;
        delivery.captured();
        let entry = registry
            .lookup(&owner, &id)
            .await
            .map_err(|error| error.to_string())?;
        let output = settled_report(&entry).await?;
        assert_eq!(output["exit_code"], 0, "{output}");
        let text = output["output"].as_str().ok_or("shell output absent")?;
        if login == Some(true) {
            assert!(text.contains(expected), "{output}");
        } else {
            assert_eq!(text, expected);
        }
        assert_eq!(output["done"], true);
    }
    Ok(())
}

#[tokio::test]
async fn reservations_and_foreign_handles_obey_session_and_global_bounds() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let owner = session("ses_terminal_owner")?;
    let foreign = session("ses_terminal_foreign")?;
    let registry = TerminalRegistry::default();
    let mut entries = Vec::new();
    for index in 0..SESSION_RESOURCES {
        let id = operation(&format!("op_terminal_{index}"))?;
        entries.push(
            registry
                .reserve(owner.clone(), id, spec(&scratch.0, "printf ok", false)?)
                .map_err(|error| error.to_string())?,
        );
    }
    assert!(registry
        .reserve(
            owner.clone(),
            operation("op_overfull")?,
            spec(&scratch.0, "printf bad", false)?
        )
        .is_err());
    assert!(registry
        .lookup(&foreign, &entries[0].operation)
        .await
        .is_err());
    assert!(registry.lookup(&owner, &entries[0].operation).await.is_ok());
    let _interaction = entries[0].acquire().map_err(|error| error.to_string())?;
    assert!(
        entries[0].acquire().is_err(),
        "parallel writes were admitted"
    );
    for index in 1..=7 {
        let owner = session(&format!("ses_other_{index}"))?;
        for ordinal in 0..SESSION_RESOURCES {
            registry
                .reserve(
                    owner.clone(),
                    operation(&format!("op_other_{index}_{ordinal}"))?,
                    spec(&scratch.0, "printf ok", false)?,
                )
                .map_err(|error| error.to_string())?;
        }
    }
    assert!(registry
        .reserve(
            foreign,
            operation("op_global_overfull")?,
            spec(&scratch.0, "printf bad", false)?
        )
        .is_err());
    Ok(())
}

pub(super) fn waiting_entry(
    registry: &TerminalRegistry,
    root: &Path,
) -> Result<Arc<Entry>, Box<dyn std::error::Error>> {
    Ok(registry.reserve(
        session("ses_wait")?,
        operation("op_wait")?,
        spec(root, "exit 31", false)?,
    )?)
}

#[tokio::test(start_paused = true)]
async fn readiness_preserves_pages_and_respects_both_wait_deadlines(
) -> Result<(), Box<dyn std::error::Error>> {
    use tokio::time::Instant;

    let registry = TerminalRegistry::default();
    let entry = waiting_entry(&registry, Path::new("."))?;
    let start = Instant::now();
    let publish = async {
        tokio::time::sleep(Duration::from_millis(230)).await;
        lock(&entry.observation).output.append(b"ready\nnext")?;
        entry.changed.notify_waiters();
        Ok::<_, &'static str>(())
    };
    let (first, published) = tokio::join!(observe(&entry, 250, 6, None, true), publish);
    published?;
    let (first, cursor) = first?;
    assert_eq!(start.elapsed(), Duration::from_millis(250));
    assert_eq!(json(&first)?["has_more_output"], true);
    assert_eq!(cursor, 6);
    let (next, _) = observe(&entry, 5_000, 40, Some(cursor), true).await?;
    assert_eq!(json(&next)?["output"], "next");
    assert_eq!(start.elapsed(), Duration::from_millis(250));
    let (default, _) = observe(&entry, 5_000, 40, Some(cursor), false).await?;
    assert_eq!(json(&default)?["output"], "next");
    assert_eq!(start.elapsed(), Duration::from_millis(5_250));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn readiness_coalesces_from_the_first_complete_scalar_until_settled_or_50ms(
) -> Result<(), Box<dyn std::error::Error>> {
    for settle in [false, true] {
        let registry = TerminalRegistry::default();
        let entry = waiting_entry(&registry, Path::new("."))?;
        let publish = |bytes: &[u8]| {
            lock(&entry.observation).output.append(bytes)?;
            entry.changed.notify_waiters();
            Ok::<_, &'static str>(())
        };
        publish(&[0xf0])?;
        let start = tokio::time::Instant::now();
        let burst = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            publish(&[0x9f, 0x98, 0x80])?;
            if settle {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let mut data = lock(&entry.observation);
                data.exit = Some(ShellTerminal::Exited(0));
                data.pipe = PipeState::Drained;
                data.cleanup = CleanupState::Complete;
                entry.changed.notify_waiters();
            } else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                publish(b"second")?;
            }
            Ok::<_, &'static str>(())
        };
        let (result, sent) = tokio::join!(observe(&entry, 5_000, 40, None, true), burst);
        sent?;
        let report = json(&result?.0)?;
        assert_eq!(report["output"], if settle { "😀" } else { "😀second" });
        assert_eq!(report["done"], settle);
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(if settle { 110 } else { 150 })
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn closed_streams_do_not_end_a_running_process() -> Result<(), Box<dyn std::error::Error>> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_closed_streams")?;
    let id = operation("op_closed_streams")?;
    let mut request = spec(&scratch.0, "exec >&- 2>&-; exec /bin/sleep 30", false)?;
    request.wait_ms = 1_000;
    let (bytes, delivery) = registry
        .exec(&owner, id.clone(), request)
        .await
        .map_err(failure)?;
    let report = json(&bytes)?;
    assert_eq!(report["pipe"], "drained", "{report}");
    assert_eq!(report["status"], "running");
    let entry = registry.lookup(&owner, &id).await?;
    delivery.captured();
    entry.cancel();
    let stopped = settled_report(&entry).await?;
    assert_eq!(stopped["status"], "cancelled");
    assert_eq!(stopped["cleanup"], "complete");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn short_command_returns_full_output_and_confirmed_cleanup() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_short")?;
    let mut request = spec(&scratch.0, "printf first; sleep 0.01; printf last", false)?;
    // Linux also confirms group cleanup by scanning the host process table.
    request.wait_ms = 1_500;
    let (bytes, delivery) = registry
        .exec(&owner, operation("op_short")?, request)
        .await
        .map_err(failure)?;
    let report = json(&bytes)?;
    assert_eq!(report["output"], "firstlast");
    assert_eq!(report["exit_code"], 0);
    assert_eq!(report["pipe"], "drained");
    assert_eq!(report["cleanup"], "complete");
    assert_eq!(report["done"], true);
    delivery.captured();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn real_pty_accepts_input_and_keeps_retryable_output_after_exit(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_interactive")?;
    let id = operation("op_interactive")?;
    let command = "test -t 0 && test -t 1 || exit 17; printf 'ready> '; IFS= read -r word; printf '\\nreply=%s\\n' \"$word\"";
    let request = spec(&scratch.0, command, true)?;
    let delivery = start_ready(&registry, &owner, &id, request, "ready>").await?;
    delivery.captured();
    let request = stdin_spec(id.clone(), "hello\n", 5_000, None);
    let (last, delivery) = registry.stdin(&owner, &request).await.map_err(failure)?;
    let last = json(&last)?;
    assert_eq!(last["exit_code"], 0);
    assert_eq!(last["done"], true);
    assert!(last["output"]
        .as_str()
        .is_some_and(|text| text.contains("reply=hello")));
    delivery.captured();
    let retry = StdinSpec {
        chars: String::new(),
        cursor: Some(0),
        ..request
    };
    let (retried, delivery) = registry.stdin(&owner, &retry).await.map_err(failure)?;
    assert!(json(&retried)?["output"]
        .as_str()
        .is_some_and(|text| text.contains("ready>") && text.contains("reply=hello")));
    delivery.captured();
    assert!(registry
        .lookup(&session("ses_foreign")?, &id)
        .await
        .is_err());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn background_timeout_retains_output_and_does_not_confuse_exit_with_drain(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_background")?;
    let id = operation("op_background")?;
    let request = spec(&scratch.0, "printf before; /bin/sleep 30", false)?;
    let delivery = start_ready(&registry, &owner, &id, request, "before").await?;
    delivery.captured();
    let poll = stdin_spec(id, "", 15_000, Some(0));
    let (last, delivery) = registry.stdin(&owner, &poll).await.map_err(failure)?;
    let last = json(&last)?;
    assert_eq!(last["status"], "timed_out");
    assert_eq!(last["done"], true);
    assert_eq!(last["pipe"], "drained");
    assert_eq!(last["cleanup"], "complete");
    assert_eq!(last["output"], "before");
    delivery.captured();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn discarded_spawn_result_stops_the_process_and_does_not_advance_output_cursor(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_discarded")?;
    let id = operation("op_discarded")?;
    let request = spec(&scratch.0, "printf saved; /bin/sleep 10", false)?;
    let delivery = start_ready(&registry, &owner, &id, request, "saved").await?;
    drop(delivery);
    let poll = stdin_spec(id, "", 5_000, None);
    let (last, delivery) = registry.stdin(&owner, &poll).await.map_err(failure)?;
    let last = json(&last)?;
    assert_eq!(last["status"], "cancelled");
    assert_eq!(last["done"], true);
    assert_eq!(last["output"], "saved");
    delivery.captured();
    Ok(())
}

#[tokio::test]
async fn only_empty_owned_polls_use_the_read_only_permission_resource() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_poll_permissions")?;
    let id = operation("op_poll_permissions")?;
    registry
        .reserve(
            owner.clone(),
            id.clone(),
            spec(&scratch.0, "approved command", false)?,
        )
        .map_err(|error| error.to_string())?;
    let make_input = |chars: &str| {
        BoundedToolInput::new(
            serde_json::to_vec(&serde_json::json!({"session_id":id.as_str(),"chars":chars}))
                .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())
    };
    let poll = registry
        .prepare_stdin(&scratch.0, &owner, &make_input("")?)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(poll.action, "shell.poll");
    assert_eq!(poll.resource, "session terminal output");
    let write = registry
        .prepare_stdin(&scratch.0, &owner, &make_input("rm file\n")?)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(write.action, "shell");
    assert!(write.resource.contains("approved command") && write.resource.contains("rm file"));
    assert_ne!(write.capability, poll.capability);
    assert!(registry
        .prepare_stdin(
            &scratch.0,
            &session("ses_foreign_permissions")?,
            &make_input("")?
        )
        .await
        .is_err());
    Ok(())
}

/// Review HOLD: a destructive command typed in pieces is
/// decided whole, and input too long or edited to read asks.
#[tokio::test]
async fn split_terminal_input_is_decided_as_the_line_it_completes() -> Result<(), String> {
    use grapt_permission::preset::{decide, Effect, Layer, Preset};
    let scratch = super::super::tests::Scratch::new()?;
    let root = path_text(&scratch.0);
    let registry = TerminalRegistry::default();
    let owner = session("ses_split_input")?;
    let id = operation("op_split_input")?;
    let entry = registry
        .reserve(owner.clone(), id.clone(), spec(&scratch.0, "bash", false)?)
        .map_err(|error| error.to_string())?;
    let layers = [
        Layer::owner(),
        Layer::preset_in(Preset::Maintainer, Some(&root)),
        Layer {
            name: grapt_permission::preset::LayerName::Config,
            rules: vec![
                grapt_permission::preset::Rule::new("shell", "*", Effect::Allow),
                grapt_permission::preset::Rule::destructive("shell", Effect::Ask, Some(&root)),
            ],
            floor: false,
            compose: grapt_permission::preset::Compose::Override,
        },
    ];
    // Each allowed piece is delivered; an asked one is refused.
    let send = async |chars: &str| -> Result<Effect, String> {
        let input = BoundedToolInput::new(
            serde_json::to_vec(&serde_json::json!({"session_id":id.as_str(),"chars":chars}))
                .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let write = registry
            .prepare_stdin(&scratch.0, &owner, &input)
            .await
            .map_err(|error| error.to_string())?;
        let effect = decide(&write.action, &[&write.resource], &layers).effect;
        let EffectTarget::TerminalStdin(spec) = write.target else {
            return Err("stdin target".into());
        };
        if effect == Effect::Allow {
            entry.record_input(spec.line.as_ref(), true);
        }
        Ok(effect)
    };
    assert_eq!(send("rm -").await?, Effect::Allow);
    assert_eq!(send("rf build\n").await?, Effect::Ask);
    // The refused piece was never delivered: the line is still `rm -`.
    assert_eq!(send("r build\n").await?, Effect::Ask);
    assert_eq!(send("x\n").await?, Effect::Allow);
    assert_eq!(send("ls\n").await?, Effect::Allow);
    // An escaped Enter continues the line,
    assert_eq!(send("r\\\n").await?, Effect::Allow);
    assert_eq!(send("m -rf build\n").await?, Effect::Ask);
    assert_eq!(send("\n").await?, Effect::Allow);
    // and so does a quote left open.
    assert_eq!(send("echo '").await?, Effect::Allow);
    // Read alone, a piece cannot be hidden by the quote left open before it,
    assert_eq!(send("rm -rf build\n").await?, Effect::Ask);
    // and joined to that quote it reads as the shell would run it.
    assert_eq!(send("'\nrm -rf build\n").await?, Effect::Ask);
    assert_eq!(send("'\n").await?, Effect::Allow);
    assert_eq!(send("git reset \u{3}ls\n").await?, Effect::Allow);
    // An editor can ignore Ctrl-D, joining what surrounds it.
    assert_eq!(send("rm -\u{4}rf build\n").await?, Effect::Ask);
    assert_eq!(send("rmx\u{7f} -rf build\n").await?, Effect::Ask);
    // An unfinished line too long to keep asks from then on.
    assert_eq!(send(&"a".repeat(40 * 1024)).await?, Effect::Allow);
    assert_eq!(send(&"b".repeat(40 * 1024)).await?, Effect::Allow);
    assert_eq!(send("c").await?, Effect::Ask);
    assert_eq!(send("\nls\n").await?, Effect::Ask);
    // Input delivered uncertainly, or never decided, leaves the line unknown.
    let unread = format!("\n{}", grapt_permission::command_safety::UNREAD_INPUT);
    let other = registry
        .reserve(
            owner.clone(),
            operation("op_uncertain_input")?,
            spec(&scratch.0, "bash", false)?,
        )
        .map_err(|error| error.to_string())?;
    let (section, line) = other.input_line("ls\n");
    assert_eq!(section, "");
    other.record_input(Some(&line), false);
    assert_eq!(other.input_line("ls\n").0, unread);
    let another = registry
        .reserve(
            owner.clone(),
            operation("op_undecided_input")?,
            spec(&scratch.0, "bash", false)?,
        )
        .map_err(|error| error.to_string())?;
    another.record_input(None, true);
    assert_eq!(another.input_line("ls\n").0, unread);
    Ok(())
}

/// Re-review probes against a real shell: neither an escaped Enter,
/// a refused piece nor a write decided before another was delivered can
/// complete a delete.
#[cfg(unix)]
#[tokio::test]
async fn a_real_shell_never_runs_a_delete_typed_around_its_decision() -> Result<(), String> {
    use grapt_permission::preset::{decide, Effect, Layer, Preset};
    let scratch = super::super::tests::Scratch::new()?;
    let victim = scratch.0.join("victim");
    std::fs::create_dir(&victim).map_err(|error| error.to_string())?;
    std::fs::write(victim.join("kept"), "kept").map_err(|error| error.to_string())?;
    let root = path_text(&scratch.0);
    let registry = TerminalRegistry::default();
    let owner = session("ses_split_shell")?;
    let id = operation("op_split_shell")?;
    let (_, delivery) = registry
        .exec(&owner, id.clone(), spec(&scratch.0, "bash", false)?)
        .await
        .map_err(failure)?;
    delivery.captured();
    let layers = [
        Layer::owner(),
        Layer::preset_in(Preset::Maintainer, Some(&root)),
        Layer {
            name: grapt_permission::preset::LayerName::Config,
            rules: vec![
                grapt_permission::preset::Rule::new("shell", "*", Effect::Allow),
                grapt_permission::preset::Rule::destructive("shell", Effect::Ask, Some(&root)),
            ],
            floor: false,
            compose: grapt_permission::preset::Compose::Override,
        },
    ];
    let prepare = async |chars: &str| -> Result<(Effect, StdinSpec), String> {
        let input = BoundedToolInput::new(
            serde_json::to_vec(&serde_json::json!({"session_id":id.as_str(),"chars":chars}))
                .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let write = registry
            .prepare_stdin(&scratch.0, &owner, &input)
            .await
            .map_err(|error| error.to_string())?;
        let effect = decide(&write.action, &[&write.resource], &layers).effect;
        let EffectTarget::TerminalStdin(spec) = write.target else {
            return Err("stdin target".into());
        };
        Ok((effect, spec))
    };
    // Prepare, decide, and deliver only what is allowed.
    let mut typed = Vec::new();
    for chars in [
        "r\\\n",
        "m -rf victim\n",
        "\n",
        "rm -",
        "rf victim\n",
        "r victim\n",
        "x\n",
    ] {
        let (effect, spec) = prepare(chars).await?;
        typed.push((chars, effect));
        if effect == Effect::Allow {
            let (_, delivery) = registry.stdin(&owner, &spec).await.map_err(failure)?;
            delivery.captured();
        }
    }
    assert_eq!(
        typed,
        [
            ("r\\\n", Effect::Allow),
            ("m -rf victim\n", Effect::Ask),
            ("\n", Effect::Allow),
            ("rm -", Effect::Allow),
            ("rf victim\n", Effect::Ask),
            ("r victim\n", Effect::Ask),
            ("x\n", Effect::Allow),
        ]
    );
    // Both decided against an empty line; the second is stale once the first
    // is delivered.
    let (first, piece) = prepare("rm -").await?;
    let (second, rest) = prepare("rf victim\n").await?;
    assert_eq!((first, second), (Effect::Allow, Effect::Allow));
    let (_, delivery) = registry.stdin(&owner, &piece).await.map_err(failure)?;
    delivery.captured();
    let stale = registry.stdin(&owner, &rest).await.err().map(failure);
    assert!(
        stale
            .as_deref()
            .is_some_and(|detail| detail.contains("changed")),
        "{stale:?}"
    );
    let (effect, spec) = prepare("x\ntest -f victim/kept && echo victim-alive\n").await?;
    assert_eq!(effect, Effect::Allow);
    let (_, delivery) = registry.stdin(&owner, &spec).await.map_err(failure)?;
    delivery.captured();
    let entry = registry
        .lookup(&owner, &id)
        .await
        .map_err(|error| error.to_string())?;
    await_output(&entry, "victim-alive").await?;
    assert!(victim.join("kept").exists());
    let (_, spec) = prepare("exit\n").await?;
    let (_, delivery) = registry.stdin(&owner, &spec).await.map_err(failure)?;
    delivery.captured();
    Ok(())
}
#[tokio::test]
async fn closing_a_session_cannot_return_capacity_while_cleanup_is_unconfirmed(
) -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_quarantine_owner")?;
    let id = operation("op_quarantine")?;
    let entry = registry
        .reserve(
            owner.clone(),
            id.clone(),
            spec(&scratch.0, "printf ok", false)?,
        )
        .map_err(|error| error.to_string())?;
    {
        // The root exited and its pipes drained, but a descendant's exit was
        // never confirmed: the settled cleanup failure.
        let mut data = lock(&entry.observation);
        data.exit = Some(ShellTerminal::Exited(0));
        data.pipe = PipeState::Drained;
        data.cleanup_error = Some(Arc::new(CleanupFailure::TestFixture(
            "terminal job still had 1 active process(es)",
        )));
    }
    drop(entry);
    registry.close_session(&owner);
    assert!(
        registry.lookup(&owner, &id).await.is_err(),
        "the closed handle stayed reachable"
    );
    assert_eq!(registry.capacity.available_permits(), GLOBAL_RESOURCES - 1);
    // Every other Session together still cannot reclaim the held capacity.
    for index in 0..GLOBAL_RESOURCES - 1 {
        let other = session(&format!("ses_quarantine_{}", index / SESSION_RESOURCES))?;
        registry
            .reserve(
                other,
                operation(&format!("op_quarantine_{index}"))?,
                spec(&scratch.0, "printf ok", false)?,
            )
            .map_err(|error| error.to_string())?;
    }
    let refused = registry.reserve(
        session("ses_quarantine_last")?,
        operation("op_quarantine_last")?,
        spec(&scratch.0, "printf bad", false)?,
    );
    assert!(refused.is_err(), "unconfirmed cleanup returned capacity");
    assert_eq!(lock(&registry.entries).quarantine.len(), 1);
    // Once cleanup completes, the next reservation prunes it and capacity returns.
    {
        let entries = lock(&registry.entries);
        let mut data = lock(&entries.quarantine[0].observation);
        data.cleanup_error = None;
        data.cleanup = CleanupState::Complete;
        data.startup_settled = true;
    }
    registry
        .reserve(
            session("ses_quarantine_last")?,
            operation("op_quarantine_after")?,
            spec(&scratch.0, "printf ok", false)?,
        )
        .map_err(|error| error.to_string())?;
    assert!(lock(&registry.entries).quarantine.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn closing_a_session_stops_its_background_process_and_forgets_the_handle(
) -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_close_terminal")?;
    let id = operation("op_close_terminal")?;
    let (_, delivery) = registry
        .exec(
            &owner,
            id.clone(),
            spec(&scratch.0, "/bin/sleep 1; printf late > late.txt", false)?,
        )
        .await
        .map_err(failure)?;
    delivery.captured();
    let entry = registry
        .lookup(&owner, &id)
        .await
        .map_err(|error| error.to_string())?;
    registry.close_session(&owner);
    assert!(registry.lookup(&owner, &id).await.is_err());
    let (output, _) = observe(&entry, 5_000, 40_000, Some(0), false)
        .await
        .map_err(|error| error.to_string())?;
    let output = json(&output)?;
    assert_eq!(output["status"], "cancelled");
    assert_eq!(output["done"], true);
    assert!(!scratch.0.join("late.txt").exists());
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn child_exit_with_a_held_stdout_reports_incomplete_cleanup_until_io_closes(
) -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_held_pipe")?;
    let id = operation("op_held_pipe")?;
    let (_, delivery) = registry
        .exec(
            &owner,
            id.clone(),
            spec(
                &scratch.0,
                "printf ready; IFS= read -r word; printf done",
                false,
            )?,
        )
        .await
        .map_err(failure)?;
    delivery.captured();
    let entry = registry
        .lookup(&owner, &id)
        .await
        .map_err(|error| error.to_string())?;
    let control = lock(&entry.control)
        .clone()
        .ok_or("process control absent")?;
    let held = lock(&control).hold_stdout_for_test()?;
    let request = stdin_spec(id.clone(), "finish\n", 5_000, Some(0));
    let (output, delivery) = registry.stdin(&owner, &request).await.map_err(failure)?;
    let output = json(&output)?;
    assert_eq!(output["exit_code"], 0);
    assert_eq!(output["pipe"], "timed-out");
    assert_eq!(output["cleanup"], "incomplete");
    assert!(output["cleanup_error"]
        .as_str()
        .is_some_and(|error| error.contains("I/O cleanup is incomplete")));
    assert_eq!(output["done"], true);
    delivery.captured();
    drop(held);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let changed = entry.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let drained = {
                let data = lock(&entry.observation);
                data.readers == 0 && !data.writer_open
            };
            if drained {
                break;
            }
            changed.await;
        }
    })
    .await
    .map_err(|_| "fixture I/O did not close")?;
    let (output, delivery) = registry
        .stdin(
            &owner,
            &StdinSpec {
                chars: String::new(),
                ..request
            },
        )
        .await
        .map_err(failure)?;
    let output = json(&output)?;
    assert_eq!(output["cleanup"], "complete");
    assert_eq!(
        output["pipe"], "timed-out",
        "a missed drain deadline must remain visible"
    );
    assert!(output.get("cleanup_error").is_none());
    assert_eq!(output["output"], "readydone");
    delivery.captured();
    Ok(())
}

#[tokio::test]
async fn cancelled_reservation_cannot_start_a_later_process(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let entry = waiting_entry(&registry, &scratch.0)?;
    registry.close_session(&entry.session);
    assert!(supervise::start(Arc::clone(&entry), entry.spec.clone()).is_err());
    assert!(
        lock(&entry.control).is_none(),
        "a cancelled reservation started a process"
    );
    assert!(lock(&entry.input).is_none());
    Ok(())
}

#[tokio::test]
async fn an_opaque_post_creation_failure_cannot_claim_no_effect_or_complete_cleanup(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    for (ordinal, uncertain) in [false, true].into_iter().enumerate() {
        let id = operation(&format!("op_spawn_failure_{ordinal}"))?;
        let entry = registry.reserve(
            session("ses_spawn_failure")?,
            id,
            spec(&scratch.0, "exit 0", false)?,
        )?;
        let failure = if uncertain {
            process::SpawnFailure::uncertain("post-creation watcher failed".into())
        } else {
            process::SpawnFailure::from(serde_json::json!({
                "enforcement":{"kind":"degraded","backend":"bwrap","reason":"shell preflight failed"},
                "ran":false
            }).to_string())
        };
        let result = settle_spawn_failure(&entry, failure).await;
        let receipt =
            sandbox::receipt(&result.detail).ok_or("spawn failure lost its execution receipt")?;
        assert_eq!(
            receipt["ran"],
            serde_json::json!((!uncertain).then_some(false))
        );
        if !uncertain {
            assert_eq!(receipt["error"], "shell preflight failed");
        }
        assert_eq!(
            matches!(result.reason, ToolFailureReason::EffectUnknown),
            uncertain
        );
        assert_eq!(entry.evictable(), !uncertain);
        let observation = lock(&entry.observation);
        if uncertain {
            assert_eq!(observation.cleanup(), CleanupState::Pending);
            assert!(result.detail.contains("do not replay"));
            assert!(observation.cleanup_error.is_some());
        } else {
            assert_eq!(observation.cleanup(), CleanupState::Complete);
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn an_immediate_timeout_can_precede_the_first_output() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let mut request = spec(&scratch.0, "/bin/sleep 10; printf too-late", false)?;
    request.timeout_ms = 1;
    request.wait_ms = 5_000;
    let (bytes, delivery) = registry
        .exec(
            &session("ses_early_timeout")?,
            operation("op_early_timeout")?,
            request,
        )
        .await
        .map_err(failure)?;
    let result = json(&bytes)?;
    assert_eq!(result["status"], "timed_out");
    assert_eq!(result["done"], true);
    assert_eq!(result["output"], "");
    delivery.captured();
    Ok(())
}

#[test]
fn nul_command_refusal_keeps_literal_shell_escape_text_valid() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let input = |cmd: &str| {
        BoundedToolInput::new(
            serde_json::to_vec(&serde_json::json!({"cmd":cmd}))
                .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())
    };
    let invalid = arguments::decode_exec(
        &scratch.0,
        &input("echo before\0echo after")?,
        shell_environment::Environment::parent()?,
    );
    assert!(invalid
        .err()
        .is_some_and(|error| error.to_string().contains("NUL")));
    let literal = r"printf '\0'";
    let prepared = arguments::decode_exec(
        &scratch.0,
        &input(literal)?,
        shell_environment::Environment::parent()?,
    )
    .map_err(|error| error.to_string())?;
    assert_eq!(prepared.command, literal);
    Ok(())
}

#[test]
fn cancelling_a_queued_spawn_releases_its_session_reservation() -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let (release, held) = std::sync::mpsc::sync_channel::<()>(1);
        let ready = Arc::new(Notify::new());
        let worker_ready = Arc::clone(&ready);
        let blocker = tokio::task::spawn_blocking(move || {
            worker_ready.notify_one();
            held.recv_timeout(Duration::from_secs(30))
        });
        tokio::time::timeout(Duration::from_secs(5), ready.notified())
            .await
            .map_err(|_| "fixture blocking worker did not become ready")?;
        let scratch = super::super::tests::Scratch::new()?;
        let registry = Arc::new(TerminalRegistry::default());
        let owner = session("ses_queued_cancel")?;
        let id = operation("op_queued_cancel")?;
        let queued_registry = Arc::clone(&registry);
        let queued_owner = owner.clone();
        let queued_id = id.clone();
        let request = spec(&scratch.0, "exit 31", false)?;
        let queued = tokio::spawn(async move {
            queued_registry
                .exec(&queued_owner, queued_id, request)
                .await
        });
        let entry = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(entry) = registry.lookup(&owner, &id).await {
                    break entry;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "fixture exec did not reserve its queued resource")?;
        queued.abort();
        if !queued.await.is_err_and(|error| error.is_cancelled()) {
            return Err("fixture exec completed before its queued startup was cancelled".into());
        }
        // Dropping the only sender also releases this worker on any error path.
        drop(release);
        let _released = blocker.await.map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !entry.evictable() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "cancelled queued startup kept a session resource reserved")?;
        assert!(
            lock(&entry.control).is_none(),
            "cancelled startup created a process"
        );
        drop(entry);
        for index in 0..SESSION_RESOURCES {
            registry
                .reserve(
                    owner.clone(),
                    operation(&format!("op_after_cancel_{index}"))?,
                    spec(&scratch.0, "exit 0", false)?,
                )
                .map_err(|error| error.to_string())?;
        }
        assert!(registry.lookup(&owner, &id).await.is_err());
        Ok(())
    })
}

#[cfg(unix)]
#[tokio::test]
async fn a_retry_cursor_past_the_observed_output_names_the_latest_returned_cursor(
) -> Result<(), Box<dyn std::error::Error>> {
    // The fixture emits exactly OUTPUT and nothing else, so waiting for the
    // whole string pins the observed total before any cursor is judged.
    const OUTPUT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let owner = session("ses_cursor_reject")?;
    let id = operation("op_cursor_reject")?;
    let request = spec(
        &scratch.0,
        &format!("printf '{OUTPUT}'; /bin/sleep 30"),
        false,
    )?;
    let delivery = start_ready(&registry, &owner, &id, request, OUTPUT).await?;
    delivery.captured();
    // One successful poll makes the latest returned cursor deterministic:
    // it is the full fixture total whether the first response captured the
    // output or not.
    let (polled, second) = registry
        .stdin(&owner, &stdin_spec(id.clone(), "", 100, None))
        .await
        .map_err(failure)?;
    let returned = json(&polled)?["output_cursor"]
        .as_u64()
        .ok_or("poll response has no output_cursor")?;
    assert_eq!(
        returned,
        OUTPUT.len() as u64,
        "fixture output must be fully captured"
    );
    second.captured();
    let rejected = returned + 4;
    let error = registry
        .stdin(&owner, &stdin_spec(id, "", 5_000, Some(rejected)))
        .await
        .err()
        .ok_or("a past-the-end cursor was accepted")?
        .detail;
    assert_eq!(
        error,
        format!(
            "cursor {rejected} is past the observed output; pass the latest returned output_cursor ({returned}) unchanged."
        )
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reaped_failures_keep_unknown_effects_without_consuming_terminal_capacity(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = TerminalRegistry::default();
    let command = spec(&scratch.0, "exit 17", false)?;
    for round in 0..2 {
        let owner = session(&format!("ses_reaped_{round}"))?;
        for index in 0..SESSION_RESOURCES {
            let id = operation(&format!("op_reaped_{round}_{index}"))?;
            let entry = registry.reserve(owner.clone(), id, command.clone())?;
            let failure = process::SpawnFailure {
                cleanup_confirmed: true,
                ..process::SpawnFailure::uncertain("lost helper receipt".into())
            };
            let result = settle_spawn_failure(&entry, failure).await;
            assert_eq!(result.reason, ToolFailureReason::EffectUnknown);
            assert!(entry.evictable());
        }
        let id = operation(&format!("op_after_reap_{round}"))?;
        let (_, delivery) = registry
            .exec(&owner, id.clone(), command.clone())
            .await
            .map_err(failure)?;
        delivery.captured();
        let entry = registry.lookup(&owner, &id).await?;
        assert_eq!(settled_report(&entry).await?["exit_code"], 17);
        drop(entry);
        registry.close_session(&owner);
        assert_eq!(registry.capacity.available_permits(), GLOBAL_RESOURCES);
    }
    Ok(())
}
