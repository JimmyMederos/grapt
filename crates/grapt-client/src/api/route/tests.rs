//! Sub-resource identities are parsed at ingress, so a mistyped one is
//! refused by name before any request is addressed.
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn a_form_id_is_refused_as_a_permission_reply() {
    let refused = permission("frm_a");
    assert!(
        matches!(
            &refused,
            Err(ApiClientError::InvalidIdentity { what: "permission id", value }) if value == "frm_a"
        ),
        "a form id was admitted as a permission: {refused:?}"
    );
}

#[test]
fn an_empty_id_is_refused_by_name() {
    assert!(matches!(
        permission(""),
        Err(ApiClientError::InvalidIdentity {
            what: "permission id",
            ..
        })
    ));
    assert!(matches!(
        form(""),
        Err(ApiClientError::InvalidIdentity {
            what: "form id",
            ..
        })
    ));
}

#[test]
fn parsed_ids_address_their_own_routes() -> TestResult {
    let session = "ses_a".parse::<SessionId>()?;
    let reply = permission_reply(&session, &permission("per_a")?)?;
    let cancel = form_cancel(&session, &form("frm_a")?)?;
    assert_eq!(
        reply.operation(),
        Operation::Permission(PermissionOperation::SessionReply)
    );
    assert!(reply.path().ends_with("/per_a/reply"), "{}", reply.path());
    assert_eq!(
        cancel.operation(),
        Operation::Form(FormOperation::SessionCancel)
    );
    assert!(
        cancel.path().ends_with("/frm_a/cancel"),
        "{}",
        cancel.path()
    );
    Ok(())
}
