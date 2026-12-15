use std::collections::BTreeMap;

use serde_json::Value;

use crate::provider::{
    AssistantItem, Attachment, ContentPart, FinishReason, HttpProvider, ImageDetail, Message,
    NativeReplay, NativeReplayPayload, ProviderError, ReasoningVisibility, Request, SseEvent,
    StreamEvent, StreamResult, ToolCall, ToolCallDelta, Usage, UserContent, classify_stream_error,
    validate_completed_tool_arguments,
};

pub(crate) async fn stream(
    provider: &HttpProvider,
    request: &Request,
    on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
) -> Result<StreamResult, ProviderError> {
    let body = request.json(crate::provider::ModelApi::Responses)?;
    let mut state = ResponsesStreamState::default();
    let delivery = provider
        .stream_sse(&body, &mut |event| match event {
            SseEvent::Tick => on_event(StreamEvent::Tick),
            SseEvent::Data(data) => consume_event(&data, &mut state, on_event),
        })
        .await;
    if state.refusal.is_none() {
        delivery?;
    }
    if state.reasoning_output_index.is_some() {
        on_event(StreamEvent::ReasoningEnd)?;
    }
    if state.native_response.is_none() && state.refusal.is_none() {
        return Err(ProviderError::Transport(
            "Responses stream ended before response.completed".into(),
        ));
    }

    let replayable = state.native_response.is_some() && state.finish_reason.is_none();
    let native_response = state.native_response.or_else(|| {
        state.refusal.as_ref().map(|refusal| {
            serde_json::json!({
                "refusal": refusal,
                "output": state.streamed_output.values().collect::<Vec<_>>(),
            })
        })
    });
    let output = state.output;
    let mut items = match responses_items(&output) {
        Ok(items) => items,
        Err(error) => {
            if let Some(response) = native_response {
                on_event(StreamEvent::FailedResponse {
                    response,
                    usage: state.usage,
                })?;
            }
            return Err(error);
        }
    };
    if let Some(refusal) = state.refusal {
        items.retain(|item| !matches!(item, AssistantItem::Text { .. }));
        state.finish_reason = Some(FinishReason::Refusal(refusal));
    } else if !state.content.is_empty()
        && !items
            .iter()
            .any(|item| matches!(item, AssistantItem::Text { .. }))
    {
        let position = items
            .iter()
            .position(|item| matches!(item, AssistantItem::BashCall(_)))
            .unwrap_or(items.len());
        items.insert(
            position,
            AssistantItem::Text {
                text: state.content,
            },
        );
    }
    let finish_reason = state.finish_reason.unwrap_or_else(|| {
        if items
            .iter()
            .any(|item| matches!(item, AssistantItem::BashCall(_)))
        {
            FinishReason::ToolCalls
        } else if items
            .iter()
            .any(|item| matches!(item, AssistantItem::Text { text } if !text.is_empty()))
        {
            FinishReason::Stop
        } else {
            FinishReason::Resume
        }
    });
    Ok(StreamResult {
        message: Message::Assistant {
            items,
            native_replay: replayable.then(|| NativeReplay {
                provider_id: request.model.provider_id.clone(),
                endpoint: provider.endpoint.clone(),
                model: request.model.model_id.clone(),
                payload: NativeReplayPayload::ResponsesOutput(output),
            }),
        },
        finish_reason,
        usage: state.usage,
        native_response,
    })
}

pub(crate) fn build_request_body(request: &Request, tools: &[Value]) -> Value {
    let mut input = Vec::new();
    for message in &request.messages {
        responses_input_items(message, &mut input);
    }
    let mut body = serde_json::json!({
        "model": request.model.model_id,
        "input": input,
        "tools": tools,
        "stream": true,
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "reasoning": {"summary":"auto"}
    });
    if let Some(effort) = &request.model.effort {
        body["reasoning"]["effort"] = effort.clone().into();
    }
    body
}

fn responses_input_items(message: &Message, input: &mut Vec<Value>) {
    match message {
        Message::System { content } => input.push(serde_json::json!({
            "role": "system", "content": content
        })),
        Message::User { content } => input.push(serde_json::json!({
            "role": "user", "content": responses_user_content(content)
        })),
        Message::Assistant {
            native_replay:
                Some(NativeReplay {
                    payload: NativeReplayPayload::ResponsesOutput(items),
                    ..
                }),
            ..
        } => input.extend_from_slice(items),
        Message::Assistant { items, .. } => {
            if let Some(content) = message.assistant_text() {
                input.push(serde_json::json!({"role":"assistant", "content":content}));
            }
            for item in items {
                if let AssistantItem::BashCall(call) = item {
                    input.push(serde_json::json!({
                        "type": "function_call", "call_id": call.id,
                        "name": "bash", "arguments": call.arguments
                    }));
                }
            }
        }
        Message::Tool {
            content,
            attachments,
            tool_call_id,
        } => {
            let output = if attachments.is_empty() {
                Value::String(content.clone())
            } else {
                let mut parts = vec![serde_json::json!({
                    "type": "input_text",
                    "text": content,
                })];
                parts.extend(
                    attachments
                        .iter()
                        .map(|a| media_part(&a.attachment, Some(a.detail))),
                );
                Value::Array(parts)
            };
            input.push(serde_json::json!({
                "type": "function_call_output", "call_id": tool_call_id, "output": output
            }));
        }
    }
}

fn responses_user_content(content: &UserContent) -> Value {
    match content {
        UserContent::Text(text) => Value::String(text.clone()),
        UserContent::Parts(parts) => Value::Array(
            parts
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => {
                        serde_json::json!({"type": "input_text", "text": text})
                    }
                    ContentPart::Attachment { attachment } => media_part(attachment, None),
                })
                .collect(),
        ),
    }
}

fn media_part(attachment: &Attachment, detail: Option<ImageDetail>) -> Value {
    if attachment.is_audio() {
        return serde_json::json!({"type": "input_audio", "audio_url": attachment.data_url()});
    }
    let mut image = serde_json::json!({"type": "input_image", "image_url": attachment.data_url()});
    if let Some(detail) = detail {
        image["detail"] = Value::String(detail.to_string());
    }
    image
}

#[derive(Default)]
struct ResponsesStreamState {
    content: String,
    refusal: Option<String>,
    output: Vec<Value>,
    streamed_output: BTreeMap<usize, Value>,
    usage: Option<Usage>,
    native_response: Option<Value>,
    finish_reason: Option<FinishReason>,
    reasoning_output_index: Option<usize>,
    tool_indexes: BTreeMap<usize, usize>,
}

fn consume_event(
    data: &str,
    state: &mut ResponsesStreamState,
    on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    if data.is_empty() || data == "[DONE]" {
        return Ok(());
    }
    let value: Value =
        serde_json::from_str(data).map_err(|error| ProviderError::Protocol(error.to_string()))?;
    let event_type = value["type"].as_str().unwrap_or("");
    let output_index = value["output_index"].as_u64().unwrap_or(0) as usize;
    match event_type {
        "response.output_item.added" => {
            let item = &value["item"];
            merge_output_item(&mut state.streamed_output, output_index, item);
            if item["type"] == "reasoning" && state.reasoning_output_index.is_none() {
                state.reasoning_output_index = Some(output_index);
                on_event(StreamEvent::ReasoningStart(ReasoningVisibility::Opaque))?;
            } else if item["type"] == "function_call" {
                let tool_index = state.tool_indexes.len();
                state.tool_indexes.insert(output_index, tool_index);
                on_event(StreamEvent::ToolCallDelta(ToolCallDelta {
                    index: tool_index,
                    arguments_delta: item["arguments"].as_str().unwrap_or("").to_string(),
                }))?;
            }
        }
        "response.output_item.done" => {
            merge_output_item(&mut state.streamed_output, output_index, &value["item"]);
            if value["item"]["type"] == "reasoning"
                && state.reasoning_output_index == Some(output_index)
            {
                state.reasoning_output_index = None;
                on_event(StreamEvent::ReasoningEnd)?;
            }
        }
        "response.reasoning_summary_text.delta" => {
            let output_index = value["output_index"].as_u64().unwrap_or(u64::MAX) as usize;
            let summary_index = value["summary_index"].as_u64().unwrap_or(u64::MAX) as usize;
            if state.reasoning_output_index == Some(output_index)
                && let Some(delta) = value["delta"].as_str()
            {
                on_event(StreamEvent::ReasoningSummaryDelta {
                    part_index: summary_index,
                    text: delta.to_string(),
                })?;
            }
        }
        "response.output_text.delta" => {
            if let Some(delta) = value["delta"].as_str() {
                state.content.push_str(delta);
                on_event(StreamEvent::TextDelta(delta.to_string()))?;
            }
        }
        "response.refusal.delta" => {
            if let Some(delta) = value["delta"].as_str() {
                state.refusal.get_or_insert_default().push_str(delta);
            }
        }
        "response.refusal.done" => {
            if let Some(refusal) = value["refusal"].as_str() {
                state.refusal = Some(refusal.to_string());
            }
        }
        "response.function_call_arguments.delta" => {
            let index = state
                .tool_indexes
                .get(&output_index)
                .copied()
                .unwrap_or(output_index);
            let delta = value["delta"].as_str().unwrap_or("").to_string();
            on_event(StreamEvent::ToolCallDelta(ToolCallDelta {
                index,
                arguments_delta: delta,
            }))?;
        }
        "response.completed" | "response.incomplete" => {
            let mut response = value["response"].clone();
            let Some(snapshot) = response["output"].as_array() else {
                return Err(ProviderError::Protocol(format!(
                    "Responses {event_type} is missing an output array"
                )));
            };
            state.output = merge_snapshot(state.streamed_output.clone(), snapshot)?;
            if event_type == "response.incomplete" {
                let reason = response["incomplete_details"]["reason"]
                    .as_str()
                    .unwrap_or("incomplete");
                state.finish_reason = Some(FinishReason::Other(reason.to_string()));
            }
            state.usage = responses_usage(&response["usage"]);
            collect_refusals(&state.output, &mut state.refusal);
            response["output"] = Value::Array(state.output.clone());
            state.native_response = Some(response);
        }
        "response.failed" => return Err(classify_stream_error(&value["response"]["error"])),
        "error" => return Err(classify_stream_error(&value)),
        _ => {}
    }

    Ok(())
}

fn collect_refusals(output: &[Value], refusal: &mut Option<String>) {
    let mut complete = None::<String>;
    for part in output
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "refusal")
    {
        complete
            .get_or_insert_default()
            .push_str(part["refusal"].as_str().unwrap_or_default());
    }
    if complete.is_some() {
        *refusal = complete;
    }
}

fn merge_output_item(output: &mut BTreeMap<usize, Value>, index: usize, item: &Value) {
    merge_json(output.entry(index).or_default(), item);
}

fn merge_json(target: &mut Value, source: &Value) {
    match (target, source) {
        (Value::Object(target), Value::Object(source)) => {
            for (key, value) in source {
                merge_json(target.entry(key).or_insert(Value::Null), value);
            }
        }
        (target, source) => *target = source.clone(),
    }
}

fn merge_snapshot(
    mut output: BTreeMap<usize, Value>,
    snapshot: &[Value],
) -> Result<Vec<Value>, ProviderError> {
    for (index, item) in snapshot.iter().enumerate() {
        let matching_index = output.iter().find_map(|(index, existing)| {
            same_output_item(existing, item, false).then_some(*index)
        });
        let target = if let Some(found) = matching_index {
            found
        } else if output
            .get(&index)
            .is_none_or(|existing| same_output_item(existing, item, true))
        {
            index
        } else {
            let last = output.last_key_value().unwrap().0;
            last.checked_add(1)
                .ok_or_else(|| ProviderError::Protocol("Responses output index overflow".into()))?
        };
        merge_output_item(&mut output, target, item);
    }
    Ok(output.into_values().collect())
}

fn same_output_item(left: &Value, right: &Value, same_index: bool) -> bool {
    // A hosted call and its result share a call_id, not an item identity.
    if left["type"] != right["type"] {
        return false;
    }
    for key in ["id", "call_id"] {
        if let (Some(a), Some(b)) = (left[key].as_str(), right[key].as_str())
            && !a.is_empty()
            && !b.is_empty()
        {
            return a == b;
        }
    }
    same_index
}

fn responses_usage(value: &Value) -> Option<Usage> {
    value.is_object().then(|| Usage {
        input_tokens: value["input_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: value["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0),
        cache_write_input_tokens: value["input_tokens_details"]["cache_write_tokens"]
            .as_u64()
            .or_else(|| value["input_tokens_details"]["cache_creation_tokens"].as_u64()),
        output_tokens: value["output_tokens"].as_u64().unwrap_or(0),
        reasoning_output_tokens: value["output_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .unwrap_or(0),
        total_tokens: value["total_tokens"].as_u64().unwrap_or(0),
    })
}

fn responses_items(output: &[Value]) -> Result<Vec<AssistantItem>, ProviderError> {
    let mut items = Vec::new();
    for item in output {
        match item["type"].as_str() {
            Some("reasoning") => items.push(AssistantItem::Reasoning { text: None }),
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if part["type"] == "output_text"
                        && let Some(text) = part["text"].as_str()
                    {
                        items.push(AssistantItem::Text {
                            text: text.to_string(),
                        });
                    }
                }
            }
            Some("function_call") => {
                let id = item["call_id"].as_str().unwrap_or("call");
                let name = item["name"].as_str().unwrap_or("");
                if name != "bash" {
                    return Err(ProviderError::Protocol(format!(
                        "Responses function call `{id}` calls unsupported tool `{name}`"
                    )));
                }
                let arguments = item["arguments"].as_str().unwrap_or("");
                let arguments = validate_completed_tool_arguments(arguments)?;
                items.push(AssistantItem::BashCall(ToolCall {
                    id: id.to_string(),
                    arguments,
                }));
            }
            _ => {}
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ModelApi, ProviderDisposition, test_request};
    use serde_json::json;

    fn frames(data: &[&str]) -> (ResponsesStreamState, Vec<StreamEvent>) {
        let mut state = ResponsesStreamState::default();
        let mut events = Vec::new();
        for chunk in data {
            consume_event(chunk, &mut state, &mut |event| {
                events.push(event);
                Ok(())
            })
            .unwrap();
        }
        (state, events)
    }

    #[test]
    fn accumulates_text_refusal_and_usage() {
        let (state, _) = frames(&[
            r#"{"type":"response.output_text.delta","delta":"hello"}"#,
            r#"{"type":"response.refusal.delta","delta":" no"}"#,
            r#"{"type":"response.completed","response":{"output":[],"usage":{
                "input_tokens":12,"input_tokens_details":{"cached_tokens":3,"cache_creation_tokens":2},
                "output_tokens":5,"output_tokens_details":{"reasoning_tokens":4},"total_tokens":17}}}"#,
        ]);
        assert_eq!(state.content, "hello");
        assert_eq!(state.refusal.as_deref(), Some(" no"));
        assert!(state.native_response.is_some());
        let usage = state.usage.unwrap();
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.cache_read_input_tokens, 3);
        assert_eq!(usage.cache_write_input_tokens, Some(2));
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.reasoning_output_tokens, 4);
        assert_eq!(usage.total_tokens, 17);
    }

    #[test]
    fn streams_only_active_summary_parts_and_keeps_encrypted_state() {
        let (state, events) = frames(&[
            r#"{"type":"response.output_item.added","output_index":2,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":1,"summary_index":0,"delta":"ignored"}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":2,"summary_index":1,"delta":"second"}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":2,"summary_index":0,"delta":"**Inspecting"}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":2,"summary_index":0,"delta":" renderer**\n"}"#,
            r#"{"type":"response.output_item.done","output_index":2,"item":{"type":"reasoning","encrypted_content":"opaque"}}"#,
            r#"{"type":"response.completed","response":{"output":[{"type":"reasoning","id":"rs_1",
                "summary":[{"type":"summary_text","text":"visible"}]}]}}"#,
        ]);
        assert!(matches!(events.as_slice(), [
            StreamEvent::ReasoningStart(ReasoningVisibility::Opaque),
            StreamEvent::ReasoningSummaryDelta { part_index: 1, text: second },
            StreamEvent::ReasoningSummaryDelta { part_index: 0, text: a },
            StreamEvent::ReasoningSummaryDelta { part_index: 0, text: b },
            StreamEvent::ReasoningEnd,
        ] if second == "second" && a == "**Inspecting" && b == " renderer**\n"));
        assert_eq!(state.output[0]["encrypted_content"], "opaque");
        assert_eq!(state.output[0]["summary"][0]["text"], "visible");
        assert_eq!(
            state.native_response.unwrap()["output"],
            Value::Array(state.output)
        );
    }

    #[test]
    fn snapshot_respects_item_type_ids_then_position() {
        let call = json!({"type":"clock_call", "id":"cc_1", "call_id":"call_1"});
        for other in [
            json!({"type":"clock_call_output", "call_id":"call_1"}),
            json!({"type":"clock_call", "id":"cc_2", "call_id":"call_1"}),
            json!({"type":"clock_call", "call_id":"call_2"}),
        ] {
            let output = merge_snapshot(BTreeMap::new(), &[call.clone(), other.clone()]).unwrap();
            assert_eq!(output, [call.clone(), other]);
        }
        let streamed = BTreeMap::from([
            (0, json!({"type":"reasoning","encrypted_content":"opaque"})),
            (2, call),
        ]);
        let merged = merge_snapshot(
            streamed,
            &[
                json!({"type":"reasoning","summary":[]}),
                json!({"type":"clock_call","call_id":"call_1","status":"done"}),
            ],
        )
        .unwrap();
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["encrypted_content"], "opaque");
        assert_eq!(merged[0]["summary"], json!([]));
        assert_eq!(merged[1]["id"], "cc_1");
        assert_eq!(merged[1]["status"], "done");
    }

    #[test]
    fn keeps_dense_indexes_for_interleaved_tool_calls() {
        let (state, events) = frames(&[
            r#"{"type":"response.output_item.added","output_index":5,"item":{"type":"function_call","id":"fc_a","name":"bash"}}"#,
            r#"{"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","id":"fc_b","name":"bash"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":2,"delta":"second"}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":5,"delta":"first"}"#,
            r#"{"type":"response.completed","response":{"output":[{"type":"function_call","id":"fc_a","arguments":"{}"}]}}"#,
        ]);
        let deltas: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ToolCallDelta(delta) => {
                    Some((delta.index, delta.arguments_delta.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(deltas, [(0, ""), (1, ""), (1, "second"), (0, "first")]);
        assert_eq!(responses_items(&state.output).unwrap().len(), 2);
        assert_eq!(state.output[1]["arguments"], "{}");
    }

    #[test]
    fn falls_back_to_completed_output_text_without_projecting_refusal_text() {
        let output = serde_json::json!([
            {
                "type": "message",
                "content": [
                    {"type": "output_text", "text": "first"},
                    {"type": "refusal", "refusal": " second"},
                    {"type": "other", "text": "ignored"}
                ]
            },
            {"type": "reasoning", "content": [{"type": "output_text", "text": "private"}]},
            {
                "type": "function_call",
                "call_id": "call-1",
                "name": "bash",
                "arguments": "{\"command\":\"true\"}"
            },
            {"type": "message", "content": [{"type": "output_text", "text": " third"}]}
        ]);

        let items = responses_items(output.as_array().unwrap()).unwrap();
        assert!(matches!(
            items.as_slice(),
            [
                AssistantItem::Text { text: first },
                AssistantItem::Reasoning { text: None },
                AssistantItem::BashCall(ToolCall { id, .. }),
                AssistantItem::Text { text: third },
            ] if first == "first" && id == "call-1" && third == " third"
        ));
    }

    #[test]
    fn classifies_response_error_envelopes() {
        for (code, class, disposition) in [
            ("server_error", "overloaded", ProviderDisposition::Retry),
            ("stream_read_error", "transport", ProviderDisposition::Retry),
            (
                "rate_limit_exceeded",
                "rate_limit",
                ProviderDisposition::Retry,
            ),
            ("invalid_prompt", "bad_request", ProviderDisposition::Fail),
        ] {
            for frame in [
                json!({"type":"response.failed","response":{"error":{"code":code}}}),
                json!({"type":"error","error":{"code":code}}),
                json!({"type":"error","code":code}),
            ] {
                let error = consume_event(
                    &frame.to_string(),
                    &mut ResponsesStreamState::default(),
                    &mut |_| Ok(()),
                )
                .unwrap_err();
                assert_eq!(error.class(), class);
                assert_eq!(error.disposition(), disposition);
            }
        }
    }

    #[test]
    fn malformed_json_is_a_parse_error_without_partial_state() {
        let mut state = ResponsesStreamState::default();
        let data = r#"{"type":"response.output_text.delta","delta":}"#;
        let error =
            consume_event(data, &mut state, &mut |_| panic!("unexpected event")).unwrap_err();
        assert!(matches!(error, ProviderError::Protocol(_)));
        assert!(state.content.is_empty());
        assert!(state.native_response.is_none());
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
        let matching = test_request(None, messages)
            .json(ModelApi::Responses)
            .unwrap();
        assert_eq!(matching["input"][0], native_items[0]);
        assert_eq!(matching["input"][1], native_items[1]);
        assert_eq!(matching["input"][2]["type"], "function_call_output");
    }
}
