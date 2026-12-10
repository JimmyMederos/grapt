use std::collections::BTreeSet;

use grapt_schema::{tri_state_ledger as ledger, OptionalNullable, TriStateEvidence};

macro_rules! frozen_rows {
    ($( $marker:ident => $row:literal ),+ $(,)?) => {
        const EXPECTED: &[&str] = &[$($row),+];

        fn assert_sealed_carriers() {
            fn carrier<E: TriStateEvidence>(expected: &str) {
                assert_eq!(E::LEDGER_ROW, expected);
                let _ = OptionalNullable::<bool, E>::null();
            }
            $(carrier::<ledger::$marker>($row);)+
        }
    };
}

frozen_rows! {
    WireConflictErrorResource => "schema:ConflictError.resource",
    WireInvalidRequestErrorKind => "schema:InvalidRequestError.kind",
    WireInvalidRequestErrorField => "schema:InvalidRequestError.field",
    WireInvalidRequestError1Kind => "schema:InvalidRequestError1.kind",
    WireInvalidRequestError1Field => "schema:InvalidRequestError1.field",
    WireServiceUnavailableErrorService => "schema:ServiceUnavailableError.service",
    WireSessionActiveExecutionId => "schema:SessionActive.executionID",
    WireSessionMessagesCursorPrevious => "schema:SessionMessagesResponse.cursor.previous",
    WireSessionMessagesCursorNext => "schema:SessionMessagesResponse.cursor.next",
    WireSessionsCursorPrevious => "schema:SessionsResponse.cursor.previous",
    WireSessionsCursorNext => "schema:SessionsResponse.cursor.next",
    WireToolFileContentName => "schema:Tool.FileContent.name",
    WireUnknownErrorRef => "schema:UnknownError.ref",
    WireProjectCurrentLocation => "operation:GET /api/project/current.query.location",
    WireProjectCurrentLocationDirectory => "operation:GET /api/project/current.query.location.directory",
    WireProjectCurrentLocationWorkspace => "operation:GET /api/project/current.query.location.workspace",
    WireProviderLocation => "operation:GET /api/provider.query.location",
    WireProviderLocationDirectory => "operation:GET /api/provider.query.location.directory",
    WireProviderLocationWorkspace => "operation:GET /api/provider.query.location.workspace",
    WireModelLocation => "operation:GET /api/model.query.location",
    WireModelLocationDirectory => "operation:GET /api/model.query.location.directory",
    WireModelLocationWorkspace => "operation:GET /api/model.query.location.workspace",
    WireModelDefaultLocation => "operation:GET /api/model/default.query.location",
    WireModelDefaultLocationDirectory => "operation:GET /api/model/default.query.location.directory",
    WireModelDefaultLocationWorkspace => "operation:GET /api/model/default.query.location.workspace",
    WireAgentLocation => "operation:GET /api/agent.query.location",
    WireAgentLocationDirectory => "operation:GET /api/agent.query.location.directory",
    WireAgentLocationWorkspace => "operation:GET /api/agent.query.location.workspace",
    WireSessionListWorkspace => "operation:GET /api/session.query.workspace",
    WireSessionListLimit => "operation:GET /api/session.query.limit",
    WireSessionListOrder => "operation:GET /api/session.query.order",
    WireSessionListSearch => "operation:GET /api/session.query.search",
    WireSessionListParentId => "operation:GET /api/session.query.parentID",
    WireSessionListDirectory => "operation:GET /api/session.query.directory",
    WireSessionListProject => "operation:GET /api/session.query.project",
    WireSessionListSubpath => "operation:GET /api/session.query.subpath",
    WireSessionListCursor => "operation:GET /api/session.query.cursor",
    WireMessageListLimit => "operation:GET /api/session/{sessionID}/message.query.limit",
    WireMessageListOrder => "operation:GET /api/session/{sessionID}/message.query.order",
    WireMessageListCursor => "operation:GET /api/session/{sessionID}/message.query.cursor",
    WireSessionCreateId => "operation:POST /api/session.body.id",
    WireSessionCreateAgent => "operation:POST /api/session.body.agent",
    WireSessionCreateModel => "operation:POST /api/session.body.model",
    WireSessionCreateLocation => "operation:POST /api/session.body.location",
    WirePromptId => "operation:POST /api/session/{sessionID}/prompt.body.id",
    WirePromptDelivery => "operation:POST /api/session/{sessionID}/prompt.body.delivery",
    WirePromptResume => "operation:POST /api/session/{sessionID}/prompt.body.resume",
    WireInterruptExecutionId => "operation:POST /api/session/{sessionID}/interrupt.body.executionID",
    WireSessionShellId => "operation:POST /api/session/{sessionID}/shell.body.id",
}

#[test]
fn exact_49_frozen_contract_rows_are_unique_and_attributable() {
    let actual = ledger::WIRE_OPTIONAL_NULLABLE_LEDGER;
    assert_eq!(actual, EXPECTED);
    assert_eq!(actual.len(), 49);
    assert_eq!(actual.iter().copied().collect::<BTreeSet<_>>().len(), 49);
    assert!(actual
        .iter()
        .all(|row| row.starts_with("schema:") || row.starts_with("operation:")));
    assert_sealed_carriers();
}
