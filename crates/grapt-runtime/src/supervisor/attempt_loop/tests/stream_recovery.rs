use super::*;

#[tokio::test]
async fn text_partial_arguments_and_hosted_results_do_not_authorize_recovery() {
    let block = grapt_provider::BlockOrdinal::new(0);
    let text = vec![
        TextOpened {
            block,
            state: AdapterState::none(),
        },
        TextDelta {
            block,
            text: "finished".into(),
            state: AdapterState::none(),
        },
        TextClosed {
            block,
            state: AdapterState::none(),
        },
    ];
    let mut partial = text.clone();
    partial.push(AttemptFragment::ToolInputOpened {
        call: call(),
        tool: "shell".into(),
        execution: ToolExecution::Local,
        state: AdapterState::none(),
    });
    let mut hosted = script(HostedToolResult {
        call: call(),
        tool: "hosted".into(),
        result: "found".into(),
        state: AdapterState::none(),
    });
    hosted.pop();
    for (mut frames, name) in [
        (text, "att_text_cut"),
        (partial, "att_args_cut"),
        (hosted, "att_hosted_cut"),
    ] {
        frames.push(ProviderFailure {
            class: ProviderFailureClass::Transport,
            classification: None,
            diagnostic: None,
            message: "connection cut".into(),
            state: AdapterState::none(),
        });
        let (_, report) = execute_report(frames, name).await;
        assert_eq!(
            report.outcome.provider_failure_class(),
            Some(grapt_types::ProviderFailureClass::Transport),
            "{name}"
        );
        assert!(report.diagnostics.visible_output);
        assert_eq!(report.diagnostics.settled_local_calls, 0);
    }
}
