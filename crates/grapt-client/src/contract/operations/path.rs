//! Resolving an operation's frozen template into the concrete path one
//! request is sent to.

use super::Operation;
use crate::contract::ContractError;
use crate::identity::Spelled;

/// The `{sessionID}` placeholder exactly as the frozen record spells it.
const SESSION_PLACEHOLDER: &str = "{sessionID}";
/// The `{requestID}` placeholder exactly as the frozen record spells it.
const REQUEST_PLACEHOLDER: &str = "{requestID}";
/// The `{formID}` placeholder exactly as the frozen record spells it.
const FORM_PLACEHOLDER: &str = "{formID}";
/// The `{messageID}` placeholder exactly as the frozen record spells it.
const MESSAGE_PLACEHOLDER: &str = "{messageID}";

impl Operation {
    /// True when the template carries `{sessionID}`.
    pub fn needs_session(self) -> bool {
        self.template().contains(SESSION_PLACEHOLDER)
    }

    /// True when the template carries `{requestID}`.
    pub fn needs_request(self) -> bool {
        self.template().contains(REQUEST_PLACEHOLDER)
    }

    /// True when the template carries `{formID}`.
    ///
    /// No frozen template carries both this and `{requestID}`, which is why
    /// one sub-resource coordinate addresses either. The closure witness
    /// asserts that exclusivity rather than leaving it as an assumption: if
    /// the contract ever grows a route scoped by both, this collapses two
    /// distinct identities into one argument and the witness reddens.
    pub fn needs_form(self) -> bool {
        self.template().contains(FORM_PLACEHOLDER)
    }

    /// True when the template carries `{messageID}`, which the same one
    /// sub-resource coordinate addresses.
    pub fn needs_message(self) -> bool {
        self.template().contains(MESSAGE_PLACEHOLDER)
    }

    /// Resolve the concrete path.
    ///
    /// A scoped operation given no scope is a CALLER defect, not a server one,
    /// so it is refused here rather than producing a path containing a literal
    /// brace that a server would answer with a 404 — which the client would
    /// then have to interpret, and could mistake for an unavailable route and
    /// report as a product gap.
    ///
    /// The session scope is a `SessionWireId`, not a `&str`. That closes the
    /// last route by which an unparsed identity could reach the wire: there is
    /// no way to address a session-scoped operation without first having
    /// parsed the identity, so a path can never be built from a string the
    /// domain would refuse.
    pub fn path(
        self,
        session: Option<&crate::identity::SessionWireId>,
        request: Option<&str>,
    ) -> Result<String, ContractError> {
        let mut path = self.template().to_owned();
        if path.contains("{integrationID}") || path.contains("{credentialID}") {
            // These routes require their own typed coordinates, including both
            // integration and attempt for OAuth. Use WireRequest::integration.
            return Err(ContractError::RequestRequired {
                operation: self.operation_id(),
            });
        }
        // A server name or an entry key is a name, not an identity: it is
        // bounded, and every byte of it is escaped into one path segment.
        for placeholder in ["{server}", "{key}"] {
            if path.contains(placeholder) {
                let name = request
                    .filter(|name| {
                        !name.is_empty()
                            && name.len() <= 256
                            && !name.chars().any(char::is_control)
                            && !matches!(*name, "." | "..")
                    })
                    .ok_or(ContractError::RequestRequired {
                        operation: self.operation_id(),
                    })?;
                path = path.replace(placeholder, &crate::percent::segment(name));
            }
        }
        if self.needs_session() {
            match session {
                Some(id) => {
                    path = path.replace(SESSION_PLACEHOLDER, id.spelled());
                }
                _ => {
                    return Err(ContractError::SessionRequired {
                        operation: self.operation_id(),
                    })
                }
            }
        }
        if self.needs_request() {
            match request {
                Some(id) if !id.is_empty() => path = path.replace(REQUEST_PLACEHOLDER, id),
                _ => {
                    return Err(ContractError::RequestRequired {
                        operation: self.operation_id(),
                    })
                }
            }
        }
        if self.needs_form() {
            match request {
                Some(id) if !id.is_empty() => path = path.replace(FORM_PLACEHOLDER, id),
                _ => {
                    return Err(ContractError::FormRequired {
                        operation: self.operation_id(),
                    })
                }
            }
        }
        if self.needs_message() {
            match request {
                Some(id) if !id.is_empty() => path = path.replace(MESSAGE_PLACEHOLDER, id),
                _ => {
                    return Err(ContractError::RequestRequired {
                        operation: self.operation_id(),
                    })
                }
            }
        }
        Ok(path)
    }
}
