use super::*;
use crate::wire::SessionShellApplicationError;

fn post(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .body(Body::from(body.to_owned()))
        .unwrap_or_else(|error| panic!("shell request: {error}"))
}

#[tokio::test]
async fn shell_requires_authentication_and_the_exact_frozen_body() {
    let path = "/api/session/ses_shell/shell";
    let state = Arc::new(RouteState {
        application: ApplicationBinding::Fixed(never_application()),
    });
    assert_eq!(
        handle(
            state,
            Endpoint::SessionShell,
            post(path, r#"{"command":"ls"}"#)
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    for (accepted, id) in [
        (r#"{"command":"ls -la"}"#, None),
        (r#"{"id":null,"command":"ls -la"}"#, None),
        (
            r#"{"id":"evt_shell","command":"ls -la"}"#,
            Some("evt_shell"),
        ),
    ] {
        let Ok(ApplicationRequest::SessionEdit(SessionEditRequest::Shell {
            session_id,
            request,
        })) = request_for(Endpoint::SessionShell, post(path, accepted)).await
        else {
            panic!("valid shell body {accepted} was not a shell request");
        };
        assert_eq!(session_id.as_inner().to_string(), "ses_shell");
        assert_eq!(request.command().get().as_str(), "ls -la");
        assert_eq!(
            request
                .id()
                .as_value()
                .map(|id| id.as_inner().to_string())
                .as_deref(),
            id
        );
    }
    for refused in [
        "[]",
        "null",
        "{}",
        r#"{"command":null}"#,
        r#"{"command":1}"#,
        r#"{"command":"ls","extra":1}"#,
        r#"{"id":"msg_wrong","command":"ls"}"#,
    ] {
        let Err(response) = request_for(Endpoint::SessionShell, post(path, refused)).await else {
            panic!("invalid shell body {refused} reached application dispatch");
        };
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}

#[test]
fn shell_refusals_keep_their_typed_statuses() {
    assert_eq!(
        dispatch::session_shell_error_response(SessionShellApplicationError::InvalidRequest(
            invalid()
        ))
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        dispatch::session_shell_error_response(SessionShellApplicationError::SessionNotFound(
            not_found()
        ))
        .status(),
        StatusCode::NOT_FOUND
    );
}
