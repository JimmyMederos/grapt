//! File effects published under a checkpoint owner, formatted before their
//! receipt settles and diagnosed after it.
use crate::application::read_projection::blocking;
use crate::tools::coding::checkpoints::{publish, FileContext};
use crate::tools::coding::file_effects::PreparedFile;
use crate::tools::coding::patch;
use crate::tools::mcp_call::EffectFailure;
use crate::tools::{diagnostics, formatting};
use std::path::{Path, PathBuf};

mod scoped;

pub(super) async fn run_formatted(
    context: Option<FileContext<'_>>,
    root: &Path,
    plan: &patch::PatchPlan,
    input: &grapt_runtime::BoundedToolInput,
    formatter: formatting::Context<'_>,
    diagnostics: diagnostics::Context<'_>,
) -> Result<Published, EffectFailure> {
    let planned = blocking(|| patch::planned_files(root, plan, input))?;
    run_planned(
        context,
        root,
        &planned,
        |modes| patch::run_observed(root, plan, input, modes),
        formatter,
        diagnostics,
    )
    .await
}

pub(super) async fn run_file_formatted(
    context: Option<FileContext<'_>>,
    root: &Path,
    file: PreparedFile,
    formatter: formatting::Context<'_>,
    diagnostics: diagnostics::Context<'_>,
) -> Result<Published, EffectFailure> {
    let planned = file.planned(root)?;
    run_planned(
        context,
        root,
        &planned,
        |modes| file.run(root, modes),
        formatter,
        diagnostics,
    )
    .await
}

async fn run_planned(
    context: Option<FileContext<'_>>,
    root: &Path,
    planned: &patch::PlannedSteps,
    effect: impl FnOnce(
        Option<&std::collections::BTreeMap<std::path::PathBuf, u32>>,
    ) -> Result<patch::FileExecution, patch::PatchError>,
    formatter: formatting::Context<'_>,
    diagnostics: diagnostics::Context<'_>,
) -> Result<Published, EffectFailure> {
    // Prepare formatting before mutation. Diagnostics run after the receipt settles.
    let formatter = formatter.prepare(planned).await;
    let (result, images) = publish(context, root, planned, effect, |execution| {
        let formatted = formatter.apply(root, planned, execution);
        let images = diagnostics::Images::published(planned, &formatted, &diagnostics.settings);
        (formatted, images)
    })
    .await?;
    Ok(Published {
        output: diagnostics.annotate(result?, images).await,
        workspace_paths: Some(planned.paths()),
    })
}

/// Finish the receipt only once all notices that consume its budget are known.
/// External files have no workspace scopes or checkpoint coverage.
pub(super) struct Published {
    output: Vec<u8>,
    workspace_paths: Option<Vec<PathBuf>>,
}

impl Published {
    pub(super) fn external(output: Vec<u8>) -> Self {
        Self {
            output,
            workspace_paths: None,
        }
    }

    pub(super) fn finish(
        self,
        root: &Path,
        ephemeral: bool,
        stale: Option<String>,
    ) -> Result<Vec<u8>, EffectFailure> {
        use crate::tools::{coding::checkpoints, read_awareness};
        let output = match &self.workspace_paths {
            None => checkpoints::without_undo_external(self.output),
            Some(_) if ephemeral => checkpoints::without_undo(self.output),
            Some(_) => Ok(self.output),
        };
        let output = read_awareness::prepend_stale_notice(output, stale)?;
        Ok(blocking(|| {
            scoped::annotate(
                root,
                self.workspace_paths.as_deref().unwrap_or_default(),
                output,
            )
        }))
    }
}
