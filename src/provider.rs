use std::{
    fmt,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime};
use percent_encoding::percent_decode_str;
use reqwest::Client;
use serde::{
    Deserialize, Serialize,
    de::{Error as _, MapAccess, Visitor},
};
use serde_json::Value;
use tokio::time::{self, MissedTickBehavior};

use crate::config::Config;
use crate::models::{ResolvedModelChoice, ResolvedModelRef};

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: UserContent,
    },
    Assistant {
        items: Vec<AssistantItem>,
        /// Exact protocol-native continuation state. Request assembly filters
        /// this by current replay key and API before the adapter serializes it.
        native_replay: Option<NativeReplay>,
    },
    Tool {
        content: String,
        attachments: Vec<Attachment>,
        tool_call_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantItem {
    Reasoning { text: Option<String> },
    Text { text: String },
    BashCall(ToolCall),
}

pub(crate) fn assistant_text(items: &[AssistantItem]) -> Option<String> {
    let mut text = None::<String>;
    for item in items {
        if let AssistantItem::Text { text: part } = item {
            text.get_or_insert_default().push_str(part);
        }
    }
    text
}

impl Message {
    pub fn assistant(
        content: Option<String>,
        reasoning: Option<String>,
        tool_calls: Option<Vec<ToolCall>>,
        native_replay: Option<NativeReplay>,
    ) -> Self {
        let mut items = Vec::new();
        if let Some(text) = reasoning {
            items.push(AssistantItem::Reasoning { text: Some(text) });
        }
        if let Some(text) = content {
            items.push(AssistantItem::Text { text });
        }
        items.extend(
            tool_calls
                .into_iter()
                .flatten()
                .map(AssistantItem::BashCall),
        );
        Self::Assistant {
            items,
            native_replay,
        }
    }

    pub fn assistant_text(&self) -> Option<String> {
        let Self::Assistant { items, .. } = self else {
            return None;
        };
        assistant_text(items)
    }

    pub fn assistant_tool_calls(&self) -> Vec<&ToolCall> {
        let Self::Assistant { items, .. } = self else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(|item| match item {
                AssistantItem::BashCall(call) => Some(call),
                _ => None,
            })
            .collect()
    }

    pub fn approx_tokens(&self) -> u64 {
        message_approx_tokens(self, true)
    }

    pub fn has_audio(&self) -> bool {
        match self {
            Self::User { content: UserContent::Parts(parts) } => parts.iter().any(|part| {
                matches!(part, ContentPart::Attachment { attachment } if attachment.is_audio())
            }),
            Self::Tool { attachments, .. } => attachments.iter().any(Attachment::is_audio),
            _ => false,
        }
    }
}

fn message_approx_tokens(message: &Message, keep_native_replay: bool) -> u64 {
    match message {
        Message::System { content } => approx_tokens(content),
        Message::User { content } => user_content_approx_tokens(content),
        Message::Assistant {
            items,
            native_replay,
        } => {
            let semantic = items
                .iter()
                .map(|item| match item {
                    AssistantItem::Reasoning { .. } => 0,
                    AssistantItem::Text { text } => approx_tokens(text),
                    AssistantItem::BashCall(call) => {
                        approx_tokens(&serde_json::to_string(call).unwrap_or_default())
                    }
                })
                .sum::<u64>();
            match native_replay
                .as_ref()
                .filter(|_| keep_native_replay)
                .map(|native| &native.payload)
            {
                Some(NativeReplayPayload::ChatReasoning(reasoning)) => {
                    semantic.saturating_add(approx_tokens(reasoning))
                }
                Some(NativeReplayPayload::Chat(replay)) => {
                    semantic.saturating_add(replay.approx_tokens())
                }
                Some(NativeReplayPayload::ResponsesOutput(items))
                | Some(NativeReplayPayload::AnthropicContent(items)) => {
                    approx_tokens(&serde_json::to_string(items).unwrap_or_default())
                }
                None => semantic,
            }
        }
        Message::Tool {
            content,
            attachments,
            ..
        } => attachments
            .iter()
            .fold(approx_tokens(content), |tokens, attachment| {
                tokens.saturating_add(attachment_approx_tokens(attachment.data.len() as u64))
            }),
    }
}

fn user_content_approx_tokens(content: &UserContent) -> u64 {
    match content {
        UserContent::Text(text) => approx_tokens(text),
        UserContent::Parts(parts) => parts.iter().fold(0u64, |tokens, part| {
            tokens.saturating_add(match part {
                ContentPart::Text { text } => approx_tokens(text),
                ContentPart::Attachment { attachment } => {
                    attachment_approx_tokens(attachment.data.len() as u64)
                }
            })
        }),
    }
}

pub(crate) fn attachment_approx_tokens(bytes: u64) -> u64 {
    // Media tokenization is provider- and model-specific. Charge a bounded,
    // nonzero amount based on compressed bytes until a provider reports the
    // actual request total.
    bytes.div_ceil(256).clamp(1_024, 16_384)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NativeReplay {
    pub provider_id: String,
    pub endpoint: String,
    pub model: String,
    pub payload: NativeReplayPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ReplayOrigin {
    pub api: String,
    pub provider_id: String,
    pub endpoint: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "api", content = "data", rename_all = "snake_case")]
pub enum NativeReplayPayload {
    ChatReasoning(String),
    Chat(Box<crate::chat_completions::ChatReplay>),
    ResponsesOutput(Vec<Value>),
    AnthropicContent(Vec<Value>),
}

impl NativeReplayPayload {
    pub(crate) fn api(&self) -> ModelApi {
        match self {
            NativeReplayPayload::ChatReasoning(_) | NativeReplayPayload::Chat(_) => {
                ModelApi::ChatCompletions
            }
            NativeReplayPayload::ResponsesOutput(_) => ModelApi::Responses,
            NativeReplayPayload::AnthropicContent(_) => ModelApi::AnthropicMessages,
        }
    }
}

impl NativeReplay {
    pub(crate) fn api(&self) -> ModelApi {
        self.payload.api()
    }

    fn origin(&self) -> ReplayOrigin {
        ReplayOrigin {
            api: self.api().name().to_string(),
            provider_id: self.provider_id.clone(),
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
        }
    }
}

fn filter_native_replay(
    messages: &[Message],
    mut keep: impl FnMut(&NativeReplay) -> bool,
) -> Vec<Message> {
    let mut messages = messages.to_vec();
    for message in &mut messages {
        if let Message::Assistant { native_replay, .. } = message
            && native_replay.as_ref().is_some_and(|native| !keep(native))
        {
            *native_replay = None;
        }
    }
    messages
}

pub fn filter_native_replay_for_config(
    messages: &[Message],
    config: &Config,
    target: &ResolvedModelRef,
    target_api: ModelApi,
) -> Vec<Message> {
    filter_native_replay(messages, |native| {
        native_replay_compatible_for_config(native, config, target, target_api)
    })
}

pub fn estimate_messages_tokens(
    messages: &[Message],
    config: &Config,
    target: &ResolvedModelRef,
    target_api: ModelApi,
) -> u64 {
    messages
        .iter()
        .map(|message| {
            let keep_native = match message {
                Message::Assistant {
                    native_replay: Some(native),
                    ..
                } => native_replay_compatible_for_config(native, config, target, target_api),
                _ => true,
            };
            message_approx_tokens(message, keep_native)
        })
        .sum()
}

pub(crate) fn native_replay_compatible_for_config(
    native: &NativeReplay,
    config: &Config,
    target: &ResolvedModelRef,
    target_api: ModelApi,
) -> bool {
    if native.api() != target_api {
        return false;
    }
    config.replay_key(&native.provider_id, &native.model)
        == config.replay_key(&target.provider_id, &target.model_id)
}

pub fn filter_native_replay_for_origins(
    messages: &[Message],
    target_api: ModelApi,
    origins: &[ReplayOrigin],
) -> Vec<Message> {
    filter_native_replay(messages, |native| {
        native.api() == target_api && origins.contains(&native.origin())
    })
}

pub fn native_replay_origins(messages: &[Message]) -> Vec<ReplayOrigin> {
    let mut origins = Vec::new();
    for message in messages {
        if let Message::Assistant {
            native_replay: Some(native),
            ..
        } = message
        {
            let origin = native.origin();
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
    }
    origins
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelApi {
    ChatCompletions,
    Responses,
    AnthropicMessages,
}

impl ModelApi {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            #[cfg(test)]
            "test" => Some(Self::ChatCompletions),
            "chat_completions" => Some(Self::ChatCompletions),
            "responses" => Some(Self::Responses),
            "anthropic_messages" => Some(Self::AnthropicMessages),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "responses",
            Self::AnthropicMessages => "anthropic_messages",
        }
    }

    // Bump when the wire format or tool schema changes so old token counts aren't reused.
    pub fn request_format(self) -> &'static str {
        match self {
            Self::ChatCompletions => "openai.chat_completions.v6",
            Self::Responses => "openai.responses.v5",
            Self::AnthropicMessages => "anthropic.messages.v4",
        }
    }
}

#[derive(Debug)]
pub struct Request {
    pub model: ResolvedModelRef,
    pub cache_key: Option<String>,
    pub messages: Vec<Message>,
}

impl Request {
    pub fn json(&self, api: ModelApi) -> Result<Value, ProviderError> {
        let description = crate::bash::description();
        let parameters = crate::bash::parameters_schema();
        let function = || {
            serde_json::json!({
                "name": "bash", "description": description, "parameters": parameters, "strict": false,
            })
        };
        let mut body = match api {
            ModelApi::ChatCompletions => {
                let tool = serde_json::json!({"type":"function", "function":function()});
                crate::chat_completions::build_request_body(self, &[tool])
            }
            ModelApi::Responses => {
                let mut tool = function();
                tool["type"] = "function".into();
                crate::responses::build_request_body(self, &[tool])
            }
            ModelApi::AnthropicMessages => {
                let tool = serde_json::json!({
                    "name": "bash", "description": description, "input_schema": parameters,
                });
                crate::anthropic::build_request_body(self, &[tool])?
            }
        };
        if api != ModelApi::AnthropicMessages
            && let Some(key) = &self.cache_key
        {
            body["prompt_cache_key"] = key.clone().into();
        }
        if let Some(tier) = &self.model.processing {
            body["service_tier"] = Value::String(tier.clone());
        }
        Ok(body)
    }
}

/// Bound the connect phase so a dead host fails fast instead of hanging the turn.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum gap between stream bytes. This is an inter-chunk idle bound, not a
/// total-turn bound; models may legitimately reason for a long time.
const DEFAULT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_mins(10);

pub struct HttpProvider {
    client: Client,
    pub(crate) endpoint: String,
    request_url: String,
    api: ModelApi,
    api_key: Option<String>,
    pub(crate) idle_timeout: Duration,
}

struct ParsedEndpoint {
    endpoint: String,
    request_url: String,
    api: ModelApi,
    unix_socket: Option<PathBuf>,
}

pub(crate) enum SseEvent {
    Data(String),
    Tick,
}

// Keep canonical JSON sorted for request verification. Only the tool schema on
// the wire hints that the model should generate preview metadata first.
struct WireJson<'a>(&'a str, &'a Value);

impl Serialize for WireJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match (self.0, self.1) {
            ("tools", Value::Array(tools)) => {
                serializer.collect_seq(tools.iter().map(|tool| WireJson("tool", tool)))
            }
            (
                "request" | "tool" | "function" | "parameters" | "input_schema",
                Value::Object(fields),
            ) => serializer.collect_map(
                fields
                    .iter()
                    .map(|(key, value)| (key, WireJson(key, value))),
            ),
            ("properties", Value::Object(fields)) => {
                let mut properties: Vec<_> = fields.iter().collect();
                properties.sort_by_key(|(name, _)| match name.as_str() {
                    "title" => 0,
                    "risk" => 1,
                    _ => 2,
                });
                serializer.collect_map(properties)
            }
            (_, value) => value.serialize(serializer),
        }
    }
}

impl HttpProvider {
    pub fn new(endpoint: String, api_key: Option<String>) -> anyhow::Result<Self> {
        let parsed = parse_endpoint(&endpoint)?;
        let mut client = Client::builder()
            .user_agent(concat!("mu/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT);
        if let Some(socket) = parsed.unix_socket.as_ref() {
            client = client.unix_socket(socket.as_path());
        }
        let client = client.build()?;
        Ok(Self {
            client,
            endpoint: parsed.endpoint,
            request_url: parsed.request_url,
            api: parsed.api,
            api_key,
            idle_timeout: DEFAULT_STREAM_IDLE_TIMEOUT,
        })
    }

    pub(crate) async fn stream_sse(
        &self,
        body: &Value,
        on_sse: &mut dyn FnMut(SseEvent) -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        let response = self
            .post_request(body)
            .send()
            .await
            .map_err(|error| ProviderError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(
                response.headers().get(reqwest::header::RETRY_AFTER),
                SystemTime::now(),
            );
            let body = response.text().await.unwrap_or_default();
            return Err(classify_http_error(status, body, retry_after));
        }

        let mut response = response;
        let mut buffer = Vec::new();
        let mut last_activity = std::time::Instant::now();
        let mut tick = time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            let chunk = tokio::select! {
                chunk = response.chunk() => {
                    last_activity = std::time::Instant::now();
                    chunk.map_err(|error| ProviderError::Transport(error.to_string()))?
                }
                _ = tick.tick() => {
                    if last_activity.elapsed() > self.idle_timeout {
                        return Err(ProviderError::Transport(format!(
                            "stream idle for over {}s", self.idle_timeout.as_secs()
                        )));
                    }
                    on_sse(SseEvent::Tick)?;
                    continue;
                }
            };
            let Some(chunk) = chunk else { break };
            consume_sse_events(&mut buffer, &chunk, on_sse)?;
        }
        // Flush a final event even if the gateway omitted its blank line.
        consume_sse_events(&mut buffer, b"\n\n", on_sse)
    }

    fn post_request(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(&self.request_url)
            .json(&WireJson("request", body));
        if let Some(key) = &self.api_key {
            request = match self.api {
                ModelApi::AnthropicMessages => request.header("x-api-key", key),
                ModelApi::ChatCompletions | ModelApi::Responses => request.bearer_auth(key),
            };
        }
        if self.api == ModelApi::AnthropicMessages {
            request = request.header("anthropic-version", "2023-06-01");
        }
        request
    }
}

fn parse_endpoint(endpoint: &str) -> anyhow::Result<ParsedEndpoint> {
    if let Some(rest) = endpoint.strip_prefix("http+unix://") {
        return parse_http_unix_endpoint(endpoint, rest);
    }

    let url = normalized_url(endpoint, endpoint)?;
    if !matches!(url.scheme(), "http" | "https") {
        anyhow::bail!(
            "unsupported provider endpoint protocol `{}`; only HTTP(S) endpoints are supported",
            url.scheme()
        );
    }
    let api = classify_endpoint_path(endpoint, url.path())?;
    let endpoint = url.to_string();
    Ok(ParsedEndpoint {
        request_url: endpoint.clone(),
        endpoint,
        api,
        unix_socket: None,
    })
}

fn parse_http_unix_endpoint(endpoint: &str, rest: &str) -> anyhow::Result<ParsedEndpoint> {
    let (encoded_socket, request_path) = rest.split_once('/').ok_or_else(|| {
        anyhow::anyhow!("invalid provider endpoint `{endpoint}`: http+unix requires a request path")
    })?;
    if encoded_socket.is_empty() || !valid_encoded_socket(encoded_socket) {
        anyhow::bail!(
            "invalid provider endpoint `{endpoint}`: socket path must be percent-encoded"
        );
    }
    let socket = percent_decode_str(encoded_socket)
        .decode_utf8()
        .map_err(|error| {
            anyhow::anyhow!(
                "invalid provider endpoint `{endpoint}`: socket path is not UTF-8: {error}"
            )
        })?
        .into_owned();
    if socket.contains('\0') || !std::path::Path::new(&socket).is_absolute() {
        anyhow::bail!(
            "invalid provider endpoint `{endpoint}`: socket path must decode to an absolute path"
        );
    }

    let request_url = normalized_url(&format!("http://localhost/{request_path}"), endpoint)?;
    let api = classify_endpoint_path(endpoint, request_url.path())?;
    let suffix = request_url.as_str().trim_prefix("http://localhost");
    Ok(ParsedEndpoint {
        endpoint: format!("http+unix://{encoded_socket}{suffix}"),
        request_url: request_url.to_string(),
        api,
        unix_socket: Some(PathBuf::from(socket)),
    })
}

fn valid_encoded_socket(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') => {
                index += 1;
            }
            b'%' if bytes
                .get(index + 1..index + 3)
                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit)) =>
            {
                index += 3;
            }
            _ => return false,
        }
    }
    true
}

fn normalized_url(url: &str, endpoint: &str) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(url)
        .map_err(|error| anyhow::anyhow!("invalid provider endpoint `{endpoint}`: {error}"))?;
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    Ok(url)
}

fn classify_endpoint_path(endpoint: &str, path: &str) -> anyhow::Result<ModelApi> {
    if path.ends_with("/chat/completions") {
        Ok(ModelApi::ChatCompletions)
    } else if path.ends_with("/responses") {
        Ok(ModelApi::Responses)
    } else if path.ends_with("/messages") {
        Ok(ModelApi::AnthropicMessages)
    } else {
        anyhow::bail!(
            "unsupported provider endpoint `{endpoint}`; path must end in `/chat/completions`, `/responses`, or `/messages`"
        )
    }
}

fn consume_sse_events(
    buffer: &mut Vec<u8>,
    chunk: &[u8],
    on_sse: &mut dyn FnMut(SseEvent) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    // Frame bytes before decoding: a chunk can end inside a UTF-8 character.
    for line in chunk.split_inclusive(|&byte| byte == b'\n') {
        buffer.extend_from_slice(line);
        if !buffer.ends_with(b"\n\n") && !buffer.ends_with(b"\n\r\n") {
            continue;
        }
        let data = String::from_utf8_lossy(buffer)
            .lines()
            .filter_map(|line| line.trim().strip_prefix("data:"))
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        buffer.clear();
        if !data.is_empty() {
            on_sse(SseEvent::Data(data))?;
        }
    }
    Ok(())
}

pub fn classify_endpoint(endpoint: &str) -> anyhow::Result<ModelApi> {
    Ok(parse_endpoint(endpoint)?.api)
}

#[derive(Debug, Clone, PartialEq)]
pub enum UserContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl UserContent {
    #[cfg(test)]
    pub fn text(&self) -> String {
        match self {
            UserContent::Text(text) => text.clone(),
            UserContent::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text, .. } => Some(text.as_str()),
                    ContentPart::Attachment { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

impl From<String> for UserContent {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for UserContent {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ContentPart {
    Text { text: String },
    Attachment { attachment: Attachment },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub media_type: String,
    pub data: Arc<[u8]>,
}

impl Attachment {
    pub fn is_audio(&self) -> bool {
        self.media_type.starts_with("audio/")
    }

    pub fn data_url(&self) -> String {
        let mut url = format!("data:{};base64,", self.media_type);
        append_base64(&mut url, &self.data);
        url
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub arguments: String,
}

// MapAccess exposes duplicate keys before Value deserialization collapses them.
struct UniqueToolArguments(Value);

impl<'de> Deserialize<'de> for UniqueToolArguments {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct UniqueToolArgumentsVisitor;

        impl<'de> Visitor<'de> for UniqueToolArgumentsVisitor {
            type Value = UniqueToolArguments;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object with unique keys")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut object = serde_json::Map::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    if object.contains_key(&key) {
                        return Err(A::Error::custom(format!("duplicate key `{key}`")));
                    }
                    object.insert(key, value);
                }
                Ok(UniqueToolArguments(Value::Object(object)))
            }
        }

        deserializer.deserialize_map(UniqueToolArgumentsVisitor)
    }
}

pub(crate) fn parse_completed_tool_arguments(arguments: &str) -> Result<Value, ProviderError> {
    let arguments = if arguments.trim().is_empty() {
        "{}"
    } else {
        arguments
    };
    serde_json::from_str::<UniqueToolArguments>(arguments)
        .map(|arguments| arguments.0)
        .map_err(|error| {
            ProviderError::Protocol(format!("invalid completed tool arguments: {error}"))
        })
}

pub(crate) fn validate_completed_tool_arguments(arguments: &str) -> Result<String, ProviderError> {
    parse_completed_tool_arguments(arguments)?;
    Ok(if arguments.trim().is_empty() {
        "{}".into()
    } else {
        arguments.into()
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub cache_read_input_tokens: u64,
    /// `None` means the provider did not report cache-write usage.
    pub cache_write_input_tokens: Option<u64>,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
}

impl Usage {
    pub fn context_total(&self) -> Option<u64> {
        let component_total = self.input_tokens.saturating_add(self.output_tokens);
        if self.total_tokens == 0 {
            return (component_total > 0).then_some(component_total);
        }
        (self.total_tokens >= component_total).then_some(self.total_tokens)
    }

    pub fn visible_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_sub(self.cache_read_input_tokens)
            .saturating_sub(self.cache_write_input_tokens.unwrap_or(0))
    }

    pub fn visible_output_tokens(&self) -> u64 {
        self.output_tokens
    }
}

#[derive(Debug, Clone)]
pub struct StreamResult {
    pub message: Message,
    pub finish_reason: FinishReason,
    pub usage: Option<Usage>,
    pub native_response: Option<Value>,
}

pub fn reported_service_tier(response: Option<&Value>) -> Option<&str> {
    let response = response?;
    response
        .get("service_tier")
        .and_then(Value::as_str)
        .or_else(|| {
            response
                .pointer("/usage/service_tier")
                .and_then(Value::as_str)
        })
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningStart(ReasoningVisibility),
    ReasoningDelta(String),
    ReasoningSummaryDelta {
        part_index: usize,
        text: String,
    },
    ReasoningEnd,
    ToolCallDelta(ToolCallDelta),
    /// Audit-only response rejected before semantic projection.
    FailedResponse {
        response: Value,
        usage: Option<Usage>,
    },
    Tick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningVisibility {
    StreamedTrace,
    Opaque,
}

#[derive(Debug, Clone, Default)]
pub struct ToolCallDelta {
    pub index: usize,
    pub arguments_delta: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Resume,
    Refusal(String),
    Incomplete(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    ContextLength {
        detail: String,
    },
    RequestTooLarge {
        status: Option<u16>,
        detail: String,
    },
    UnsupportedInput {
        status: Option<u16>,
        code: String,
        detail: String,
    },
    ModelUnavailable {
        detail: String,
    },
    AuthFailed {
        detail: String,
    },
    Overloaded {
        status: Option<u16>,
        retry_after: Option<Duration>,
        detail: String,
    },
    RateLimit {
        retry_after: Option<Duration>,
        detail: String,
    },
    BadRequestPermanent {
        status: Option<u16>,
        detail: String,
    },
    Refusal {
        detail: String,
    },
    Incomplete {
        reason: String,
    },
    Transport(String),
    Protocol(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderDisposition {
    ContextRecovery,
    Advance,
    Retry,
    Fail,
}

impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(status) = self.status() {
            write!(formatter, "HTTP {status}: ")?;
        }
        match self {
            Self::ContextLength { detail } => {
                write!(formatter, "context length exceeded: {detail}")
            }
            Self::Refusal { detail } => write!(formatter, "provider refusal: {detail}"),
            Self::Incomplete { reason } => write!(
                formatter,
                "provider returned an incomplete response: {reason}"
            ),
            Self::Transport(message) => write!(formatter, "transport error: {message}"),
            Self::Protocol(message) => write!(formatter, "protocol error: {message}"),
            Self::RequestTooLarge { detail, .. }
            | Self::UnsupportedInput { detail, .. }
            | Self::BadRequestPermanent { detail, .. }
            | Self::ModelUnavailable { detail }
            | Self::AuthFailed { detail }
            | Self::Overloaded { detail, .. }
            | Self::RateLimit { detail, .. } => formatter.write_str(detail),
        }?;
        if let Some(delay) = self.retry_after() {
            write!(formatter, " (Retry-After: {}s)", delay.as_secs())?;
        }
        Ok(())
    }
}

impl std::error::Error for ProviderError {}

impl ProviderError {
    pub fn class(&self) -> &'static str {
        match self {
            Self::ContextLength { .. } => "context_length",
            Self::RequestTooLarge { .. } => "request_too_large",
            Self::UnsupportedInput { .. } => "unsupported_input",
            Self::ModelUnavailable { .. } => "unavailable",
            Self::AuthFailed { .. } => "auth",
            Self::Overloaded { .. } => "overloaded",
            Self::RateLimit { .. } => "rate_limit",
            Self::BadRequestPermanent { .. } => "bad_request",
            Self::Refusal { .. } => "refusal",
            Self::Incomplete { .. } => "incomplete",
            Self::Transport(_) => "transport",
            Self::Protocol(_) => "protocol",
        }
    }

    pub fn disposition(&self) -> ProviderDisposition {
        match self {
            Self::ContextLength { .. } | Self::RequestTooLarge { .. } => {
                ProviderDisposition::ContextRecovery
            }
            Self::ModelUnavailable { .. }
            | Self::AuthFailed { .. }
            | Self::UnsupportedInput { .. } => ProviderDisposition::Advance,
            Self::Overloaded { .. } | Self::RateLimit { .. } | Self::Transport(_) => {
                ProviderDisposition::Retry
            }
            Self::BadRequestPermanent { .. }
            | Self::Refusal { .. }
            | Self::Incomplete { .. }
            | Self::Protocol(_) => ProviderDisposition::Fail,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Overloaded { retry_after, .. } | Self::RateLimit { retry_after, .. } => {
                *retry_after
            }
            _ => None,
        }
    }

    pub fn diagnostic(&self) -> Value {
        let mut diagnostic = match self {
            Self::UnsupportedInput { code, detail, .. } => {
                serde_json::json!({"code": code, "message": detail})
            }
            _ => serde_json::json!({"message": self.to_string()}),
        };
        if let Some(status) = self.status() {
            diagnostic["status"] = Value::from(status);
        }
        if let Some(retry_after) = self.retry_after() {
            diagnostic["retry_after_ms"] =
                Value::from(u64::try_from(retry_after.as_millis()).unwrap_or(u64::MAX));
        }
        diagnostic
    }

    fn status(&self) -> Option<u16> {
        match self {
            Self::RequestTooLarge { status, .. }
            | Self::UnsupportedInput { status, .. }
            | Self::Overloaded { status, .. }
            | Self::BadRequestPermanent { status, .. } => *status,
            Self::RateLimit { .. } => Some(429),
            _ => None,
        }
    }
}

#[async_trait(?Send)]
pub trait Provider: Send + Sync {
    fn endpoint(&self) -> &str {
        ""
    }

    fn api(&self) -> ModelApi {
        ModelApi::ChatCompletions
    }

    async fn stream(
        &self,
        request: &Request,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
    ) -> Result<StreamResult, ProviderError>;
}

#[async_trait(?Send)]
impl Provider for HttpProvider {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn api(&self) -> ModelApi {
        self.api
    }

    async fn stream(
        &self,
        request: &Request,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
    ) -> Result<StreamResult, ProviderError> {
        match self.api {
            ModelApi::ChatCompletions => {
                crate::chat_completions::stream(self, request, on_event).await
            }
            ModelApi::Responses => crate::responses::stream(self, request, on_event).await,
            ModelApi::AnthropicMessages => crate::anthropic::stream(self, request, on_event).await,
        }
    }
}

pub fn approx_tokens(s: &str) -> u64 {
    (s.len() as u64).div_ceil(4)
}

pub fn build_provider(
    config: &Config,
    model: &ResolvedModelRef,
) -> anyhow::Result<Box<dyn Provider>> {
    let provider = config.route(model)?;
    let api_key = config.api_key(model, provider)?;
    Ok(Box::new(HttpProvider::new(
        provider.endpoint.clone(),
        api_key,
    )?))
}

pub const MAX_PROVIDER_RETRY_AFTER: Duration = Duration::from_secs(60);

pub fn provider_retry_limit(model: &ResolvedModelChoice) -> u32 {
    if model.is_floating() { 3 } else { 5 }
}

pub fn provider_retry_delay(retry_ordinal: u32) -> Duration {
    Duration::from_secs(match retry_ordinal {
        0 | 1 => 1,
        2 => 2,
        _ => 4,
    })
}

pub fn effective_retry_delay(error: &ProviderError, retry_ordinal: u32) -> Duration {
    provider_retry_delay(retry_ordinal).max(error.retry_after().unwrap_or_default())
}

pub(crate) fn classify_http_error(
    status: u16,
    body: String,
    retry_after: Option<Duration>,
) -> ProviderError {
    let parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
    let error = parsed.get("error").unwrap_or(&parsed);
    classify_provider_error(Some(status), error, &body, retry_after)
}

pub(crate) fn classify_stream_error(error: &Value) -> ProviderError {
    let error = error
        .get("error")
        .filter(|nested| nested.is_object())
        .unwrap_or(error);
    let raw = error.to_string();
    let message = error["message"].as_str().unwrap_or(&raw);
    let status = embedded_status(error).or_else(|| bracketed_status(message));
    classify_provider_error(status, error, &raw, None)
}

fn classify_provider_error(
    status: Option<u16>,
    error: &Value,
    raw: &str,
    retry_after: Option<Duration>,
) -> ProviderError {
    let code = error["code"].as_str().unwrap_or("");
    let error_type = error["type"].as_str().unwrap_or("");
    let message = error["message"].as_str().unwrap_or(raw).trim();
    let detail = if message.is_empty() {
        raw.trim()
    } else {
        message
    }
    .to_owned();
    let code_is = |expected: &str| {
        code.eq_ignore_ascii_case(expected) || error_type.eq_ignore_ascii_case(expected)
    };

    if status == Some(413) || code_is("request_too_large") {
        return ProviderError::RequestTooLarge { status, detail };
    }
    if let Some(nested) = nested_gateway_error(error) {
        let nested_status = embedded_status(&nested).or(status);
        return classify_provider_error(
            nested_status,
            nested.get("error").unwrap_or(&nested),
            &nested.to_string(),
            retry_after,
        );
    }

    if code_is("context_length_exceeded") || code_is("string_above_max_length") {
        return ProviderError::ContextLength { detail };
    }
    // The provider's suggestion to use an API key is not an authentication failure.
    if code == "subscription_sharing_unsupported_capability"
        && error["param"].as_str().is_none_or(|p| p == "input")
    {
        return ProviderError::UnsupportedInput {
            status,
            code: code.into(),
            detail,
        };
    }
    if code_is("model_not_found") || code_is("not_found_error") || code_is("Router.Unavailable") {
        return ProviderError::ModelUnavailable { detail };
    }
    if code_is("authentication_error") || code_is("invalid_api_key") || code_is("permission_error")
    {
        return ProviderError::AuthFailed { detail };
    }
    if code_is("rate_limit_exceeded") || code_is("rate_limit_error") {
        return ProviderError::RateLimit {
            retry_after,
            detail,
        };
    }
    if code_is("stream_read_error") || code_is("upstream_error") {
        return ProviderError::Transport(detail);
    }
    if code_is("server_error") || code_is("overloaded_error") {
        return ProviderError::Overloaded {
            status,
            retry_after,
            detail,
        };
    }

    let lower = message.to_ascii_lowercase();
    let mentions = |markers: &[&str]| markers.iter().any(|marker| lower.contains(marker));
    let auth = mentions(&[
        "authentication",
        "authorization",
        "api key",
        "api-key",
        "access denied",
        "permission",
    ]);
    match status {
        Some(401) => return ProviderError::AuthFailed { detail },
        Some(404) => return ProviderError::ModelUnavailable { detail },
        Some(403) if auth || mentions(&["model access", "model_not_found"]) => {
            return ProviderError::AuthFailed { detail };
        }
        Some(429) => {
            return ProviderError::RateLimit {
                retry_after,
                detail,
            };
        }
        _ => {}
    }

    if status.is_none_or(|s| (400..500).contains(&s))
        && (lower.contains("range of input length")
            || (mentions(&["context", "prompt", "input length"])
                && mentions(&["overflow", "exceed", "above max", "maximum", "too long"])))
    {
        return ProviderError::ContextLength { detail };
    }
    if mentions(&["rate limit", "tokens per min"])
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "tpm")
    {
        return ProviderError::RateLimit {
            retry_after,
            detail,
        };
    }
    if lower.contains("no available channel") {
        return ProviderError::ModelUnavailable { detail };
    }
    if auth {
        return ProviderError::AuthFailed { detail };
    }
    if matches!(status, Some(408 | 425 | 500..=599))
        || mentions(&["queue is full", "cpu overloaded", "bad gateway"])
        || (mentions(&["try again later", "retry later"])
            && mentions(&[
                "server", "service", "upstream", "temporar", "overload", "capacity",
            ]))
    {
        ProviderError::Overloaded {
            status,
            retry_after,
            detail,
        }
    } else {
        ProviderError::BadRequestPermanent { status, detail }
    }
}

fn nested_gateway_error(error: &Value) -> Option<Value> {
    let raw = error
        .pointer("/metadata/raw")
        .or_else(|| error.pointer("/error/metadata/raw"))?
        .as_str()?;
    serde_json::from_str(raw).ok()
}

fn embedded_status(error: &Value) -> Option<u16> {
    ["status", "status_code", "http_status"]
        .into_iter()
        .find_map(|key| {
            error
                .get(key)
                .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
                .and_then(|status| u16::try_from(status).ok())
                .filter(|status| (100..=599).contains(status))
        })
}

fn bracketed_status(message: &str) -> Option<u16> {
    let bytes = message.as_bytes();
    bytes.windows(5).find_map(|window| {
        (window[0] == b'[' && window[4] == b']' && window[1..4].iter().all(u8::is_ascii_digit))
            .then(|| std::str::from_utf8(&window[1..4]).ok()?.parse().ok())
            .flatten()
    })
}

fn parse_retry_after(
    value: Option<&reqwest::header::HeaderValue>,
    now: SystemTime,
) -> Option<Duration> {
    let value = value?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let timestamp = DateTime::parse_from_rfc2822(value)
        .map(|date| date.timestamp())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(value, "%A, %d-%b-%y %H:%M:%S GMT")
                .map(|date| date.and_utc().timestamp())
        })
        .or_else(|_| {
            NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y")
                .map(|date| date.and_utc().timestamp())
        })
        .ok()?;
    let timestamp = u64::try_from(timestamp).ok()?;
    let target = UNIX_EPOCH.checked_add(Duration::from_secs(timestamp))?;
    Some(target.duration_since(now).unwrap_or_default())
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    append_base64(&mut out, bytes);
    out
}

fn append_base64(out: &mut String, bytes: &[u8]) {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    out.reserve(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0b0000_0011) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0b0000_1111) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0b0011_1111) as usize] as char);
        } else {
            out.push('=');
        }
    }
}

#[cfg(test)]
pub(crate) fn test_request(effort: Option<&str>, messages: Vec<Message>) -> Request {
    Request {
        model: ResolvedModelRef {
            canonical: match effort {
                Some(level) => format!("test/gpt-test:{level}"),
                None => "test/gpt-test".into(),
            },
            provider_id: "test".into(),
            model_id: "gpt-test".into(),
            effort: effort.map(str::to_owned),
            processing: None,
        },
        cache_key: None,
        messages,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frames_sse_payloads_across_partial_and_mixed_boundaries() {
        let mut buffer = Vec::new();
        let mut payloads = Vec::new();
        let chunks: [(&[u8], &[&str]); 5] = [
            (b": keepalive\n\nevent: delta\r\ndata: first\r", &[]),
            (b"\ndata: second\r\n\r", &[]),
            (b"\nid: 1\ndata: caf\xc3", &["first\nsecond"]),
            (b"\xa9\n\ndata: [DO", &["first\nsecond", "café"]),
            (b"NE]\n\r\n", &["first\nsecond", "café", "[DONE]"]),
        ];
        for (chunk, expected) in chunks {
            consume_sse_events(&mut buffer, chunk, &mut |event| {
                let SseEvent::Data(data) = event else {
                    panic!("framing emitted a tick");
                };
                payloads.push(data);
                Ok(())
            })
            .unwrap();
            assert_eq!(payloads, expected);
        }
        assert!(buffer.is_empty());
    }

    #[test]
    fn assistant_constructor_uses_chat_canonical_order() {
        let calls = ["first", "second"].map(|id| ToolCall {
            id: id.into(),
            arguments: "{}".into(),
        });
        let Message::Assistant { items, .. } = Message::assistant(
            Some("text".into()),
            Some(String::new()),
            Some(calls.to_vec()),
            None,
        ) else {
            unreachable!()
        };
        let [first, second] = calls;
        assert_eq!(
            items,
            [
                AssistantItem::Reasoning {
                    text: Some(String::new())
                },
                AssistantItem::Text {
                    text: "text".into()
                },
                AssistantItem::BashCall(first),
                AssistantItem::BashCall(second),
            ]
        );
    }

    fn replay_config(source_key: Option<&str>, target_key: Option<&str>) -> Config {
        Config {
            providers: serde_json::from_value(json!({
                "source": {"models": {"source-model": {"replay_key": source_key}}},
                "target": {"models": {"target-model": {"replay_key": target_key}}}
            }))
            .unwrap(),
            ..Config::default()
        }
    }

    fn replay_message(payload: NativeReplayPayload) -> Message {
        Message::assistant(
            Some("semantic".into()),
            None,
            None,
            Some(NativeReplay {
                provider_id: "source".into(),
                endpoint: "https://source.test/v1/chat/completions".into(),
                model: "source-model".into(),
                payload,
            }),
        )
    }

    fn target_model() -> ResolvedModelRef {
        ResolvedModelRef {
            canonical: "target/target-model".into(),
            provider_id: "target".into(),
            model_id: "target-model".into(),
            effort: None,
            processing: None,
        }
    }

    #[test]
    fn replay_filter_and_token_estimate_agree_on_api_and_key() {
        let native = vec![json!({"type":"reasoning", "encrypted_content":"opaque"})];
        let response_tokens = approx_tokens(&serde_json::to_string(&native).unwrap());
        let chat = serde_json::from_value(json!({
            "api":"chat", "data": {"reasoning":"display mirror", "reasoning_details":[
                {"type":"reasoning.summary","summary":"summary"},
                {"type":"reasoning.encrypted","data":"not plaintext tokens"}
            ], "reasoning_opaque":"opaque state"}
        }))
        .unwrap();
        let semantic = approx_tokens("semantic");
        let target = target_model();
        let shared = replay_config(Some("shared"), Some("shared"));
        let different = replay_config(Some("shared"), Some("replacement"));
        let default_keys = replay_config(None, None);
        for (payload, tokens) in [
            (
                NativeReplayPayload::ResponsesOutput(native),
                response_tokens,
            ),
            (chat, semantic + approx_tokens("summary")),
            (
                NativeReplayPayload::ChatReasoning("trace".into()),
                semantic + approx_tokens("trace"),
            ),
        ] {
            let api = payload.api();
            let messages = [replay_message(payload)];
            assert_eq!(messages[0].approx_tokens(), tokens);
            for (config, target_api, keep) in [
                (&default_keys, api, false),
                (&different, api, false),
                (&shared, ModelApi::AnthropicMessages, false),
                (&shared, api, true),
            ] {
                let filtered =
                    filter_native_replay_for_config(&messages, config, &target, target_api);
                assert_eq!(!native_replay_origins(&filtered).is_empty(), keep);
                assert_eq!(filtered[0].assistant_text().as_deref(), Some("semantic"));
                assert_eq!(
                    estimate_messages_tokens(&messages, config, &target, target_api),
                    if keep { tokens } else { semantic }
                );
            }
        }
    }

    #[test]
    fn context_total_rejects_missing_or_inconsistent_usage() {
        assert_eq!(Usage::default().context_total(), None);
        let mut usage = Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Usage::default()
        };
        for (total, expected) in [(0, Some(15)), (14, None), (15, Some(15))] {
            usage.total_tokens = total;
            assert_eq!(usage.context_total(), expected);
        }
    }

    #[test]
    fn classifies_only_supported_endpoint_paths() {
        assert_eq!(
            classify_endpoint("https://gateway.test/v1/chat/completions?route=a").unwrap(),
            ModelApi::ChatCompletions
        );
        assert_eq!(
            classify_endpoint("https://gateway.test/custom/responses/").unwrap(),
            ModelApi::Responses
        );
        assert_eq!(
            classify_endpoint("https://gateway.test/v1/messages?route=a").unwrap(),
            ModelApi::AnthropicMessages
        );
        assert_eq!(
            classify_endpoint("http+unix://%2Frun%2Fprovider.sock/v1/responses?route=a").unwrap(),
            ModelApi::Responses
        );
        for endpoint in [
            "https://gateway.test/v1",
            "https://gateway.test/v1/Responses",
            "https://gateway.test/v1/message",
            "https://gateway.test/v1/chat/completions/extra",
            "ftp://gateway.test/v1/chat/completions",
            "file:///tmp/chat/completions",
        ] {
            assert!(classify_endpoint(endpoint).is_err(), "accepted {endpoint}");
        }
    }

    #[test]
    fn parses_http_unix_endpoint() {
        use std::path::Path;

        let endpoint = "http+unix://%2Frun%2Fprovider.sock/v1/responses/?route=a";
        let parsed = parse_endpoint(endpoint).unwrap();

        assert_eq!(
            parsed.endpoint,
            "http+unix://%2Frun%2Fprovider.sock/v1/responses?route=a"
        );
        assert_eq!(parsed.request_url, "http://localhost/v1/responses?route=a");
        assert_eq!(
            parsed.unix_socket.as_deref(),
            Some(Path::new("/run/provider.sock"))
        );

        for endpoint in [
            "http+unix://%2Frun%2Fprovider.sock",
            "http+unix://run%2Fprovider.sock/v1/responses",
            "http+unix://%2Grun%2Fprovider.sock/v1/responses",
        ] {
            assert!(parse_endpoint(endpoint).is_err(), "accepted {endpoint}");
        }
    }

    #[test]
    fn anthropic_requests_use_native_headers_without_bearer_auth() {
        let provider = HttpProvider::new(
            "https://api.anthropic.test/v1/messages".into(),
            Some("test-key".into()),
        )
        .unwrap();
        let request = provider
            .post_request(&serde_json::json!({ "model": "claude-test" }))
            .build()
            .unwrap();

        assert_eq!(request.headers()["x-api-key"], "test-key");
        assert_eq!(request.headers()["anthropic-version"], "2023-06-01");
        assert!(request.headers().get("authorization").is_none());
    }

    #[test]
    fn http_and_stream_errors_share_semantic_classification() {
        use ProviderDisposition::*;
        let cases = [
            (
                400,
                json!({"type":"request_too_large"}),
                "request_too_large",
                ContextRecovery,
            ),
            (
                502,
                json!({"metadata": {"raw": r#"{"status":413,"error":{"message":"payload too large"}}"#}}),
                "request_too_large",
                ContextRecovery,
            ),
            (
                429,
                json!({"code":"rate_limit_exceeded"}),
                "rate_limit",
                Retry,
            ),
            (
                400,
                json!({"code":"invalid_request_error", "message":"tool schema has too many tokens"}),
                "bad_request",
                Fail,
            ),
            (
                400,
                json!({"message":"input must be within the range of input length [1, 32768]"}),
                "context_length",
                ContextRecovery,
            ),
            (
                404,
                json!({"code":"model_not_found"}),
                "unavailable",
                Advance,
            ),
            (
                503,
                json!({"type":"server_error", "message":"[503] queue is full"}),
                "overloaded",
                Retry,
            ),
            (
                502,
                json!({"code":"stream_read_error", "type":"upstream_error"}),
                "transport",
                Retry,
            ),
            (
                400,
                json!({"message":"Our servers are currently overloaded. Please try again later."}),
                "overloaded",
                Retry,
            ),
            (
                400,
                json!({"message":"Temporary upstream failure; please retry later."}),
                "overloaded",
                Retry,
            ),
            (
                400,
                json!({"message":"Invalid request; please retry with corrected parameters."}),
                "bad_request",
                Fail,
            ),
        ];
        for (status, error, class, disposition) in cases {
            for result in [
                classify_http_error(status, json!({"error": error}).to_string(), None),
                classify_stream_error(&error),
            ] {
                assert_eq!(result.class(), class, "{error}");
                assert_eq!(result.disposition(), disposition, "{error}");
            }
        }
    }

    #[test]
    fn refusal_error_is_a_terminal_refusal_diagnostic() {
        let error = ProviderError::Refusal {
            detail: "explicit refusal".into(),
        };
        assert_eq!(error.class(), "refusal");
        assert_eq!(error.disposition(), ProviderDisposition::Fail);
        assert_eq!(error.to_string(), "provider refusal: explicit refusal");
        assert_eq!(error.diagnostic()["message"], error.to_string());
    }

    #[test]
    fn classifies_gateway_wrappers_and_rejects_weak_context_phrases() {
        for (status, body, class) in [
            (
                502,
                r#"{"error":{"metadata":{"raw":"{\"error\":{\"type\":\"authentication_error\"}}"}}}"#,
                "auth",
            ),
            (
                400,
                r#"{"error":{"message":"Upstream request failed"}}"#,
                "bad_request",
            ),
            (413, "Payload Too Large", "request_too_large"),
            (
                413,
                r#"{"error":{"type":"server_error","message":"input length exceeds maximum"}}"#,
                "request_too_large",
            ),
            (400, "reduce the length of this tool schema", "bad_request"),
            (
                400,
                "This model's maximum context length is 128000 tokens",
                "context_length",
            ),
            (
                500,
                "internal error in context length calculator",
                "overloaded",
            ),
        ] {
            assert_eq!(
                classify_http_error(status, body.into(), None).class(),
                class,
                "{body}"
            );
        }
    }

    #[test]
    fn retry_after_is_parsed_and_takes_precedence() {
        let error = ProviderError::Overloaded {
            status: Some(503),
            retry_after: Some(Duration::from_secs(20)),
            detail: "busy".into(),
        };
        assert_eq!(effective_retry_delay(&error, 2), Duration::from_secs(20));

        let now = UNIX_EPOCH + Duration::from_secs(1_784_000_000);
        let seconds = reqwest::header::HeaderValue::from_static("20");
        assert_eq!(
            parse_retry_after(Some(&seconds), now),
            Some(Duration::from_secs(20))
        );
        let malformed = reqwest::header::HeaderValue::from_static("later");
        assert_eq!(parse_retry_after(Some(&malformed), now), None);
        let date = reqwest::header::HeaderValue::from_static("Thu, 01 Jan 1970 00:01:00 GMT");
        assert_eq!(
            parse_retry_after(Some(&date), UNIX_EPOCH),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            parse_retry_after(Some(&date), UNIX_EPOCH + Duration::from_secs(120)),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn processing_passes_through_without_changing_model_or_effort() {
        let mut request = test_request(
            Some("high"),
            vec![Message::System {
                content: "system".into(),
            }],
        );
        for tier in [None, Some("fast"), Some("standard"), Some("custom")] {
            request.model.processing = tier.map(str::to_owned);
            for (api, effort) in [
                (ModelApi::ChatCompletions, "/reasoning_effort"),
                (ModelApi::Responses, "/reasoning/effort"),
                (ModelApi::AnthropicMessages, "/output_config/effort"),
            ] {
                let body = request.json(api).unwrap();
                assert_eq!(body["model"], "gpt-test");
                assert_eq!(body.get("service_tier").and_then(Value::as_str), tier);
                assert_eq!(body.pointer(effort).unwrap(), "high");
            }
        }
    }

    fn image() -> Attachment {
        Attachment {
            filename: "pixel.png".into(),
            media_type: "image/png".into(),
            data: [1, 2, 3].into(),
        }
    }

    #[test]
    fn wire_schema_puts_title_and_risk_first() {
        let request = test_request(
            None,
            vec![Message::System {
                content: "system".into(),
            }],
        );
        let properties = &crate::bash::parameters_schema()["properties"];
        let prefix = format!(
            r#""properties":{{"title":{},"risk":{},"#,
            properties["title"], properties["risk"]
        );
        for path in ["chat/completions", "responses", "messages"] {
            let provider =
                HttpProvider::new(format!("https://example.test/v1/{path}"), None).unwrap();
            let body = request.json(provider.api).unwrap();
            let http = provider.post_request(&body).build().unwrap();
            let bytes = http.body().unwrap().as_bytes().unwrap();
            assert!(
                std::str::from_utf8(bytes).unwrap().contains(&prefix),
                "{path}"
            );
            assert_eq!(serde_json::from_slice::<Value>(bytes).unwrap(), body);
        }
    }

    #[test]
    fn openai_request_shapes_keep_tool_and_media_formats_distinct() {
        let mut request = test_request(
            Some("provider-custom"),
            vec![Message::User {
                content: UserContent::Parts(vec![
                    ContentPart::Text {
                        text: "inspect".into(),
                    },
                    ContentPart::Attachment {
                        attachment: image(),
                    },
                ]),
            }],
        );
        request.cache_key = Some("test:session:0".into());
        let chat = request.json(ModelApi::ChatCompletions).unwrap();
        let responses = request.json(ModelApi::Responses).unwrap();
        for body in [&chat, &responses] {
            assert_eq!(body["prompt_cache_key"], "test:session:0");
            assert_eq!(body["stream"], true);
            assert_eq!(body["tools"].as_array().unwrap().len(), 1);
            assert_eq!(body["tools"][0]["type"], "function");
            let tool = &body["tools"][0];
            let function = tool.get("function").unwrap_or(tool);
            assert_eq!(function["name"], "bash");
            assert_eq!(function["strict"], false);
            assert_eq!(function["parameters"], crate::bash::parameters_schema());
        }
        assert!(chat["tools"][0]["function"].is_object());
        assert_eq!(chat["reasoning_effort"], "provider-custom");
        let parts = &chat["messages"][0]["content"];
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(
            parts[1],
            json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AQID"}})
        );

        assert_eq!(responses["store"], false);
        assert_eq!(responses["include"][0], "reasoning.encrypted_content");
        assert_eq!(responses["reasoning"]["effort"], "provider-custom");
        assert_eq!(responses["reasoning"]["summary"], "auto");
        assert!(responses.get("previous_response_id").is_none());
        assert!(responses.get("conversation").is_none());
        assert!(responses["tools"][0].get("function").is_none());
        let parts = &responses["input"][0]["content"];
        assert_eq!(parts[0]["type"], "input_text");
        assert_eq!(
            parts[1],
            json!({"type": "input_image", "image_url": "data:image/png;base64,AQID"})
        );
    }

    #[test]
    fn tool_images_follow_chat_replies_but_stay_inline_for_responses() {
        let tools = ["call-1", "call-2"].map(|id| Message::Tool {
            content: "Viewed image".into(),
            attachments: vec![image()],
            tool_call_id: id.into(),
        });
        let mut messages = Vec::from(tools);
        messages.push(Message::User {
            content: UserContent::Parts(vec![ContentPart::Attachment {
                attachment: image(),
            }]),
        });
        let request = test_request(None, messages);
        let responses = request.json(ModelApi::Responses).unwrap();
        let chat = request.json(ModelApi::ChatCompletions).unwrap();
        let messages = &chat["messages"];
        for (i, id) in ["call-1", "call-2"].into_iter().enumerate() {
            let result = &responses["input"][i];
            assert_eq!(result["type"], "function_call_output");
            assert_eq!(result["call_id"], id);
            assert_eq!(result["output"][0]["type"], "input_text");
            assert_eq!(result["output"][1], responses["input"][2]["content"][0]);

            assert_eq!(messages[i]["role"], "tool");
            assert_eq!(messages[i]["tool_call_id"], id);
            assert_eq!(messages[i + 2]["role"], "user");
            let content = &messages[i + 2]["content"];
            assert!(content[0]["text"].as_str().unwrap().contains(id));
            assert_eq!(content[1], messages[4]["content"][0]);
        }
    }

    #[test]
    fn serializes_user_and_tool_audio_identically() {
        for (mime, format) in [("audio/wav", "wav"), ("audio/mpeg", "mp3")] {
            let attachment = Attachment {
                filename: format!("clip.{format}"),
                media_type: mime.into(),
                data: [1, 2, 3].into(),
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
                    attachments: vec![attachment],
                },
            ];
            let request = test_request(None, messages);
            let responses = request.json(ModelApi::Responses).unwrap();
            let audio = serde_json::json!({"type": "input_audio", "audio_url": format!("data:{mime};base64,AQID")});
            assert_eq!(responses["input"][0]["content"][0], audio);
            assert_eq!(responses["input"][1]["output"][1], audio);
            let chat = request.json(ModelApi::ChatCompletions).unwrap();
            let audio = serde_json::json!({"type": "input_audio", "input_audio": {"format": format, "data": "AQID"}});
            assert_eq!(chat["messages"][0]["content"][0], audio);
            assert_eq!(chat["messages"][2]["content"][1], audio);
        }
    }

    #[tokio::test]
    async fn stalled_stream_trips_idle_timeout() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Keep the connection open after a partial event to simulate a stalled stream.
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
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
            std::future::pending::<()>().await;
        });

        let mut provider =
            HttpProvider::new(format!("http://{addr}/chat/completions"), None).unwrap();
        provider.idle_timeout = Duration::from_millis(200);

        let request = test_request(None, vec![]);
        let result = provider.stream(&request, &mut |_| Ok(())).await;

        server.abort();

        assert!(
            matches!(result, Err(ProviderError::Transport(message)) if message.contains("idle"))
        );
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
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{"}}]},"finish_reason":"length"}]}"#,
                Ok(FinishReason::Incomplete("length".into())),
            ),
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
                r#"data: {"type":"response.incomplete","response":{"output":[{"type":"function_call","name":"bash","call_id":"c","arguments":"{"}],"incomplete_details":{"reason":"max_output_tokens"}}}"#,
                Ok(FinishReason::Incomplete("max_output_tokens".into())),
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
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"bash","id":"c","input":{}}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}}

data: {"type":"content_block_stop","index":0}

data: {"type":"message_delta","delta":{"stop_reason":"max_tokens"}}

data: {"type":"message_stop"}"#,
                Ok(FinishReason::Incomplete("max_tokens".into())),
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
                    &test_request(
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
                    if let Message::Assistant { native_replay, .. } = &result.message
                        && path == "responses"
                    {
                        assert_eq!(
                            native_replay.is_some(),
                            !matches!(finish, FinishReason::Incomplete(_))
                        );
                    }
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
