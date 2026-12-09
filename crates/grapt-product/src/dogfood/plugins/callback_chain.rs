//! One plugin callback chain: each callback's result feeds the next, and a
//! failed callback either stops the chain or is skipped with a warning.
use grapt_plugin::PluginError;
use serde_json::Value;

/// What a failed plugin callback does to the chain it is part of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum OnCallbackFailure {
    /// Skip the failing callback with a warning and go on.
    Skip,
    /// Stop: the failure is the outcome, as when a callback gates one call.
    Refuse,
}

/// Runs `callbacks` over `value` through `invoke`. A result that fails `check`
/// counts as that callback's failure. A skipped callback leaves the value it
/// was given, and its warning is added to `skipped`. With no callback applied
/// the result is `None`: nothing changed, so there is nothing to apply.
pub(crate) fn run(
    callbacks: Vec<(String, u64)>,
    (domain, name): (&str, &str),
    mut value: Value,
    (on_failure, skipped): (OnCallbackFailure, &mut Vec<String>),
    check: &dyn Fn(&Value) -> Result<(), CallbackCheckError>,
    mut invoke: impl FnMut(&str, u64, Value) -> Result<Value, PluginError>,
) -> Result<Option<Value>, CallbackError> {
    let mut applied = false;
    for (plugin_id, callback) in callbacks {
        let next = invoke(&plugin_id, callback, value.clone())
            .map_err(CallbackCause::Invocation)
            .and_then(|next| check(&next).map(|()| next).map_err(CallbackCause::Check));
        match next {
            Ok(next) => {
                value = next;
                applied = true;
            }
            Err(source) => match on_failure {
                OnCallbackFailure::Refuse => {
                    return Err(CallbackError::Refused {
                        plugin_id,
                        domain: domain.to_owned(),
                        name: name.to_owned(),
                        source,
                    })
                }
                OnCallbackFailure::Skip => {
                    let warning = format!(
                        "plugin {plugin_id} {domain}.{name} failed and was skipped: {source}"
                    );
                    crate::diagnostics::report(warning.clone());
                    skipped.push(warning);
                }
            },
        }
    }
    Ok(applied.then_some(value))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CallbackCheckError {
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Projection(String),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CallbackCause {
    #[error("{0}")]
    Invocation(#[source] PluginError),
    #[error("{0}")]
    Check(#[source] CallbackCheckError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CallbackError {
    #[error("plugin {plugin_id} {domain}.{name} failed: {source}")]
    Refused {
        plugin_id: String,
        domain: String,
        name: String,
        #[source]
        source: CallbackCause,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `a` appends, `b` fails or returns a malformed value, `c` appends.
    fn chain(
        on_failure: OnCallbackFailure,
        malformed: bool,
    ) -> (Result<Option<Value>, CallbackError>, usize) {
        let callbacks = ["a", "b", "c"].map(|id| (id.to_owned(), 0)).to_vec();
        let mut skipped = Vec::new();
        let result = run(
            callbacks,
            ("tool", "hook.execute.before"),
            json!(["start"]),
            (on_failure, &mut skipped),
            &|value| {
                value
                    .is_array()
                    .then_some(())
                    .ok_or_else(|| CallbackCheckError::Projection("malformed".into()))
            },
            |plugin, _, mut value| match (plugin, malformed) {
                ("b", false) => Err(PluginError::Invocation("callback threw".into())),
                ("b", true) => Ok(json!({"not": "a list"})),
                _ => {
                    if let Some(list) = value.as_array_mut() {
                        list.push(json!(plugin));
                    }
                    Ok(value)
                }
            },
        );
        (result, skipped.len())
    }

    #[test]
    fn a_gating_chain_refuses_on_the_first_failure() {
        for malformed in [false, true] {
            let (result, skipped) = chain(OnCallbackFailure::Refuse, malformed);
            assert!(result.is_err_and(|error| error.to_string().contains("plugin b")));
            assert_eq!(skipped, 0);
        }
    }

    #[test]
    fn a_skipping_chain_keeps_the_value_before_a_failed_or_malformed_callback() {
        for malformed in [false, true] {
            let (result, skipped) = chain(OnCallbackFailure::Skip, malformed);
            assert_eq!(
                result.map_err(|error| error.to_string()),
                Ok(Some(json!(["start", "a", "c"])))
            );
            assert_eq!(skipped, 1);
        }
    }

    /// A chain whose every callback was skipped changed nothing.
    #[test]
    fn a_chain_with_no_applied_callback_has_no_result() {
        let mut skipped = Vec::new();
        let result = run(
            vec![("a".to_owned(), 0)],
            ("session", "hook.context"),
            json!({}),
            (OnCallbackFailure::Skip, &mut skipped),
            &|_| Err(CallbackCheckError::Projection("malformed".into())),
            |_, _, value| Ok(value),
        );
        assert_eq!(result.map_err(|error| error.to_string()), Ok(None));
        assert_eq!(skipped.len(), 1);
    }
}
