use super::data::{CodexInputItem, MessageRole, ProviderRequest};

/// A SHA-256 over `request`'s protocol, model, tools and tool choice and every
/// byte of its first `items` input items, opaque replay included, so a later
/// request can be checked to repeat this one exactly without retaining it.
/// `None` when the request has fewer items. Not an identity; never displayed.
pub fn prefix_digest(request: &ProviderRequest, items: usize) -> Option<[u8; 32]> {
    use sha2::Digest;
    let items = request.items().get(..items)?;
    let mut hash = sha2::Sha256::new();
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    };
    field(format!("{:?}", request.family()).as_bytes());
    // Not the catalog that issued the model: a later process loads another,
    // and the same prefix must still match there.
    let model = request.model();
    field(model.provider().as_str().as_bytes());
    field(model.model().as_str().as_bytes());
    field(format!("{:?}", model.variant()).as_bytes());
    field(format!("{:?}{:?}", request.tools(), request.tool_choice()).as_bytes());
    if let Some(search) = request.web_search() {
        field(b"native-web-search");
        field(search.wire().to_string().as_bytes());
    }
    if let Some(search) = request.anthropic_web_search() {
        field(b"anthropic-web-search");
        field(search.wire().to_string().as_bytes());
    }

    if let ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) =
        request
    {
        if let Some(suffix) = request
            .uncached_system_suffix
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            field(b"uncached-system-suffix");
            field(suffix.as_bytes());
        }
    }

    for item in items {
        digest_item(item, &mut field);
    }
    Some(hash.finalize().into())
}

fn digest_item(item: &CodexInputItem, field: &mut impl FnMut(&[u8])) {
    match item {
        CodexInputItem::EffortUpdate(effort) => {
            field(b"effort");
            field(effort.as_str().as_bytes());
        }
        CodexInputItem::CompatibleReasoning(text) => {
            field(b"compatible-reasoning");
            field(text.as_str().as_bytes());
        }
        CodexInputItem::ProviderReplay(replay) => {
            field(b"replay");
            replay.digest_fields(&mut *field);
        }
        CodexInputItem::Message(message) => {
            field(match message.role {
                MessageRole::System => b"system",
                MessageRole::RuntimeContext => b"runtime-context",
                MessageRole::User => b"user",
                MessageRole::Assistant => b"assistant",
            });
            field(message.content.as_bytes());
        }
        CodexInputItem::ImageUser { text, images } => {
            field(b"image_user");
            field(text.as_str().as_bytes());
            images.digest_fields(&mut *field);
        }
        CodexInputItem::ImageToolOutput {
            call,
            output,
            images,
        } => {
            field(b"image_tool_output");
            field(call.as_str().as_bytes());
            field(output.as_str().as_bytes());
            images.digest_fields(&mut *field);
        }
        CodexInputItem::ToolCall {
            call,
            tool,
            arguments,
        } => {
            field(b"call");
            field(call.as_str().as_bytes());
            field(tool.as_str().as_bytes());
            // Include both the original spelling and the optional projection
            // consumed by object-only routes.
            field(arguments.as_str().as_bytes());
            if let Some(object) = &arguments.recovered_object {
                field(b"recovered-object");
                field(object.as_bytes());
            }
        }
        CodexInputItem::TextToolCall { call, tool, input } => {
            field(b"text-call");
            field(call.as_str().as_bytes());
            field(tool.as_str().as_bytes());
            field(input.as_str().as_bytes());
        }
        CodexInputItem::ToolOutput {
            call,
            output,
            is_error,
        } => {
            field(if *is_error { b"error" } else { b"output" });
            field(call.as_str().as_bytes());
            field(output.as_str().as_bytes());
        }
        CodexInputItem::UserTurnStart => field(b"user_turn_start"),
        CodexInputItem::AssistantResponseStart => field(b"assistant_response_start"),
        CodexInputItem::CompactionTrigger => field(b"compaction_trigger"),
    }
}
