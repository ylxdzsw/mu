use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::provider::{
    AssistantItem, Attachment, ContentPart, FinishReason, HttpProvider, Message, NativeReplay,
    NativeReplayPayload, ProviderError, ReasoningVisibility, Request, SseEvent, StreamEvent,
    StreamResult, ToolCall, ToolCallDelta, Usage, UserContent, assistant_text, base64_encode,
    classify_stream_error, parse_completed_tool_arguments,
};

const MAX_OUTPUT_TOKENS: u64 = 64_000;

pub(crate) async fn stream(
    provider: &HttpProvider,
    request: &Request,
    on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
) -> Result<StreamResult, ProviderError> {
    let body = request.json(crate::provider::ModelApi::AnthropicMessages)?;
    let mut state = AnthropicStreamState::default();
    let delivery = provider
        .stream_sse(&body, &mut |event| match event {
            SseEvent::Tick => on_event(StreamEvent::Tick),
            SseEvent::Data(data) => consume_event(&data, &mut state, on_event),
        })
        .await;
    if state.stop_reason.as_deref() != Some("refusal") {
        delivery?;
        if !state.terminal {
            return Err(ProviderError::Transport(
                "Anthropic stream ended before message_stop".into(),
            ));
        }
    }
    let blocks = state.completed_blocks()?;
    let items = items_from_blocks(&blocks)?;
    let finish_reason = finish_reason(&state, &blocks, &items)?;
    let usage = state.usage.finish();
    let native_response = Some(serde_json::json!({
        "type": "message",
        "role": "assistant",
        "model": request.model.model_id,
        "content": &blocks,
        "stop_reason": &state.stop_reason,
        "stop_details": &state.stop_details,
        "stop_sequence": null,
        "usage": usage.as_ref().map(|usage| serde_json::json!({
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "cache_read_input_tokens": usage.cache_read_input_tokens,
            "cache_creation_input_tokens": usage.cache_write_input_tokens,
            "service_tier": state.usage.service_tier,
        })),
    }));

    Ok(StreamResult {
        message: Message::Assistant {
            items,
            native_replay: Some(NativeReplay {
                provider_id: request.model.provider_id.clone(),
                endpoint: provider.endpoint.clone(),
                model: request.model.model_id.clone(),
                payload: NativeReplayPayload::AnthropicContent(blocks),
            }),
        },
        finish_reason,
        usage,
        native_response,
    })
}

pub(crate) fn build_request_body(
    request: &Request,
    tools: &[Value],
) -> Result<Value, ProviderError> {
    let mut system = None;
    let mut wire_messages = Vec::<Value>::new();

    for (index, message) in request.messages.iter().enumerate() {
        let (role, mut blocks) = match message {
            Message::System { content } => {
                if index != 0 {
                    return Err(ProviderError::Protocol(
                        "Anthropic requires exactly one leading system message".into(),
                    ));
                }
                system = Some(content);
                continue;
            }
            Message::User { content } => ("user", user_blocks(content)?),
            Message::Assistant {
                items,
                native_replay,
            } => {
                let blocks = assistant_blocks(items, native_replay.as_ref())?;
                if blocks.is_empty() {
                    continue;
                }
                ("assistant", blocks)
            }
            Message::Tool {
                content,
                attachments,
                tool_call_id,
            } => {
                let result_content = if attachments.is_empty() {
                    Value::String(content.clone())
                } else {
                    let mut parts = vec![serde_json::json!({
                        "type": "text",
                        "text": content,
                    })];
                    for attachment in attachments {
                        parts.push(attachment_block(attachment)?);
                    }
                    Value::Array(parts)
                };
                (
                    "user",
                    vec![serde_json::json!({
                        "type": "tool_result", "tool_use_id": tool_call_id, "content": result_content,
                    })],
                )
            }
        };
        if let Some(last) = wire_messages.last_mut()
            && last["role"] == role
        {
            last["content"].as_array_mut().unwrap().append(&mut blocks);
        } else {
            wire_messages.push(serde_json::json!({"role": role, "content": blocks}));
        }
    }

    let system = system.ok_or_else(|| {
        ProviderError::Protocol("Anthropic request is missing the leading system message".into())
    })?;
    let mut body = serde_json::json!({
        "model": request.model.model_id,
        "system": system,
        "messages": wire_messages,
        "tools": tools,
        "stream": true,
        "max_tokens": MAX_OUTPUT_TOKENS,
        "thinking": {
            "type": "adaptive",
            "display": "summarized",
        },
        "cache_control": {
            "type": "ephemeral",
        },
    });
    if let Some(effort) = request.model.effort.as_deref() {
        body["output_config"] = serde_json::json!({"effort": effort});
    }
    Ok(body)
}

fn user_blocks(content: &UserContent) -> Result<Vec<Value>, ProviderError> {
    match content {
        UserContent::Text(text) => Ok(vec![serde_json::json!({
            "type": "text",
            "text": text,
        })]),
        UserContent::Parts(parts) => parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => Ok(serde_json::json!({
                    "type": "text",
                    "text": text,
                })),
                ContentPart::Attachment { attachment } => attachment_block(attachment),
            })
            .collect(),
    }
}

fn attachment_block(attachment: &Attachment) -> Result<Value, ProviderError> {
    if attachment.is_audio() {
        return Err(ProviderError::UnsupportedInput {
            status: None,
            code: "unsupported_audio".into(),
            detail: "Anthropic Messages does not support audio attachments.".into(),
        });
    }
    if !attachment.media_type.starts_with("image/") {
        return Err(ProviderError::Protocol(format!(
            "Anthropic Messages does not support attachment `{}` ({})",
            attachment.filename, attachment.media_type
        )));
    }
    Ok(serde_json::json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": attachment.media_type,
            "data": base64_encode(&attachment.data),
        },
    }))
}

fn assistant_blocks(
    items: &[AssistantItem],
    native_replay: Option<&NativeReplay>,
) -> Result<Vec<Value>, ProviderError> {
    if let Some(NativeReplay {
        payload: NativeReplayPayload::AnthropicContent(blocks),
        ..
    }) = native_replay
    {
        return Ok(blocks.clone());
    }

    let mut blocks = Vec::new();
    if let Some(content) = assistant_text(items) {
        blocks.push(serde_json::json!({
            "type": "text",
            "text": content,
        }));
    }
    for item in items {
        if let AssistantItem::BashCall(call) = item {
            let input: Value = serde_json::from_str(&call.arguments).map_err(|error| {
                ProviderError::Protocol(format!(
                    "invalid JSON arguments for Anthropic tool call `{}`: {error}",
                    call.id
                ))
            })?;
            if !input.is_object() {
                return Err(ProviderError::Protocol(format!(
                    "Anthropic tool call `{}` arguments must be a JSON object",
                    call.id
                )));
            }
            blocks.push(serde_json::json!({
                "type": "tool_use",
                "id": call.id,
                "name": "bash",
                "input": input,
            }));
        }
    }
    Ok(blocks)
}

#[derive(Default)]
struct AnthropicStreamState {
    blocks: BTreeMap<usize, Value>,
    open_blocks: BTreeMap<usize, Value>,
    tool_arguments: BTreeMap<usize, (usize, String)>,
    next_tool: usize,
    reasoning_index: Option<usize>,
    stop_reason: Option<String>,
    stop_details: Option<Value>,
    usage: AnthropicUsage,
    terminal: bool,
}

impl AnthropicStreamState {
    fn completed_blocks(&mut self) -> Result<Vec<Value>, ProviderError> {
        if !self.open_blocks.is_empty() {
            return Err(ProviderError::Protocol(format!(
                "Anthropic stream ended with unclosed content blocks: {:?}",
                self.open_blocks.keys().collect::<BTreeSet<_>>()
            )));
        }
        if self.blocks.keys().copied().ne(0..self.blocks.len()) {
            return Err(ProviderError::Protocol(
                "Anthropic stream left a gap in content block indexes".into(),
            ));
        }
        // A tool block can close mid-JSON before the later max_tokens signal.
        // Preserve that fragment for the audit without treating it as a call.
        for (index, (_, arguments)) in std::mem::take(&mut self.tool_arguments) {
            if arguments.is_empty() {
                continue;
            }
            let block = self.blocks.get_mut(&index).unwrap();
            match parse_completed_tool_arguments(&arguments) {
                Ok(input) => block["input"] = input,
                Err(error) if self.stop_reason.as_deref() == Some("tool_use") => return Err(error),
                Err(_) => block["partial_json"] = arguments.into(),
            }
        }
        Ok(std::mem::take(&mut self.blocks).into_values().collect())
    }
}

#[derive(Default)]
struct AnthropicUsage {
    seen: bool,
    service_tier: Option<String>,
    input_tokens: u64,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: u64,
    output_tokens: u64,
    thinking_tokens: u64,
}

impl AnthropicUsage {
    fn update(&mut self, value: &Value) {
        if !value.is_object() {
            return;
        }
        self.seen = true;
        if let Some(tier) = value["service_tier"].as_str() {
            self.service_tier = Some(tier.into());
        }
        if let Some(tokens) = value["cache_creation_input_tokens"].as_u64() {
            self.cache_creation_input_tokens = Some(tokens);
        }
        for (target, value) in [
            (&mut self.input_tokens, &value["input_tokens"]),
            (
                &mut self.cache_read_input_tokens,
                &value["cache_read_input_tokens"],
            ),
            (&mut self.output_tokens, &value["output_tokens"]),
            (
                &mut self.thinking_tokens,
                &value["output_tokens_details"]["thinking_tokens"],
            ),
        ] {
            if let Some(tokens) = value.as_u64() {
                *target = tokens;
            }
        }
    }

    fn finish(&self) -> Option<Usage> {
        self.seen.then(|| {
            let input_tokens = self
                .input_tokens
                .saturating_add(self.cache_creation_input_tokens.unwrap_or_default())
                .saturating_add(self.cache_read_input_tokens);
            Usage {
                input_tokens,
                cache_read_input_tokens: self.cache_read_input_tokens,
                cache_write_input_tokens: self.cache_creation_input_tokens,
                output_tokens: self.output_tokens,
                reasoning_output_tokens: self.thinking_tokens,
                total_tokens: input_tokens.saturating_add(self.output_tokens),
            }
        })
    }
}

fn consume_event(
    data: &str,
    state: &mut AnthropicStreamState,
    on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    if data.is_empty() || data == "[DONE]" {
        return Ok(());
    }
    let value: Value =
        serde_json::from_str(data).map_err(|error| ProviderError::Protocol(error.to_string()))?;
    match value["type"].as_str().unwrap_or("") {
        "message_start" => state.usage.update(&value["message"]["usage"]),
        "content_block_start" => {
            let index = event_index(&value)?;
            if state.blocks.contains_key(&index) || state.open_blocks.contains_key(&index) {
                return Err(ProviderError::Protocol(format!(
                    "Anthropic content block {index} started more than once"
                )));
            }
            let block = &value["content_block"];
            if !block.is_object() {
                return Err(ProviderError::Protocol(format!(
                    "Anthropic content block {index} is not an object"
                )));
            }
            match block["type"].as_str().unwrap_or("") {
                "thinking" => {
                    if state.reasoning_index.replace(index).is_some() {
                        return Err(ProviderError::Protocol(
                            "Anthropic started overlapping thinking blocks".into(),
                        ));
                    }
                    on_event(StreamEvent::ReasoningStart(ReasoningVisibility::Opaque))?;
                }
                "tool_use" => {
                    let tool_index = state.next_tool;
                    state.next_tool += 1;
                    state
                        .tool_arguments
                        .insert(index, (tool_index, String::new()));
                    on_event(StreamEvent::ToolCallDelta(ToolCallDelta {
                        index: tool_index,
                        arguments_delta: String::new(),
                    }))?;
                }
                _ => {}
            }
            state.open_blocks.insert(index, block.clone());
        }
        "content_block_delta" => {
            let index = event_index(&value)?;
            let block = state.open_blocks.get_mut(&index).ok_or_else(|| {
                ProviderError::Transport(format!(
                    "Anthropic delta references closed content block {index}"
                ))
            })?;
            let delta = &value["delta"];
            match delta["type"].as_str().unwrap_or("") {
                "text_delta" => {
                    let text = required_str(delta, "text", "Anthropic text delta")?;
                    append_json_string(block, "text", text);
                    on_event(StreamEvent::TextDelta(text.to_string()))?;
                }
                "thinking_delta" => {
                    let text = required_str(delta, "thinking", "Anthropic thinking delta")?;
                    append_json_string(block, "thinking", text);
                    on_event(StreamEvent::ReasoningSummaryDelta {
                        part_index: 0,
                        text: text.to_string(),
                    })?;
                }
                "signature_delta" => {
                    let signature = required_str(delta, "signature", "Anthropic signature delta")?;
                    append_json_string(block, "signature", signature);
                }
                "input_json_delta" => {
                    let partial =
                        required_str(delta, "partial_json", "Anthropic tool input delta")?;
                    let (tool_index, arguments) =
                        state.tool_arguments.get_mut(&index).ok_or_else(|| {
                            ProviderError::Protocol(format!(
                                "Anthropic tool delta references missing block {index}"
                            ))
                        })?;
                    arguments.push_str(partial);
                    on_event(StreamEvent::ToolCallDelta(ToolCallDelta {
                        index: *tool_index,
                        arguments_delta: partial.to_string(),
                    }))?;
                }
                "citations_delta" => {
                    let citation = delta["citation"].clone();
                    if let Some(citations) = block["citations"].as_array_mut() {
                        citations.push(citation);
                    } else {
                        block["citations"] = Value::Array(vec![citation]);
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            let index = event_index(&value)?;
            let block = state.open_blocks.remove(&index).ok_or_else(|| {
                ProviderError::Protocol(format!(
                    "Anthropic stop references missing content block {index}"
                ))
            })?;
            state.blocks.insert(index, block);
            if state.reasoning_index == Some(index) {
                state.reasoning_index = None;
                on_event(StreamEvent::ReasoningEnd)?;
            }
        }
        "message_delta" => {
            if let Some(reason) = value["delta"]["stop_reason"].as_str() {
                state.stop_reason = Some(reason.to_string());
                if reason == "refusal" {
                    let details = &value["delta"]["stop_details"];
                    state.stop_details = (!details.is_null()).then(|| details.clone());
                }
            }
            state.usage.update(&value["usage"]);
        }
        "message_stop" => {
            if state.stop_reason.is_none() {
                return Err(ProviderError::Protocol(
                    "Anthropic message_stop is missing a stop reason".into(),
                ));
            }
            state.terminal = true;
        }
        "error" => return Err(classify_stream_error(&value["error"])),
        _ => {}
    }
    Ok(())
}

fn event_index(value: &Value) -> Result<usize, ProviderError> {
    let index = value["index"].as_u64().ok_or_else(|| {
        ProviderError::Protocol("Anthropic content block event is missing index".into())
    })?;
    usize::try_from(index).map_err(|_| {
        ProviderError::Protocol(format!(
            "Anthropic content block index {index} is too large"
        ))
    })
}

fn required_str<'a>(value: &'a Value, key: &str, context: &str) -> Result<&'a str, ProviderError> {
    value[key]
        .as_str()
        .ok_or_else(|| ProviderError::Protocol(format!("{context} is missing `{key}`")))
}

fn append_json_string(value: &mut Value, key: &str, suffix: &str) {
    if let Value::String(current) = &mut value[key] {
        current.push_str(suffix);
    } else {
        value[key] = Value::String(suffix.to_string());
    }
}

fn items_from_blocks(blocks: &[Value]) -> Result<Vec<AssistantItem>, ProviderError> {
    let mut items = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("thinking" | "redacted_thinking") => {
                items.push(AssistantItem::Reasoning { text: None });
            }
            Some("text") => {
                if let Some(text) = block["text"].as_str() {
                    items.push(AssistantItem::Text {
                        text: text.to_string(),
                    });
                }
            }
            Some("tool_use") => {
                items.push(AssistantItem::BashCall(tool_call_from_block(block)?));
            }
            _ => {}
        }
    }
    Ok(items)
}

fn tool_call_from_block(block: &Value) -> Result<ToolCall, ProviderError> {
    let id = required_str(block, "id", "Anthropic tool_use block")?;
    let name = required_str(block, "name", "Anthropic tool_use block")?;
    if name != "bash" {
        return Err(ProviderError::Protocol(format!(
            "Anthropic tool_use block `{id}` calls unsupported tool `{name}`"
        )));
    }
    let input = &block["input"];
    if !input.is_object() {
        return Err(ProviderError::Protocol(format!(
            "Anthropic tool_use block `{id}` has non-object input"
        )));
    }
    Ok(ToolCall {
        id: id.to_string(),
        arguments: input.to_string(),
    })
}

fn finish_reason(
    state: &AnthropicStreamState,
    blocks: &[Value],
    items: &[AssistantItem],
) -> Result<FinishReason, ProviderError> {
    // message_stop requires a reason; only an explicit refusal can finish earlier.
    Ok(match state.stop_reason.as_deref().unwrap() {
        "refusal" => {
            let mut detail = assistant_text(items)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "Anthropic refused the request".into());
            if let Some(details) = &state.stop_details {
                detail.push_str(&format!(": {details}"));
            }
            FinishReason::Refusal(detail)
        }
        "model_context_window_exceeded" => {
            return Err(ProviderError::ContextLength {
                detail: "Anthropic reported model_context_window_exceeded".into(),
            });
        }
        "tool_use" => {
            if !items
                .iter()
                .any(|item| matches!(item, AssistantItem::BashCall(_)))
            {
                return Err(ProviderError::Protocol(
                    "Anthropic stopped for tool_use without a tool_use block".into(),
                ));
            }
            FinishReason::ToolCalls
        }
        "end_turn"
            if blocks.iter().all(|block| {
                matches!(
                    block["type"].as_str(),
                    Some("thinking" | "redacted_thinking")
                ) || (block["type"] == "text" && block["text"] == "")
            }) =>
        {
            FinishReason::Resume
        }
        "end_turn" | "stop_sequence" => FinishReason::Stop,
        other => FinishReason::Incomplete(other.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ModelApi, ProviderDisposition, test_request as request};
    use serde_json::json;

    fn request_body(messages: Vec<Message>) -> Result<Value, ProviderError> {
        request(None, messages).json(ModelApi::AnthropicMessages)
    }

    fn system() -> Message {
        Message::System {
            content: "system".into(),
        }
    }

    fn start(index: usize, block: Value) -> Value {
        json!({"type":"content_block_start", "index":index, "content_block":block})
    }

    fn delta(index: usize, delta: Value) -> Value {
        json!({"type":"content_block_delta", "index":index, "delta":delta})
    }

    fn stop(index: usize) -> Value {
        json!({"type":"content_block_stop", "index":index})
    }

    fn consume(state: &mut AnthropicStreamState, frame: Value) -> Result<(), ProviderError> {
        consume_event(&frame.to_string(), state, &mut |_| Ok(()))
    }

    #[test]
    fn builds_latest_messages_request_with_fixed_limits_and_tools() {
        let mut request = request(
            Some("max"),
            vec![
                system(),
                Message::User {
                    content: "hello".into(),
                },
            ],
        );
        request.cache_key = Some("mu:ses_test:agent".into());
        let body = request.json(ModelApi::AnthropicMessages).unwrap();

        assert_eq!(body["stream"], true);
        assert_eq!(body["system"], "system");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(body["output_config"]["effort"], "max");
        assert_eq!(body["max_tokens"], MAX_OUTPUT_TOKENS);
        assert_eq!(body["cache_control"]["type"], "ephemeral");
        assert!(body.get("prompt_cache_key").is_none());
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(body["tools"][0]["name"], "bash");
        assert_eq!(
            body["tools"][0]["input_schema"],
            crate::bash::parameters_schema()
        );
        assert!(body["tools"][0].get("type").is_none());
        assert!(body["tools"][0].get("strict").is_none());
    }

    #[test]
    fn classifies_thinking_only_and_empty_end_turn_as_resumable() {
        let mut state = AnthropicStreamState {
            stop_reason: Some("end_turn".into()),
            ..Default::default()
        };
        let thinking = json!({"type":"thinking", "thinking":"still working", "signature":"sig"});
        let redacted = json!({"type":"redacted_thinking", "data":"opaque"});
        for blocks in [
            vec![],
            vec![thinking.clone()],
            vec![redacted],
            vec![json!({"type":"text", "text":""})],
        ] {
            assert_eq!(
                finish_reason(&state, &blocks, &[]).unwrap(),
                FinishReason::Resume
            );
        }
        let blocks = [thinking, json!({"type":"text", "text":"done"})];
        assert_eq!(
            finish_reason(&state, &blocks, &[]).unwrap(),
            FinishReason::Stop
        );
        state.stop_reason = Some("stop_sequence".into());
        assert_eq!(finish_reason(&state, &[], &[]).unwrap(), FinishReason::Stop);
    }

    #[test]
    fn serializes_images_without_detail_and_rejects_audio_during_assembly() {
        let image = Attachment {
            filename: "pixel.png".into(),
            media_type: "image/png".into(),
            data: [1, 2, 3].into(),
        };
        let body = request_body(vec![
            system(),
            Message::User {
                content: UserContent::Parts(vec![
                    ContentPart::Attachment {
                        attachment: image.clone(),
                    },
                    ContentPart::Text {
                        text: "inspect".into(),
                    },
                ]),
            },
            Message::assistant(
                None,
                None,
                Some(vec![ToolCall {
                    id: "toolu_1".into(),
                    arguments: r#"{"command":"pwd"}"#.into(),
                }]),
                None,
            ),
            Message::Tool {
                content: "Viewed image".into(),
                attachments: vec![image],
                tool_call_id: "toolu_1".into(),
            },
        ])
        .unwrap();

        let user_image = &body["messages"][0]["content"][0];
        assert_eq!(user_image["type"], "image");
        assert_eq!(user_image["source"]["data"], "AQID");
        assert!(user_image.get("detail").is_none());
        let tool_image = &body["messages"][2]["content"][0]["content"][1];
        assert_eq!(tool_image, user_image);

        let error = request_body(vec![
            system(),
            Message::User {
                content: UserContent::Parts(vec![ContentPart::Attachment {
                    attachment: Attachment {
                        filename: "voice.wav".into(),
                        media_type: "audio/wav".into(),
                        data: [0].into(),
                    },
                }]),
            },
        ])
        .unwrap_err();
        assert!(matches!(
            error,
            ProviderError::UnsupportedInput { status: None, .. }
        ));
    }

    #[test]
    fn assembles_streamed_thinking_tools_text_usage_and_replay_blocks() {
        let mut state = AnthropicStreamState::default();
        let mut events = Vec::new();
        let frames = [
            json!({"type":"message_start", "message":{"usage":{
                "input_tokens":10, "cache_creation_input_tokens":2, "cache_read_input_tokens":3
            }}}),
            start(0, json!({"type":"thinking", "thinking":"", "signature":""})),
            delta(0, json!({"type":"thinking_delta", "thinking":"plan"})),
            delta(0, json!({"type":"signature_delta", "signature":"sig"})),
            stop(0),
            start(
                1,
                json!({"type":"tool_use", "id":"toolu_1", "name":"bash", "input":{}}),
            ),
            delta(
                1,
                json!({"type":"input_json_delta", "partial_json":r#"{"command":"pwd"}"#}),
            ),
            stop(1),
            start(2, json!({"type":"text", "text":""})),
            delta(2, json!({"type":"text_delta", "text":"done"})),
            stop(2),
            json!({"type":"message_delta", "delta":{"stop_reason":"tool_use"},
                "usage":{"output_tokens":9, "output_tokens_details":{"thinking_tokens":4}}
            }),
            json!({"type":"message_stop"}),
        ];
        for frame in frames {
            consume_event(&frame.to_string(), &mut state, &mut |event| {
                events.push(event);
                Ok(())
            })
            .unwrap();
        }

        let blocks = state.completed_blocks().unwrap();
        assert_eq!(blocks[0]["thinking"], "plan");
        assert_eq!(blocks[0]["signature"], "sig");
        assert_eq!(blocks[1]["input"]["command"], "pwd");
        assert_eq!(blocks[2]["text"], "done");
        let items = items_from_blocks(&blocks).unwrap();
        let mut unsupported = blocks.clone();
        unsupported[1]["name"] = Value::String("python".into());
        assert!(matches!(
            items_from_blocks(&unsupported),
            Err(ProviderError::Protocol(_))
        ));
        assert!(matches!(
            items.as_slice(),
            [
                AssistantItem::Reasoning { text: None },
                AssistantItem::BashCall(ToolCall { id, arguments }),
                AssistantItem::Text { text },
            ] if id == "toolu_1" && arguments == r#"{"command":"pwd"}"# && text == "done"
        ));
        assert_eq!(
            finish_reason(&state, &blocks, &items).unwrap(),
            FinishReason::ToolCalls
        );

        let usage = state.usage.finish().unwrap();
        assert_eq!(usage.input_tokens, 15);
        assert_eq!(usage.cache_read_input_tokens, 3);
        assert_eq!(usage.cache_write_input_tokens, Some(2));
        assert_eq!(usage.output_tokens, 9);
        assert_eq!(usage.reasoning_output_tokens, 4);
        assert_eq!(usage.total_tokens, 24);
        assert!(state.terminal);
        assert!(matches!(events.as_slice(), [
            StreamEvent::ReasoningStart(ReasoningVisibility::Opaque),
            StreamEvent::ReasoningSummaryDelta { part_index: 0, text: thought },
            StreamEvent::ReasoningEnd,
            StreamEvent::ToolCallDelta(start),
            StreamEvent::ToolCallDelta(args),
            StreamEvent::TextDelta(text),
        ] if thought == "plan" && start.index == 0 && args.index == 0
            && args.arguments_delta == r#"{"command":"pwd"}"# && text == "done"));

        let message = Message::Assistant {
            items,
            native_replay: Some(NativeReplay {
                provider_id: "test".into(),
                endpoint: "https://api.test/v1/messages".into(),
                model: "gpt-test".into(),
                payload: NativeReplayPayload::AnthropicContent(blocks.clone()),
            }),
        };
        let matching = request_body(vec![system(), message]).unwrap();
        assert_eq!(matching["messages"][0]["content"], Value::Array(blocks));
    }

    #[test]
    fn accumulates_refusal_details_and_usage() {
        let mut state = AnthropicStreamState::default();
        let refusal = json!({"type":"refusal", "category":"cyber", "explanation":"declined"});
        consume(
            &mut state,
            json!({
                "type":"message_delta", "delta":{"stop_reason":"refusal", "stop_details":refusal},
                "usage":{"output_tokens":3}
            }),
        )
        .unwrap();
        assert_eq!(state.stop_details, Some(refusal));
        assert!(
            matches!(finish_reason(&state, &[], &[]), Ok(FinishReason::Refusal(detail)) if detail.contains("cyber"))
        );
        let usage = state.usage.finish().unwrap();
        assert_eq!(usage.output_tokens, 3);
        assert_eq!(usage.cache_write_input_tokens, None);
        consume_event("[DONE]", &mut state, &mut |_| Ok(())).unwrap();
        assert!(!state.terminal);
        consume(&mut state, json!({"type":"message_stop"})).unwrap();
        consume_event("[DONE]", &mut state, &mut |_| Ok(())).unwrap();
        assert!(state.terminal);
    }

    #[test]
    fn only_late_deltas_make_invalid_block_order_retryable() {
        let mut state = AnthropicStreamState::default();
        let block = start(0, json!({"type":"text", "text":""}));
        consume(&mut state, block.clone()).unwrap();
        assert!(matches!(
            state.completed_blocks(),
            Err(ProviderError::Protocol(_))
        ));
        consume(&mut state, stop(0)).unwrap();
        let late = delta(0, json!({"type":"text_delta", "text":"late"}));
        assert!(matches!(
            consume(&mut state, late),
            Err(ProviderError::Transport(_))
        ));
        for invalid in [block, stop(0)] {
            assert!(matches!(
                consume(&mut state, invalid),
                Err(ProviderError::Protocol(_))
            ));
        }
        consume(&mut state, start(usize::MAX, json!({"type":"text"}))).unwrap();
        consume(&mut state, stop(usize::MAX)).unwrap();
        assert!(matches!(
            state.completed_blocks(),
            Err(ProviderError::Protocol(_))
        ));
    }

    #[test]
    fn maps_overload_and_rejects_malformed_tool_calls() {
        let event = json!({"type":"error", "error":{"type":"overloaded_error", "message":"busy"}});
        let error = consume(&mut AnthropicStreamState::default(), event).unwrap_err();
        assert_eq!(error.disposition(), ProviderDisposition::Retry);

        let malformed = Message::assistant(
            None,
            None,
            Some(vec![ToolCall {
                id: "toolu_bad".into(),
                arguments: "{".into(),
            }]),
            None,
        );
        assert!(matches!(
            request_body(vec![system(), malformed]),
            Err(ProviderError::Protocol(_))
        ));
    }
}
