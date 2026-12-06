use grapt_api::{ApiRefusal, AuthenticationPolicyVersion, Redacted, SubjectId};

#[test]
fn malformed_subject_and_policy_name_their_own_laws() {
    match SubjectId::try_new("") {
        Ok(_) => panic!("an empty authentication subject must be refused"),
        Err(refusal) => assert!(
            matches!(
                refusal,
                ApiRefusal::SubjectMalformed { max, .. }
                    if max == grapt_api::MAX_SUBJECT_ID_BYTES
            ),
            "a subject defect must name the subject bound; got {refusal:?}"
        ),
    }

    match AuthenticationPolicyVersion::try_new("") {
        Ok(_) => panic!("an empty authentication policy version must be refused"),
        Err(refusal) => assert!(
            matches!(refusal, ApiRefusal::PolicyVersionMalformed),
            "a policy-version defect must name its own rule; got {refusal:?}"
        ),
    }
}

#[test]
fn the_redaction_wrapper_renders_a_sentinel_in_both_formats() {
    // `Redacted` is the single carrier of the no-echo law, so it is asserted
    // directly rather than only through the refusals that use it. `Debug`
    // matters as much as `Display`: a structured log line or a panic message
    // formats with `{:?}`, and a derived `Debug` would print exactly what
    // `Display` was keeping quiet.
    let secret = Redacted::new("hunter2-super-secret".to_owned());
    assert_eq!(secret.to_string(), "<redacted>");
    assert_eq!(format!("{secret:?}"), "<redacted>");

    let length = Redacted::new(8_192_usize);
    assert_eq!(length.to_string(), "<redacted>");
    assert_eq!(format!("{length:?}"), "<redacted>");
}
