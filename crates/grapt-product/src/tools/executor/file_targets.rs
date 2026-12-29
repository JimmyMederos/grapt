//! Read, prepare and publish the files an effect target names.
use super::formatted::Published;
use super::*;

/// The checkpoint, formatter and diagnostics contexts a file effect runs under.
struct FileContexts<'a> {
    checkpoint: Option<coding::checkpoints::FileContext<'a>>,
    formatter: formatting::Context<'a>,
    diagnostics: diagnostics::Context<'a>,
}

impl Dispatch {
    /// Run a read-only step against the workspace off the async workers. It
    /// changes nothing, so an interrupt may drop it and leave it to end alone.
    async fn off_worker<T: Send + 'static>(
        &self,
        input: &BoundedToolInput,
        work: impl FnOnce(&Path, &BoundedToolInput) -> T + Send + 'static,
    ) -> Result<T, mcp_call::EffectFailure> {
        let (root, input) = (self.workspace.root.clone(), input.clone());
        tokio::task::spawn_blocking(move || work(&root, &input))
            .await
            .map_err(mcp_call::EffectFailure::caused_by)
    }

    pub(super) async fn document(
        &self,
        expected: Readable,
        input: &BoundedToolInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        self.off_worker(input, move |root, input| {
            documents::run_document(root, &expected, input)
        })
        .await?
        .map_err(mcp_call::EffectFailure::caused_by)
    }

    /// The contexts a file effect runs under. Formatter and diagnostics
    /// settings load only for a mutation.
    async fn file_contexts<'a>(&'a self, call: &'a CallInput) -> FileContexts<'a> {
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
            settings: crate::application::read_projection::blocking(|| {
                formatting::Settings::load(&self.workspace.root, service)
            }),
            cancellation: &call.cancellation,
        };
        let diagnostics = diagnostics::Context {
            root: &self.workspace.root,
            service,
            credentials: &self.workspace.credential_environment,
            pool: &self.workspace.terminals.language_servers,
            consent: &call.language_servers,
            private: call.private.clone(),
            settings: diagnostics::Settings::load_async(&self.workspace.root, service).await,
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

    async fn publish_file(
        &self,
        prepared: Result<coding::file_effects::PreparedFile, mcp_call::EffectFailure>,
        external: bool,
        call: &CallInput,
    ) -> Result<Published, mcp_call::EffectFailure> {
        match prepared {
            Ok(file) if external => self.run_external_file(file).await.map(Published::external),
            Ok(file) => {
                let contexts = self.file_contexts(call).await;
                super::formatted::run_file_formatted(
                    contexts.checkpoint,
                    &self.workspace.root,
                    file,
                    contexts.formatter,
                    contexts.diagnostics,
                )
                .await
            }
            Err(failure) => Err(failure),
        }
    }

    /// Edit the text file or notebook `target` names at `expected`. Only a
    /// text edit is told that its last read went stale.
    pub(super) async fn edit(
        &self,
        target: &EffectTarget,
        expected: &Path,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let notebook = matches!(target, EffectTarget::NotebookEdit(_));
        let stale = if notebook {
            None
        } else {
            let context = self.read_awareness_context();
            read_awareness::edit_stale_notice(context, expected, &call.input).await
        };
        let external = paths::is_outside_workspace(&self.workspace.root, expected);
        let path = expected.to_path_buf();
        let prepared = if notebook {
            self.off_worker(&call.input, move |root, input| {
                documents::prepare_edit(root, &path, input)
                    .map_err(mcp_call::EffectFailure::caused_by)
            })
            .await?
        } else {
            match self
                .off_worker(&call.input, move |root, input| {
                    effects::prepare_edit(root, &path, input)
                })
                .await?
            {
                Ok(file) => Ok(file),
                Err(error @ effects::EditEffectError::OldTextNotFound { .. }) => {
                    let mut detail = error.to_string();
                    if let Some(lines) = self.edit_hint(expected, error).await {
                        detail.push_str(&lines);
                    }
                    return Err(detail.into());
                }
                Err(error) => return Err(mcp_call::EffectFailure::caused_by(error)),
            }
        };
        self.publish_file(prepared, external, call).await?.finish(
            &self.workspace.root,
            self.workspace.ephemeral,
            stale,
        )
    }

    async fn edit_hint(&self, expected: &Path, error: effects::EditEffectError) -> Option<String> {
        let runner = self.edit_read.as_ref()?;
        let effects::EditEffectError::OldTextNotFound {
            path,
            before,
            wanted,
        } = error
        else {
            return None;
        };
        if !runner.may_show_edit_lines(expected, &path).await {
            return None;
        }
        tokio::task::spawn_blocking(move || edit_miss::nearest(&before, &wanted))
            .await
            .ok()?
    }

    pub(super) async fn coding(
        &self,
        expected: &coding::CodingTarget,
        call: &CallInput,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let output = match expected {
            coding::CodingTarget::Patch(plan) => {
                let contexts = self.file_contexts(call).await;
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
            coding::CodingTarget::Write { path, .. }
            | coding::CodingTarget::Overwrite { path, .. } => {
                let external_write = paths::is_outside_workspace(&self.workspace.root, path);
                let target = expected.clone();
                let prepared = self
                    .off_worker(&call.input, move |root, input| {
                        coding::file_effects::prepare_write(root, &target, input)
                            .map_err(mcp_call::EffectFailure::from)
                    })
                    .await?;
                self.publish_file(prepared, external_write, call).await
            }
            coding::CodingTarget::ReadLines(path) => {
                let private = call.private.clone().ok_or_else(|| {
                    "credential paths were not checked, so nothing ran".to_owned()
                })?;
                return read_awareness::run_read_lines(
                    self.read_awareness_context(),
                    expected,
                    path,
                    private,
                    &call.input,
                )
                .await;
            }
            _ => {
                let private = call.private.clone().ok_or_else(|| {
                    "credential paths were not checked, so nothing ran".to_owned()
                })?;
                return read_awareness::run_coding_read(
                    &self.workspace.root,
                    private,
                    expected,
                    &call.input,
                )
                .await;
            }
        }?;
        output.finish(&self.workspace.root, self.workspace.ephemeral, None)
    }
}
