//! Headers a named gateway expects on the compatible chat route. Each goes
//! only to that gateway's host and its subdomains, never to another endpoint.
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

/// Add the headers the gateway at `base` expects to a compatible chat request.
pub(super) fn compatible(request: reqwest::RequestBuilder, base: &str) -> reqwest::RequestBuilder {
    attribution(base)
        .iter()
        .fold(request, |request, (name, value)| {
            request.header(*name, *value)
        })
}

/// Only these two session headers participate in routing diagnostics.
/// The name and value are resolved once, before building the HTTP request.
pub(super) fn affinity<'a>(
    request: &'a ProviderRequest,
    base: &str,
) -> Option<(&'static str, &'a str)> {
    match request {
        ProviderRequest::ChatGptCodex(codex) => Some((
            "session-id",
            codex.prompt_cache_key.as_ref()?.session_header(),
        )),
        ProviderRequest::OpenAiCompatible(chat) if session_routed(base) => Some((
            SESSION_ROUTING_HEADER,
            chat.routing_session.as_ref()?.session_header(),
        )),
        _ => None,
    }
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
pub(super) const SESSION_GATEWAY: (&str, &str) = (SESSION_ROUTED_HOST, SESSION_ROUTING_HEADER);

#[cfg(test)]
mod tests;
