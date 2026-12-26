//! Route one prepared effect target to the owner that runs it.
use super::*;
use crate::process_control::{Attended, Detached, Patience, ShellRunError};
use grapt_types::{OperationId, RealizedEnforcement};

/// The checkpoint, formatter and diagnostics contexts a file effect runs under.
struct FileContexts<'a> {
    checkpoint: Option<coding::checkpoints::FileContext<'a>>,
    formatter: formatting::Context<'a>,
    diagnostics: diagnostics::Context<'a>,
}

impl Dispatch {
    /// Run the prepared target. The question owner is consumed only by `ask`.
    pub(super) async fn effect(
        &self,
        target: EffectTarget,
        owner: ask::Owner,
        call: &CallInput,
        records: &mut EffectRecords,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let (id, input, cancellation) = (&call.call, &call.input, &call.cancellation);
        let (root, child, parent) = (&self.workspace.root, &self.child, &self.scope.session);
        let (scope, credentials) = (&self.scope, &self.workspace.credential_environment);
        match target {
            EffectTarget::WebFetch(url) => web::run(url, cancellation)
                .await
                .map_err(mcp_call::EffectFailure::caused_by),
            EffectTarget::AgentWait { timeout_ms } => {
                agent_wait::run(child, parent, timeout_ms, cancellation)
                    .await
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::AgentList { after } => {
                agents::run_list(child, parent, after.as_ref(), cancellation)
                    .await
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::Ask(args) => {
                ask::run(self.forms.clone(), owner, args, self.hooks.as_deref(), id)
                    .await
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::Plan => Ok(plan::ACKNOWLEDGEMENT.as_bytes().to_vec()),
            EffectTarget::PlanGit(inspection) => {
                plan_mode::run_git(root, inspection, cancellation).await
            }
            EffectTarget::CodeMode { request, nested } => self.codemode(request, nested, id).await,
            EffectTarget::Read(expected) | EffectTarget::Image(expected) => {
                self.read_or_image(records.image_receipt, expected, input, records)
                    .await
            }
            EffectTarget::Lsp(query) => self.lsp(query, call.private.clone(), cancellation).await,
            EffectTarget::Edit(expected) => self.edit(&expected, call).await,
            EffectTarget::Document(expected) => documents::run_document(root, &expected, input)
                .map_err(mcp_call::EffectFailure::caused_by),
            EffectTarget::NotebookEdit(expected) => self.notebook_edit(&expected, call).await,
            EffectTarget::Coding(expected) => self.coding(&expected, call).await,
            EffectTarget::TerminalExec(spec) => self.terminal_exec(spec, records).await,
            EffectTarget::TerminalStdin(spec) => self.terminal_stdin(&spec, records).await,
            EffectTarget::Shell {
                command,
                program,
                environment,
            } => {
                self.shell(command, program, environment, call, records)
                    .await
            }
            EffectTarget::Mcp { route, arguments } => self.mcp(&route, arguments, call).await,
            EffectTarget::Plugin { route, arguments } => self.plugin(route, arguments, id).await,
            EffectTarget::IntegrationCommand { argv } => self.integration_command(argv).await,
            EffectTarget::Subagent { task, agent_type } => {
                let task = crate::application::tool_seam::SubagentTask {
                    text: &task,
                    credential_environment: credentials,
                };
                run_subagent(child, scope, agent_type.as_ref(), id, task, cancellation)
                    .await
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::AgentSpawn(task) => {
                agent_spawn::run(child, scope, id, &task, credentials)
                    .await
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::AgentInterrupt { child: target } => {
                agent_interrupt::run(child, parent, &target)
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::AgentFollowup { target, text } => {
                agent_followup::run(child, parent, &target, &scope.principal, id, &text)
                    .map_err(mcp_call::EffectFailure::from)
            }
            EffectTarget::AgentMessage { target, text } => {
                agent_message::run(child, parent, &target, id, &text, cancellation).await
            }
            EffectTarget::Skill(request) => skill::run(&self.extensions.plugins, root, request)
                .await
                .map_err(mcp_call::EffectFailure::caused_by),
            EffectTarget::ReadHistory(request) => read_history::run(child, parent, request)
                .map_err(mcp_call::EffectFailure::caused_by),
            EffectTarget::Memory(request) => self.memory(request).await,
            EffectTarget::History {
                call,
                artifact,
                cursor,
                offset,
                limit,
            } => self.history(call, artifact, cursor, offset, limit).await,
        }
    }

    async fn codemode(
        &self,
        request: grapt_tools::codemode::ExecuteRequest,
        nested: grapt_runtime::NestedTools,
        id: &ToolCallId,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        codemode::run(
            request,
            nested,
            id.clone(),
            Arc::clone(&self.workspace.workers),
            Arc::clone(&self.store.ids),
            Arc::clone(&self.store.artifacts),
        )
        .await
    }

    async fn memory(&self, request: memory::Request) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        memory::run(
            self.extensions.plugins.service_root().to_path_buf(),
            self.workspace.root.clone(),
            self.child.clone(),
            self.scope.session.clone(),
            request,
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)
    }

    async fn integration_command(
        &self,
        argv: Vec<String>,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let root = self.workspace.root.clone();
        self.workspace
            .terminals
            .run_helper_owned(self.scope.session.clone(), move |control| async move {
                effects::integration::run(root, argv, control).await
            })
            .await
            .map_err(mcp_call::EffectFailure::caused_by)
    }

    fn read_awareness_context(&self) -> read_awareness::Context<'_> {
        read_awareness::Context {
            workspace: &self.workspace,
            store: &self.store,
            session: &self.scope.session,
            machine_output: self.machine_output,
        }
    }

    async fn read_or_image(
        &self,
        explicit_image: bool,
        expected: PathBuf,
        input: &BoundedToolInput,
        records: &mut EffectRecords,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        read_awareness::run_read_or_image(
            self.read_awareness_context(),
            explicit_image,
            expected,
            input,
            &mut records.image_receipt,
        )
        .await
    }

    async fn lsp(
        &self,
        query: diagnostics::navigation::Query,
        private: Option<Arc<sandbox::PrivatePaths>>,
        cancellation: &ToolCancellation,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        diagnostics::navigation::run(
            &self.workspace.terminals.language_servers,
            &self.workspace.root,
            self.extensions.plugins.service_root(),
            &self.workspace.credential_environment,
            private,
            query,
            cancellation,
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)
    }

    /// The contexts a file effect runs under. Formatter and diagnostics
    /// settings load only for a mutation.
    async fn file_contexts<'a>(&'a self, call: &'a CallInput, mutation: bool) -> FileContexts<'a> {
        let service = self.extensions.plugins.service_root();
        let checkpoint = self
            .workspace
            .checkpoint_root
            .as_deref()
            .filter(|_| !self.workspace.ephemeral)
            .map(|service| coding::checkpoints::FileContext {
                service,
                artifacts: &self.store.artifacts,
                gateway: &self.store.gateway,
                clock: Arc::clone(&self.forms.clock) as Arc<dyn ClockAuthority + Send + Sync>,
                ids: Arc::clone(&self.store.ids) as Arc<dyn IdAuthority + Send + Sync>,
                session: &self.scope.session,
                input: &self.scope.message,
                call: &call.call,
            });
        let formatter = formatting::Context {
            root: &self.workspace.root,
            service,
            credentials: &self.workspace.credential_environment,
            process_owner: Some((&self.workspace.terminals, &self.scope.session)),
            settings: if mutation {
                formatting::Settings::load(&self.workspace.root, service)
            } else {
                Ok(formatting::Settings::default())
            },
            cancellation: &call.cancellation,
        };
        let diagnostics = diagnostics::Context {
            root: &self.workspace.root,
            service,
            credentials: &self.workspace.credential_environment,
            pool: &self.workspace.terminals.language_servers,
            consent: &call.language_servers,
            private: call.private.clone(),
            settings: if mutation {
                diagnostics::Settings::load_async(&self.workspace.root, service).await
            } else {
                Ok(diagnostics::Settings::default())
            },
            cancellation: &call.cancellation,
        };
        FileContexts {
            checkpoint,
            formatter,
            diagnostics,
        }
    }

    async fn run_external_file(
        &self,
        file: coding::file_effects::PreparedFile,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let root = self.workspace.root.clone();
        tokio::task::spawn_blocking(move || file.run_bytes(&root))
            .await
            .map_err(|error| {
                mcp_call::EffectFailure::from_source(ToolFailureReason::EffectUnknown, error)
            })?
            .map_err(mcp_call::EffectFailure::from)
    }

    async fn edit(
        &self,
        expected: &Path,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let stale =
            read_awareness::edit_stale_notice(self.read_awareness_context(), expected, &call.input)
                .await;
        let external = paths::is_outside_workspace(&self.workspace.root, expected);
        let output = match effects::prepare_edit(&self.workspace.root, expected, &call.input) {
            Ok(file) if external => self.run_external_file(file).await,
            Ok(file) => {
                let contexts = self.file_contexts(call, true).await;
                super::formatted::run_file_formatted(
                    contexts.checkpoint,
                    &self.workspace.root,
                    file,
                    contexts.formatter,
                    contexts.diagnostics,
                )
                .await
            }
            Err(reason) => Err(mcp_call::EffectFailure::caused_by(reason)),
        };
        let output = if external {
            output.and_then(coding::checkpoints::without_undo_external)
        } else if self.workspace.ephemeral {
            output.and_then(coding::checkpoints::without_undo)
        } else {
            output
        };
        read_awareness::prepend_stale_notice(output, stale)
    }

    async fn notebook_edit(
        &self,
        expected: &Path,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let external = paths::is_outside_workspace(&self.workspace.root, expected);
        let output = match documents::prepare_edit(&self.workspace.root, expected, &call.input) {
            Ok(file) if external => self.run_external_file(file).await,
            Ok(file) => {
                let contexts = self.file_contexts(call, true).await;
                super::formatted::run_file_formatted(
                    contexts.checkpoint,
                    &self.workspace.root,
                    file,
                    contexts.formatter,
                    contexts.diagnostics,
                )
                .await
            }
            Err(error) => Err(mcp_call::EffectFailure::caused_by(error)),
        };
        if external {
            output.and_then(coding::checkpoints::without_undo_external)
        } else if self.workspace.ephemeral {
            output.and_then(coding::checkpoints::without_undo)
        } else {
            output
        }
    }

    async fn coding(
        &self,
        expected: &coding::CodingTarget,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let mutation = matches!(
            expected,
            coding::CodingTarget::Patch(_)
                | coding::CodingTarget::Write(_)
                | coding::CodingTarget::Overwrite { .. }
        );
        let external_write = match expected {
            coding::CodingTarget::Write(path) | coding::CodingTarget::Overwrite { path, .. } => {
                paths::is_outside_workspace(&self.workspace.root, path)
            }
            _ => false,
        };
        let output = match expected {
            coding::CodingTarget::Patch(plan) => {
                let contexts = self.file_contexts(call, mutation).await;
                super::formatted::run_formatted(
                    contexts.checkpoint,
                    &self.workspace.root,
                    plan,
                    &call.input,
                    contexts.formatter,
                    contexts.diagnostics,
                )
                .await
            }
            coding::CodingTarget::Write(_) | coding::CodingTarget::Overwrite { .. } => {
                match coding::file_effects::prepare_write(
                    &self.workspace.root,
                    expected,
                    &call.input,
                ) {
                    Ok(file) if external_write => self.run_external_file(file).await,
                    Ok(file) => {
                        let contexts = self.file_contexts(call, mutation).await;
                        super::formatted::run_file_formatted(
                            contexts.checkpoint,
                            &self.workspace.root,
                            file,
                            contexts.formatter,
                            contexts.diagnostics,
                        )
                        .await
                    }
                    Err(reason) => Err(reason.into()),
                }
            }
            coding::CodingTarget::ReadLines(path) => {
                let private = call.private.as_deref().ok_or_else(|| {
                    "credential paths were not checked, so nothing ran".to_owned()
                })?;
                read_awareness::run_read_lines(
                    self.read_awareness_context(),
                    expected,
                    path,
                    private,
                    &call.input,
                )
                .await
            }
            _ => {
                let private = call.private.as_deref().ok_or_else(|| {
                    "credential paths were not checked, so nothing ran".to_owned()
                })?;
                coding::run(&self.workspace.root, private, expected, &call.input).map_err(|error| {
                    mcp_call::EffectFailure::from_source(ToolFailureReason::EffectFailed, error)
                })
            }
        };
        if external_write {
            output.and_then(coding::checkpoints::without_undo_external)
        } else if self.workspace.ephemeral && mutation {
            output.and_then(coding::checkpoints::without_undo)
        } else {
            output
        }
    }

    async fn terminal_exec(
        &self,
        mut spec: terminal::ExecSpec,
        records: &mut EffectRecords,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        if !self.workspace.ephemeral && spec.environment.sandbox().is_some() {
            self.before_sandboxed_command().await;
        }
        spec.origin = Some(terminal::recovery::Origin::local(
            self.forms.clock.now().as_millis(),
        ));
        let operation = OperationId::new(format!("op_{}", self.store.ids.mint().as_str()));
        match operation {
            Some(operation) => self
                .workspace
                .terminals
                .exec(&self.scope.session, operation, spec)
                .await
                .map(|(bytes, delivery)| {
                    records.delivery = Some(delivery);
                    bytes
                }),
            None => Err(mcp_call::EffectFailure::from(
                "terminal operation identity was invalid".to_owned(),
            )),
        }
    }

    async fn before_sandboxed_command(&self) {
        crate::sandbox_worktree_config::before_command(
            &self.workspace.root,
            &self.workspace.sandbox_worktree_notices,
            &self.scope.session,
        )
        .await;
    }

    async fn terminal_stdin(
        &self,
        spec: &terminal::StdinSpec,
        records: &mut EffectRecords,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        if !self.workspace.ephemeral
            && self
                .workspace
                .terminals
                .contained_input(&self.scope.session, spec)
        {
            self.before_sandboxed_command().await;
        }
        self.workspace
            .terminals
            .stdin(&self.scope.session, spec)
            .await
            .map(|(bytes, delivery)| {
                records.delivery = Some(delivery);
                bytes
            })
    }

    async fn shell(
        &self,
        command: String,
        program: PathBuf,
        environment: shell_environment::Environment,
        call: &CallInput,
        records: &mut EffectRecords,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let requested = environment.sandbox().is_some();
        if !self.workspace.ephemeral && requested {
            self.before_sandboxed_command().await;
        }
        let intended = environment.intended();
        // This effect is reachable only through the separate MSYS consent.
        let msys = !environment.msys_executables().is_empty();
        let args: ShellArguments =
            decode_tool_input(&call.input).map_err(mcp_call::EffectFailure::caused_by)?;
        let at_once = args.run_in_background == Some(true);
        let parks = match self.machine_output || self.typed_input || self.workspace.ephemeral {
            true => None,
            false => background::port(&self.child, &self.scope.session).await,
        };
        // Asked again: a hook or plugin may have rewritten the call.
        if at_once && parks.is_none() {
            return Err(background::UNAVAILABLE.to_owned().into());
        }
        let live = parks
            .as_ref()
            .map(|_| Arc::new(effects::Live::new(&self.workspace.credential_environment)));
        let reminder = background::command_line(&command, &self.workspace.credential_environment);
        let lifetime = self.workspace.background_lifetime();
        let total_lifetime_ms = lifetime.total_lifetime_ms(at_once, args.wait_ms());
        let environment = Arc::new(environment);
        let (terminals, session) = (&self.workspace.terminals, &self.scope.session);
        let work = {
            let environment = Arc::clone(&environment);
            let (root, input) = (self.workspace.root.clone(), call.input.clone());
            let credentials = self.workspace.credential_environment.clone();
            let live = live.clone();
            // Code reads the command's bytes alone, so its Session is not told.
            #[cfg(not(windows))]
            let reader = (!self.machine_output).then(|| terminals.reader(session));
            move |control| async move {
                let request = effects::ShellRequest {
                    root: &root,
                    expected: &command,
                    program: &program,
                    environment: &environment,
                    input: &input,
                    credentials: &credentials,
                    background: live.as_deref().map(|live| effects::Background {
                        live,
                        lifetime_ms: total_lifetime_ms,
                    }),
                    #[cfg(not(windows))]
                    reader: reader.as_ref(),
                };
                effects::run_shell_cancellable(request, control).await
            }
        };
        let started_ms = self.forms.clock.now().as_millis();
        let observed_ms = u64::try_from(started_ms).ok().filter(|_| cfg!(windows));
        let owner = (session.clone(), call.call.clone(), observed_ms);
        let result = match parks.zip(live) {
            None => {
                let (session, id, observed_ms) = owner;
                let cancellation = call.cancellation.clone();
                effects::run_shell_owned(terminals, session, id, observed_ms, cancellation, work)
                    .await
            }
            Some((port, live)) => {
                let wait_ms = (!at_once).then(|| args.wait_ms());
                let began = tokio::time::Instant::now();
                let attended = effects::run_shell_detachable(
                    terminals,
                    owner,
                    call.cancellation.clone(),
                    match at_once {
                        true => Patience::None,
                        false => Patience::Foreground,
                    },
                    (
                        background::over(&live, wait_ms.map(Duration::from_millis)),
                        || live.call_in(args.wait_ms()),
                    ),
                    work,
                )
                .await;
                match attended {
                    Ok(Attended::Ended(outcome)) => Ok(outcome),
                    Ok(Attended::Detached(running)) => {
                        let contained = live.enforcement().filter(|_| !msys);
                        records.receipt =
                            Some(sandbox::Receipt::started(contained.unwrap_or(intended)));
                        records.running = true;
                        return self.leave_running(
                            &*port,
                            running,
                            live,
                            (began, terminal::recovery::Origin::local(started_ms)),
                            environment,
                            (reminder, wait_ms, lifetime),
                        );
                    }
                    Err(error) => Err(error),
                }
            }
        };
        self.shell_ended(result, requested, intended, records)
    }

    /// The result of a command that ended before its call did.
    fn shell_ended(
        &self,
        result: Result<effects::ShellOutcome, ShellRunError<effects::ShellWorkFailure>>,
        requested: bool,
        intended: RealizedEnforcement,
        records: &mut EffectRecords,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        match result {
            Ok(outcome) => {
                records.receipt = Some(sandbox::Receipt::started(outcome.enforcement.clone()));
                if self.machine_output {
                    outcome
                        .tool_command_text()
                        .map_err(mcp_call::EffectFailure::caused_by)
                } else {
                    outcome
                        .model_output()
                        .map_err(mcp_call::EffectFailure::caused_by)
                }
            }
            Err(error) => {
                let detail = error.to_string();
                records.receipt =
                    Some(
                        sandbox::Receipt::parse(&detail).unwrap_or_else(|| sandbox::Receipt {
                            enforcement: if requested {
                                sandbox::degraded(detail.clone())
                            } else {
                                intended
                            },
                            ran: None,
                        }),
                    );
                Err(mcp_call::EffectFailure::caused_by(error))
            }
        }
    }

    /// Hand a running command over to its Session and describe it.
    fn leave_running(
        &self,
        port: &dyn crate::application::tool_seam::ProductToolPort,
        running: Detached<effects::ShellOutcome, effects::ShellWorkFailure>,
        live: Arc<effects::Live>,
        (began, origin): (tokio::time::Instant, terminal::recovery::Origin),
        environment: Arc<shell_environment::Environment>,
        (command, waited_ms, lifetime): (
            String,
            Option<u64>,
            crate::background_timeout::BackgroundLifetime,
        ),
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let task = OperationId::new(format!("op_{}", self.store.ids.mint().as_str()))
            .ok_or_else(|| "background command identity was invalid".to_owned())?;
        let handle = background::handle((&task, &origin), &live, waited_ms, &environment, lifetime);
        port.park_shell(crate::background_shell::BackgroundShell {
            session: self.scope.session.clone(),
            principal: self.scope.principal.clone(),
            task,
            command,
            ended: Box::pin(background::ended(
                running,
                live,
                environment,
                began,
                self.workspace.credential_environment.clone(),
                Arc::clone(&self.store.artifacts),
                lifetime,
            )),
        })
        .map_err(mcp_call::EffectFailure::caused_by)?;
        Ok(handle)
    }

    async fn mcp(
        &self,
        route: &grapt_extensions::mcp::McpRoute,
        arguments: serde_json::Value,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        run_mcp(
            &self.extensions.mcp,
            &self.extensions.location,
            route,
            &call.call,
            arguments,
            &self.forms.erased(),
            mcp_call::McpCallContext {
                attempt: self.attempt.as_ref(),
                service: self.workspace.checkpoint_root.as_deref(),
                session: &self.scope.session,
                tool: self.tool.as_str(),
                custody: &self.extensions.session_capabilities,
                seam: &self.child,
                machine: self.machine_output.then_some(&call.artifacts),
            },
        )
        .await
    }

    async fn plugin(
        &self,
        route: grapt_plugin::PluginToolRoute,
        arguments: serde_json::Value,
        call: &ToolCallId,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        run_plugin_tool(
            &self.extensions.plugins,
            route,
            arguments,
            &self.scope,
            call,
        )
        .await
    }

    async fn history(
        &self,
        call: Option<ToolCallId>,
        artifact: Option<grapt_types::ArtifactId>,
        cursor: Option<u64>,
        offset: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let port = self.child.port().ok_or_else(|| {
            mcp_call::EffectFailure::from("the history application is unavailable")
        })?;
        port.history_snapshot(
            &self.store.gateway,
            Arc::clone(&self.store.artifacts),
            crate::application::tool_seam::HistorySnapshotRequest {
                session: self.scope.session.clone(),
                call,
                artifact,
                cursor,
                offset,
                limit,
            },
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)
    }
}
