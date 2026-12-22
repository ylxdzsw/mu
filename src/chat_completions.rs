use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::{
    AssistantItem, Attachment, ContentPart, FinishReason, HttpProvider, Message, NativeReplay,
    NativeReplayPayload, ProviderError, ReasoningVisibility, Request, SseEvent, StreamEvent,
    StreamResult, ToolCall, ToolCallDelta as ProviderToolCallDelta, Usage, UserContent,
    assistant_text, base64_encode, classify_stream_error, validate_completed_tool_arguments,
};

#[derive(Debug, Deserialize)]
struct ChunkResponse {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<UsageJson>,
    service_tier: Option<String>,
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
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    total_tokens: Option<u64>,
    prompt_tokens_details: Option<PromptTokensDetailsJson>,
    completion_tokens_details: Option<CompletionTokensDetailsJson>,
    prompt_cache_hit_tokens: Option<u64>,
    prompt_cache_miss_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct PromptTokensDetailsJson {
    cached_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct CompletionTokensDetailsJson {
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
    if state.refusal.is_none() && !matches!(state.finish_reason, Some(FinishReason::Incomplete(_)))
    {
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
    let mut native_calls = Vec::with_capacity(state.tool_accum.len());
    for partial in state.tool_accum.into_values() {
        native_calls.push(function_json(
            partial.id.as_deref(),
            partial.name.as_deref(),
            &partial.arguments,
            partial.signature.as_deref(),
        ));
        if matches!(
            finish_reason,
            FinishReason::Incomplete(_) | FinishReason::Refusal(_)
        ) {
            continue;
        }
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
    assistant["tool_calls"] = if native_calls.is_empty() {
        Value::Null
    } else {
        Value::Array(native_calls)
    };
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
                FinishReason::Incomplete(reason) => reason,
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
    if let Some(effort) = &request.model.effort {
        body["reasoning_effort"] = effort.clone().into();
    }
    body
}

fn chat_messages_json(messages: &[Message]) -> Vec<Value> {
    let mut serialized = Vec::new();
    let mut pending_media = Vec::new();
    for message in messages {
        // Chat requires consecutive tool replies before synthetic user media.
        if !matches!(message, Message::Tool { .. }) {
            serialized.append(&mut pending_media);
        }
        let wire = match message {
            Message::System { content } => {
                serde_json::json!({"role": "system", "content": content})
            }
            Message::User { content } => serde_json::json!({
                "role": "user", "content": user_content_json(content),
            }),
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
                value
            }
            Message::Tool {
                content,
                attachments,
                tool_call_id,
            } => {
                if !attachments.is_empty() {
                    let label = if attachments.iter().any(Attachment::is_audio) {
                        "Media"
                    } else {
                        "Images"
                    };
                    let mut content = vec![serde_json::json!({
                        "type": "text",
                        "text": format!("{label} returned by the preceding tool call `{tool_call_id}`."),
                    })];
                    content.extend(attachments.iter().map(media_part));
                    pending_media.push(serde_json::json!({
                        "role": "user",
                        "content": content,
                    }));
                }
                serde_json::json!({"role": "tool", "content": content, "tool_call_id": tool_call_id})
            }
        };
        serialized.push(wire);
    }
    serialized.append(&mut pending_media);
    serialized
}

fn tool_call_json(call: &ToolCall, replay: Option<&ChatReplay>) -> Value {
    function_json(
        Some(&call.id),
        Some("bash"),
        &call.arguments,
        replay
            .and_then(|r| r.tool_signatures.get(&call.id))
            .map(String::as_str),
    )
}

fn function_json(
    id: Option<&str>,
    name: Option<&str>,
    arguments: &str,
    signature: Option<&str>,
) -> Value {
    let mut value = serde_json::json!({
        "id": id, "type": "function",
        "function": { "name": name, "arguments": arguments }
    });
    if let Some(signature) = signature {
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
        ContentPart::Attachment { attachment } => media_part(attachment),
    }
}

fn media_part(attachment: &Attachment) -> Value {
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
    serde_json::json!({"type": "image_url", "image_url": {"url": attachment.data_url()}})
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

    if let Some(choice) = parsed.choices.into_iter().next() {
        let delta = choice.delta;
        state.replay.fields.capture(&delta);
        // Select a readable channel once per assistant message, so even mirrors
        // arriving in different SSE frames are not printed twice.
        let details: String = delta
            .reasoning_details
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(detail_text)
            .collect();
        let mut content = String::new();
        collect_reasoning_text(&delta.reasoning_content, &mut content);
        let readable = [
            ("reasoning_details", Some(details.as_str())),
            ("reasoning_content", Some(content.as_str())),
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
            && (delta.content.is_some()
                || delta.refusal.is_some()
                || delta.tool_calls.is_some()
                || choice.finish_reason.is_some())
        {
            on_event(StreamEvent::ReasoningEnd)?;
            state.reasoning_active = false;
        }

        if let Some(refusal) = delta.refusal.as_deref() {
            state.refusal.get_or_insert_default().push_str(refusal);
        }

        if let Some(text) = delta.content.filter(|_| state.refusal.is_none()) {
            on_event(StreamEvent::TextDelta(text.clone()))?;
            state.content.push_str(&text);
        }
        for tc in delta.tool_calls.unwrap_or_default() {
            let entry = state.tool_accum.entry(tc.index).or_default();
            if let Some(signature) = tc.extra_content["google"]["thought_signature"].as_str() {
                entry.signature = Some(signature.to_owned());
            }
            if let Some(id) = tc.id.filter(|id| !id.is_empty()) {
                entry.id = Some(id);
            }
            let function = tc.function.unwrap_or_default();
            if let Some(name) = function.name.filter(|name| !name.is_empty()) {
                entry.name = Some(name);
            }
            let arguments_delta = function.arguments.unwrap_or_default();
            entry.arguments.push_str(&arguments_delta);
            on_event(StreamEvent::ToolCallDelta(ProviderToolCallDelta {
                index: tc.index,
                arguments_delta,
            }))?;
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
                other => FinishReason::Incomplete(other.to_string()),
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
    use crate::provider::{ModelApi, test_request as request};
    use serde_json::json;

    fn frames(data: &[&str]) -> Result<(StreamParseState, Vec<StreamEvent>), ProviderError> {
        let mut state = StreamParseState::default();
        let mut events = Vec::new();
        for chunk in data {
            consume_event(chunk, &mut state, &mut |event| {
                events.push(event);
                Ok(())
            })?;
        }
        Ok((state, events))
    }

    #[test]
    fn processing_metadata_retains_reported_tier_across_chunks() {
        let (state, _) = frames(&[
            r#"{"choices":[],"service_tier":"default"}"#,
            r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}"#,
        ])
        .unwrap();
        assert_eq!(state.service_tier.as_deref(), Some("default"));
        let (missing, _) = frames(&[r#"{"choices":[],"service_tier":null}"#]).unwrap();
        assert!(missing.service_tier.is_none());
    }

    #[test]
    fn recognizes_only_explicit_refusal_deltas() {
        for refusal in ["I cannot help.", ""] {
            let chunk = json!({
                "choices":[{"delta":{"refusal":refusal, "content":"ignored"}, "finish_reason":"stop"}],
                "usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}
            });
            let (state, events) = frames(&[&chunk.to_string()]).unwrap();
            let expected = if refusal.is_empty() {
                "provider refused the request"
            } else {
                refusal
            };
            assert_eq!(
                finalized_finish_reason(&state),
                FinishReason::Refusal(expected.into())
            );
            assert!(events.is_empty());
            assert_eq!(state.usage.unwrap().total_tokens, 6);
        }
        let (state, _) =
            frames(&[r#"{"choices":[{"delta":{},"finish_reason":"refusal"}]}"#]).unwrap();
        assert_eq!(
            finalized_finish_reason(&state),
            FinishReason::Incomplete("refusal".into())
        );
    }

    #[test]
    fn streams_deltas_and_accumulates_tool_calls() {
        let first = r#"{"title":"Inspect","risk":"readonly","command":"#;
        let last = r#""pwd"}"#;
        let chunk = |arguments, name, content, finish| {
            json!({"choices":[{
                "delta":{"content":content,"tool_calls":[{
                    "index":0,"id":"call_1","function":{"name":name,"arguments":arguments}
                }]}, "finish_reason":finish
            }]})
            .to_string()
        };
        let (state, events) = frames(&[
            &chunk(first, "bash", "hel", None),
            &chunk(last, "", "lo", Some("tool_calls")),
            r#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":5,"total_tokens":17,
                "prompt_tokens_details":{"cached_tokens":3,"cache_creation_tokens":2},
                "completion_tokens_details":{"reasoning_tokens":4}}}"#,
            "[DONE]",
        ])
        .unwrap();
        assert!(matches!(events.as_slice(), [
            StreamEvent::TextDelta(a), StreamEvent::ToolCallDelta(x),
            StreamEvent::TextDelta(b), StreamEvent::ToolCallDelta(y),
        ] if a == "hel" && b == "lo" && x.index == 0 && y.index == 0
            && x.arguments_delta == first && y.arguments_delta == last));
        let result = finish(state, &request(None, vec![]), "test").unwrap();
        assert_eq!(result.finish_reason, FinishReason::ToolCalls);
        assert_eq!(result.message.assistant_text().unwrap(), "hello");
        assert_eq!(
            result.message.assistant_tool_calls()[0].arguments,
            format!("{first}{last}")
        );
        let usage = result.usage.unwrap();
        assert_eq!(usage.cache_read_input_tokens, 3);
        assert_eq!(usage.cache_write_input_tokens, Some(2));
        assert_eq!(usage.reasoning_output_tokens, 4);
        assert_eq!(usage.total_tokens, 17);
    }

    #[test]
    fn accepts_usage_chunk_with_empty_choices_and_null_details() {
        let (state, _) = frames(&[
            r#"{"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":3,
            "prompt_tokens_details":null,"completion_tokens_details":null}}"#,
        ])
        .unwrap();
        assert_eq!(state.usage.unwrap().total_tokens, 11);
        assert!(matches!(
            frames(&[r#"{"choices":[],"usage":{"prompt_tokens":"8"}}"#]),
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
        let (state, _) = frames(&[
            r#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":5,
            "total_tokens":17,"prompt_cache_hit_tokens":7,"prompt_cache_miss_tokens":5}}"#,
        ])
        .unwrap();
        let usage = state.usage.unwrap();
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.cache_read_input_tokens, 7);
        assert_eq!(usage.visible_input_tokens(), 5);
    }

    #[test]
    fn classifies_in_stream_error_payload() {
        assert!(matches!(
            frames(&[r#"{"error":{"message":"upstream unavailable","type":"server_error"}}"#]),
            Err(ProviderError::Overloaded { detail, .. }) if detail == "upstream unavailable"
        ));
        assert!(matches!(
            frames(&[r#"{"choices":[{"delta":{},"finish_reason":"network_error"}]}"#]),
            Err(ProviderError::Transport(message)) if message.contains("network_error")
        ));
    }

    #[test]
    fn thinking_only_and_empty_stops_are_resumable() {
        for delta in [json!({"reasoning_content":"still working"}), json!({})] {
            let data = json!({"choices":[{"delta":delta,"finish_reason":"stop"}]}).to_string();
            let (state, _) = frames(&[&data]).unwrap();
            assert_eq!(finalized_finish_reason(&state), FinishReason::Resume);
        }
    }

    #[test]
    fn reasoning_content_emits_start_delta_and_end() {
        let (state, events) = frames(&[
            r#"{"choices":[{"delta":{"reasoning_content":[{"type":"reasoning_text","text":"step 1"}]}}]}"#,
            r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}"#,
        ]).unwrap();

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
        for key in ["reasoning_content", "reasoning"] {
            let (answer, text) = completed_message(
                vec![
                    json!({key:"  first"}),
                    json!({key:"\n\ttrace  ", "content":"answer"}),
                ],
                "stop",
            );
            assert_eq!(text, "  first\n\ttrace  ");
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
                json!({"role":"assistant","content":"answer",key:"  first\n\ttrace  "})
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
        for (delta, expected) in [
            (json!({}), json!({})),
            (
                json!({"reasoning_content":""}),
                json!({"reasoning_content":""}),
            ),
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
            assert_eq!(chat_messages_json(&[message]), [expected]);
        }
        let (partial, _) = completed_message(
            vec![json!({"reasoning_opaque":"partial","content":"answer"})],
            "length",
        );
        assert!(
            chat_messages_json(&[partial])[0]
                .get("reasoning_opaque")
                .is_none()
        );
    }
}
