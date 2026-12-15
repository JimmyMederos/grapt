//! Route one prepared effect target to the owner that runs it.
use super::*;
use grapt_types::OperationId;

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
        let CallInput {
            call: id,
            input,
            cancellation,
            ..
        } = call;
        let (child, parent) = (&self.child, &self.parent);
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
                plan_mode::run_git(&self.root, inspection, cancellation).await
            }
            EffectTarget::CodeMode { request, nested } => {
                codemode::run(
                    request,
                    nested,
                    id.clone(),
                    Arc::clone(&self.workers),
                    Arc::clone(&self.ids),
                    Arc::clone(&self.artifact_store),
                )
                .await
            }
            EffectTarget::Read(expected) => {
                run_read(&self.root, &expected, input).map_err(mcp_call::EffectFailure::from)
            }
            EffectTarget::Lsp(query) => self.lsp(query, cancellation).await,
            EffectTarget::Image(expected) => {
                image::run(&self.root, &expected, input).map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::Edit(expected) => self.edit(&expected, call).await,
            EffectTarget::Document(expected) => {
                documents::run_document(&self.root, &expected, input)
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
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
            EffectTarget::Subagent { task } => self.subagent(&task, call).await,
            EffectTarget::AgentSpawn(task) => {
                agent_spawn::run(child, parent, &self.agent, &self.principal, id, &task)
                    .await
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::AgentInterrupt { child: target } => {
                agent_interrupt::run(child, parent, &target)
                    .map_err(mcp_call::EffectFailure::caused_by)
            }
            EffectTarget::AgentFollowup { target, text } => {
                agent_followup::run(child, parent, &target, &self.principal, id, &text)
                    .map_err(mcp_call::EffectFailure::from)
            }
            EffectTarget::AgentMessage { target, text } => {
                agent_message::run(child, parent, &target, id, &text, cancellation).await
            }
            EffectTarget::Skill(request) => skill::run(&self.plugins, &self.root, request)
                .await
                .map_err(mcp_call::EffectFailure::from),
            EffectTarget::ReadHistory(request) => read_history::run(child, parent, request)
                .map_err(mcp_call::EffectFailure::caused_by),
            EffectTarget::Memory(request) => self.memory(request).await,
            EffectTarget::History {
                call,
                cursor,
                offset,
            } => self.history(call, cursor, offset).await,
        }
    }

    async fn memory(&self, request: memory::Request) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        memory::run(
            self.plugins.service_root().to_path_buf(),
            self.root.clone(),
            self.child.clone(),
            self.parent.clone(),
            request,
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)
    }

    async fn integration_command(
        &self,
        argv: Vec<String>,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let root = self.root.clone();
        self.terminals
            .run_helper_owned(self.parent.clone(), move |control| async move {
                effects::integration::run(root, argv, control).await
            })
            .await
            .map_err(mcp_call::EffectFailure::caused_by)
    }

    async fn lsp(
        &self,
        query: diagnostics::navigation::Query,
        cancellation: &ToolCancellation,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        diagnostics::navigation::run(
            &self.terminals.language_servers,
            &self.root,
            self.plugins.service_root(),
            &self.credential_environment,
            query,
            cancellation,
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)
    }

    /// The contexts a file effect runs under. Formatter and diagnostics
    /// settings load only for a mutation.
    async fn file_contexts<'a>(&'a self, call: &'a CallInput, mutation: bool) -> FileContexts<'a> {
        let service = self.plugins.service_root();
        let checkpoint = self
            .checkpoint_root
            .as_deref()
            .filter(|_| !self.ephemeral)
            .map(|service| coding::checkpoints::FileContext {
                service,
                artifacts: &self.artifact_store,
                gateway: &self.gateway,
                clock: Arc::clone(&self.forms.clock) as Arc<dyn ClockAuthority + Send + Sync>,
                ids: Arc::clone(&self.ids) as Arc<dyn IdAuthority + Send + Sync>,
                session: &self.parent,
                input: &self.message,
                call: &call.call,
            });
        let formatter = formatting::Context {
            root: &self.root,
            service,
            credentials: &self.credential_environment,
            process_owner: Some((&self.terminals, &self.parent)),
            settings: if mutation {
                formatting::Settings::load(&self.root, service)
            } else {
                Ok(formatting::Settings::default())
            },
            cancellation: &call.cancellation,
        };
        let diagnostics = diagnostics::Context {
            root: &self.root,
            service,
            credentials: &self.credential_environment,
            pool: &self.terminals.language_servers,
            consent: &call.language_servers,
            settings: if mutation {
                diagnostics::Settings::load_async(&self.root, service).await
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

    async fn edit(
        &self,
        expected: &Path,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let contexts = self.file_contexts(call, true).await;
        let output = match effects::prepare_edit(&self.root, expected, &call.input) {
            Ok(file) => {
                super::formatted::run_file_formatted(
                    contexts.checkpoint,
                    &self.root,
                    file,
                    contexts.formatter,
                    contexts.diagnostics,
                )
                .await
            }
            Err(reason) => Err(reason.into()),
        };
        if self.ephemeral {
            output.and_then(coding::checkpoints::without_undo)
        } else {
            output
        }
    }

    async fn notebook_edit(
        &self,
        expected: &Path,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let contexts = self.file_contexts(call, true).await;
        let output = match documents::prepare_edit(&self.root, expected, &call.input) {
            Ok(file) => {
                super::formatted::run_file_formatted(
                    contexts.checkpoint,
                    &self.root,
                    file,
                    contexts.formatter,
                    contexts.diagnostics,
                )
                .await
            }
            Err(error) => Err(mcp_call::EffectFailure::caused_by(error)),
        };
        if self.ephemeral {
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
        let output = match expected {
            coding::CodingTarget::Patch(plan) => {
                let contexts = self.file_contexts(call, mutation).await;
                super::formatted::run_formatted(
                    contexts.checkpoint,
                    &self.root,
                    plan,
                    &call.input,
                    contexts.formatter,
                    contexts.diagnostics,
                )
                .await
            }
            coding::CodingTarget::Write(_) | coding::CodingTarget::Overwrite { .. } => {
                let contexts = self.file_contexts(call, mutation).await;
                match coding::file_effects::prepare_write(&self.root, expected, &call.input) {
                    Ok(file) => {
                        super::formatted::run_file_formatted(
                            contexts.checkpoint,
                            &self.root,
                            file,
                            contexts.formatter,
                            contexts.diagnostics,
                        )
                        .await
                    }
                    Err(reason) => Err(reason.into()),
                }
            }
            _ => coding::run(&self.root, expected, &call.input).map_err(|error| {
                mcp_call::EffectFailure::from_source(ToolFailureReason::EffectFailed, error)
            }),
        };
        if self.ephemeral && mutation {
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
        if !self.ephemeral && spec.environment.sandbox().is_some() {
            crate::sandbox_worktree_config::before_command(
                &self.root,
                &self.sandbox_worktree_notices,
                &self.parent,
            )
            .await;
        }
        spec.origin = Some(terminal::recovery::Origin::local(
            self.forms.clock.now().as_millis(),
        ));
        let operation = OperationId::new(format!("op_{}", self.ids.mint().as_str()));
        match operation {
            Some(operation) => self
                .terminals
                .exec(&self.parent, operation, spec)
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

    async fn terminal_stdin(
        &self,
        spec: &terminal::StdinSpec,
        records: &mut EffectRecords,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        if !self.ephemeral && self.terminals.contained_input(&self.parent, spec) {
            crate::sandbox_worktree_config::before_command(
                &self.root,
                &self.sandbox_worktree_notices,
                &self.parent,
            )
            .await;
        }
        self.terminals
            .stdin(&self.parent, spec)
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
        if !self.ephemeral && requested {
            crate::sandbox_worktree_config::before_command(
                &self.root,
                &self.sandbox_worktree_notices,
                &self.parent,
            )
            .await;
        }
        let intended = environment.intended();
        let shell_root = self.root.clone();
        let shell_input = call.input.clone();
        let shell_credentials = self.credential_environment.clone();
        let result = effects::run_shell_owned(
            &self.terminals,
            self.parent.clone(),
            call.call.clone(),
            if cfg!(windows) {
                u64::try_from(self.forms.clock.now().as_millis()).ok()
            } else {
                None
            },
            call.cancellation.clone(),
            move |control| async move {
                effects::run_shell_cancellable(
                    &shell_root,
                    &command,
                    &program,
                    &environment,
                    &shell_input,
                    &shell_credentials,
                    control,
                )
                .await
            },
        )
        .await;
        match result {
            Ok(outcome) => {
                records.receipt = Some(sandbox::Receipt::started(outcome.enforcement.clone()));
                if self.machine_output {
                    outcome
                        .tool_command_text()
                        .map_err(mcp_call::EffectFailure::from)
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
                                intended.clone()
                            },
                            ran: None,
                        }),
                    );
                Err(mcp_call::EffectFailure::caused_by(error))
            }
        }
    }

    async fn mcp(
        &self,
        route: &grapt_extensions::mcp::McpRoute,
        arguments: serde_json::Value,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        run_mcp(
            &self.mcp,
            &self.location,
            route,
            &call.call,
            arguments,
            &self.forms.erased(),
            mcp_call::McpCallContext {
                attempt: self.attempt.as_ref(),
                service: self.checkpoint_root.as_deref(),
                session: &self.parent,
                tool: self.tool.as_str(),
                custody: &self.session_capabilities,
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
            &self.plugins,
            route,
            arguments,
            PluginToolContext {
                call,
                session: &self.parent,
                agent: &self.agent,
                message: &self.message,
                principal: &self.principal,
            },
        )
        .await
    }

    async fn subagent(
        &self,
        task: &str,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        run_subagent(
            &self.child,
            &self.parent,
            &self.agent,
            &self.principal,
            &call.call,
            task,
            &call.cancellation,
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)
    }

    async fn history(
        &self,
        call: Option<ToolCallId>,
        cursor: Option<u64>,
        offset: Option<u64>,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let port = self.child.port().ok_or_else(|| {
            mcp_call::EffectFailure::from("the history application is unavailable")
        })?;
        port.history_snapshot(
            &self.gateway,
            Arc::clone(&self.artifact_store),
            crate::application::tool_seam::HistorySnapshotRequest {
                session: self.parent.clone(),
                call,
                cursor,
                offset,
            },
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)
    }
}
