use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::{
    AssistantItem, Attachment, ContentPart, FinishReason, HttpProvider, ImageDetail, Message,
    NativeReplay, NativeReplayPayload, ProviderError, ReasoningVisibility, Request, SseEvent,
    StreamEvent, StreamResult, ToolCall, ToolCallDelta as ProviderToolCallDelta, Usage,
    UserContent, assistant_text, base64_encode, classify_stream_error,
    validate_completed_tool_arguments,
};

#[derive(Debug, Deserialize)]
struct ChunkResponse {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<UsageJson>,
    service_tier: Option<String>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ChunkChoice {
    delta: ChunkDelta,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct ChunkDelta {
    content: Option<String>,
    refusal: Option<String>,
    #[serde(default)]
    reasoning_content: Value,
    #[serde(default)]
    reasoning: Value,
    #[serde(default)]
    reasoning_text: Value,
    #[serde(default)]
    reasoning_opaque: Value,
    #[serde(default)]
    reasoning_details: Value,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct ToolCallDelta {
    index: usize,
    id: Option<String>,
    function: Option<FunctionDelta>,
    #[serde(default)]
    extra_content: Value,
}

#[derive(Debug, Deserialize, Default)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UsageJson {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    total_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetailsJson>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetailsJson>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    prompt_cache_miss_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct PromptTokensDetailsJson {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct CompletionTokensDetailsJson {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

#[derive(Default)]
struct PartialToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    signature: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatReplay {
    #[serde(flatten)]
    fields: ChatFields,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tool_signatures: BTreeMap<String, String>,
}

/// Captured assistant-message extensions. Only the wire projection drops mirrors
/// and validates signed formats; the journal retains the assembled records.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct ChatFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_opaque: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_details: Option<Vec<Value>>,
}

impl ChatFields {
    fn capture(&mut self, delta: &ChunkDelta) {
        for (dest, src) in [
            (&mut self.reasoning_content, &delta.reasoning_content),
            (&mut self.reasoning, &delta.reasoning),
            (&mut self.reasoning_text, &delta.reasoning_text),
        ] {
            if let Some(text) = src.as_str() {
                dest.get_or_insert_default().push_str(text);
            }
        }
        if let Some(opaque) = delta.reasoning_opaque.as_str()
            && (!opaque.is_empty() || self.reasoning_opaque.is_none())
        {
            self.reasoning_opaque = Some(opaque.to_owned());
        }
        if let Some(details) = delta.reasoning_details.as_array() {
            if details.is_empty() {
                self.reasoning_details.get_or_insert_default();
            }
            for detail in details.iter().filter(|d| d.is_object()) {
                append_detail(self.reasoning_details.get_or_insert_default(), detail);
            }
        }
    }

    fn replay_text_fields(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let plain = self.reasoning_details.is_none();
        [
            (
                "reasoning_content",
                self.reasoning_content.as_deref().filter(|_| plain),
            ),
            ("reasoning", self.reasoning.as_deref().filter(|_| plain)),
            ("reasoning_text", self.reasoning_text.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, text)| Some((key, text?)))
    }

    fn replay_details(&self) -> impl Iterator<Item = &Value> {
        self.reasoning_details.iter().flatten().filter(|d| {
            // These tagged text records require a signature. Never replace a
            // filtered record with its unsigned scalar mirror.
            !(d["type"] == "reasoning.text"
                && matches!(
                    d["format"].as_str(),
                    Some("anthropic-claude-v1" | "google-gemini-v1")
                ))
                || has_signature(d)
        })
    }

    fn write_message_fields(&self, message: &mut Value) {
        for (key, text) in self.replay_text_fields() {
            message[key] = text.into();
        }
        if let Some(opaque) = &self.reasoning_opaque {
            message["reasoning_opaque"] = opaque.clone().into();
        }
        if self.reasoning_details.is_some() {
            message["reasoning_details"] = Value::Array(self.replay_details().cloned().collect());
        }
    }
}

impl ChatReplay {
    pub(crate) fn approx_tokens(&self) -> u64 {
        self.fields
            .replay_text_fields()
            .map(|(_, s)| s)
            .chain(self.fields.replay_details().filter_map(detail_text))
            .map(crate::provider::approx_tokens)
            .sum()
    }
}

fn detail_field(record: &Value) -> Option<&'static str> {
    match record["type"].as_str()? {
        "reasoning.text" => Some("text"),
        "reasoning.summary" => Some("summary"),
        _ => None,
    }
}

fn detail_text(record: &Value) -> Option<&str> {
    record[detail_field(record)?].as_str()
}

fn has_signature(record: &Value) -> bool {
    record["signature"].as_str().is_some_and(|s| !s.is_empty())
}

fn append_detail(records: &mut Vec<Value>, fragment: &Value) {
    // Index is not a global identity: consecutive independently signed blocks
    // can both have index zero. Only the last, still-open block can grow.
    if let Some(field) = detail_field(fragment)
        && let Some(last) = records.last_mut()
        && last["type"] == fragment["type"]
        && !has_signature(last)
        && ["id", "index", "format"].iter().all(|&key| {
            last[key].is_null() || fragment[key].is_null() || last[key] == fragment[key]
        })
    {
        for (key, value) in fragment.as_object().unwrap() {
            if key == field
                && let Some(text) = value.as_str()
                && let Some(Value::String(prev)) = last.get_mut(key)
            {
                prev.push_str(text);
            } else if !value.is_null() {
                last[key] = value.clone();
            }
        }
    } else {
        records.push(fragment.clone());
    }
}

#[derive(Default)]
struct StreamParseState {
    content: String,
    refusal: Option<String>,
    replay: ChatReplay,
    display_source: Option<&'static str>,
    display_reasoning: Option<String>,
    tool_accum: BTreeMap<usize, PartialToolCall>,
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
    service_tier: Option<String>,
    reasoning_active: bool,
}

pub(crate) async fn stream(
    provider: &HttpProvider,
    request: &Request,
    on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
) -> Result<StreamResult, ProviderError> {
    let body = request.json(crate::provider::ModelApi::ChatCompletions)?;
    let mut state = StreamParseState::default();
    let delivery = provider
        .stream_sse(&body, &mut |event| match event {
            SseEvent::Tick => on_event(StreamEvent::Tick),
            SseEvent::Data(data) => consume_event(&data, &mut state, on_event),
        })
        .await;
    if state.refusal.is_none() {
        delivery?;
        if state.finish_reason.is_none() {
            return Err(ProviderError::Transport(
                "Chat stream ended before a finish reason".into(),
            ));
        }
    }
    if state.reasoning_active {
        on_event(StreamEvent::ReasoningEnd)?;
    }
    finish(state, request, &provider.endpoint)
}

fn finish(
    mut state: StreamParseState,
    request: &Request,
    endpoint: &str,
) -> Result<StreamResult, ProviderError> {
    let finish_reason = finalized_finish_reason(&state);

    let mut calls = Vec::with_capacity(state.tool_accum.len());
    for partial in state.tool_accum.into_values() {
        let (call, signature) = partial.complete(finish_reason == FinishReason::ToolCalls)?;
        if let Some(signature) = signature {
            state
                .replay
                .tool_signatures
                .insert(call.id.clone(), signature);
        }
        calls.push(call);
    }
    let tool_calls = (!calls.is_empty()).then_some(calls);
    let content = (!state.content.is_empty()).then_some(state.content);
    let mut assistant = serde_json::json!(state.replay.fields);
    let has_replay = state.replay != ChatReplay::default();
    assistant["role"] = "assistant".into();
    assistant["content"] = serde_json::json!(content);
    assistant["refusal"] = serde_json::json!(state.refusal);
    assistant["tool_calls"] = serde_json::json!(tool_calls.as_ref().map(|calls| {
        calls
            .iter()
            .map(|call| tool_call_json(call, Some(&state.replay)))
            .collect::<Vec<_>>()
    }));
    let native_response = serde_json::json!({
        "object": "chat.completion",
        "model": request.model.model_id,
        "service_tier": state.service_tier,
        "choices": [{
            "index": 0,
            "message": assistant,
            "finish_reason": match state.finish_reason.as_ref().unwrap_or(&FinishReason::Stop) {
                FinishReason::Stop => "stop",
                FinishReason::ToolCalls => "tool_calls",
                FinishReason::Resume => "stop",
                FinishReason::Refusal(_) => "refusal",
                FinishReason::Other(reason) => reason,
            },
        }],
        "usage": state.usage.as_ref().map(|usage| serde_json::json!({
            "prompt_tokens": usage.input_tokens,
            "completion_tokens": usage.output_tokens,
            "total_tokens": usage.total_tokens,
            "prompt_tokens_details": {
                "cached_tokens": usage.cache_read_input_tokens,
                "cache_creation_tokens": usage.cache_write_input_tokens,
            },
            "completion_tokens_details": {
                "reasoning_tokens": usage.reasoning_output_tokens,
            },
        })),
    });
    let native_replay = (has_replay
        && matches!(
            finish_reason,
            FinishReason::Stop | FinishReason::ToolCalls | FinishReason::Resume
        ))
    .then(|| NativeReplay {
        provider_id: request.model.provider_id.clone(),
        endpoint: endpoint.to_owned(),
        model: request.model.model_id.clone(),
        payload: NativeReplayPayload::Chat(Box::new(state.replay)),
    });
    let message = Message::assistant(content, state.display_reasoning, tool_calls, native_replay);
    Ok(StreamResult {
        message,
        finish_reason,
        usage: state.usage,
        native_response: Some(native_response),
    })
}

pub(crate) fn build_request_body(request: &Request, tools: &[Value]) -> Value {
    let mut body = serde_json::json!({
        "model": request.model.model_id.as_str(),
        "messages": chat_messages_json(&request.messages),
        "tools": tools,
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    if let Some(cache_key) = request.cache_key.as_deref() {
        body["prompt_cache_key"] = Value::String(cache_key.to_string());
    }
    if let Some(effort) = request.model.effort.as_deref() {
        // Chat Completions uses a top-level `reasoning_effort` string. (The
        // nested `reasoning: { effort }` object is the Responses API shape and
        // is rejected by real OpenAI `/chat/completions`.)
        body["reasoning_effort"] = Value::String(effort.to_string());
    }
    body
}

fn chat_messages_json(messages: &[Message]) -> Vec<Value> {
    let mut serialized = Vec::new();
    let mut pending_tool_attachments = Vec::new();
    for message in messages {
        let mut values = chat_message_json(message);
        if matches!(message, Message::Tool { .. }) {
            serialized.push(values.remove(0));
            pending_tool_attachments.extend(values);
        } else {
            serialized.append(&mut pending_tool_attachments);
            serialized.append(&mut values);
        }
    }
    serialized.append(&mut pending_tool_attachments);
    serialized
}

fn chat_message_json(message: &Message) -> Vec<Value> {
    match message {
        Message::System { content } => vec![serde_json::json!({
            "role": "system",
            "content": content,
        })],
        Message::User { content } => vec![serde_json::json!({
            "role": "user",
            "content": user_content_json(content),
        })],
        Message::Assistant {
            items,
            native_replay,
        } => {
            let content = assistant_text(items);
            let tool_calls = items.iter().filter_map(|item| match item {
                AssistantItem::BashCall(call) => Some(call),
                _ => None,
            });
            let mut value = serde_json::json!({
                "role": "assistant",
                "content": content,
            });
            let replay = match native_replay.as_ref().map(|native| &native.payload) {
                Some(NativeReplayPayload::ChatReasoning(text)) => {
                    value["reasoning_content"] = text.clone().into();
                    None
                }
                Some(NativeReplayPayload::Chat(replay)) => {
                    replay.fields.write_message_fields(&mut value);
                    Some(replay.as_ref())
                }
                _ => None,
            };
            let calls: Vec<_> = tool_calls
                .map(|call| tool_call_json(call, replay))
                .collect();
            if !calls.is_empty() {
                value["tool_calls"] = Value::Array(calls);
            }
            vec![value]
        }
        Message::Tool {
            content,
            attachments,
            tool_call_id,
        } => {
            let mut messages = vec![serde_json::json!({
                "role": "tool",
                "content": content,
                "tool_call_id": tool_call_id,
            })];
            if !attachments.is_empty() {
                // Preserve image-only wording for checksummed historical requests.
                let label = if attachments.iter().any(|a| a.attachment.is_audio()) {
                    "Media"
                } else {
                    "Images"
                };
                let mut content = vec![serde_json::json!({
                    "type": "text",
                    "text": format!("{label} returned by the preceding tool call `{tool_call_id}`."),
                })];
                content.extend(
                    attachments
                        .iter()
                        .map(|a| media_part(&a.attachment, Some(a.detail))),
                );
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": content,
                }));
            }
            messages
        }
    }
}

fn tool_call_json(call: &ToolCall, replay: Option<&ChatReplay>) -> Value {
    let mut value = serde_json::json!({
        "id": call.id, "type": "function",
        "function": { "name": "bash", "arguments": call.arguments }
    });
    if let Some(signature) = replay.and_then(|r| r.tool_signatures.get(&call.id)) {
        value["extra_content"] = serde_json::json!({"google":{"thought_signature":signature}});
    }
    value
}

fn user_content_json(content: &UserContent) -> Value {
    match content {
        UserContent::Text(text) => Value::String(text.clone()),
        UserContent::Parts(parts) => Value::Array(parts.iter().map(content_part_json).collect()),
    }
}

fn content_part_json(part: &ContentPart) -> Value {
    match part {
        ContentPart::Text { text } => serde_json::json!({
            "type": "text",
            "text": text,
        }),
        ContentPart::Attachment { attachment } => media_part(attachment, None),
    }
}

fn media_part(attachment: &Attachment, detail: Option<ImageDetail>) -> Value {
    if attachment.is_audio() {
        let format = match attachment.media_type.as_str() {
            "audio/wav" => "wav",
            "audio/mpeg" => "mp3",
            other => panic!("unsupported audio type reached provider: {other}"),
        };
        return serde_json::json!({
            "type": "input_audio",
            "input_audio": {"data": base64_encode(&attachment.data), "format": format},
        });
    }
    let mut image =
        serde_json::json!({"type": "image_url", "image_url": {"url": attachment.data_url()}});
    if let Some(detail) = detail {
        image["image_url"]["detail"] = Value::String(detail.to_string());
    }
    image
}

fn consume_event(
    data: &str,
    state: &mut StreamParseState,
    on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    if data == "[DONE]" {
        return Ok(());
    }
    let parsed: ChunkResponse =
        serde_json::from_str(data).map_err(|e| ProviderError::Protocol(e.to_string()))?;

    if let Some(error) = parsed.error {
        return Err(classify_stream_error(&error));
    }

    if let Some(tier) = parsed.service_tier {
        state.service_tier = Some(tier);
    }

    if let Some(u) = parsed.usage {
        let prompt_tokens_details = u.prompt_tokens_details.unwrap_or_default();
        let completion_tokens_details = u.completion_tokens_details.unwrap_or_default();
        let prompt_tokens = u.prompt_tokens.unwrap_or(0);
        let completion_tokens = u.completion_tokens.unwrap_or(0);
        let prompt_cache_hit_tokens = u.prompt_cache_hit_tokens.unwrap_or(0);
        let prompt_cache_miss_tokens = u.prompt_cache_miss_tokens.unwrap_or(0);
        let cache_read = prompt_tokens_details
            .cached_tokens
            .unwrap_or(0)
            .max(prompt_cache_hit_tokens);
        let input_tokens =
            prompt_tokens.max(prompt_cache_hit_tokens.saturating_add(prompt_cache_miss_tokens));
        let total_tokens = u
            .total_tokens
            .unwrap_or_else(|| input_tokens.saturating_add(completion_tokens));
        state.usage = Some(Usage {
            input_tokens,
            cache_read_input_tokens: cache_read,
            cache_write_input_tokens: prompt_tokens_details.cache_creation_tokens,
            output_tokens: completion_tokens,
            reasoning_output_tokens: completion_tokens_details.reasoning_tokens.unwrap_or(0),
            total_tokens,
        });
    }

    if let Some(choice) = parsed.choices.first() {
        let delta = &choice.delta;
        state.replay.fields.capture(delta);
        // Select a readable channel once per assistant message, so even mirrors
        // arriving in different SSE frames are not printed twice.
        let details: String = delta
            .reasoning_details
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(detail_text)
            .collect();
        let content = reasoning_text_from_value(&delta.reasoning_content);
        let readable = [
            ("reasoning_details", Some(details.as_str())),
            ("reasoning_content", content.as_deref()),
            ("reasoning", delta.reasoning.as_str()),
            ("reasoning_text", delta.reasoning_text.as_str()),
        ]
        .into_iter()
        .find_map(|(key, text)| {
            let text = text.filter(|s| !s.is_empty())?;
            (*state.display_source.get_or_insert(key) == key).then_some(text)
        });
        if let Some(text) = readable {
            state
                .display_reasoning
                .get_or_insert_default()
                .push_str(text);
            if !state.reasoning_active {
                on_event(StreamEvent::ReasoningStart(
                    ReasoningVisibility::StreamedTrace,
                ))?;
                state.reasoning_active = true;
            }
            on_event(StreamEvent::ReasoningDelta(text.to_owned()))?;
        } else if state.reasoning_active
            && (choice.delta.content.is_some()
                || choice.delta.refusal.is_some()
                || choice.delta.tool_calls.is_some()
                || choice.finish_reason.is_some())
        {
            on_event(StreamEvent::ReasoningEnd)?;
            state.reasoning_active = false;
        }

        if let Some(refusal) = choice.delta.refusal.as_deref() {
            state.refusal.get_or_insert_default().push_str(refusal);
        }

        if let Some(text) = choice
            .delta
            .content
            .clone()
            .filter(|_| state.refusal.is_none())
        {
            on_event(StreamEvent::TextDelta(text.clone()))?;
            state.content.push_str(&text);
        }
        if let Some(ref tcs) = choice.delta.tool_calls {
            for tc in tcs {
                let entry = state.tool_accum.entry(tc.index).or_default();
                if let Some(signature) = tc
                    .extra_content
                    .pointer("/google/thought_signature")
                    .and_then(Value::as_str)
                {
                    entry.signature = Some(signature.to_owned());
                }
                if let Some(id) = tc.id.as_deref().filter(|id| !id.is_empty()) {
                    entry.id = Some(id.to_string());
                }
                if let Some(ref f) = tc.function {
                    if let Some(name) = f.name.as_deref().filter(|name| !name.is_empty()) {
                        entry.name = Some(name.to_string());
                    }
                    if let Some(ref args) = f.arguments {
                        entry.arguments.push_str(args);
                    }
                }
                let arguments_delta = tc
                    .function
                    .as_ref()
                    .and_then(|f| f.arguments.clone())
                    .unwrap_or_default();
                on_event(StreamEvent::ToolCallDelta(ProviderToolCallDelta {
                    index: tc.index,
                    arguments_delta,
                }))?;
            }
        }
        if let Some(ref reason) = choice.finish_reason {
            state.finish_reason = Some(match reason.as_str() {
                "stop" => FinishReason::Stop,
                "tool_calls" => FinishReason::ToolCalls,
                // Some gateways encode transport failures as terminal finish reasons.
                "network_error" => {
                    return Err(ProviderError::Transport(
                        "provider ended response with finish_reason=network_error".into(),
                    ));
                }
                other => FinishReason::Other(other.to_string()),
            });
        }
    }

    Ok(())
}

fn finalized_finish_reason(state: &StreamParseState) -> FinishReason {
    if let Some(refusal) = &state.refusal {
        return FinishReason::Refusal(if refusal.is_empty() {
            "provider refused the request".into()
        } else {
            refusal.clone()
        });
    }
    if state.finish_reason == Some(FinishReason::Stop)
        && state.content.is_empty()
        && state.tool_accum.is_empty()
    {
        FinishReason::Resume
    } else {
        state.finish_reason.clone().unwrap_or(FinishReason::Stop)
    }
}

impl PartialToolCall {
    fn complete(
        self,
        validate_arguments: bool,
    ) -> Result<(ToolCall, Option<String>), ProviderError> {
        let id = self.id.unwrap_or_else(|| "call".into());
        let name = self.name.unwrap_or_default();
        if name != "bash" {
            return Err(ProviderError::Protocol(format!(
                "Chat Completions tool call `{id}` calls unsupported tool `{name}`"
            )));
        }
        let arguments = if validate_arguments {
            validate_completed_tool_arguments(&self.arguments)?
        } else {
            self.arguments
        };
        Ok((ToolCall { id, arguments }, self.signature))
    }
}

fn reasoning_text_from_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                collect_reasoning_text(part, &mut out);
            }
            (!out.is_empty()).then_some(out)
        }
        Value::Object(map) => {
            let mut out = String::new();
            collect_reasoning_text(&Value::Object(map.clone()), &mut out);
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

fn collect_reasoning_text(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => out.push_str(text),
        Value::Array(parts) => {
            for part in parts {
                collect_reasoning_text(part, out);
            }
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(|value| value.as_str()) {
                out.push_str(text);
            }
            if let Some(value) = map.get("content") {
                collect_reasoning_text(value, out);
            }
            if let Some(value) = map.get("reasoning") {
                collect_reasoning_text(value, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ResolvedModelRef;
    use crate::provider::{ModelApi, Provider};
    use crate::responses::{ResponsesStreamState, consume_event as consume_responses_event};
    use std::time::Duration;
    fn test_model(effort: Option<&str>) -> ResolvedModelRef {
        ResolvedModelRef {
            canonical: match effort {
                Some(level) => format!("test/gpt-test:{level}"),
                None => "test/gpt-test".into(),
            },
            provider_id: "test".into(),
            model_id: "gpt-test".into(),
            effort: effort.map(str::to_string),
            processing: None,
        }
    }

    fn request(effort: Option<&str>, messages: Vec<Message>) -> Request {
        Request {
            model: test_model(effort),
            cache_key: None,
            messages,
        }
    }

    fn body(
        api: ModelApi,
        effort: Option<&str>,
        messages: Vec<Message>,
    ) -> Result<Value, ProviderError> {
        request(effort, messages).json(api)
    }

    #[test]
    fn processing_passes_through_without_changing_model_or_effort() {
        for tier in [None, Some("fast"), Some("standard"), Some("custom")] {
            let mut request = request(
                Some("high"),
                vec![Message::System {
                    content: "system".into(),
                }],
            );
            request.model.processing = tier.map(str::to_owned);
            for api in [ModelApi::ChatCompletions, ModelApi::Responses] {
                let body = request.json(api).unwrap();
                assert_eq!(body["model"], "gpt-test");
                assert_eq!(body.get("service_tier").and_then(Value::as_str), tier);
                assert_eq!(
                    body.pointer(if api == ModelApi::Responses {
                        "/reasoning/effort"
                    } else {
                        "/reasoning_effort"
                    })
                    .unwrap(),
                    "high"
                );
            }
            let body = request.json(ModelApi::AnthropicMessages).unwrap();
            assert_eq!(body.get("service_tier").and_then(Value::as_str), tier);
        }
    }

    #[test]
    fn processing_metadata_retains_reported_tier_across_chunks() {
        let mut state = StreamParseState::default();
        for chunk in [
            r#"{"choices":[],"service_tier":"default"}"#,
            r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}"#,
        ] {
            consume_event(chunk, &mut state, &mut |_| Ok(())).unwrap();
        }
        assert_eq!(state.service_tier.as_deref(), Some("default"));
        let mut missing = StreamParseState::default();
        consume_event(
            r#"{"choices":[],"service_tier":null}"#,
            &mut missing,
            &mut |_| Ok(()),
        )
        .unwrap();
        assert!(missing.service_tier.is_none());
    }

    #[test]
    fn accumulates_explicit_refusal_without_text_delta() {
        let mut state = StreamParseState::default();
        let mut events = Vec::new();
        consume_event(
            r#"{"choices":[{"delta":{"refusal":"I cannot help."},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}"#,
            &mut state,
            &mut |event| { events.push(event); Ok(()) },
        ).unwrap();

        assert_eq!(
            finalized_finish_reason(&state),
            FinishReason::Refusal("I cannot help.".into())
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::TextDelta(_)))
        );
        assert_eq!(state.usage.as_ref().unwrap().total_tokens, 6);
    }

    #[test]
    fn recognizes_only_documented_refusal_markers() {
        let mut state = StreamParseState::default();
        consume_event(
            r#"{"choices":[{"delta":{"refusal":""},"finish_reason":"stop"}]}"#,
            &mut state,
            &mut |_| Ok(()),
        )
        .unwrap();
        assert!(matches!(
            finalized_finish_reason(&state),
            FinishReason::Refusal(_)
        ));
        let mut state = StreamParseState::default();
        consume_event(
            r#"{"choices":[{"delta":{},"finish_reason":"refusal"}]}"#,
            &mut state,
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(
            finalized_finish_reason(&state),
            FinishReason::Other("refusal".into())
        );
    }

    #[test]
    fn streams_deltas_and_accumulates_tool_calls() {
        let mut seen = String::new();
        let mut tool_call_deltas = Vec::new();
        let mut on_event = |event: StreamEvent| -> Result<(), ProviderError> {
            match event {
                StreamEvent::TextDelta(delta) => seen.push_str(&delta),
                StreamEvent::ToolCallDelta(delta) => tool_call_deltas.push(delta),
                _ => {}
            }
            Ok(())
        };

        let mut state = StreamParseState::default();

        for data in [
            "{\"choices\":[{\"delta\":{\"content\":\"hel\"},\"finish_reason\":null}]}",
            "{\"choices\":[{\"delta\":{\"content\":\"lo\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"title\\\":\\\"Inspect\\\",\\\"risk\\\":\\\"readonly\\\",\\\"command\\\":\"}}]},\"finish_reason\":null}]}",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"\",\"arguments\":\"\\\"pwd\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":5,\"total_tokens\":17,\"prompt_tokens_details\":{\"cached_tokens\":3,\"cache_creation_tokens\":2},\"completion_tokens_details\":{\"reasoning_tokens\":4}}}",
            "[DONE]",
        ] {
            consume_event(data, &mut state, &mut on_event).unwrap();
        }

        assert_eq!(seen, "hello");
        assert_eq!(tool_call_deltas.len(), 2);
        assert_eq!(tool_call_deltas[0].index, 0);
        assert_eq!(
            tool_call_deltas[0].arguments_delta,
            "{\"title\":\"Inspect\",\"risk\":\"readonly\",\"command\":"
        );
        assert_eq!(tool_call_deltas[1].arguments_delta, "\"pwd\"}");
        assert_eq!(state.finish_reason, Some(FinishReason::ToolCalls));
        let usage = state.usage.unwrap();
        assert_eq!(usage.cache_read_input_tokens, 3);
        assert_eq!(usage.cache_write_input_tokens, Some(2));
        assert_eq!(usage.total_tokens, 17);
    }

    #[test]
    fn distinguishes_omitted_reasoning_from_explicit_empty_reasoning() {
        let mut on_event = |_event: StreamEvent| -> Result<(), ProviderError> { Ok(()) };
        let data =
            "{\"choices\":[{\"delta\":{\"reasoning_content\":\"\"},\"finish_reason\":null}]}";
        let mut state = StreamParseState::default();
        consume_event(data, &mut state, &mut on_event).unwrap();
        assert_eq!(state.replay.fields.reasoning_content.as_deref(), Some(""));

        let data = "{\"choices\":[{\"delta\":{},\"finish_reason\":null}]}";
        let mut state = StreamParseState::default();
        consume_event(data, &mut state, &mut on_event).unwrap();
        assert!(state.replay.fields.reasoning_content.is_none());
    }

    #[test]
    fn accepts_usage_chunk_with_empty_choices_and_null_details() {
        let mut on_event = |_event: StreamEvent| -> Result<(), ProviderError> { Ok(()) };
        let data = "{\"choices\":[],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":3,\"prompt_tokens_details\":null,\"completion_tokens_details\":null}}";
        let mut state = StreamParseState::default();
        consume_event(data, &mut state, &mut on_event).unwrap();
        let usage = state.usage.unwrap();
        assert_eq!(usage.total_tokens, 11);

        let data = "{\"choices\":[],\"usage\":{\"prompt_tokens\":\"8\"}}";
        assert!(matches!(
            consume_event(data, &mut StreamParseState::default(), &mut on_event),
            Err(ProviderError::Protocol(_))
        ));
    }

    #[test]
    fn validates_only_completed_tool_call_arguments() {
        let call = |name: &str, args: &str, validate| {
            PartialToolCall {
                id: Some("call_1".into()),
                name: Some(name.into()),
                arguments: args.into(),
                signature: None,
            }
            .complete(validate)
            .map(|(call, _)| call)
        };

        assert_eq!(call("bash", "  \n", true).unwrap().arguments, "{}");
        let preserved = "  {\"command\":\"pwd\"} \n";
        assert_eq!(call("bash", preserved, true).unwrap().arguments, preserved);
        for invalid in ["{", "[]", "\"text\"", "1", "true", "null"] {
            assert!(
                matches!(call("bash", invalid, true), Err(ProviderError::Protocol(_))),
                "accepted {invalid}"
            );
        }
        assert!(matches!(
            call("bash", r#"{"command":"pwd","command":"whoami"}"#, true),
            Err(ProviderError::Protocol(message)) if message.contains("duplicate key `command`")
        ));
        assert_eq!(call("bash", "{", false).unwrap().arguments, "{");
        assert!(matches!(
            call("python", "{}", true),
            Err(ProviderError::Protocol(_))
        ));
    }

    #[test]
    fn maps_deepseek_prompt_cache_hit_and_miss_usage() {
        let mut on_event = |_event: StreamEvent| -> Result<(), ProviderError> { Ok(()) };
        let mut state = StreamParseState::default();
        for data in [
            "{\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":5,\"total_tokens\":17,\"prompt_cache_hit_tokens\":7,\"prompt_cache_miss_tokens\":5}}",
            "[DONE]",
        ] {
            consume_event(data, &mut state, &mut on_event).unwrap();
        }

        let usage = state.usage.unwrap();
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.cache_read_input_tokens, 7);
        assert_eq!(usage.visible_input_tokens(), 5);
    }

    #[test]
    fn classifies_in_stream_error_payload() {
        let mut on_event = |_event: StreamEvent| -> Result<(), ProviderError> { Ok(()) };
        let data = "{\"error\":{\"message\":\"upstream unavailable\",\"type\":\"server_error\"}}";
        assert!(matches!(
            consume_event(
                data,
                &mut StreamParseState::default(),
                &mut on_event
            ),
            Err(ProviderError::Overloaded { detail, .. }) if detail == "upstream unavailable"
        ));

        let data = "{\"choices\":[{\"delta\":{},\"finish_reason\":\"network_error\"}]}";
        assert!(matches!(
            consume_event(
                data,
                &mut StreamParseState::default(),
                &mut on_event
            ),
            Err(ProviderError::Transport(message)) if message.contains("network_error")
        ));
    }

    #[test]
    fn thinking_only_and_empty_stops_are_resumable() {
        for delta in [
            serde_json::json!({"reasoning_content":"still working"}),
            serde_json::json!({}),
        ] {
            let mut state = StreamParseState::default();
            let data =
                serde_json::json!({"choices":[{"delta":delta,"finish_reason":"stop"}]}).to_string();
            consume_event(&data, &mut state, &mut |_| Ok(())).unwrap();
            assert_eq!(finalized_finish_reason(&state), FinishReason::Resume);
        }
    }

    #[test]
    fn reasoning_content_emits_start_delta_and_end() {
        let mut events = Vec::new();
        let mut on_event = |event: StreamEvent| -> Result<(), ProviderError> {
            events.push(event);
            Ok(())
        };

        let mut state = StreamParseState::default();

        for data in [
            "{\"choices\":[{\"delta\":{\"reasoning_content\":[{\"type\":\"reasoning_text\",\"text\":\"step 1\"}]},\"finish_reason\":null}]}",
            "{\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}",
            "[DONE]",
        ] {
            consume_event(data, &mut state, &mut on_event).unwrap();
        }

        assert!(matches!(
            events.as_slice(),
            [
                StreamEvent::ReasoningStart(ReasoningVisibility::StreamedTrace),
                StreamEvent::ReasoningDelta(reasoning),
                StreamEvent::ReasoningEnd,
                StreamEvent::TextDelta(text),
            ] if reasoning == "step 1" && text == "done"
        ));
        assert!(!state.reasoning_active);
    }

    #[test]
    fn preserves_reasoning_content_verbatim_across_events() {
        let mut on_event = |_event: StreamEvent| -> Result<(), ProviderError> { Ok(()) };
        let mut state = StreamParseState::default();

        for data in [
            "{\"choices\":[{\"delta\":{\"reasoning_content\":\"  first line\\n\"},\"finish_reason\":null}]}",
            "{\"choices\":[{\"delta\":{\"reasoning_content\":\"\\tsecond line  \"},\"finish_reason\":\"tool_calls\"}]}",
        ] {
            consume_event(data, &mut state, &mut on_event).unwrap();
        }

        assert_eq!(
            state.replay.fields.reasoning_content.as_deref(),
            Some("  first line\n\tsecond line  ")
        );
    }

    fn completed_message(deltas: Vec<Value>, reason: &str) -> (Message, String) {
        let mut state = StreamParseState::default();
        let mut displayed = String::new();
        for (delta, finish_reason) in deltas
            .into_iter()
            .map(|d| (d, None))
            .chain([(serde_json::json!({}), Some(reason))])
        {
            let frame =
                serde_json::json!({"choices":[{"delta":delta,"finish_reason":finish_reason}]});
            consume_event(&frame.to_string(), &mut state, &mut |event| {
                if let StreamEvent::ReasoningDelta(text) = event {
                    displayed.push_str(&text);
                }
                Ok(())
            })
            .unwrap();
        }
        (
            finish(
                state,
                &request(None, vec![]),
                "http://local/chat/completions",
            )
            .unwrap()
            .message,
            displayed,
        )
    }

    fn call_delta() -> Value {
        serde_json::json!({"tool_calls":[{"index":0,"id":"call-1","function":{"name":"bash","arguments":"{}"}}]})
    }

    fn tool_result() -> Message {
        Message::Tool {
            content: "ok".into(),
            attachments: vec![],
            tool_call_id: "call-1".into(),
        }
    }

    #[test]
    fn scalar_replay_keeps_earlier_answers_and_tool_turns() {
        use serde_json::json;
        for key in ["reasoning_content", "reasoning"] {
            let (answer, text) = completed_message(
                vec![
                    json!({key:"  first"}),
                    json!({key:" trace\n", "content":"answer"}),
                ],
                "stop",
            );
            assert_eq!(text, "  first trace\n");
            let (call, _) =
                completed_message(vec![json!({key:"next"}), call_delta()], "tool_calls");
            let history = chat_messages_json(&[
                answer,
                call,
                tool_result(),
                Message::User {
                    content: "continue".into(),
                },
            ]);
            assert_eq!(
                history[0],
                json!({"role":"assistant","content":"answer",key:"  first trace\n"})
            );
            assert_eq!(history[1][key], "next");
            assert_eq!(
                history[1]["tool_calls"][0]["id"],
                history[2]["tool_call_id"]
            );
            assert_eq!(history[3]["role"], "user");
        }
    }

    #[test]
    fn structured_replay_preserves_signed_block_boundaries_and_hides_mirrors() {
        use serde_json::json;
        let record = |detail| json!({"reasoning_details":[detail]});
        let first =
            json!({"type":"reasoning.text","index":0,"format":"anthropic-claude-v1","text":"one"});
        let second = json!({"type":"reasoning.text","index":0,"text":"two","signature":"s2"});
        let encrypted = json!({"type":"reasoning.encrypted","data":"ciphertext","metadata":42});
        let unknown = json!({"type":"future","text":"not for display"});
        let (call, displayed) = completed_message(
            vec![
                json!({"reasoning_details":[first],"reasoning":"one"}),
                record(json!({"type":"reasoning.text","text":"!"})),
                json!({"content":"answer"}),
                record(json!({"type":"reasoning.text","signature":"s1","index":0})),
                record(second.clone()),
                record(json!({"type":"reasoning.summary","summary":"sum","id":"r"})),
                record(json!({"type":"reasoning.summary","summary":"mary"})),
                json!({"reasoning_details":[encrypted, encrypted, unknown]}),
                json!({"reasoning_details":[]}),
                record(
                    json!({"type":"reasoning.text","format":"anthropic-claude-v1","text":"unsigned"}),
                ),
                json!({"reasoning":"late mirror"}),
                call_delta(),
            ],
            "tool_calls",
        );
        assert_eq!(displayed, "one!twosummaryunsigned");
        let history = chat_messages_json(&[call, tool_result()]);
        assert_eq!(
            history[0]["reasoning_details"],
            json!([
                {"type":"reasoning.text","index":0,"format":"anthropic-claude-v1","text":"one!","signature":"s1"},
                second, {"type":"reasoning.summary","summary":"summary","id":"r"}, encrypted, encrypted, unknown
            ])
        );
        assert!(history[0].get("reasoning").is_none());
        assert!(history[1].get("reasoning_details").is_none());
    }

    #[test]
    fn opaque_replay_keeps_latest_whole_value_even_after_tool_delta() {
        use serde_json::json;
        for with_text in [false, true] {
            let mut deltas = vec![json!({"reasoning_opaque":"old"})];
            if with_text {
                deltas.extend([
                    json!({"reasoning_text":"ab"}),
                    json!({"reasoning_text":" c"}),
                ]);
            }
            deltas.extend([
                call_delta(),
                json!({"reasoning_opaque":"new"}),
                json!({"reasoning_opaque":""}),
            ]);
            let (call, displayed) = completed_message(deltas, "tool_calls");
            let history = chat_messages_json(&[call, tool_result()]);
            assert_eq!(history[0]["reasoning_opaque"], "new");
            assert_eq!(
                history[0]["reasoning_text"].as_str(),
                with_text.then_some("ab c")
            );
            assert_eq!(displayed, if with_text { "ab c" } else { "" });
        }
    }

    #[test]
    fn tool_signature_follows_its_call_and_not_the_semantic_projection() {
        use serde_json::json;
        let (call, displayed) = completed_message(
            vec![
                json!({"tool_calls":[{"index":3,"extra_content":{"google":{"thought_signature":"sig", "other":"ignored"},"other":true}}]}),
                call_delta(),
                json!({"tool_calls":[{"index":3,"id":"call-2","function":{"name":"bash","arguments":"{}"}}]}),
            ],
            "tool_calls",
        );
        assert_eq!(displayed, "");
        let messages = [
            call,
            tool_result(),
            Message::Tool {
                content: "ok".into(),
                attachments: vec![],
                tool_call_id: "call-2".into(),
            },
        ];
        let mut wire = chat_messages_json(&messages);
        let calls = wire[0]["tool_calls"].as_array_mut().unwrap();
        assert!(calls[0].get("extra_content").is_none());
        assert_eq!(calls[1]["id"], "call-2");
        assert_eq!(
            calls[1].as_object_mut().unwrap().remove("extra_content"),
            Some(json!({"google":{"thought_signature":"sig"}}))
        );
        let semantic = crate::provider::filter_native_replay_for_origins(
            &messages,
            ModelApi::ChatCompletions,
            &[],
        );
        assert_eq!(chat_messages_json(&semantic), wire);
    }

    #[test]
    fn only_observed_well_typed_extensions_are_replayed() {
        use serde_json::json;
        for (delta, expected) in [
            (json!({}), json!({})),
            (
                json!({"reasoning":true,"reasoning_content":{"text":"display only"},"reasoning_details":42,"reasoning_opaque":[],"unknown":7}),
                json!({}),
            ),
            (
                json!({"reasoning":"","reasoning_text":null}),
                json!({"reasoning":""}),
            ),
            (
                json!({"reasoning_details":[],"reasoning":"mirror"}),
                json!({"reasoning_details":[]}),
            ),
            (
                json!({"reasoning_opaque":"opaque"}),
                json!({"reasoning_opaque":"opaque"}),
            ),
        ] {
            let (message, _) = completed_message(vec![delta, json!({"content":"answer"})], "stop");
            let mut expected = expected;
            expected["role"] = "assistant".into();
            expected["content"] = "answer".into();
            assert_eq!(chat_message_json(&message), [expected]);
        }
        let (partial, _) = completed_message(
            vec![json!({"reasoning_opaque":"partial","content":"answer"})],
            "length",
        );
        assert!(
            chat_message_json(&partial)[0]
                .get("reasoning_opaque")
                .is_none()
        );
    }

    #[test]
    fn serializes_image_and_audio_attachments_for_chat_completions() {
        let messages = vec![Message::User {
            content: UserContent::Parts(vec![
                ContentPart::Text {
                    text: "inspect these".into(),
                },
                ContentPart::Attachment {
                    attachment: crate::provider::Attachment {
                        filename: "pixel.png".into(),
                        media_type: "image/png".into(),
                        data: vec![1, 2, 3],
                    },
                },
                ContentPart::Attachment {
                    attachment: crate::provider::Attachment {
                        filename: "beeps.wav".into(),
                        media_type: "audio/wav".into(),
                        data: vec![4, 5, 6],
                    },
                },
            ]),
        }];

        let body = body(ModelApi::ChatCompletions, Some("provider-custom"), messages).unwrap();

        assert_eq!(body["reasoning_effort"], "provider-custom");
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "bash");
        assert_eq!(body["tools"][0]["function"]["strict"], false);
        assert_eq!(
            body["tools"][0]["function"]["parameters"],
            crate::bash::parameters_schema()
        );
        assert_eq!(body["messages"][0]["content"][0]["type"], "text");
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AQID"
        );
        assert_eq!(
            body["messages"][0]["content"][2],
            serde_json::json!({
                "type": "input_audio",
                "input_audio": { "data": "BAUG", "format": "wav" }
            })
        );
    }

    #[test]
    fn responses_request_is_stateless_and_transforms_tools_effort_and_images() {
        let messages = vec![Message::User {
            content: UserContent::Parts(vec![
                ContentPart::Text {
                    text: "inspect".into(),
                },
                ContentPart::Attachment {
                    attachment: crate::provider::Attachment {
                        filename: "pixel.png".into(),
                        media_type: "image/png".into(),
                        data: vec![1, 2, 3],
                    },
                },
            ]),
        }];
        let body = body(ModelApi::Responses, Some("max"), messages).unwrap();

        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert!(body.get("previous_response_id").is_none());
        assert!(body.get("conversation").is_none());
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "bash");
        assert_eq!(body["tools"][0]["strict"], false);
        assert_eq!(
            body["tools"][0]["parameters"],
            crate::bash::parameters_schema()
        );
        assert!(body["tools"][0].get("function").is_none());
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(
            body["input"][0]["content"][1]["image_url"],
            "data:image/png;base64,AQID"
        );
    }

    #[test]
    fn responses_replays_native_items_exactly() {
        let native_items = vec![
            serde_json::json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque"}),
            serde_json::json!({"type":"function_call","call_id":"call_1","name":"bash","arguments":"{}"}),
        ];
        let assistant = Message::assistant(
            None,
            None,
            Some(vec![ToolCall {
                id: "call_1".into(),
                arguments: "{}".into(),
            }]),
            Some(NativeReplay {
                provider_id: "test".into(),
                endpoint: "https://api.test/v1/responses".into(),
                model: "gpt-test".into(),
                payload: NativeReplayPayload::ResponsesOutput(native_items.clone()),
            }),
        );
        let messages = vec![
            assistant,
            Message::Tool {
                content: "ok".into(),
                attachments: Vec::new(),
                tool_call_id: "call_1".into(),
            },
        ];
        let matching = body(ModelApi::Responses, None, messages).unwrap();
        assert_eq!(matching["input"][0], native_items[0]);
        assert_eq!(matching["input"][1], native_items[1]);
        assert_eq!(matching["input"][2]["type"], "function_call_output");
    }

    #[test]
    fn serializes_tool_images_natively_for_responses_and_as_chat_fallback() {
        let attachment = crate::provider::ToolAttachment {
            attachment: crate::provider::Attachment {
                filename: "tool.png".into(),
                media_type: "image/png".into(),
                data: b"png".to_vec(),
            },
            detail: crate::provider::ImageDetail::Original,
            object_sha256: None,
        };
        let messages = vec![Message::Tool {
            content: "Viewed image".into(),
            attachments: vec![attachment],
            tool_call_id: "call-image".into(),
        }];

        let responses = body(ModelApi::Responses, None, messages.clone()).unwrap();
        assert_eq!(responses["input"][0]["output"][0]["type"], "input_text");
        assert_eq!(responses["input"][0]["output"][1]["type"], "input_image");
        assert_eq!(responses["input"][0]["output"][1]["detail"], "original");

        let chat = body(ModelApi::ChatCompletions, None, messages).unwrap();
        assert_eq!(chat["messages"][0]["role"], "tool");
        assert_eq!(chat["messages"][1]["role"], "user");
        assert_eq!(
            chat["messages"][1]["content"][1]["image_url"]["detail"],
            "original"
        );
    }

    #[test]
    fn chat_serializes_parallel_tool_replies_before_image_fallbacks() {
        let attachment = |filename: &str| crate::provider::ToolAttachment {
            attachment: crate::provider::Attachment {
                filename: filename.into(),
                media_type: "image/png".into(),
                data: b"png".to_vec(),
            },
            detail: crate::provider::ImageDetail::Auto,
            object_sha256: None,
        };
        let messages = vec![
            Message::Tool {
                content: "first".into(),
                attachments: vec![attachment("first.png")],
                tool_call_id: "call-1".into(),
            },
            Message::Tool {
                content: "second".into(),
                attachments: vec![attachment("second.png")],
                tool_call_id: "call-2".into(),
            },
        ];
        let chat = body(ModelApi::ChatCompletions, None, messages).unwrap();
        assert_eq!(chat["messages"][0]["tool_call_id"], "call-1");
        assert_eq!(chat["messages"][1]["tool_call_id"], "call-2");
        assert_eq!(chat["messages"][2]["role"], "user");
        assert_eq!(chat["messages"][3]["role"], "user");
    }

    #[test]
    fn serializes_user_and_tool_audio_without_image_detail() {
        for (mime, format) in [("audio/wav", "wav"), ("audio/mpeg", "mp3")] {
            let attachment = Attachment {
                filename: format!("clip.{format}"),
                media_type: mime.into(),
                data: vec![1, 2, 3],
            };
            let messages = vec![
                Message::User {
                    content: UserContent::Parts(vec![ContentPart::Attachment {
                        attachment: attachment.clone(),
                    }]),
                },
                Message::Tool {
                    content: "Loaded audio".into(),
                    tool_call_id: "call-audio".into(),
                    attachments: vec![crate::provider::ToolAttachment {
                        attachment,
                        detail: ImageDetail::High,
                        object_sha256: None,
                    }],
                },
            ];
            let responses = body(ModelApi::Responses, None, messages.clone()).unwrap();
            let audio = serde_json::json!({"type": "input_audio", "audio_url": format!("data:{mime};base64,AQID")});
            assert_eq!(responses["input"][0]["content"][0], audio);
            assert_eq!(responses["input"][1]["output"][1], audio);
            let chat = body(ModelApi::ChatCompletions, None, messages).unwrap();
            let audio = serde_json::json!({"type": "input_audio", "input_audio": {"format": format, "data": "AQID"}});
            assert_eq!(chat["messages"][0]["content"][0], audio);
            assert_eq!(chat["messages"][2]["content"][1], audio);
        }
    }

    #[test]
    fn streams_every_summary_part_for_the_active_reasoning_item() {
        let mut state = ResponsesStreamState::default();
        let mut events = Vec::new();
        let mut on_event = |event| {
            events.push(event);
            Ok(())
        };
        for data in [
            "{\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}",
            "{\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":1,\"summary_index\":0,\"delta\":\"ignored output\"}",
            "{\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":2,\"summary_index\":1,\"delta\":\"ignored part\"}",
            "{\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":2,\"summary_index\":0,\"delta\":\"**Inspecting\"}",
            "{\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":2,\"summary_index\":0,\"delta\":\" renderer**\\n\"}",
            "{\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"type\":\"reasoning\"}}",
        ] {
            consume_responses_event(data, &mut state, &mut on_event).unwrap();
        }

        assert!(matches!(
            events.first(),
            Some(StreamEvent::ReasoningStart(ReasoningVisibility::Opaque))
        ));
        assert!(matches!(
            events.get(1),
            Some(StreamEvent::ReasoningSummaryDelta { part_index: 1, text })
                if text == "ignored part"
        ));
        assert!(matches!(
            events.get(2),
            Some(StreamEvent::ReasoningSummaryDelta { part_index: 0, text })
                if text == "**Inspecting"
        ));
        assert!(matches!(
            events.get(3),
            Some(StreamEvent::ReasoningSummaryDelta { part_index: 0, text })
                if text == " renderer**\n"
        ));
        assert!(matches!(events.get(4), Some(StreamEvent::ReasoningEnd)));
        assert_eq!(events.len(), 5);
    }

    #[test]
    fn responses_incomplete_maps_finish_reason_without_replayable_completion() {
        let mut state = ResponsesStreamState::default();
        let mut on_event = |_event| Ok(());
        let data = "{\"type\":\"response.incomplete\",\"response\":{\"output\":[],\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":2,\"output_tokens\":3,\"total_tokens\":5}}}";
        consume_responses_event(data, &mut state, &mut on_event).unwrap();

        assert!(state.terminal);
        assert!(!state.replayable);
        assert!(matches!(state.finish_reason,
            Some(FinishReason::Other(ref reason)) if reason == "max_output_tokens"
        ));
    }

    #[tokio::test]
    async fn stalled_stream_trips_idle_timeout() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Server: accept, send a valid SSE prelude and one partial chunk, then
        // hold the socket open forever without sending the boundary or [DONE].
        // The response is close-delimited (no Content-Length / chunked framing),
        // so reqwest keeps reading until EOF — which never comes, modeling a
        // black-holed connection.
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            // Read at least the request line/headers so the client finishes
            // sending before we respond.
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\n\
                      Content-Type: text/event-stream\r\n\
                      Connection: close\r\n\r\n\
                      data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n",
                )
                .await
                .unwrap();
            socket.flush().await.unwrap();
            // Stall: never send more bytes and never close. The client observes
            // silence rather than EOF.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let mut provider =
            HttpProvider::new(format!("http://{addr}/chat/completions"), None).unwrap();
        provider.idle_timeout = Duration::from_millis(200);

        let request = request(None, vec![]);
        let mut on_event = |_event: StreamEvent| -> Result<(), ProviderError> { Ok(()) };
        let result = provider.stream(&request, &mut on_event).await;

        server.abort();

        assert!(matches!(result, Err(ProviderError::Transport(_))));
    }

    #[tokio::test]
    async fn streams_over_http_unix_with_validated_completion_boundaries() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        for (path, body, expected) in [
            (
                "chat/completions",
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"socket ok\"},\r\n",
                    "data: \"finish_reason\":\"stop\"}]}\r\n\r\n"
                ),
                Ok(FinishReason::Stop),
            ),
            (
                "responses",
                concat!(
                    "data: {\"type\":\"response.output_text.delta\",\n",
                    "data: \"delta\":\"socket ok\"}\n\n",
                    "data: {\"type\":\"response.completed\",\r\n",
                    "data: \"response\":{\"output\":[]}}\r\n\r\n",
                    "data: [DONE]\n\n"
                ),
                Ok(FinishReason::Stop),
            ),
            (
                "chat/completions",
                "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: [DONE]\n\n",
                Err("transport"),
            ),
            ("chat/completions", "", Err("transport")),
            (
                "chat/completions",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                Ok(FinishReason::Resume),
            ),
            (
                "responses",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                Err("transport"),
            ),
            (
                "responses",
                "data: {\"type\":\"response.completed\",\"response\":{}}\n\n",
                Err("protocol"),
            ),
            (
                "responses",
                "data: {\"type\":\"response.incomplete\",\"response\":{}}\n\n",
                Err("protocol"),
            ),
            (
                "responses",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
                Ok(FinishReason::Resume),
            ),
            (
                "responses",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"reasoning\",\"encrypted_content\":\"opaque\"}]}}\n\n",
                Ok(FinishReason::Resume),
            ),
            (
                "messages",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                Err("transport"),
            ),
            (
                "messages",
                "data: {\"type\":\"message_stop\"}\n\n",
                Err("protocol"),
            ),
            (
                "messages",
                concat!(
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                ),
                Ok(FinishReason::Resume),
            ),
        ] {
            let tmp =
                crate::random::create_temp_dir(&std::env::temp_dir(), "mu-http-unix-").unwrap();
            let socket_path = tmp.join("provider.sock");
            let listener = UnixListener::bind(&socket_path).unwrap();

            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0; 4096];
                    let read = socket.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|part| part == b"\r\n\r\n") {
                        break;
                    }
                }

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                String::from_utf8(request).unwrap()
            });

            let encoded_socket = socket_path.to_str().unwrap().replace('/', "%2F");
            let endpoint = format!("http+unix://{encoded_socket}/{path}?route=local");
            let provider = HttpProvider::new(endpoint, None).unwrap();

            let mut text = String::new();
            let mut on_event = |event| {
                if let StreamEvent::TextDelta(delta) = event {
                    text.push_str(&delta);
                }
                Ok(())
            };
            let result = provider
                .stream(
                    &request(
                        None,
                        vec![Message::System {
                            content: "system".into(),
                        }],
                    ),
                    &mut on_event,
                )
                .await;

            let wire_request = server.await.unwrap();
            assert!(wire_request.starts_with(&format!("POST /{path}?route=local HTTP/1.1\r\n")));
            assert!(wire_request.to_ascii_lowercase().contains(concat!(
                "\r\nuser-agent: mu/",
                env!("CARGO_PKG_VERSION"),
                "\r\n"
            )));
            assert!(
                wire_request
                    .to_ascii_lowercase()
                    .contains("\r\nhost: localhost\r\n")
            );
            match expected {
                Ok(finish) => {
                    let result = result.unwrap();
                    assert_eq!(result.finish_reason, finish);
                    let expected_text = if finish == FinishReason::Stop {
                        "socket ok"
                    } else {
                        ""
                    };
                    assert_eq!(text, expected_text);
                    assert_eq!(
                        result.message.assistant_text().unwrap_or_default(),
                        expected_text
                    );
                }
                Err(class) => assert_eq!(result.unwrap_err().class(), class, "{path}: {body}"),
            }

            std::fs::remove_dir_all(tmp).unwrap();
        }
    }
}
