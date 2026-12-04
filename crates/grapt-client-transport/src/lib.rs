//! The client's transport, contract and wire layer, below `grapt-client`:
//! the HTTP and in-process connections and their SSE reader, the frozen
//! operation contract, the wire DTO decoders, the cache-usage model those
//! decoders produce, and the client's bounds. It owns no client state; the
//! client depends on it, never the reverse.

mod allowance;
pub mod bounds;
pub mod cache;
pub mod connection;
pub mod contract;
pub mod format;
pub mod http;
mod identity;
pub mod local;
mod outgoing;
mod percent;
pub mod preset;
mod product;
mod subscription;
pub mod transport;
mod watched;
pub mod wire;
