//! The `/api/event` subscription every connection opens: the request that
//! names the watched Sessions, how a refusal reads, the reader a positioned
//! stream needs, and the binding a resume is offered under.
use std::hash::{Hash, Hasher};

use crate::bounds::Bounds;
use crate::connection::{ResumeToken, StreamBinding};
use crate::contract::Operation;
use crate::outgoing::{encode_query_value, encoded_query_bytes};
use crate::transport::{SseReader, TransportError, WireRequest};
use crate::watched::WatchedSessions;

/// The longest resume id a connection will send.
const MAX_RESUME_ID_BYTES: usize = 128;

/// The subscribe request, naming the watched Session when one is known.
///
/// Every path that opens `/api/event` must carry the Session: a subscription
/// with no `session` parameter registers no lease, so the service sees no
/// window and a grace expiring later stops a turn nobody has stopped. Every
/// connection's first subscribe, resubscribe and incremental recovery build
/// their request here so none of them can drift.
///
/// Every subscribe opts into stream positions. A service that predates them
/// refuses the unknown parameter with exactly 400, which [`refusal`] names;
/// retained Sessions ride with positions.
pub(crate) fn request(watched: &WatchedSessions) -> Result<WireRequest, TransportError> {
    let request = WireRequest::new(Operation::EventSubscribe, None, None)?;
    let request = match watched.current() {
        Some(session) => request.with_query("session", session.as_str()),
        // No Session selected yet is a real state: the window names nothing
        // and the service decides from its own registry.
        None => request,
    };
    let request = request.with_query("positions", "1");
    // Newest first, as many as keep the whole query within the service's
    // bound: past it the service would refuse the subscribe with 400.
    let mut retain = String::new();
    let mut bytes = encoded_query_bytes(request.query()) + "&retain=".len();
    for kept in watched.retained() {
        let separator = if retain.is_empty() { 0 } else { ",".len() * 3 };
        let added = separator + encode_query_value(kept.as_str()).len();
        if bytes + added > grapt_api::u3a::MAX_QUERY_BYTES {
            break;
        }
        bytes += added;
        if !retain.is_empty() {
            retain.push(',');
        }
        retain.push_str(kept.as_str());
    }
    if retain.is_empty() {
        return Ok(request);
    }
    Ok(request.with_query("retain", &retain))
}

/// Why a subscribe was refused. Every subscribe asks for positions, so the
/// 400 a service answers to that unknown parameter means it predates them.
pub(crate) fn refusal(status: u16) -> TransportError {
    if status == 400 {
        TransportError::ServerTooOld {
            missing: "stream positions",
        }
    } else {
        TransportError::Status { status }
    }
}

/// A reader for a positioned stream: a frame may carry its `id:` line and
/// offset past the unpositioned frame bound.
pub(crate) fn reader(mut bounds: Bounds) -> SseReader {
    bounds.max_frame_bytes = bounds
        .max_frame_bytes
        .max(grapt_api::u3a::MAX_POSITIONED_FRAME_BYTES);
    SseReader::new(bounds)
}

/// The binding a subscribe opened now would have: where it goes, a
/// fingerprint of the credential it carries, and the Session it watches.
pub(crate) fn binding(
    endpoint: String,
    authorization: &str,
    session: Option<&grapt_types::SessionId>,
) -> StreamBinding {
    let mut fingerprint = std::hash::DefaultHasher::new();
    authorization.hash(&mut fingerprint);
    StreamBinding::new(endpoint, fingerprint.finish(), session.cloned())
}

/// Keep an offered token only when its id is a safe header value.
pub(crate) fn accepted(token: Option<ResumeToken>) -> Option<ResumeToken> {
    token.filter(|token| {
        !token.id.is_empty()
            && token.id.len() <= MAX_RESUME_ID_BYTES
            && token.id.bytes().all(|byte| byte.is_ascii_graphic())
    })
}

/// The id a subscribe under `binding` resumes from: the token's, only when
/// the binding is exactly the token's.
pub(crate) fn resume_id<'t>(
    token: Option<&'t ResumeToken>,
    binding: &StreamBinding,
) -> Option<&'t str> {
    let token = token?;
    (token.binding == *binding).then_some(token.id.as_str())
}
