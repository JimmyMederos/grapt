//! Protocol projections for bounded, prepared image input.
use crate::{wire::object, InputImages};
use serde_json::{json, Value};

pub(super) fn responses(text: &str, images: &InputImages) -> Vec<Value> {
    (!text.trim().is_empty())
        .then(|| json!({"type":"input_text","text":text}))
        .into_iter()
        .chain(images.items().iter().map(|image| {
            object([
                ("type", "input_image".into()),
                ("image_url", image.data_url().into()),
                ("detail", image.detail().as_str().into()),
            ])
        }))
        .collect()
}

pub(super) fn anthropic(text: &str, images: &InputImages) -> Vec<Value> {
    (!text.trim().is_empty())
        .then(|| json!({"type":"text","text":text}))
        .into_iter()
        .chain(images.items().iter().map(|image| {
            json!({
                "type":"image", "source":{"type":"base64",
                    "media_type":image.media().mime(), "data":image.encoded()},
            })
        }))
        .collect()
}

pub(super) fn compatible(text: &str, images: &InputImages) -> Vec<Value> {
    (!text.trim().is_empty())
        .then(|| json!({"type":"text","text":text}))
        .into_iter()
        .chain(images.items().iter().map(|image| {
            let url = object([("url", image.data_url().into()), ("detail", "high".into())]);
            object([("type", "image_url".into()), ("image_url", url)])
        }))
        .collect()
}
