//! Headers a named gateway expects on the compatible chat route. Each goes
//! only to that gateway's host and its subdomains, never to another endpoint.
use super::adapter::AttemptInput;
use crate::request::ProviderRequest;

/// A session-routed gateway: its compatible chat route routes and caches a
/// conversation by its Session and refuses a request that names none.
const SESSION_ROUTED_HOST: &str = "opencode.ai";
const SESSION_ROUTING_HEADER: &str = "x-opencode-session";

/// OpenRouter credits requests to the application its attribution headers
/// name: our public project page and our product name.
const ATTRIBUTED_HOST: &str = "openrouter.ai";
const ATTRIBUTION: [(&str, &str); 2] = [
    ("http-referer", "https://github.com/StateEngine/grapt"),
    ("x-openrouter-title", "Grapt"),
];

/// Add the headers `input`'s gateway expects to a compatible chat request.
pub(super) fn compatible(
    request: reqwest::RequestBuilder,
    input: &AttemptInput,
) -> reqwest::RequestBuilder {
    let request = match routing_session(input) {
        Some(session) => request.header(SESSION_ROUTING_HEADER, session),
        None => request,
    };
    attribution(input.endpoint.base())
        .iter()
        .fold(request, |request, (name, value)| {
            request.header(*name, *value)
        })
}

/// The Session to send as [`SESSION_ROUTING_HEADER`]: only on a compatible
/// request to the session-routed gateway, so no other provider learns it.
fn routing_session(input: &AttemptInput) -> Option<&str> {
    let ProviderRequest::OpenAiCompatible(request) = &input.request else {
        return None;
    };
    let session = request.routing_session.as_ref()?;
    session_routed(input.endpoint.base()).then(|| session.session_header())
}

/// Same host rule as the key check's in `grapt-login`; neither crate depends
/// on the other, so a new gateway host changes both.
fn session_routed(base: &str) -> bool {
    hosted_by(base, SESSION_ROUTED_HOST)
}

/// The attribution headers for a request to `base`: OpenRouter's, or none.
fn attribution(base: &str) -> &'static [(&'static str, &'static str)] {
    if hosted_by(base, ATTRIBUTED_HOST) {
        &ATTRIBUTION
    } else {
        &[]
    }
}

/// Whether `base` is on `host` or one of its subdomains.
fn hosted_by(base: &str, host: &str) -> bool {
    reqwest::Url::parse(base).ok().is_some_and(|url| {
        url.host_str().is_some_and(|name| {
            name.strip_suffix(host)
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'))
        })
    })
}

#[cfg(test)]
mod tests;
