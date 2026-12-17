//! Select framing before socket reads; native AWS bytes never enter SSE parsing.
pub(crate) use super::sse::SseItem as FrameItem;
use super::{
    eventstream::EventStream,
    sse::{SseDecodeError, SseDecoder},
};
#[derive(Debug)]
pub(crate) enum Framing {
    Sse(SseDecoder),
    EventStream(EventStream),
}
impl Framing {
    pub(crate) fn new(bedrock: bool) -> Self {
        if bedrock {
            Self::EventStream(EventStream::default())
        } else {
            Self::Sse(SseDecoder::new())
        }
    }
    pub(crate) fn feed(
        &mut self,
        bytes: &[u8],
        items: &mut Vec<FrameItem>,
    ) -> Result<(), &'static str> {
        match self {
            Self::Sse(sse) => sse.feed_items(bytes, items).map_err(message),
            Self::EventStream(stream) => stream
                .feed(bytes)
                .map(|data| items.extend(data.into_iter().map(FrameItem::Payload))),
        }
    }
    pub(crate) fn take_heartbeat(&mut self) -> bool {
        match self {
            Self::Sse(sse) => sse.take_heartbeat(),
            Self::EventStream(_) => false,
        }
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<FrameItem>, &'static str> {
        match self {
            Self::Sse(sse) => sse.finish_items().map_err(message),
            Self::EventStream(stream) => stream
                .finish()
                .map(|data| data.into_iter().map(FrameItem::Payload).collect()),
        }
    }
}
fn message(error: SseDecodeError) -> &'static str {
    match error {
        SseDecodeError::NotUtf8 => {
            "the provider stream carried bytes that are not valid UTF-8, or ended mid-character"
        }
        SseDecodeError::Oversized => "the provider stream exceeded the adapter capture bound",
    }
}
