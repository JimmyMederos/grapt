//! File effects published under a checkpoint owner, formatted before their
//! receipt settles and diagnosed after it.
use crate::application::read_projection::blocking;
use crate::tools::coding::checkpoints::{publish, FileContext};
use crate::tools::coding::file_effects::PreparedFile;
use crate::tools::coding::patch;
use crate::tools::mcp_call::EffectFailure;
use crate::tools::{diagnostics, formatting};
use std::path::Path;

mod scoped;

pub(in crate::tools) async fn run_formatted(
    context: Option<FileContext<'_>>,
    root: &Path,
    plan: &patch::PatchPlan,
    input: &grapt_runtime::BoundedToolInput,
    formatter: formatting::Context<'_>,
    diagnostics: diagnostics::Context<'_>,
) -> Result<Vec<u8>, EffectFailure> {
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

pub(in crate::tools) async fn run_file_formatted(
    context: Option<FileContext<'_>>,
    root: &Path,
    file: PreparedFile,
    formatter: formatting::Context<'_>,
    diagnostics: diagnostics::Context<'_>,
) -> Result<Vec<u8>, EffectFailure> {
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
) -> Result<Vec<u8>, EffectFailure> {
    // Prepare formatting before mutation. Diagnostics run after the receipt settles.
    let formatter = formatter.prepare(planned).await;
    let (result, images) = publish(context, root, planned, effect, |execution| {
        let formatted = formatter.apply(root, planned, execution);
        let images = diagnostics::Images::published(planned, &formatted, &diagnostics.settings);
        (formatted, images)
    })
    .await?;
    match result {
        Ok(output) => {
            let output = diagnostics.annotate(output, images).await;
            Ok(blocking(|| {
                scoped::annotate(root, &planned.paths(), output)
            }))
        }
        Err(failure) => Err(failure),
    }
}
