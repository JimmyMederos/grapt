//! Verify the versioned principal reported by the continuity producer.
use grapt_session::execution::ContinuityFailure as E;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Principal(PrincipalKind);

#[derive(Clone, Debug, PartialEq, Eq)]
enum PrincipalKind {
    NodeFingerprint(String),
    RustSession(EngineSession),
}

/// The remote session is distinct from this harness's local Session identity.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EngineSession(String);

impl Principal {
    pub(crate) fn from_fingerprint(value: &str) -> Self {
        Self(PrincipalKind::NodeFingerprint(value.to_owned()))
    }

    pub(crate) fn matches_fingerprint(&self, expected: &str) -> bool {
        matches!(&self.0, PrincipalKind::NodeFingerprint(actual) if actual == expected)
    }

    pub(crate) fn is_rust(&self) -> bool {
        matches!(self.0, PrincipalKind::RustSession(_))
    }

    pub(crate) fn read(value: &Value, project: &str, agent: &str) -> Result<Self, E> {
        match value.get("schema_version").and_then(Value::as_u64) {
            Some(2) => {
                verify(value, project, agent, None)?;
                Ok(Self::from_fingerprint(bounded_string(
                    value.get("principal").ok_or(E::Principal)?,
                    "identity_fingerprint",
                    128,
                )?))
            }
            Some(1) => {
                let principal = value.get("principal").ok_or(E::Principal)?;
                if principal.pointer("/project/id").and_then(Value::as_str) != Some(project)
                    || principal.pointer("/agent/id").and_then(Value::as_str) != Some(agent)
                    || principal.get("preview") != Some(&Value::Bool(false))
                {
                    return Err(E::Principal);
                }
                // The approved MCP launch and Session capability authenticate
                // these coordinates; display names grant no authority.
                let session = bounded_string(principal, "session_id", 512)?;
                if !session.bytes().all(|byte| byte.is_ascii_graphic()) {
                    return Err(E::Principal);
                }
                Ok(Self(PrincipalKind::RustSession(EngineSession(
                    session.to_owned(),
                ))))
            }
            _ => Err(E::Contract),
        }
    }
}

pub(crate) fn bounded_string<'a>(value: &'a Value, key: &str, bound: usize) -> Result<&'a str, E> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && text.len() <= bound)
        .ok_or(E::Contract)
}
pub(crate) fn verify(
    value: &Value,
    project: &str,
    agent: &str,
    fingerprint: Option<&str>,
) -> Result<(), E> {
    if value.get("schema_version").and_then(Value::as_u64) != Some(2) {
        return Err(E::Contract);
    }
    let principal = value.get("principal").ok_or(E::Principal)?;
    if principal.get("verified") != Some(&Value::Bool(true))
        || principal.get("project_id").and_then(Value::as_str) != Some(project)
        || principal.get("agent_id").and_then(Value::as_str) != Some(agent)
    {
        return Err(E::Principal);
    }
    let actual = bounded_string(principal, "identity_fingerprint", 128)?;
    if fingerprint.is_some_and(|expected| expected != actual) {
        return Err(E::Principal);
    }
    Ok(())
}
