//! Apache-2.0, Copyright 2025 OpenAI.
//! Modified by Grapt: offered catalog rows and the existing atomic selection owner.
use super::{Client, Completion, Connection, View};
use grapt_client::wire::{ModelRow, Spelled};

fn picker(done: &mut Completion) -> Option<ModelRow> {
    done.view = Some(View::Models);
    done.consume = true;
    None
}

/// The notice a confirmed choice of `row` leaves.
pub(super) fn chosen(row: &ModelRow) -> String {
    format!(
        "Model: {}/{} · effort: {}",
        row.provider_id.spelled(),
        row.id.spelled(),
        crate::models::effort(row),
    )
}

/// The offered row `/model` names, for the command lane to choose; none
/// when it opens the picker or is refused.
pub(super) fn model<C: Connection>(
    client: &Client<C>,
    args: &str,
    done: &mut Completion,
) -> Option<ModelRow> {
    let mut args = args.split_whitespace();
    let Some(name) = args.next() else {
        return picker(done);
    };
    let effort = args.next();
    if args.next().is_some() {
        done.notice = "Use /model [provider/model [effort]]; draft kept.".into();
        return None;
    }
    let (provider, name) = name
        .split_once('/')
        .map_or((None, name), |(p, m)| (Some(p), m));
    let mut offered = client.models().iter().filter(|row| {
        row.id.spelled() == name
            && provider.is_none_or(|p| row.provider_id.spelled() == p)
            && row.variant.as_ref().map(Spelled::spelled) == effort.filter(|e| *e != "default")
    });
    let Some(row) = offered.next().cloned() else {
        done.notice =
            "Model or effort not offered. Use /model to choose an available entry; draft kept."
                .into();
        return None;
    };
    if offered.next().is_some() {
        done.notice =
            "Model name is ambiguous. Use /model provider/model [effort]; draft kept.".into();
        return None;
    }
    Some(row)
}

/// The offered row `/effort` names for the current model, for the command
/// lane to choose; none when it opens the picker, reports or is refused.
pub(super) fn effort<C: Connection>(
    client: &Client<C>,
    args: &str,
    done: &mut Completion,
) -> Option<ModelRow> {
    let mut args = args.split_whitespace();
    let Some(level) = args.next() else {
        return picker(done);
    };
    if args.next().is_some() {
        done.notice = "Use /effort [level|default|status]; draft kept.".into();
        return None;
    }
    let Some(current) = client.model() else {
        done.notice = "Choose a model with /model before setting effort; draft kept.".into();
        return None;
    };
    if level == "status" {
        done.consume = true;
        done.view = Some(View::Text(vec![
            "REASONING EFFORT".into(),
            format!(
                "Model: {}/{}",
                current.provider_id.spelled(),
                current.id.spelled()
            ),
            format!("Effort: {}", crate::models::effort(current)),
            "Use /effort to choose an offered model and effort.".into(),
        ]));
        return None;
    }
    let row = client
        .models()
        .iter()
        .find(|row| {
            row.provider_id == current.provider_id
                && row.id == current.id
                && row.variant.as_ref().map(Spelled::spelled)
                    == (level != "default").then_some(level)
        })
        .cloned();
    if row.is_none() {
        done.notice = "Effort not offered for this model. Use /effort to choose an available entry; draft kept.".into();
    }
    row
}
