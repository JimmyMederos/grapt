// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: compare bounded hashes of the final serialized request,
// retaining no prompt text.
//! Request comparisons never certify provider cache reuse.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{self, Write};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ITEMS: usize = grapt_types::request_cache::MAX_PREFIX_ITEMS;
type Hash = [u8; 32];

/// A local difference from the previous observed request in this Session.
/// A stable request can still miss the provider's cache for an unreported reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestDelta {
    FirstObservation,
    TargetChanged,
    CacheKeyChanged,
    RoutingChanged,
    ToolsChanged,
    InstructionsChanged,
    OptionsChanged,
    /// First differing item, or MAX_PREFIX_ITEMS as a lower bound for a tail edit.
    InputChanged {
        index: usize,
    },
    InputShortened {
        index: usize,
    },
    AppendOnly,
    Identical,
    ComparisonBound,
}

/// Debug deliberately omits hashes; durable snapshots contain hashes only.
#[derive(Clone)]
pub struct RequestFingerprint {
    target: Hash,
    cache_key: Hash,
    routing: Hash,
    tools: Hash,
    instructions: Hash,
    options: Hash,
    input: Hash,
    items: Vec<Hash>,
    boundary: Option<(u32, Hash)>,
    markers: MarkerHashes,
    count: usize,
    /// Actual compact JSON bytes, not tokens or billing.
    pub body_bytes: usize,
    pub tools_bytes: usize,
    pub instructions_bytes: usize,
}
impl std::fmt::Debug for RequestFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestFingerprint").finish_non_exhaustive()
    }
}
impl RequestFingerprint {
    #[cfg(test)]
    pub(crate) fn of(body: &Value, target: &[&str], body_bytes: usize) -> Option<Self> {
        Self::at_boundary(body, target, body_bytes, None)
    }

    pub(crate) fn at_boundary(
        body: &Value,
        target: &[&str],
        body_bytes: usize,
        previous: Option<usize>,
    ) -> Option<Self> {
        if body_bytes > MAX_BYTES + MAX_IMAGE_BYTES {
            return None;
        }
        let object = body.as_object()?;
        let input_key = if object.contains_key("input") {
            "input"
        } else if object.contains_key("contents") {
            "contents"
        } else {
            "messages"
        };
        let input = object.get(input_key)?.as_array()?;
        let tools = hash_fields(object, ["tools"])?;
        // Top-level instructions precede the input array. System/developer
        // input items remain in its digest and prefix ladder: appending one
        // must not claim an edit to bytes before the stable input prefix.
        let instructions = if object.contains_key("systemInstruction") {
            hash_fields(object, ["instructions", "system", "systemInstruction"])?.0
        } else {
            hash_fields(object, ["instructions", "system"])?.0
        };
        let bytes = |key| -> Option<usize> {
            object
                .get(key)
                .map_or(Some(0), |value| hash(value).map(|hashed| hashed.1))
        };
        let mut instructions_bytes = bytes("instructions")?
            .checked_add(bytes("system")?)?
            .checked_add(bytes("systemInstruction")?)?;
        for item in instruction_items(input) {
            instructions_bytes = instructions_bytes.checked_add(hash(item)?.1)?;
        }
        // New wire fields participate automatically: no silent comparison hole
        // when another route adds an option. The route's object is bounded.
        if object.len() > 64 {
            return None;
        }
        let options = object.keys().map(String::as_str).filter(|key| {
            ![
                "model",
                "prompt_cache_key",
                "tools",
                "instructions",
                "system",
                "systemInstruction",
                input_key,
            ]
            .contains(key)
        });
        let normalize_messages = input_key == "messages";
        // Leading system/developer messages carry Layer 0 cache breakpoints on
        // compatible routes and stay hashed raw; rolling conversation markers
        // are normalized only from the first non-system/developer item onward.
        let raw_prefix = if normalize_messages {
            input
                .iter()
                .take_while(|item| {
                    matches!(
                        item.get("role").and_then(Value::as_str),
                        Some("system" | "developer")
                    )
                })
                .count()
        } else {
            input.len()
        };
        let digest = hash_input(input, raw_prefix, previous)?;
        if body_bytes.saturating_sub(digest.image_bytes) > MAX_BYTES {
            return None;
        }
        let items = input
            .iter()
            .enumerate()
            .take(MAX_ITEMS)
            .map(|(index, item)| {
                if normalize_messages && index >= raw_prefix {
                    hash_normalized_message(item).map(|hashed| hashed.0)
                } else {
                    hash_with_images(item).map(|hashed| hashed.0)
                }
            })
            .collect::<Option<_>>()?;
        Some(Self {
            target: hash_target(target, object.get("model"))?,
            cache_key: hash_fields(object, ["prompt_cache_key"])?.0,
            routing: hash_routing(None, None)?,
            tools: tools.0,
            instructions,
            options: hash_fields(object, options)?.0,
            input: digest.full,
            boundary: digest.boundary,
            markers: hash_markers(object)?,
            items,
            count: input.len(),
            body_bytes,
            tools_bytes: bytes("tools")?,
            instructions_bytes,
        })
    }
    /// Include only cache-affinity headers, never authorization credentials.
    pub(crate) fn with_routing(
        mut self,
        session: Option<&str>,
        turn: Option<&str>,
    ) -> Option<Self> {
        self.routing = hash_routing(session, turn)?;
        Some(self)
    }
    /// Snapshot the final staged wire request without retaining its text.
    pub fn durable(&self) -> Option<grapt_types::request_cache::RequestCacheFingerprint> {
        use grapt_types::request_cache::{RequestCacheFingerprint, RequestComponents};
        let mut chain = Sha256::new();
        chain.update(b"secode.request-prefix.v1\0");
        let prefixes = self
            .items
            .iter()
            .map(|item| {
                chain.update(item);
                chain.clone().finalize().into()
            })
            .collect();
        RequestCacheFingerprint::new(
            RequestComponents {
                target: self.target,
                cache_key: self.cache_key,
                routing: self.routing,
                tools: self.tools,
                instructions: self.instructions,
                options: self.options,
                input: self.input,
            },
            prefixes,
            u32::try_from(self.count).ok()?,
        )?
        .with_diagnostics(
            self.boundary,
            Some(self.markers.layout),
            Some(self.markers.ttls),
        )
    }

    pub(crate) fn input_count(&self) -> usize {
        self.count
    }

    /// Independent of semantic equality: a rolling breakpoint can move on
    /// a valid append, while movement on identical input merits inspection.
    pub fn cache_control_changed(&self, previous: &Self) -> bool {
        self.markers.layout != previous.markers.layout
    }

    /// Compare distinct lifetimes per section, independent of how many
    /// breakpoints use the same policy or where they occur.
    pub fn cache_control_ttl_changed(&self, previous: &Self) -> bool {
        self.markers.ttls != previous.markers.ttls
    }
    pub fn compare(&self, previous: &Self) -> RequestDelta {
        if self.target != previous.target {
            return RequestDelta::TargetChanged;
        }
        if self.cache_key != previous.cache_key {
            return RequestDelta::CacheKeyChanged;
        }
        if self.routing != previous.routing {
            return RequestDelta::RoutingChanged;
        }
        if self.tools != previous.tools {
            return RequestDelta::ToolsChanged;
        }
        if self.instructions != previous.instructions {
            return RequestDelta::InstructionsChanged;
        }
        if self.options != previous.options {
            return RequestDelta::OptionsChanged;
        }
        for (index, (old, new)) in previous.items.iter().zip(&self.items).enumerate() {
            if old != new {
                return RequestDelta::InputChanged { index };
            }
        }
        if self.count < previous.count {
            return if self.count <= MAX_ITEMS {
                RequestDelta::InputShortened { index: self.count }
            } else {
                RequestDelta::ComparisonBound
            };
        }
        if self.input == previous.input {
            return RequestDelta::Identical;
        }
        if self.count == previous.count {
            return RequestDelta::InputChanged { index: MAX_ITEMS };
        }
        if previous.count <= MAX_ITEMS {
            return RequestDelta::AppendOnly;
        }
        match self.boundary {
            Some((count, hash)) if count as usize == previous.count => {
                if hash == previous.input {
                    RequestDelta::AppendOnly
                } else {
                    RequestDelta::InputChanged { index: MAX_ITEMS }
                }
            }
            _ => RequestDelta::ComparisonBound,
        }
    }
}
/// The input items that instruct rather than converse. The user item closing
/// an opening developer run is that layered prefix's runtime context.
fn instruction_items(input: &[Value]) -> impl Iterator<Item = &Value> {
    let is = |item: &Value, name| item.get("role").and_then(Value::as_str) == Some(name);
    let developer = input
        .iter()
        .take_while(|item| is(item, "developer"))
        .count();
    input
        .iter()
        .enumerate()
        .filter(move |(index, item)| {
            is(item, "system")
                || is(item, "developer")
                || (developer > 0 && *index == developer && is(item, "user"))
        })
        .map(|(_, item)| item)
}
#[derive(Default)]
struct Hasher {
    hash: Sha256,
    bytes: usize,
    image_bytes: usize,
}
impl Write for Hasher {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let total = self
            .bytes
            .checked_add(bytes.len())
            .filter(|total| *total <= MAX_BYTES)
            .ok_or_else(|| io::Error::other("request diagnostic bound"))?;
        self.hash.update(bytes);
        self.bytes = total;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct ImageHasher<'a>(&'a mut Hasher);
impl Write for ImageHasher<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let total = self
            .0
            .image_bytes
            .checked_add(bytes.len())
            .filter(|total| *total <= MAX_IMAGE_BYTES)
            .ok_or_else(|| io::Error::other("request image diagnostic bound"))?;
        self.0.hash.update(bytes);
        self.0.image_bytes = total;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn is_image_payload_field(
    parent: &serde_json::Map<String, Value>,
    key: &str,
    field: &Value,
    in_image: bool,
) -> bool {
    let Some(text) = field.as_str() else {
        return false;
    };
    match key {
        "image_url" | "url" => text.starts_with("data:image/"),
        "data" => {
            (parent.get("type").and_then(Value::as_str) == Some("base64")
                && parent
                    .get("media_type")
                    .and_then(Value::as_str)
                    .is_some_and(|media| media.starts_with("image/")))
                || parent
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .is_some_and(|media| media.starts_with("image/"))
        }
        "bytes" => in_image,
        _ => false,
    }
}
fn write_value(writer: &mut Hasher, value: &Value, in_image: bool) -> io::Result<()> {
    match value {
        Value::Array(items) => {
            writer.write_all(b"[")?;
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    writer.write_all(b",")?;
                }
                write_value(writer, item, in_image)?;
            }
            writer.write_all(b"]")
        }
        Value::Object(object) => {
            writer.write_all(b"{")?;
            for (index, (key, field)) in object.iter().enumerate() {
                if index != 0 {
                    writer.write_all(b",")?;
                }
                serde_json::to_writer(&mut *writer, key).map_err(io::Error::other)?;
                writer.write_all(b":")?;
                if is_image_payload_field(object, key, field, in_image) {
                    serde_json::to_writer(&mut ImageHasher(&mut *writer), field)
                        .map_err(io::Error::other)?;
                } else {
                    write_value(writer, field, in_image || key == "image")?;
                }
            }
            writer.write_all(b"}")
        }
        _ => serde_json::to_writer(writer, value).map_err(io::Error::other),
    }
}
fn hash(value: &Value) -> Option<(Hash, usize)> {
    let mut writer = Hasher::default();
    serde_json::to_writer(&mut writer, value).ok()?;
    Some((writer.hash.finalize().into(), writer.bytes))
}
fn hash_with_images(value: &Value) -> Option<(Hash, usize, usize)> {
    let mut writer = Hasher::default();
    write_value(&mut writer, value, false).ok()?;
    Some((
        writer.hash.finalize().into(),
        writer.bytes,
        writer.image_bytes,
    ))
}
fn hash_normalized_message(value: &Value) -> Option<(Hash, usize, usize)> {
    let mut writer = Hasher::default();
    write_normalized_message(&mut writer, value).ok()?;
    Some((
        writer.hash.finalize().into(),
        writer.bytes,
        writer.image_bytes,
    ))
}
struct InputDigest {
    full: Hash,
    boundary: Option<(u32, Hash)>,
    image_bytes: usize,
}

#[derive(Clone)]
struct MarkerHashes {
    layout: Hash,
    ttls: Hash,
}

#[derive(Default)]
struct MarkerHasher<'a> {
    layout: Hasher,
    ttls: Hasher,
    seen: BTreeSet<(&'a str, Option<&'a str>)>,
}

impl<'a> MarkerHasher<'a> {
    fn record(
        &mut self,
        section: &'a str,
        index: usize,
        block: Option<usize>,
        marker: &'a Value,
    ) -> Option<()> {
        // Preserve the original layout digest for durable records written
        // before lifetime reporting. Omitted TTL means the route default.
        match block {
            Some(block) => {
                serde_json::to_writer(&mut self.layout, &(section, index, block, marker))
            }
            None => serde_json::to_writer(&mut self.layout, &(section, index, marker)),
        }
        .ok()?;
        let policy = (section, marker.get("ttl").and_then(Value::as_str));
        if self.seen.insert(policy) {
            serde_json::to_writer(&mut self.ttls, &policy).ok()?;
        }
        Some(())
    }

    fn finish(self) -> MarkerHashes {
        MarkerHashes {
            layout: self.layout.hash.finalize().into(),
            ttls: self.ttls.hash.finalize().into(),
        }
    }
}

/// Observe only the locations where the serializers place cache controls.
/// In particular, do not interpret user JSON or nested tool arguments as
/// provider options. Include leading instruction markers even though the
/// semantic digest already preserves those verbatim.
fn hash_markers(body: &serde_json::Map<String, Value>) -> Option<MarkerHashes> {
    let mut markers = MarkerHasher::default();
    for section in ["tools", "system", "messages"] {
        let Some(items) = body.get(section).and_then(Value::as_array) else {
            continue;
        };
        for (index, item) in items.iter().enumerate() {
            if let Some(marker) = item.get("cache_control") {
                markers.record(section, index, None, marker)?;
            }
            if section == "messages" {
                if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                    for (block, value) in blocks.iter().enumerate() {
                        if let Some(marker) = value.get("cache_control") {
                            markers.record(section, index, Some(block), marker)?;
                        }
                    }
                }
            }
        }
    }
    Some(markers.finish())
}

/// The complete array hash doubles as the next request's comparison key.
/// Close a copy of the running array at the previous count, using the same
/// serialization as the full digest, including for pre-checkpoint records.
fn hash_input(items: &[Value], raw_prefix: usize, previous: Option<usize>) -> Option<InputDigest> {
    let checkpoint = previous
        .filter(|n| *n < items.len())
        .unwrap_or_else(|| items.len().saturating_sub(1));
    let mut boundary = None;
    let mut writer = Hasher::default();
    writer.write_all(b"[").ok()?;
    for (index, item) in items.iter().enumerate() {
        if index > MAX_ITEMS && index == checkpoint {
            let hash = writer.hash.clone().chain_update(b"]").finalize().into();
            boundary = Some((u32::try_from(index).ok()?, hash));
        }
        if index != 0 {
            writer.write_all(b",").ok()?;
        }
        if index < raw_prefix {
            write_value(&mut writer, item, false).ok()?;
        } else {
            write_normalized_message(&mut writer, item).ok()?;
        }
    }
    writer.write_all(b"]").ok()?;
    Some(InputDigest {
        full: writer.hash.finalize().into(),
        boundary,
        image_bytes: writer.image_bytes,
    })
}
fn write_normalized_message(writer: &mut Hasher, value: &Value) -> io::Result<()> {
    let Some(object) = value.as_object() else {
        return write_value(writer, value, false);
    };
    writer.write_all(b"{")?;
    let mut first = true;
    for (key, field) in object {
        if key == "cache_control" {
            continue;
        }
        if !first {
            writer.write_all(b",")?;
        }
        first = false;
        serde_json::to_writer(&mut *writer, key).map_err(io::Error::other)?;
        writer.write_all(b":")?;
        if key == "content" {
            write_normalized_content(writer, field)?;
        } else {
            write_value(writer, field, key == "image")?;
        }
    }
    writer.write_all(b"}")
}
fn write_normalized_content(writer: &mut Hasher, value: &Value) -> io::Result<()> {
    let Some(blocks) = value.as_array() else {
        return write_value(writer, value, false);
    };
    if let [only] = blocks.as_slice() {
        if let Some(text) = single_text_block(only) {
            return serde_json::to_writer(writer, text).map_err(io::Error::other);
        }
    }
    writer.write_all(b"[")?;
    for (index, block) in blocks.iter().enumerate() {
        if index != 0 {
            writer.write_all(b",")?;
        }
        write_block_without_cache_control(writer, block)?;
    }
    writer.write_all(b"]")
}
fn write_block_without_cache_control(writer: &mut Hasher, value: &Value) -> io::Result<()> {
    let Some(object) = value.as_object() else {
        return write_value(writer, value, false);
    };
    writer.write_all(b"{")?;
    let mut first = true;
    for (key, field) in object {
        if key == "cache_control" {
            continue;
        }
        if !first {
            writer.write_all(b",")?;
        }
        first = false;
        serde_json::to_writer(&mut *writer, key).map_err(io::Error::other)?;
        writer.write_all(b":")?;
        if is_image_payload_field(object, key, field, false) {
            serde_json::to_writer(&mut ImageHasher(&mut *writer), field)
                .map_err(io::Error::other)?;
        } else {
            write_value(writer, field, key == "image")?;
        }
    }
    writer.write_all(b"}")
}
fn single_text_block(block: &Value) -> Option<&str> {
    let object = block.as_object()?;
    let mut text = None;
    let mut is_text_type = false;
    for (key, value) in object {
        match key.as_str() {
            "type" if value.as_str() == Some("text") => is_text_type = true,
            "text" => text = value.as_str(),
            "cache_control" => {}
            _ => return None,
        }
    }
    is_text_type.then_some(text).flatten()
}
fn hash_fields<'a>(
    object: &serde_json::Map<String, Value>,
    keys: impl IntoIterator<Item = &'a str>,
) -> Option<(Hash, usize)> {
    let mut writer = Hasher::default();
    writer.write_all(b"[").ok()?;
    for (index, key) in keys.into_iter().enumerate() {
        if index != 0 {
            writer.write_all(b",").ok()?;
        }
        writer.write_all(b"[").ok()?;
        serde_json::to_writer(&mut writer, key).ok()?;
        writer.write_all(b",").ok()?;
        serde_json::to_writer(&mut writer, &object.contains_key(key)).ok()?;
        writer.write_all(b",").ok()?;
        serde_json::to_writer(&mut writer, &object.get(key)).ok()?;
        writer.write_all(b"]").ok()?;
    }
    writer.write_all(b"]").ok()?;
    Some((writer.hash.finalize().into(), writer.bytes))
}
fn hash_routing(session: Option<&str>, turn: Option<&str>) -> Option<Hash> {
    let mut writer = Hasher::default();
    serde_json::to_writer(&mut writer, &(session, turn)).ok()?;
    Some(writer.hash.finalize().into())
}
fn hash_target(target: &[&str], model: Option<&Value>) -> Option<Hash> {
    let mut writer = Hasher::default();
    writer.write_all(b"[").ok()?;
    serde_json::to_writer(&mut writer, target).ok()?;
    writer.write_all(b",").ok()?;
    serde_json::to_writer(&mut writer, &model).ok()?;
    writer.write_all(b"]").ok()?;
    Some(writer.hash.finalize().into())
}
#[cfg(test)]
mod tests;
