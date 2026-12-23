use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::models::ResolvedModelRef;
use crate::provider::{
    AssistantItem, Attachment, ContentPart, Message, ModelApi, NativeReplay, NativeReplayPayload,
    ReplayOrigin, Request, ToolCall, Usage, UserContent, estimate_messages_tokens,
    filter_native_replay_for_config, native_replay_compatible_for_config, native_replay_origins,
};

pub const BASH_CALL_ID_ENV: &str = "MU_BASH_CALL_ID";
pub const ATTACHMENT_MANIFEST_ENV: &str = "MU_ATTACHMENT_MANIFEST";
pub const OBJECTS_DIR_ENV: &str = "MU_OBJECTS_DIR";
pub const INTERRUPTED_TOOL_RESULT: &str = "error: interrupted — this command may have started and not completed; its effects are unknown. Verify the resulting state before relying on it.";
pub const SUPERSEDED_TOOL_RESULT: &str =
    "error: not attempted — this Bash command was superseded by a new user prompt.";
pub const ABANDONED_TOOL_RESULT: &str =
    "error: not attempted — this Bash command was abandoned before it started.";
pub const RESUME_PROMPT: &str = "Continue";

const FORMAT_VERSION: u32 = 5;
const SESSION_ID_RETRIES: usize = 16;
const MAX_BASH_ATTACHMENTS: usize = 8;

#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub cwd: String,
    pub last_model: Option<String>,
    pub model_from_queue: bool,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextTokenEstimate {
    pub tokens: u64,
    pub reported: bool,
}

pub(crate) struct ContextProjection {
    pub messages: Vec<Message>,
    /// A real user prompt or Bash result, never a derived or synthetic message.
    pub last_input: Option<usize>,
    pub emergency_saved_tokens: u64,
    /// Message index to occurrence-stable durable Bash call ID.
    pub result_call_ids: HashMap<usize, i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub cwd: String,
    pub title: Option<String>,
    pub message_count: u64,
    pub turn_count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderTier {
    pub model: String,
    pub requested: Option<String>,
    pub actual: Option<String>,
}

#[derive(Serialize)]
pub struct ListedSession {
    pub id: String,
    pub title: Option<String>,
    pub last_model: Option<String>,
    pub updated_at: String,
}

#[derive(Default)]
pub struct SessionListing {
    pub sessions: Vec<ListedSession>,
    pub skipped: Vec<UnsupportedSessionVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEvent {
    User {
        prompt: TranscriptPrompt,
        model: Option<String>,
        context: Option<TranscriptContext>,
    },
    Assistant {
        turn_state: String,
        usage: Option<Usage>,
        items: Vec<TranscriptAssistantItem>,
        internal: bool,
    },
    CompactionTriggered {
        trigger: CompactionTrigger,
        context_tokens: u64,
        context_window: Option<u64>,
        reason: Option<String>,
    },
    CompactionApplied {
        from_epoch: u64,
        to_epoch: u64,
        before_context_tokens: u64,
        before_context_window: Option<u64>,
        after_context_tokens_estimate: u64,
        after_context_window: Option<u64>,
        elapsed_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptPrompt {
    pub text: String,
    pub attachments: Vec<PersistedAttachment>,
    pub cwd: String,
    pub internal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptContext {
    pub tokens: u64,
    pub estimated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptAssistantItem {
    Reasoning(Option<String>),
    Text(String),
    BashCall {
        arguments: String,
        result: Option<TranscriptBashResult>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBashResult {
    pub outcome: String,
    pub output: String,
    pub attachments: Vec<PersistedAttachment>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
}

pub struct BashResultRecord<'a> {
    pub bash_call_id: i64,
    pub outcome: &'a str,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub mounts: &'a crate::mount::Mounts,
}

#[derive(Debug, Clone)]
pub struct PendingBashCall {
    pub call_id: i64,
    pub call: ToolCall,
    pub attempts: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BashNotAttemptedReason {
    InvalidArguments,
    Superseded,
    Abandoned,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    Soft,
    Hard,
    Emergency,
    Manual,
}

impl CompactionTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Hard => "hard",
            Self::Emergency => "emergency",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    AwaitUser,
    ContinueTurn,
}

impl CompactionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AwaitUser => "await_user",
            Self::ContinueTurn => "continue_turn",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PendingCompaction {
    pub turn_id: i64,
    pub emergency: bool,
    pub mode: CompactionMode,
    pub from_epoch: u64,
    pub started_at: String,
    /// Estimated input size of the provider request whose threshold or
    /// context-length failure triggered this compaction. For soft compaction,
    /// this includes the queued prompt.
    pub before_context_tokens: u64,
    pub before_context_window: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct QueuedPrompt {
    pub epoch: u64,
}

pub(crate) struct AssistantCompletion<'a> {
    pub message: &'a Message,
    pub native_response: Option<&'a Value>,
    pub usage: Option<&'a Usage>,
    pub resumable: bool,
    pub response_complete: bool,
    pub context_output_complete: bool,
}

pub(crate) struct ProviderFailure<'a> {
    pub class: &'a str,
    pub diagnostic: Value,
    pub request_context_tokens: Option<u64>,
    pub partial_response: Option<&'a Value>,
    pub usage: Option<&'a Usage>,
}

pub struct CompactionApplication {
    /// Exact leading system prompt for the new context epoch.
    pub system_prompt: String,
    /// Estimated immediate next provider input after applying the checkpoint.
    /// Automatic await-user compaction includes its queued prompt here.
    pub after_context_tokens_estimate: u64,
    pub after_context_window: Option<u64>,
}

pub struct CompactionStart<'a> {
    pub cwd: &'a str,
    pub prompt: &'a UserContent,
    pub trap: crate::bash::TrapLevel,
    pub trigger: CompactionTrigger,
    pub mode: CompactionMode,
    pub before_context_tokens: u64,
    pub before_context_window: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderOrigin {
    pub canonical_model_ref: String,
    pub provider_id: String,
    pub api: String,
    pub endpoint: String,
    pub wire_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl ProviderOrigin {
    fn is_floating(&self) -> bool {
        !self.canonical_model_ref.contains('/')
    }

    // Historical context windows belong to the route actually used, not
    // whichever provider happens to come first in today's configuration.
    fn resolved_model(&self) -> String {
        if self.is_floating() {
            format!("{}/{}", self.provider_id, self.canonical_model_ref)
        } else {
            self.canonical_model_ref.clone()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestRecipe {
    pub format: String,
    native_replay_origins: Vec<ReplayOrigin>,
    /// Present (even if empty) only for emergency requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    emergency_elided_call_ids: Option<Vec<i64>>,
    envelope: serde_json::Map<String, Value>,
    pub canonical_sha256: String,
}

impl RequestRecipe {
    const REGENERATED_FIELDS: [&'static str; 4] = ["input", "messages", "system", "tools"];

    fn is_emergency(&self) -> bool {
        self.emergency_elided_call_ids.is_some()
    }

    fn current_api(&self, origin: &ProviderOrigin) -> Option<ModelApi> {
        ModelApi::from_name(&origin.api).filter(|api| api.request_format() == self.format)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
struct ObjectRef {
    sha256: String,
}

impl<'de> Deserialize<'de> for ObjectRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let sha256 = String::deserialize(deserializer)?;
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(serde::de::Error::custom("invalid SHA-256 object reference"));
        }
        Ok(Self { sha256 })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Meta {
    #[serde(rename = "type")]
    kind: String,
    format: String,
    version: u32,
    session_id: String,
}

#[derive(Deserialize)]
struct MetaVersion {
    #[serde(rename = "type")]
    kind: String,
    format: String,
    version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EventLine {
    seq: i64,
    at: String,
    #[serde(flatten)]
    event: Event,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum Omission {
    UnsupportedInput {
        #[serde(skip_serializing_if = "Option::is_none")]
        exchange_id: Option<i64>,
        detail: String,
    },
    RequestTooLarge,
    Emergency,
}

impl Omission {
    fn includes(&self, item: &PersistedAttachment) -> bool {
        !matches!(self, Self::UnsupportedInput { .. }) || item.is_audio()
    }

    fn notice(&self) -> String {
        match self {
            Self::UnsupportedInput { detail, .. } => format!("[mu: Audio omitted because the provider does not support it.]\n{detail}"),
            Self::RequestTooLarge => "[mu: Earlier attachments omitted because the request was too large. Reload individual items if needed.]".into(),
            Self::Emergency => "[mu: Earlier attachments omitted for emergency compaction.]".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    SystemPrompt {
        content: String,
    },
    PromptMaterialized {
        prompt_id: i64,
    },
    CompactionStarted {
        cwd: String,
        prompt: PersistedUserContent,
        trap: crate::bash::TrapLevel,
        trigger: CompactionTrigger,
        mode: CompactionMode,
        before_context_tokens: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        before_context_window: Option<u64>,
    },
    PromptQueued {
        cwd: String,
        model: String,
        trap: crate::bash::TrapLevel,
        #[serde(skip_serializing_if = "Option::is_none")]
        git_worktree_root: Option<String>,
        prompt: PersistedUserContent,
    },
    ProviderRequested {
        turn_id: i64,
        origin: ProviderOrigin,
        request_recipe: RequestRecipe,
    },
    ProviderCompleted {
        exchange_id: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        response_json: Option<ObjectRef>,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        projection: Projection,
    },
    ProviderFailed {
        exchange_id: i64,
        error_class: String,
        error: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_context_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        partial_response_json: Option<ObjectRef>,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    ProviderInterrupted {
        exchange_id: i64,
    },
    AttachmentsOmitted {
        /// Inclusive sequence of the last newly affected input (also the notice location).
        through: i64,
        #[serde(flatten)]
        reason: Omission,
    },
    BashStarted {
        call_id: i64,
    },
    BashCompleted {
        call_id: i64,
        outcome: String,
        output: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<PersistedAttachment>,
        #[serde(default, skip_serializing_if = "crate::mount::Mounts::is_empty")]
        mounts: crate::mount::Mounts,
    },
    MountsRegistered {
        mounts: crate::mount::Mounts,
    },
    BashNotAttempted {
        call_id: i64,
        reason: BashNotAttemptedReason,
        output: String,
    },
    CompactionApplied {
        system_prompt: String,
        after_context_tokens_estimate: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        after_context_window: Option<u64>,
        #[serde(default)]
        mounts: crate::mount::Mounts,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Projection {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    resumable: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    incomplete: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    context_output_incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_replay: Option<NativeReplayPayload>,
    items: Vec<PersistedAssistantItem>,
}

impl Projection {
    fn has_complete_output(&self) -> bool {
        !self.context_output_incomplete
            && (self.native_replay.is_some()
                || !self
                    .items
                    .iter()
                    .any(|item| matches!(item, PersistedAssistantItem::Reasoning { .. })))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum PersistedAssistantItem {
    Reasoning {
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    Text {
        text: String,
    },
    BashCall {
        call_id: i64,
        provider_call_id: String,
        arguments: String,
    },
}

impl PersistedAssistantItem {
    fn bash_call(&self) -> Option<(i64, &str, &str)> {
        match self {
            Self::BashCall {
                call_id,
                provider_call_id,
                arguments,
                ..
            } => Some((*call_id, provider_call_id, arguments)),
            _ => None,
        }
    }

    fn assistant_item(&self) -> AssistantItem {
        match self {
            Self::Reasoning { text } => AssistantItem::Reasoning { text: text.clone() },
            Self::Text { text } => AssistantItem::Text { text: text.clone() },
            Self::BashCall {
                provider_call_id,
                arguments,
                ..
            } => AssistantItem::BashCall(ToolCall {
                id: provider_call_id.clone(),
                arguments: arguments.clone(),
            }),
        }
    }

    fn from_assistant(item: &AssistantItem, next_call_id: &mut i64) -> Self {
        match item {
            AssistantItem::Reasoning { text } => Self::Reasoning { text: text.clone() },
            AssistantItem::Text { text } => Self::Text { text: text.clone() },
            AssistantItem::BashCall(call) => {
                let call_id = *next_call_id;
                *next_call_id += 1;
                Self::BashCall {
                    call_id,
                    provider_call_id: call.id.clone(),
                    arguments: call.arguments.clone(),
                }
            }
        }
    }
}

fn assistant_turn_state(resumable: bool, items: &[PersistedAssistantItem]) -> &'static str {
    if items
        .iter()
        .any(|item| matches!(item, PersistedAssistantItem::BashCall { .. }))
    {
        "continue"
    } else if resumable {
        "resume"
    } else {
        "complete"
    }
}

fn assistant_summary(
    resumable: bool,
    incomplete: bool,
    items: &[PersistedAssistantItem],
) -> Option<String> {
    if incomplete || assistant_turn_state(resumable, items) != "complete" {
        return None;
    }
    let summary = items
        .iter()
        .filter_map(|item| match item {
            PersistedAssistantItem::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    (!summary.trim().is_empty()).then_some(summary)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum PersistedUserContent {
    Text(String),
    Parts(Vec<PersistedContentPart>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PersistedContentPart {
    Text { text: String },
    Attachment(PersistedAttachment),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedAttachment {
    object: ObjectRef,
    filename: String,
    media_type: String,
    bytes: u64,
}

impl PersistedAttachment {
    pub(crate) fn save(objects_dir: &Path, attachment: &Attachment) -> Result<Self> {
        Ok(Self {
            object: write_object_to(objects_dir, &attachment.data)?,
            filename: attachment.filename.clone(),
            media_type: attachment.media_type.clone(),
            bytes: attachment.data.len() as u64,
        })
    }

    fn is_audio(&self) -> bool {
        self.media_type.starts_with("audio/")
    }

    fn marker(&self) -> String {
        let kind = if self.is_audio() { "Audio" } else { "Image" };
        format!(
            r#"[{kind} omitted: {}. Reload: load_media < "$MU_OBJECTS_DIR"/{:.12}*]"#,
            self.filename, self.object.sha256
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ManifestEntry {
    call_id: i64,
    #[serde(flatten)]
    attachment: PersistedAttachment,
}

// Outside a live call, a mount can be registered between a failure and its recovery.
fn recovery_events(events: &[EventLine]) -> impl DoubleEndedIterator<Item = &Event> {
    events
        .iter()
        .map(|line| &line.event)
        .filter(|event| !matches!(event, Event::MountsRegistered { .. }))
}

// Valid cutoffs, newest first. A rejection never advances the seen-input boundary.
// The writer chooses among these; readers need not reproduce that choice.
fn omission_cutoffs(events: &[EventLine], reason: &Omission) -> impl Iterator<Item = i64> {
    let mut before = match reason {
        Omission::UnsupportedInput { .. } => i64::MAX,
        _ => 0,
    };
    let mut audio_through = 0;
    let mut all_through = 0;
    let mut lines = events.iter().rev();
    std::iter::from_fn(move || {
        for line in lines.by_ref() {
            if line.seq <= all_through {
                break;
            }
            let eligible = |item: &PersistedAttachment| {
                reason.includes(item) && (!item.is_audio() || line.seq > audio_through)
            };
            match &line.event {
                Event::CompactionApplied { .. } => break,
                Event::AttachmentsOmitted {
                    through,
                    reason: prior,
                } => {
                    if matches!(prior, Omission::UnsupportedInput { .. }) {
                        audio_through = audio_through.max(*through);
                    } else {
                        all_through = all_through.max(*through);
                    }
                }
                // Emergency preparation runs once, even if a later tool request is retried.
                Event::ProviderRequested { request_recipe, .. }
                    if matches!(reason, Omission::Emergency) && request_recipe.is_emergency() =>
                {
                    break;
                }
                Event::ProviderCompleted { exchange_id, .. } if before == 0 => {
                    before = *exchange_id
                }
                Event::BashCompleted { attachments, .. }
                    if line.seq < before && attachments.iter().any(eligible) =>
                {
                    return Some(line.seq);
                }
                Event::PromptMaterialized { prompt_id } if line.seq < before => {
                    let Event::PromptQueued {
                        prompt: PersistedUserContent::Parts(parts),
                        ..
                    } = &events[*prompt_id as usize - 1].event
                    else {
                        continue;
                    };
                    if parts.iter().any(|part| match part {
                        PersistedContentPart::Attachment(item) => eligible(item),
                        PersistedContentPart::Text { .. } => false,
                    }) {
                        return Some(line.seq);
                    }
                }
                _ => {}
            }
        }
        None
    })
    .fuse()
}

#[derive(Clone)]
struct Journal {
    session_id: String,
    events: Arc<Vec<EventLine>>,
}

struct BashClaim<'a> {
    arguments: &'a str,
    started: bool,
    resolved: bool,
}

impl Journal {
    fn next_seq(&self) -> i64 {
        self.events.last().map_or(1, |line| line.seq + 1)
    }

    // Contiguous one-based event sequences are also the IDs for prompts, turns and exchanges.
    fn event(&self, seq: i64) -> Option<&Event> {
        self.events
            .get(usize::try_from(seq).ok()?.checked_sub(1)?)
            .map(|line| &line.event)
    }

    fn provider_request(&self, id: i64) -> Option<(i64, &ProviderOrigin, &RequestRecipe)> {
        let Event::ProviderRequested {
            turn_id,
            origin,
            request_recipe,
        } = self.event(id)?
        else {
            return None;
        };
        Some((*turn_id, origin, request_recipe))
    }

    // A repaired size failure does not upgrade a pending compaction, even if
    // interrupted between the omission and the corrected provider request.
    fn escalates(&self, line: &EventLine) -> bool {
        let Event::ProviderFailed { error_class, .. } = &line.event else {
            return false;
        };
        match error_class.as_str() {
            "context_length" => true,
            "request_too_large" => !matches!(
                recovery_events(&self.events[line.seq as usize..]).next(),
                Some(Event::AttachmentsOmitted {
                    reason: Omission::RequestTooLarge,
                    ..
                })
            ),
            _ => false,
        }
    }

    fn bash_calls(&self) -> impl Iterator<Item = (i64, &str, &str)> {
        self.events
            .iter()
            .flat_map(|line| match &line.event {
                Event::ProviderCompleted {
                    projection: Projection { items, .. },
                    ..
                } => items.as_slice(),
                _ => &[],
            })
            .filter_map(PersistedAssistantItem::bash_call)
    }

    fn bash_claim(&self, id: i64) -> Option<BashClaim<'_>> {
        let (_, _, arguments) = self.bash_calls().find(|call| call.0 == id)?;
        let mut claim = BashClaim {
            arguments,
            started: false,
            resolved: false,
        };
        for line in self.events.iter() {
            match line.event {
                Event::BashStarted { call_id } if call_id == id => claim.started = true,
                Event::BashCompleted { call_id, .. } | Event::BashNotAttempted { call_id, .. }
                    if call_id == id =>
                {
                    claim.resolved = true
                }
                _ => {}
            }
        }
        Some(claim)
    }
}

pub struct Store {
    root: PathBuf,
    attachment_scope: PathBuf,
    locks: Mutex<HashMap<String, LockedSession>>,
    ephemeral: bool,
}

struct LockedSession {
    file: File,
    journal: Journal,
}

#[derive(Debug)]
pub struct SessionBusy;

impl std::fmt::Display for SessionBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session busy")
    }
}

impl std::error::Error for SessionBusy {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedSessionVersion {
    pub session_id: Option<String>,
    pub found: u32,
    pub supported: u32,
}

impl std::fmt::Display for UnsupportedSessionVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session")?;
        if let Some(id) = &self.session_id {
            write!(f, " {id}")?;
        }
        write!(
            f,
            " uses journal version {}; this Mu supports version {}",
            self.found, self.supported
        )
    }
}

impl std::error::Error for UnsupportedSessionVersion {}

impl Store {
    // Store setup and session discovery.
    pub fn open(root: &Path) -> Result<Self> {
        ensure_private_dir(root)?;
        ensure_private_dir(&root.join("sessions"))?;
        ensure_private_dir(&root.join("objects"))?;
        let canonical = root.canonicalize()?;
        let scope_key = sha256_hex(canonical.as_os_str().as_bytes());
        let attachment_scope = crate::paths::runtime_dir()?.join(scope_key);
        ensure_private_dir(&attachment_scope)?;
        Ok(Self {
            root: root.to_path_buf(),
            attachment_scope,
            locks: Mutex::new(HashMap::new()),
            ephemeral: false,
        })
    }

    pub fn open_memory() -> Result<Self> {
        let root = crate::random::create_temp_dir(&std::env::temp_dir(), "mu-store-")?;
        let mut store = Self::open(&root)?;
        store.ephemeral = true;
        Ok(store)
    }

    pub fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    pub fn attachment_paths(&self, session_id: &str) -> Result<(PathBuf, PathBuf)> {
        let directory = self.attachment_scope.join(session_id);
        ensure_private_dir(&directory)?;
        Ok((directory.join("attachments.jsonl"), self.objects_dir()))
    }

    fn session_path(&self, session_id: &str) -> PathBuf {
        self.root
            .join("sessions")
            .join(format!("{session_id}.jsonl"))
    }

    #[cfg(test)]
    pub fn set_session_version_for_test(&self, session_id: &str, version: u32) {
        let path = self.session_path(session_id);
        let text = std::fs::read_to_string(&path).unwrap();
        let (meta, events) = text.split_once('\n').unwrap();
        let mut meta: Value = serde_json::from_str(meta).unwrap();
        meta["version"] = version.into();
        std::fs::write(path, format!("{meta}\n{events}")).unwrap();
    }

    pub fn create_session_seeded(&self, system_prompt: &str) -> Result<Session> {
        for _ in 0..SESSION_ID_RETRIES {
            let id = crate::random::session_id()?;
            let path = self.session_path(&id);
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true).mode(0o600);
            let mut file = match options.open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            };
            file.lock()?;
            let meta = Meta {
                kind: "meta".into(),
                format: "mu-session".into(),
                version: FORMAT_VERSION,
                session_id: id.clone(),
            };
            write_json_line(&mut file, &meta)?;
            write_json_line(
                &mut file,
                &EventLine {
                    seq: 1,
                    at: now(),
                    event: Event::SystemPrompt {
                        content: system_prompt.to_string(),
                    },
                },
            )?;
            file.sync_all()?;
            sync_dir(&self.root.join("sessions"))?;
            file.unlock()?;
            return Ok(Session {
                id,
                cwd: String::new(),
                last_model: None,
                model_from_queue: false,
                title: None,
            });
        }
        bail!("could not allocate a unique session id")
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        Ok(self.load_optional(id)?.as_ref().map(project_session))
    }

    pub fn mounts(&self, session_id: &str) -> Result<crate::mount::Mounts> {
        mounts_from_journal(&self.load(session_id)?)
    }

    pub fn register_mounts(&self, session_id: &str, mounts: &crate::mount::Mounts) -> Result<()> {
        self.with_writer(session_id, |locked| {
            let mut visible = mounts_from_journal(&locked.journal)?;
            let before = visible.len();
            crate::mount::merge(&mut visible, mounts)?;
            if before != visible.len() {
                Self::append_locked(
                    locked,
                    Event::MountsRegistered {
                        mounts: mounts.clone(),
                    },
                )?;
            }
            Ok(())
        })
    }

    pub fn list_sessions(&self, limit: usize) -> Result<SessionListing> {
        if limit == 0 {
            return Ok(SessionListing::default());
        }
        let mut sessions = Vec::new();
        let mut skipped = Vec::new();
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(self.root.join("sessions"))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                continue;
            }
            paths.push((entry.metadata()?.modified()?, path));
        }
        paths.sort_unstable_by(|left, right| right.cmp(left));
        paths.truncate(limit);
        for (_, path) in paths {
            let journal = match self.load_path(&path) {
                Ok(journal) => journal,
                Err(_) if incomplete_session_initialization(&path)? => continue,
                Err(error) => match error.downcast_ref::<UnsupportedSessionVersion>() {
                    Some(unsupported) => {
                        skipped.push(unsupported.clone());
                        continue;
                    }
                    None => return Err(error),
                },
            };
            let session = project_session(&journal);
            sessions.push(ListedSession {
                id: session.id,
                title: session.title,
                last_model: session.last_model,
                updated_at: activity_at(&journal).to_string(),
            });
        }
        sessions.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        skipped.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        Ok(SessionListing { sessions, skipped })
    }

    pub fn session_summary(&self, id: &str) -> Result<Option<SessionSummary>> {
        let Some(journal) = self.load_optional(id)? else {
            return Ok(None);
        };
        let session = project_session(&journal);
        Ok(Some(SessionSummary {
            id: id.to_string(),
            created_at: journal
                .events
                .first()
                .expect("validated journal has a system prompt")
                .at
                .clone(),
            updated_at: activity_at(&journal).to_string(),
            cwd: session.cwd,
            title: session.title,
            message_count: journal
                .events
                .iter()
                .filter(|line| is_semantic(&line.event))
                .count() as u64,
            turn_count: journal
                .events
                .iter()
                .filter(|line| {
                    matches!(
                        line.event,
                        Event::PromptMaterialized { .. } | Event::CompactionStarted { .. }
                    )
                })
                .count() as u64,
        }))
    }

    pub fn current_session(&self) -> Result<Option<Session>> {
        let target = match std::fs::read_link(self.root.join("current-session")) {
            Ok(target) => target,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let id = target
            .file_stem()
            .and_then(|value| value.to_str())
            .context("invalid current-session target")?;
        self.get_session(id)
    }

    pub fn last_provider_tier(&self, session_id: &str) -> Result<Option<ProviderTier>> {
        let journal = self.load(session_id)?;
        let Some((exchange, response)) =
            journal
                .events
                .iter()
                .rev()
                .find_map(|line| match &line.event {
                    Event::ProviderCompleted {
                        exchange_id,
                        response_json,
                        ..
                    } => Some((exchange_id, response_json)),
                    _ => None,
                })
        else {
            return Ok(None);
        };
        let (_, origin, recipe) = journal
            .provider_request(*exchange)
            .context("provider completion has no request")?;
        let response: Option<Value> = response
            .as_ref()
            .map(|object| {
                serde_json::from_slice(&self.read_object(object)?)
                    .context("reading provider response tier")
            })
            .transpose()?;
        Ok(Some(ProviderTier {
            model: origin.canonical_model_ref.clone(),
            requested: recipe
                .envelope
                .get("service_tier")
                .and_then(Value::as_str)
                .map(str::to_owned),
            actual: crate::provider::reported_service_tier(response.as_ref()).map(str::to_owned),
        }))
    }

    pub fn select_session(&self, session_id: &str) -> Result<()> {
        if !valid_session_id(session_id) || !self.session_path(session_id).is_file() {
            bail!("session not found: {session_id}")
        }
        for _ in 0..SESSION_ID_RETRIES {
            let suffix = crate::random::random_hex::<8>()?;
            let temporary = self.root.join(format!(".current-session.{suffix}"));
            match std::os::unix::fs::symlink(
                Path::new("sessions").join(format!("{session_id}.jsonl")),
                &temporary,
            ) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
            if let Err(error) = std::fs::rename(&temporary, self.root.join("current-session")) {
                let _ = std::fs::remove_file(&temporary);
                return Err(error.into());
            }
            sync_dir(&self.root)?;
            return Ok(());
        }
        bail!("could not allocate a temporary current-session link")
    }

    pub fn latest_floating_provider(
        &self,
        session_id: &str,
        model_id: &str,
        mut provider_has_model: impl FnMut(&str) -> bool,
    ) -> Result<Option<String>> {
        let journal = self.load(session_id)?;
        Ok(journal.events.iter().rev().find_map(|line| {
            let Event::ProviderRequested { origin, .. } = &line.event else {
                return None;
            };
            (origin.is_floating()
                && origin.wire_model == model_id
                && provider_has_model(&origin.provider_id))
            .then(|| origin.provider_id.clone())
        }))
    }

    #[cfg(test)]
    fn test_request(&self, session_id: &str, model: &str) -> Result<Request> {
        let (provider_id, wire_model) = model.split_once('/').unwrap_or(("test", model));
        let (wire_model, processing) = crate::models::split_processing(wire_model)?;
        let (wire_model, effort) = wire_model
            .split_once(':')
            .map_or((wire_model, None), |(model, effort)| (model, Some(effort)));
        Ok(Request {
            model: ResolvedModelRef {
                canonical: model.to_string(),
                provider_id: provider_id.to_string(),
                model_id: wire_model.to_string(),
                effort: effort.map(str::to_string),
                processing: processing.map(str::to_owned),
            },
            cache_key: None,
            messages: self.load_context_messages(session_id)?,
        })
    }

    #[cfg(test)]
    fn record_request(
        &self,
        session_id: &str,
        turn_id: i64,
        api: ModelApi,
        request: &Request,
        native: &Value,
    ) -> Result<i64> {
        let recipe = self.request_recipe(
            api.request_format(),
            native.clone(),
            native_replay_origins(&request.messages),
            None,
        )?;
        self.start_provider_request(
            session_id,
            turn_id,
            test_origin(&request.model, api),
            recipe,
        )
    }

    #[cfg(test)]
    pub fn append_test_agent_exchange(
        &self,
        session_id: &str,
        model: &str,
        floating_provider: Option<&str>,
        outcome: &str,
        context_tokens: u64,
    ) -> Result<()> {
        let turn_id = match self.current_turn_id(session_id) {
            Ok(turn_id) => turn_id,
            Err(_) => self.start_turn(session_id, "/tmp", None, &"test".into())?,
        };
        let mut request = self.test_request(session_id, model)?;
        if let Some(provider) = floating_provider {
            request.model.provider_id = provider.to_string();
        }
        let native = request.json(ModelApi::ChatCompletions)?;
        let exchange_id = self.record_request(
            session_id,
            turn_id,
            ModelApi::ChatCompletions,
            &request,
            &native,
        )?;
        if outcome == "completed" {
            self.complete_assistant_exchange(
                session_id,
                exchange_id,
                &Message::Assistant {
                    items: Vec::new(),
                    native_replay: None,
                },
                None,
                Some(&Usage {
                    total_tokens: context_tokens,
                    ..Usage::default()
                }),
            )?;
        } else {
            self.fail_provider_exchange(
                session_id,
                exchange_id,
                ProviderFailure {
                    class: "test",
                    diagnostic: serde_json::json!({"message":"test failure"}),
                    request_context_tokens: None,
                    partial_response: None,
                    usage: None,
                },
            )?;
        }
        Ok(())
    }

    // Recovery and read-only projections.
    pub fn is_session_clean(&self, session_id: &str) -> Result<bool> {
        let journal = self.load(session_id)?;
        if queued_prompt(&journal).is_some() {
            return Ok(false);
        }
        let Some(boundary) = journal.events.iter().rfind(|line| {
            matches!(
                line.event,
                Event::PromptMaterialized { .. }
                    | Event::CompactionStarted { .. }
                    | Event::CompactionApplied { .. }
            )
        }) else {
            return Ok(true);
        };
        let mut complete = match boundary.event {
            Event::CompactionStarted { .. } => return Ok(false),
            Event::CompactionApplied { .. } => {
                continuation_turn_id(&journal, boundary.seq).is_none()
            }
            _ => false,
        };
        let mut calls = HashSet::new();
        let mut requested = HashSet::new();
        for line in &journal.events[boundary.seq as usize..] {
            match &line.event {
                Event::ProviderRequested { .. } => {
                    requested.insert(line.seq);
                }
                Event::ProviderCompleted {
                    exchange_id,
                    projection:
                        Projection {
                            resumable, items, ..
                        },
                    ..
                } => {
                    requested.remove(exchange_id);
                    calls.extend(
                        items
                            .iter()
                            .filter_map(|item| item.bash_call().map(|call| call.0)),
                    );
                    complete = assistant_turn_state(*resumable, items) == "complete";
                }
                Event::BashCompleted { call_id, .. } | Event::BashNotAttempted { call_id, .. } => {
                    calls.remove(call_id);
                }
                Event::ProviderFailed { exchange_id, .. }
                | Event::ProviderInterrupted { exchange_id } => {
                    requested.remove(exchange_id);
                }
                _ => {}
            }
        }
        Ok(complete && calls.is_empty() && requested.is_empty())
    }

    pub fn resume_reminder_needed(&self, session_id: &str) -> Result<bool> {
        let journal = self.load(session_id)?;
        let Some(turn_id) = latest_active_turn_id(&journal) else {
            return Ok(false);
        };
        let mut requests = HashSet::new();
        let mut reminder = false;
        for line in journal.events.iter() {
            match &line.event {
                Event::ProviderRequested { turn_id: id, .. } if *id == turn_id => {
                    requests.insert(line.seq);
                    reminder = false;
                }
                Event::ProviderCompleted {
                    exchange_id,
                    projection: Projection { resumable, .. },
                    ..
                } if requests.contains(exchange_id) => reminder = *resumable,
                _ => {}
            }
        }
        Ok(reminder)
    }

    pub fn recover_interrupted_tail_for_retry(&self, session_id: &str) -> Result<usize> {
        self.recover_unmatched_provider_requests(session_id)?;
        let mut pending = self.pending_bash_calls(session_id)?;
        pending.sort_unstable_by_key(|call| call.call_id);
        let mut normalized = 0;
        for call in pending {
            if call.attempts > 0
                && bash_risk(&call.call.arguments)? != crate::bash::BashRisk::Readonly
            {
                self.append_interrupted_bash_result(session_id, call.call_id)?;
                normalized += 1;
            }
        }
        Ok(normalized)
    }

    pub fn abandon_interrupted_tail(
        &self,
        session_id: &str,
        reason: BashNotAttemptedReason,
    ) -> Result<usize> {
        self.recover_unmatched_provider_requests(session_id)?;
        let pending = self.pending_bash_calls(session_id)?;
        for call in &pending {
            if call.attempts == 0 {
                let output = match reason {
                    BashNotAttemptedReason::Superseded => SUPERSEDED_TOOL_RESULT,
                    BashNotAttemptedReason::Abandoned => ABANDONED_TOOL_RESULT,
                    BashNotAttemptedReason::InvalidArguments => {
                        bail!("invalid-arguments abandonment requires a specific error")
                    }
                };
                self.persist_bash_not_attempted(session_id, call.call_id, reason, output)?;
            } else {
                self.append_interrupted_bash_result(session_id, call.call_id)?;
            }
        }
        Ok(pending.len())
    }

    fn recover_unmatched_provider_requests(&self, session_id: &str) -> Result<()> {
        self.with_writer(session_id, |locked| {
            let mut terminal = HashSet::new();
            let mut pending = Vec::new();
            for line in locked.journal.events.iter().rev() {
                match &line.event {
                    Event::ProviderCompleted { exchange_id, .. }
                    | Event::ProviderFailed { exchange_id, .. }
                    | Event::ProviderInterrupted { exchange_id } => {
                        terminal.insert(*exchange_id);
                    }
                    Event::ProviderRequested { .. } if !terminal.contains(&line.seq) => {
                        pending.push(line.seq);
                    }
                    _ => {}
                }
            }
            for exchange_id in pending.into_iter().rev() {
                Self::append_locked(locked, Event::ProviderInterrupted { exchange_id })?;
            }
            Ok(())
        })
    }

    fn append_interrupted_bash_result(&self, session_id: &str, call_id: i64) -> Result<()> {
        self.persist_bash_result(
            session_id,
            BashResultRecord {
                bash_call_id: call_id,
                outcome: "interrupted",
                exit_code: None,
                duration_ms: None,
                mounts: &Default::default(),
            },
            INTERRUPTED_TOOL_RESULT,
            &[],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn transcript_events(&self, session_id: &str) -> Result<Vec<TranscriptEvent>> {
        self.transcript_events_for_epoch(session_id, None)
    }

    pub fn transcript_events_for_epoch(
        &self,
        session_id: &str,
        selected_epoch: Option<u64>,
    ) -> Result<Vec<TranscriptEvent>> {
        let journal = self.load(session_id)?;
        let mut results = HashMap::new();
        let mut turn_models = HashMap::new();
        for line in journal.events.iter() {
            match &line.event {
                Event::BashCompleted {
                    call_id,
                    outcome,
                    output,
                    attachments,
                    exit_code,
                    duration_ms,
                    ..
                } => {
                    results.insert(
                        *call_id,
                        TranscriptBashResult {
                            outcome: outcome.clone(),
                            output: output.clone(),
                            attachments: attachments.clone(),
                            exit_code: *exit_code,
                            duration_ms: *duration_ms,
                        },
                    );
                }
                Event::BashNotAttempted {
                    call_id, output, ..
                } => {
                    results.insert(
                        *call_id,
                        TranscriptBashResult {
                            outcome: "not_attempted".into(),
                            output: output.clone(),
                            attachments: Vec::new(),
                            exit_code: None,
                            duration_ms: None,
                        },
                    );
                }
                Event::ProviderRequested {
                    turn_id, origin, ..
                } => {
                    turn_models.entry(*turn_id).or_insert(origin);
                }
                _ => {}
            }
        }

        let mut events = Vec::new();
        let mut epoch = 0;
        let mut pending = None;
        let mut exchanges = HashMap::new();
        let mut remembered_model = None;
        let mut seen_turn = false;
        for line in journal.events.iter() {
            match &line.event {
                Event::PromptQueued { model, .. } => remembered_model = Some(model),
                event @ (Event::PromptMaterialized { .. } | Event::CompactionStarted { .. }) => {
                    let turn = project_turn(event, &journal)
                        .context("turn references an unknown queued prompt")?;
                    pending = turn.compaction.map(|compaction| (line, compaction));
                    if selected_epoch.is_some_and(|selected| selected != epoch) {
                        continue;
                    }
                    if let Some(compaction) = turn.compaction {
                        events.push(TranscriptEvent::CompactionTriggered {
                            trigger: compaction.trigger,
                            context_tokens: compaction.before_context_tokens,
                            context_window: compaction.before_context_window,
                            reason: None,
                        });
                    }
                    let context = if seen_turn {
                        match reported_context_tokens_before(&journal, line.seq - 1) {
                            Some(tokens) => Some(TranscriptContext {
                                tokens,
                                estimated: false,
                            }),
                            None => {
                                let (messages, media) =
                                    Self::context_for_estimate(&journal, line.seq - 1, 0)?;
                                Some(TranscriptContext {
                                    tokens: media
                                        + messages.iter().map(Message::approx_tokens).sum::<u64>(),
                                    estimated: true,
                                })
                            }
                        }
                    } else {
                        None
                    };
                    events.push(TranscriptEvent::User {
                        prompt: turn.transcript_prompt(),
                        model: turn_models
                            .get(&line.seq)
                            .map(|origin| origin.resolved_model())
                            .or_else(|| remembered_model.cloned()),
                        context,
                    });
                    seen_turn = true;
                }
                Event::ProviderRequested {
                    origin,
                    request_recipe,
                    ..
                } => {
                    remembered_model = Some(&origin.canonical_model_ref);
                    // A terminal event belongs to the epoch and compaction of its request.
                    if selected_epoch.is_none_or(|selected| selected == epoch) {
                        exchanges.insert(
                            line.seq,
                            (pending.map(|(_, c)| c), request_recipe.is_emergency()),
                        );
                    }
                }
                Event::ProviderCompleted {
                    exchange_id,
                    usage,
                    projection:
                        Projection {
                            resumable, items, ..
                        },
                    ..
                } => {
                    let Some((compaction, _)) = exchanges.get(exchange_id) else {
                        continue;
                    };
                    events.push(TranscriptEvent::Assistant {
                        turn_state: assistant_turn_state(*resumable, items).into(),
                        usage: usage.clone(),
                        items: items
                            .iter()
                            .map(|item| match item {
                                PersistedAssistantItem::Reasoning { text } => {
                                    TranscriptAssistantItem::Reasoning(text.clone())
                                }
                                PersistedAssistantItem::Text { text } => {
                                    TranscriptAssistantItem::Text(text.clone())
                                }
                                PersistedAssistantItem::BashCall {
                                    call_id, arguments, ..
                                } => TranscriptAssistantItem::BashCall {
                                    arguments: arguments.clone(),
                                    result: results.remove(call_id),
                                },
                            })
                            .collect(),
                        internal: compaction.is_some(),
                    });
                }
                Event::ProviderFailed {
                    exchange_id,
                    error_class,
                    request_context_tokens: Some(tokens),
                    ..
                } if journal.escalates(line)
                    && let Some((Some(compaction), false)) = exchanges.get(exchange_id) =>
                {
                    events.push(TranscriptEvent::CompactionTriggered {
                        trigger: CompactionTrigger::Emergency,
                        context_tokens: *tokens,
                        context_window: compaction.before_context_window,
                        reason: Some(format!(
                            "compaction request exceeded provider limit ({error_class})"
                        )),
                    });
                }
                Event::CompactionApplied {
                    after_context_tokens_estimate,
                    after_context_window,
                    ..
                } => {
                    let (start, compaction) = pending
                        .take()
                        .context("compaction application has no start")?;
                    let from_epoch = epoch;
                    epoch += 1;
                    if selected_epoch.is_some_and(|selected| selected != from_epoch) {
                        continue;
                    }
                    events.push(TranscriptEvent::CompactionApplied {
                        from_epoch,
                        to_epoch: epoch,
                        before_context_tokens: compaction.before_context_tokens,
                        before_context_window: compaction.before_context_window,
                        after_context_tokens_estimate: *after_context_tokens_estimate,
                        after_context_window: *after_context_window,
                        elapsed_ms: elapsed_ms_between(start, line),
                    });
                }
                _ => {}
            }
        }
        Ok(events)
    }

    #[cfg(test)]
    pub fn audit_events(&self, session_id: &str) -> Result<Vec<Value>> {
        self.load(session_id)?
            .events
            .iter()
            .map(|event| serde_json::to_value(event).map_err(Into::into))
            .collect()
    }

    pub fn load_context_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        Ok(self.load_context_projection(session_id)?.messages)
    }

    pub(crate) fn load_context_projection(&self, session_id: &str) -> Result<ContextProjection> {
        let journal = self.load(session_id)?;
        self.context_projection(&journal, i64::MAX, &HashSet::new())
    }

    // Append-only turn, tool, and provider events.
    #[cfg(test)]
    pub fn start_turn(
        &self,
        session_id: &str,
        cwd: &str,
        git_worktree_root: Option<&str>,
        prompt: &UserContent,
    ) -> Result<i64> {
        self.queue_prompt(
            session_id,
            cwd,
            git_worktree_root,
            prompt,
            "test/model",
            crate::bash::TrapLevel::Destructive,
        )?;
        self.materialize_queued_prompt(session_id)?
            .context("queued prompt was not materialized")
    }

    pub fn start_compaction_turn(
        &self,
        session_id: &str,
        start: CompactionStart<'_>,
    ) -> Result<i64> {
        self.with_writer(session_id, |locked| {
            let prompt = self.persist_user_content(start.prompt)?;
            Self::append_locked(
                locked,
                Event::CompactionStarted {
                    cwd: start.cwd.to_string(),
                    prompt,
                    trap: start.trap,
                    trigger: start.trigger,
                    mode: start.mode,
                    before_context_tokens: start.before_context_tokens,
                    before_context_window: start.before_context_window,
                },
            )
        })
    }

    pub fn queue_prompt(
        &self,
        session_id: &str,
        cwd: &str,
        git_worktree_root: Option<&str>,
        prompt: &UserContent,
        model: &str,
        trap: crate::bash::TrapLevel,
    ) -> Result<i64> {
        self.with_writer(session_id, |locked| {
            let journal = &locked.journal;
            if compaction_start_before(journal, i64::MAX).is_some() {
                bail!("session compaction is incomplete; run `mu retry -s {session_id}`")
            }
            if queued_prompt(journal).is_some() {
                bail!("session already has a queued prompt; run `mu retry -s {session_id}`")
            }
            Self::append_locked(
                locked,
                Event::PromptQueued {
                    cwd: cwd.to_string(),
                    model: model.to_string(),
                    trap,
                    git_worktree_root: git_worktree_root.map(str::to_string),
                    prompt: self.persist_user_content(prompt)?,
                },
            )
        })
    }

    pub fn queued_prompt(&self, session_id: &str) -> Result<Option<QueuedPrompt>> {
        let journal = self.load(session_id)?;
        Ok(queued_prompt(&journal).map(|line| QueuedPrompt {
            epoch: context_epoch(&journal, line.seq.saturating_sub(1)),
        }))
    }

    pub fn pending_trap_level(&self, session_id: &str) -> Result<crate::bash::TrapLevel> {
        let journal = self.load(session_id)?;
        let mut queued = None;
        let mut active = None;
        let mut compaction_mode = None;
        for line in journal.events.iter() {
            match line.event {
                Event::PromptQueued { trap, .. } => queued = Some(trap),
                Event::PromptMaterialized { .. } => active = queued.take(),
                Event::CompactionStarted { trap, mode, .. } => {
                    active = Some(trap);
                    compaction_mode = Some(mode);
                }
                Event::CompactionApplied { .. } => {
                    if compaction_mode == Some(CompactionMode::AwaitUser) {
                        active = None;
                    }
                    compaction_mode = None;
                }
                _ => {}
            }
        }
        if compaction_mode.is_some() {
            return active.context("pending compaction has no turn policy");
        }
        queued
            .or(active)
            .context("session has no pending turn policy")
    }

    pub fn turn_prompt(&self, session_id: &str, turn_id: i64) -> Result<TranscriptPrompt> {
        let journal = self.load(session_id)?;
        let turn = journal
            .event(turn_id)
            .and_then(|event| project_turn(event, &journal))
            .context("missing turn prompt")?;
        Ok(turn.transcript_prompt())
    }

    pub fn materialize_queued_prompt(&self, session_id: &str) -> Result<Option<i64>> {
        self.with_writer(session_id, |locked| {
            let Some(prompt) = queued_prompt(&locked.journal) else {
                return Ok(None);
            };
            let prompt_id = prompt.seq;
            Self::append_locked(locked, Event::PromptMaterialized { prompt_id }).map(Some)
        })
    }

    pub fn context_epoch(&self, session_id: &str) -> Result<u64> {
        Ok(context_epoch(&self.load(session_id)?, i64::MAX))
    }

    pub fn has_user_turn(&self, session_id: &str) -> Result<bool> {
        let journal = self.load(session_id)?;
        Ok(journal
            .events
            .iter()
            .any(|line| matches!(&line.event, Event::PromptMaterialized { .. })))
    }

    /// Also true on retry after stopping between a completed Bash batch and its request.
    pub fn has_unsent_results(&self, session_id: &str) -> Result<bool> {
        let journal = self.load(session_id)?;
        Ok(matches!(
            recovery_events(&journal.events).next_back(),
            Some(Event::BashCompleted { .. } | Event::BashNotAttempted { .. })
        ))
    }

    pub fn pending_compaction(&self, session_id: &str) -> Result<Option<PendingCompaction>> {
        let journal = self.load(session_id)?;
        Ok(
            compaction_start_before(&journal, i64::MAX).map(|(line, compaction)| {
                PendingCompaction {
                    turn_id: line.seq,
                    emergency: compaction.trigger == CompactionTrigger::Emergency
                        || journal.events[line.seq as usize..]
                            .iter()
                            .any(|e| journal.escalates(e)),
                    mode: compaction.mode,
                    from_epoch: context_epoch(&journal, line.seq.saturating_sub(1)),
                    started_at: line.at.clone(),
                    before_context_tokens: compaction.before_context_tokens,
                    before_context_window: compaction.before_context_window,
                }
            }),
        )
    }

    /// A crash may land just after a failed exchange was synced, before its recovery event.
    pub fn pending_overflow(&self, session_id: &str) -> Result<Option<(String, u64)>> {
        let journal = self.load(session_id)?;
        if let Some(Event::ProviderFailed {
            exchange_id,
            error_class,
            request_context_tokens: Some(tokens),
            ..
        }) = recovery_events(&journal.events).next_back()
            && let Some((_, _, recipe)) = journal.provider_request(*exchange_id)
            && !recipe.is_emergency()
        {
            return Ok(Some((error_class.clone(), *tokens)));
        }
        Ok(None)
    }

    pub fn pending_compaction_summary(
        &self,
        session_id: &str,
        turn_id: i64,
    ) -> Result<Option<String>> {
        let journal = self.load(session_id)?;
        Ok(compaction_summary_before(&journal, turn_id, i64::MAX))
    }

    pub fn apply_compaction(
        &self,
        session_id: &str,
        application: CompactionApplication,
    ) -> Result<u64> {
        if application.system_prompt.trim().is_empty() {
            bail!("compaction application has an empty system prompt")
        }
        self.with_writer(session_id, |locked| {
            let journal = &locked.journal;
            let (start, _) = compaction_start_before(journal, i64::MAX)
                .context("session has no pending compaction")?;
            compaction_summary_before(journal, start.seq, i64::MAX)
                .context("pending compaction has no accepted summary")?;
            let to_epoch = context_epoch(journal, i64::MAX).saturating_add(1);
            let mounts = mounts_from_journal(journal)?;
            Self::append_locked(
                locked,
                Event::CompactionApplied {
                    system_prompt: application.system_prompt,
                    after_context_tokens_estimate: application.after_context_tokens_estimate,
                    after_context_window: application.after_context_window,
                    mounts,
                },
            )?;
            Ok(to_epoch)
        })
    }

    #[cfg(test)]
    pub fn append_message(&self, session_id: &str, message: &Message) -> Result<i64> {
        self.append_message_with_bash_calls(session_id, message)
            .map(|item| item.0)
    }

    #[cfg(test)]
    pub fn append_message_with_bash_calls(
        &self,
        session_id: &str,
        message: &Message,
    ) -> Result<(i64, Vec<i64>)> {
        match message {
            Message::User { content } => {
                let session = self.get_session(session_id)?.context("session not found")?;
                let cwd = if session.cwd.is_empty() {
                    "/tmp"
                } else {
                    &session.cwd
                };
                self.start_turn(session_id, cwd, None, content)?;
                let seq = self.load(session_id)?.events.last().unwrap().seq;
                Ok((seq, Vec::new()))
            }
            Message::Assistant { .. } => {
                let turn_id = self.current_turn_id(session_id)?;
                let exchange_id = self.start_test_provider_request(session_id, turn_id)?;
                self.complete_assistant_exchange(session_id, exchange_id, message, None, None)
            }
            Message::System { .. } => Ok((1, Vec::new())),
            Message::Tool { .. } => bail!("Bash results require an internal Bash call identity"),
        }
    }

    #[cfg(test)]
    fn start_test_provider_request(&self, session_id: &str, turn_id: i64) -> Result<i64> {
        let mut request = self.test_request(session_id, "test/model")?;
        if self.resume_reminder_needed(session_id)? {
            request.messages.push(Message::User {
                content: RESUME_PROMPT.into(),
            });
        }
        let native_request = request.json(ModelApi::ChatCompletions)?;
        let recipe = self.request_recipe(
            ModelApi::ChatCompletions.request_format(),
            native_request,
            native_replay_origins(&request.messages),
            None,
        )?;
        self.start_provider_request(
            session_id,
            turn_id,
            ProviderOrigin {
                canonical_model_ref: "test/model".into(),
                provider_id: "test".into(),
                api: "test".into(),
                endpoint: String::new(),
                wire_model: "model".into(),
                effort: None,
            },
            recipe,
        )
    }

    pub fn pending_bash_calls(&self, session_id: &str) -> Result<Vec<PendingBashCall>> {
        let journal = self.load(session_id)?;
        let mut attempts = HashMap::<i64, usize>::new();
        let mut resolved = HashSet::new();
        for line in journal.events.iter() {
            match &line.event {
                Event::BashStarted { call_id } => {
                    *attempts.entry(*call_id).or_default() += 1;
                }
                Event::BashCompleted { call_id, .. } | Event::BashNotAttempted { call_id, .. } => {
                    resolved.insert(*call_id);
                }
                _ => {}
            }
        }
        Ok(journal
            .bash_calls()
            .filter(|(call_id, _, _)| !resolved.contains(call_id))
            .map(|(call_id, provider_call_id, arguments)| PendingBashCall {
                call_id,
                call: ToolCall {
                    id: provider_call_id.to_string(),
                    arguments: arguments.to_string(),
                },
                attempts: attempts.get(&call_id).copied().unwrap_or_default(),
            })
            .collect())
    }

    pub fn start_bash_attempt(&self, session_id: &str, call_id: i64, retry: bool) -> Result<i64> {
        self.with_writer(session_id, |locked| {
            let claim = locked
                .journal
                .bash_claim(call_id)
                .context("locating Bash claim for start persistence")?;
            if claim.resolved {
                bail!("Bash claim is already resolved")
            }
            if claim.started
                && (!retry || bash_risk(claim.arguments)? != crate::bash::BashRisk::Readonly)
            {
                bail!("Bash claim has already started")
            }
            if retry && let Ok((manifest, _)) = self.attachment_paths(session_id) {
                let _ = cleanup_bash_attachments(&manifest, call_id);
            }
            Self::append_locked(locked, Event::BashStarted { call_id })
        })
    }

    pub fn persist_bash_not_attempted(
        &self,
        session_id: &str,
        call_id: i64,
        reason: BashNotAttemptedReason,
        output: &str,
    ) -> Result<i64> {
        self.with_writer(session_id, |locked| {
            let claim = locked
                .journal
                .bash_claim(call_id)
                .context("locating Bash claim for not-attempted persistence")?;
            if claim.started || claim.resolved {
                bail!("Bash claim was already started or resolved")
            }
            Self::append_locked(
                locked,
                Event::BashNotAttempted {
                    call_id,
                    reason,
                    output: output.to_string(),
                },
            )
        })
    }

    pub fn persist_bash_result(
        &self,
        session_id: &str,
        record: BashResultRecord<'_>,
        content: &str,
        attachments: &[PersistedAttachment],
    ) -> Result<i64> {
        let seq = self.with_writer(session_id, |locked| {
            let journal = &locked.journal;
            let claim = journal
                .bash_claim(record.bash_call_id)
                .context("locating Bash claim for result persistence")?;
            if !claim.started {
                bail!("Bash result has no start event")
            }
            if claim.resolved {
                bail!("Bash result already exists")
            }
            if !record.mounts.is_empty() {
                crate::mount::merge(&mut mounts_from_journal(journal)?, record.mounts)?;
            }
            Self::append_locked(
                locked,
                Event::BashCompleted {
                    call_id: record.bash_call_id,
                    outcome: record.outcome.to_string(),
                    output: content.to_string(),
                    exit_code: record.exit_code,
                    duration_ms: record.duration_ms,
                    attachments: attachments.to_vec(),
                    mounts: record.mounts.clone(),
                },
            )
        })?;
        if let Ok((manifest, _)) = self.attachment_paths(session_id) {
            let _ = cleanup_bash_attachments(&manifest, record.bash_call_id);
        }
        Ok(seq)
    }

    pub fn latest_summary_sequence(&self, session_id: &str) -> Result<Option<i64>> {
        let journal = self.load(session_id)?;
        Ok(journal.events.iter().rev().find_map(|line| {
            matches!(line.event, Event::CompactionApplied { .. }).then_some(line.seq)
        }))
    }

    pub fn context_tokens(
        &self,
        session_id: &str,
        config: &Config,
        target: &ResolvedModelRef,
        api: ModelApi,
    ) -> Result<ContextTokenEstimate> {
        let journal = self.load(session_id)?;
        self.context_tokens_for_journal(&journal, config, target, api)
    }

    pub fn queued_context_tokens(
        &self,
        session_id: &str,
        config: &Config,
        target: &ResolvedModelRef,
        api: ModelApi,
    ) -> Result<ContextTokenEstimate> {
        let mut journal = self.load(session_id)?;
        append_queued_turn_projection(&mut journal)?;
        self.context_tokens_for_journal(&journal, config, target, api)
    }

    pub fn projected_compaction_context_tokens(
        &self,
        session_id: &str,
        system_prompt: &str,
        config: &Config,
        target: &ResolvedModelRef,
        api: ModelApi,
    ) -> Result<u64> {
        let mut journal = self.load(session_id)?;
        let mode = compaction_start_before(&journal, i64::MAX)
            .context("session has no pending compaction")?
            .1
            .mode;
        let seq = journal.next_seq();
        Arc::make_mut(&mut journal.events).push(EventLine {
            seq,
            at: now(),
            event: Event::CompactionApplied {
                system_prompt: system_prompt.to_string(),
                after_context_tokens_estimate: 0,
                after_context_window: None,
                mounts: Default::default(),
            },
        });
        if mode == CompactionMode::AwaitUser && queued_prompt(&journal).is_some() {
            append_queued_turn_projection(&mut journal)?;
        }
        Ok(self
            .context_tokens_for_journal(&journal, config, target, api)?
            .tokens)
    }

    fn context_tokens_for_journal(
        &self,
        journal: &Journal,
        config: &Config,
        target: &ResolvedModelRef,
        api: ModelApi,
    ) -> Result<ContextTokenEstimate> {
        let anchor = self.latest_compatible_context_anchor(journal, config, target, api)?;
        let (start, reported) = anchor.unwrap_or_default();
        let (context, media) = Self::context_for_estimate(journal, i64::MAX, start)?;
        let suffix = context
            .get(start..)
            .context("usage anchor exceeds active context")?;
        Ok(ContextTokenEstimate {
            tokens: reported
                .saturating_add(media)
                .saturating_add(estimate_messages_tokens(suffix, config, target, api)),
            reported: anchor.is_some() && suffix.is_empty(),
        })
    }

    fn latest_compatible_context_anchor(
        &self,
        journal: &Journal,
        config: &Config,
        target: &ResolvedModelRef,
        api: ModelApi,
    ) -> Result<Option<(usize, u64)>> {
        let replay_target = ReplayTarget {
            config,
            model: target,
            api,
        };
        // A visibility change invalidates every earlier usage anchor. Search newest first,
        // so old requests (and in particular their omitted objects) need not be rebuilt.
        for line in journal.events.iter().rev() {
            match &line.event {
                Event::CompactionApplied { .. } | Event::AttachmentsOmitted { .. } => break,
                Event::ProviderCompleted {
                    exchange_id,
                    usage: Some(usage),
                    projection,
                    ..
                } => {
                    let (_, origin, recipe) = journal
                        .provider_request(*exchange_id)
                        .context("missing provider request")?;
                    let Some(count) = self.request_context_compatible(
                        journal,
                        *exchange_id,
                        origin,
                        recipe,
                        replay_target,
                    )?
                    else {
                        continue;
                    };
                    let complete = projection.has_complete_output()
                        && projection.native_replay.as_ref().is_none_or(|native| {
                            native_replay_compatible_for_config(
                                &hydrate_native_replay(native, origin),
                                config,
                                target,
                                api,
                            )
                        });
                    if complete && let Some(tokens) = usage.context_total() {
                        return Ok(Some((count + 1, tokens)));
                    }
                    if usage.input_tokens > 0 {
                        return Ok(Some((count, usage.input_tokens)));
                    }
                }
                _ => {}
            }
        }
        Ok(None)
    }

    fn request_context_compatible(
        &self,
        journal: &Journal,
        request_seq: i64,
        origin: &ProviderOrigin,
        recipe: &RequestRecipe,
        target: ReplayTarget<'_>,
    ) -> Result<Option<usize>> {
        if recipe.current_api(origin) != Some(target.api)
            || !context_origin_compatible(target.config, origin, target.model)
        {
            return Ok(None);
        }
        let through_seq = request_seq.saturating_sub(1);
        if recipe.is_emergency() {
            return Ok(None);
        }
        let (historical_context, _) = Self::context_for_estimate(journal, through_seq, 0)?;
        let current_projection = filter_native_replay_for_config(
            &historical_context,
            target.config,
            target.model,
            target.api,
        );
        Ok(
            (native_replay_origins(&current_projection) == recipe.native_replay_origins)
                .then_some(historical_context.len()),
        )
    }

    pub fn acquire_session_lock(&self, session_id: &str) -> Result<SessionLock<'_>> {
        if !valid_session_id(session_id) {
            bail!("session not found: {session_id}")
        }
        let mut locks = self.locks.lock().expect("session lock map poisoned");
        if locks.contains_key(session_id) {
            return Err(anyhow::Error::new(SessionBusy));
        }
        let locked = self.open_locked_session(session_id)?;
        locks.insert(session_id.to_string(), locked);
        Ok(SessionLock {
            store: self,
            session_id: session_id.to_string(),
        })
    }

    pub fn is_session_busy(&self, session_id: &str) -> Result<bool> {
        if !valid_session_id(session_id) {
            bail!("session not found: {session_id}")
        }
        if self
            .locks
            .lock()
            .expect("session lock map poisoned")
            .contains_key(session_id)
        {
            return Ok(true);
        }
        match open_current_locked(&self.session_path(session_id)) {
            Ok(file) => {
                file.unlock()?;
                Ok(false)
            }
            Err(error) if error.downcast_ref::<SessionBusy>().is_some() => Ok(true),
            Err(error) => Err(error),
        }
    }

    pub fn start_provider_request(
        &self,
        session_id: &str,
        turn_id: i64,
        origin: ProviderOrigin,
        recipe: RequestRecipe,
    ) -> Result<i64> {
        let exchange_id = self.with_writer(session_id, |locked| {
            if latest_active_turn_id(&locked.journal) != Some(turn_id) {
                bail!("provider request does not reference the active turn")
            }
            Self::append_locked(
                locked,
                Event::ProviderRequested {
                    turn_id,
                    origin,
                    request_recipe: recipe,
                },
            )
        })?;
        self.reconstruct_provider_request(session_id, exchange_id)
            .with_context(|| {
                format!("verifying persisted provider request recipe {exchange_id}")
            })?;
        Ok(exchange_id)
    }

    pub fn current_turn_id(&self, session_id: &str) -> Result<i64> {
        let journal = self.load(session_id)?;
        latest_active_turn_id(&journal).context("session has no submitted turn")
    }

    #[cfg(test)]
    pub fn complete_assistant_exchange(
        &self,
        session_id: &str,
        exchange_id: i64,
        message: &Message,
        native_response: Option<&Value>,
        usage: Option<&Usage>,
    ) -> Result<(i64, Vec<i64>)> {
        self.complete_assistant_exchange_record(
            session_id,
            exchange_id,
            AssistantCompletion {
                message,
                native_response,
                usage,
                resumable: false,
                response_complete: true,
                context_output_complete: true,
            },
        )
    }

    #[cfg(test)]
    pub fn complete_resumable_assistant_exchange(
        &self,
        session_id: &str,
        exchange_id: i64,
        message: &Message,
        native_response: Option<&Value>,
        usage: Option<&Usage>,
    ) -> Result<(i64, Vec<i64>)> {
        self.complete_assistant_exchange_record(
            session_id,
            exchange_id,
            AssistantCompletion {
                message,
                native_response,
                usage,
                resumable: true,
                response_complete: false,
                context_output_complete: true,
            },
        )
    }

    pub(crate) fn complete_assistant_exchange_record(
        &self,
        session_id: &str,
        exchange_id: i64,
        completion: AssistantCompletion<'_>,
    ) -> Result<(i64, Vec<i64>)> {
        let AssistantCompletion {
            message,
            native_response,
            usage,
            resumable,
            response_complete,
            context_output_complete,
        } = completion;
        let invalid = |reason: String| {
            self.fail_provider_exchange(
                session_id,
                exchange_id,
                ProviderFailure {
                    class: "invalid_response",
                    diagnostic: serde_json::json!({"message": reason}),
                    request_context_tokens: None,
                    partial_response: native_response,
                    usage,
                },
            )?;
            bail!("{reason}")
        };
        let Message::Assistant {
            items,
            native_replay,
        } = message
        else {
            return invalid("provider completion is not an assistant message".into());
        };
        let (origin, first_call) = {
            let journal = self.load(session_id)?;
            let (_, origin, _) = journal
                .provider_request(exchange_id)
                .context("assistant completion has no agent request")?;
            let next_call = journal.bash_calls().map(|call| call.0).max().unwrap_or(0) + 1;
            (origin.clone(), next_call)
        };
        if let Some(native) = native_replay
            && (native.provider_id != origin.provider_id
                || native.model != origin.wire_model
                || origin.api != "test"
                    && (native.endpoint != origin.endpoint || native.api().name() != origin.api))
        {
            return invalid("native replay origin does not match provider request".into());
        }
        let mut provider_call_ids = HashSet::new();
        let mut next_call = first_call;
        let mut persisted = Vec::with_capacity(items.len());
        for item in items {
            if let AssistantItem::BashCall(call) = item
                && !provider_call_ids.insert(&call.id)
            {
                return invalid(format!("duplicate provider tool call id: {}", call.id));
            }
            persisted.push(PersistedAssistantItem::from_assistant(item, &mut next_call));
        }
        let seq = self.append(
            session_id,
            Event::ProviderCompleted {
                exchange_id,
                response_json: self.persist_json(native_response)?,
                usage: usage.cloned(),
                projection: Projection {
                    resumable: first_call == next_call && resumable,
                    incomplete: !response_complete,
                    context_output_incomplete: !context_output_complete,
                    native_replay: native_replay.as_ref().map(|native| native.payload.clone()),
                    items: persisted,
                },
            },
        )?;
        Ok((seq, (first_call..next_call).collect()))
    }

    pub(crate) fn fail_provider_exchange(
        &self,
        session_id: &str,
        exchange_id: i64,
        failure: ProviderFailure<'_>,
    ) -> Result<()> {
        self.append(
            session_id,
            Event::ProviderFailed {
                exchange_id,
                error_class: failure.class.to_string(),
                error: failure.diagnostic,
                request_context_tokens: failure.request_context_tokens,
                partial_response_json: self.persist_json(failure.partial_response)?,
                usage: failure.usage.cloned(),
            },
        )?;
        Ok(())
    }

    pub(crate) fn omit_attachments(&self, session_id: &str, reason: Omission) -> Result<bool> {
        self.with_writer(session_id, |locked| {
            let Some(through) = omission_cutoffs(&locked.journal.events, &reason).next() else {
                return Ok(false);
            };
            Self::append_locked(locked, Event::AttachmentsOmitted { through, reason })?;
            Ok(true)
        })
    }

    pub fn interrupt_provider_exchange(&self, session_id: &str, exchange_id: i64) -> Result<()> {
        self.append(session_id, Event::ProviderInterrupted { exchange_id })?;
        Ok(())
    }

    pub fn request_recipe(
        &self,
        format: &str,
        native_request: Value,
        native_replay_origins: Vec<ReplayOrigin>,
        emergency_elided_call_ids: Option<Vec<i64>>,
    ) -> Result<RequestRecipe> {
        let canonical_sha256 = canonical_sha256(&native_request);
        let Value::Object(mut envelope) = native_request else {
            bail!("provider request is not an object")
        };
        for key in RequestRecipe::REGENERATED_FIELDS {
            envelope.remove(key);
        }
        Ok(RequestRecipe {
            format: format.to_string(),
            native_replay_origins,
            emergency_elided_call_ids,
            envelope,
            canonical_sha256,
        })
    }

    pub fn reconstruct_provider_request(
        &self,
        session_id: &str,
        exchange_id: i64,
    ) -> Result<Value> {
        let journal = self.load(session_id)?;
        self.reconstruct_provider_request_from(&journal, exchange_id)
    }

    fn reconstruct_provider_request_from(
        &self,
        journal: &Journal,
        exchange_id: i64,
    ) -> Result<Value> {
        let (_, origin, recipe) = journal
            .provider_request(exchange_id)
            .with_context(|| format!("provider request not found: {exchange_id}"))?;
        let api = recipe
            .current_api(origin)
            .with_context(|| format!("unsupported provider request format: {}", recipe.format))?;
        let elided = recipe
            .emergency_elided_call_ids
            .as_deref()
            .unwrap_or_default()
            .iter()
            .copied()
            .collect();
        let messages = self.context_until_with_elisions(journal, exchange_id - 1, &elided)?;
        let messages = crate::provider::filter_native_replay_for_origins(
            &messages,
            api,
            &recipe.native_replay_origins,
        );
        let mut body = Request {
            model: ResolvedModelRef {
                canonical: origin.canonical_model_ref.clone(),
                provider_id: origin.provider_id.clone(),
                model_id: origin.wire_model.clone(),
                effort: origin.effort.clone(),
                processing: None,
            },
            cache_key: None,
            messages,
        }
        .json(api)?;
        // Keep the recorded provider options; regenerate only the fields omitted by request_recipe.
        let mut request = recipe.envelope.clone();
        for key in RequestRecipe::REGENERATED_FIELDS {
            if let Some(value) = body.get_mut(key) {
                request.insert(key.into(), value.take());
            }
        }
        let request = Value::Object(request);
        if canonical_sha256(&request) != recipe.canonical_sha256 {
            bail!("reconstructed provider request checksum mismatch")
        }
        Ok(request)
    }

    // Semantic projections over the durable event stream.
    // Keep message positions and replay payloads, but count visible media from
    // metadata only. An existing usage anchor already covers the prefix.
    fn context_for_estimate(
        journal: &Journal,
        max_seq: i64,
        start: usize,
    ) -> Result<(Vec<Message>, u64)> {
        let mut media = 0;
        let projection =
            Self::project_context(journal, max_seq, &HashSet::new(), |index, item| {
                if index >= start {
                    media += crate::provider::attachment_approx_tokens(item.bytes);
                }
                Ok(None)
            })?;
        Ok((projection.messages, media))
    }

    fn context_until_with_elisions(
        &self,
        journal: &Journal,
        max_seq: i64,
        elided_call_ids: &HashSet<i64>,
    ) -> Result<Vec<Message>> {
        Ok(self
            .context_projection(journal, max_seq, elided_call_ids)?
            .messages)
    }

    fn context_projection(
        &self,
        journal: &Journal,
        max_seq: i64,
        elided_call_ids: &HashSet<i64>,
    ) -> Result<ContextProjection> {
        Self::project_context(journal, max_seq, elided_call_ids, |_, item| {
            self.hydrate_attachment(item).map(Some)
        })
    }

    fn project_context(
        journal: &Journal,
        max_seq: i64,
        elided_call_ids: &HashSet<i64>,
        mut visible: impl FnMut(usize, &PersistedAttachment) -> Result<Option<Attachment>>,
    ) -> Result<ContextProjection> {
        let events = &journal.events[..journal.events.len().min(max_seq as usize)];
        let (boundary, system) = events
            .iter()
            .rev()
            .find_map(|line| match &line.event {
                Event::SystemPrompt { content } => Some((line, content)),
                Event::CompactionApplied { system_prompt, .. } => Some((line, system_prompt)),
                _ => None,
            })
            .context("missing persisted system prompt")?;
        let epoch = &events[boundary.seq as usize..];
        // Match each occurrence to the first omission covering it. Later batches must
        // neither move an earlier notice nor count its savings a second time.
        let omissions: Vec<_> = epoch
            .iter()
            .filter_map(|line| match &line.event {
                Event::AttachmentsOmitted { through, reason } => Some((*through, reason)),
                _ => None,
            })
            .collect();
        let mut emergency_saved_tokens = 0u64;
        let mut marker = |seq: i64, item: &PersistedAttachment| {
            let (_, reason) = omissions
                .iter()
                .find(|(through, reason)| seq <= *through && reason.includes(item))?;
            let text = item.marker();
            if matches!(reason, Omission::Emergency) {
                emergency_saved_tokens = emergency_saved_tokens.saturating_add(
                    crate::provider::attachment_approx_tokens(item.bytes)
                        .saturating_sub(crate::provider::approx_tokens(&text)),
                );
            }
            Some(text)
        };
        let mut messages = vec![Message::System {
            content: system.clone(),
        }];
        let mut notice_cost = 0;
        let mut last_input = None;
        let mut result_call_ids = HashMap::new();
        let mut calls = HashMap::new();
        let mut found_elisions = HashSet::new();
        if matches!(boundary.event, Event::CompactionApplied { .. }) {
            messages.push(Message::User {
                content: compaction_checkpoint_for_application(journal, boundary.seq)?.into(),
            });
        }
        let mut previous_location = None;
        for line in epoch {
            match &line.event {
                event @ (Event::PromptMaterialized { .. } | Event::CompactionStarted { .. }) => {
                    let turn = project_turn(event, journal)
                        .context("turn references an unknown queued prompt")?;
                    if let Some(location) =
                        location_context(previous_location, turn.cwd, turn.git_worktree_root)
                    {
                        messages.push(Message::User {
                            content: location.into(),
                        });
                    }
                    previous_location = Some((turn.cwd, turn.git_worktree_root));
                    if matches!(event, Event::PromptMaterialized { .. }) {
                        last_input = Some(messages.len());
                    }
                    let content = match turn.prompt {
                        PersistedUserContent::Text(text) => text.clone().into(),
                        PersistedUserContent::Parts(parts) => {
                            let mut projected = Vec::with_capacity(parts.len());
                            for part in parts {
                                projected.push(match part {
                                    PersistedContentPart::Text { text } => {
                                        ContentPart::Text { text: text.clone() }
                                    }
                                    PersistedContentPart::Attachment(item) => {
                                        if let Some(text) = marker(line.seq, item) {
                                            ContentPart::Text { text }
                                        } else if let Some(attachment) =
                                            visible(messages.len(), item)?
                                        {
                                            ContentPart::Attachment { attachment }
                                        } else {
                                            continue;
                                        }
                                    }
                                });
                            }
                            UserContent::Parts(projected)
                        }
                    };
                    messages.push(Message::User { content });
                }
                Event::ProviderCompleted {
                    exchange_id,
                    projection:
                        Projection {
                            resumable,
                            native_replay,
                            items,
                            ..
                        },
                    ..
                } => {
                    let (turn_id, origin, _) = journal
                        .provider_request(*exchange_id)
                        .context("assistant completion has no request origin")?;
                    let native_replay = native_replay
                        .as_ref()
                        .map(|payload| hydrate_native_replay(payload, origin));
                    for (id, provider_id, _) in
                        items.iter().filter_map(PersistedAssistantItem::bash_call)
                    {
                        calls.insert(id, provider_id);
                    }
                    messages.push(Message::Assistant {
                        items: items
                            .iter()
                            .map(PersistedAssistantItem::assistant_item)
                            .collect(),
                        native_replay,
                    });
                    if *resumable && resume_was_requested(journal, turn_id, line.seq) {
                        messages.push(Message::User {
                            content: RESUME_PROMPT.into(),
                        });
                    }
                }
                event @ (Event::BashCompleted {
                    call_id, output, ..
                }
                | Event::BashNotAttempted {
                    call_id, output, ..
                }) => {
                    let tool_call_id = calls
                        .remove(call_id)
                        .context("Bash result claim missing")?
                        .to_string();
                    let attachments = match event {
                        Event::BashCompleted { attachments, .. } => attachments.as_slice(),
                        _ => &[],
                    };
                    last_input = Some(messages.len());
                    result_call_ids.insert(messages.len(), *call_id);
                    if elided_call_ids.contains(call_id) {
                        found_elisions.insert(*call_id);
                        messages.push(Message::Tool {
                            content: crate::compaction::EMERGENCY_OUTPUT_UNAVAILABLE.into(),
                            attachments: Vec::new(),
                            tool_call_id,
                        });
                        continue;
                    }
                    let mut content = output.clone();
                    let mut retained = Vec::new();
                    for item in attachments {
                        if let Some(text) = marker(line.seq, item) {
                            content.push('\n');
                            content.push_str(&text);
                        } else if let Some(attachment) = visible(messages.len(), item)? {
                            retained.push(attachment);
                        }
                    }
                    messages.push(Message::Tool {
                        content,
                        attachments: retained,
                        tool_call_id,
                    });
                }
                _ => continue,
            }
            for (through, reason) in &omissions {
                if *through != line.seq {
                    continue;
                }
                let notice = reason.notice();
                if matches!(reason, Omission::Emergency) {
                    notice_cost += crate::provider::approx_tokens(&notice);
                }
                match messages.last_mut() {
                    Some(Message::Tool { content, .. }) => {
                        content.push('\n');
                        content.push_str(&notice);
                    }
                    Some(Message::User {
                        content: UserContent::Parts(parts),
                    }) => parts.push(ContentPart::Text { text: notice }),
                    _ => bail!("attachment omission has no target message"),
                }
            }
        }
        if &found_elisions != elided_call_ids {
            bail!("emergency Bash elision references no visible tool result")
        }
        Ok(ContextProjection {
            messages,
            emergency_saved_tokens: emergency_saved_tokens.saturating_sub(notice_cost),
            last_input,
            result_call_ids,
        })
    }

    // Content attachments and provider payload objects.
    fn persist_user_content(&self, content: &UserContent) -> Result<PersistedUserContent> {
        Ok(match content {
            UserContent::Text(text) => PersistedUserContent::Text(text.clone()),
            UserContent::Parts(parts) => PersistedUserContent::Parts(
                parts
                    .iter()
                    .map(|part| {
                        Ok(match part {
                            ContentPart::Text { text } => {
                                PersistedContentPart::Text { text: text.clone() }
                            }
                            ContentPart::Attachment { attachment } => {
                                PersistedContentPart::Attachment(PersistedAttachment::save(
                                    &self.objects_dir(),
                                    attachment,
                                )?)
                            }
                        })
                    })
                    .collect::<Result<_>>()?,
            ),
        })
    }

    pub(crate) fn hydrate_attachment(&self, item: &PersistedAttachment) -> Result<Attachment> {
        let data = self.read_object(&item.object)?;
        if data.len() as u64 != item.bytes {
            bail!("attachment size mismatch: {}", item.object.sha256)
        }
        Ok(Attachment {
            filename: item.filename.clone(),
            media_type: item.media_type.clone(),
            data: data.into(),
        })
    }

    fn write_object(&self, bytes: &[u8]) -> Result<ObjectRef> {
        write_object_to(&self.objects_dir(), bytes)
    }

    fn persist_json(&self, value: Option<&Value>) -> Result<Option<ObjectRef>> {
        value
            .map(serde_json::to_vec)
            .transpose()?
            .map(|bytes| self.write_object(&bytes))
            .transpose()
    }

    fn read_object(&self, object: &ObjectRef) -> Result<Vec<u8>> {
        read_object_from(&self.objects_dir(), &object.sha256)
    }

    // Journal I/O and locking.
    fn append(&self, session_id: &str, event: Event) -> Result<i64> {
        self.with_writer(session_id, |locked| Self::append_locked(locked, event))
    }

    fn append_locked(locked: &mut LockedSession, event: Event) -> Result<i64> {
        let seq = locked.journal.next_seq();
        let line = EventLine {
            seq,
            at: now(),
            event,
        };
        let offset = locked.file.seek(SeekFrom::End(0))?;
        if let Err(error) = write_json_line(&mut locked.file, &line)
            .and_then(|()| locked.file.sync_data().map_err(Into::into))
        {
            let _ = locked.file.set_len(offset);
            return Err(error);
        }
        Arc::make_mut(&mut locked.journal.events).push(line);
        Ok(seq)
    }

    fn with_writer<T>(
        &self,
        session_id: &str,
        operation: impl FnOnce(&mut LockedSession) -> Result<T>,
    ) -> Result<T> {
        let mut locks = self.locks.lock().expect("session lock map poisoned");
        if let Some(locked) = locks.get_mut(session_id) {
            return operation(locked);
        }
        drop(locks);
        let mut locked = self.open_locked_session(session_id)?;
        let result = operation(&mut locked);
        locked.file.unlock()?;
        result
    }

    fn load_optional(&self, session_id: &str) -> Result<Option<Journal>> {
        if !valid_session_id(session_id) {
            return Ok(None);
        }
        if let Some(locked) = self
            .locks
            .lock()
            .expect("session lock map poisoned")
            .get(session_id)
        {
            return Ok(Some(locked.journal.clone()));
        }
        let path = self.session_path(session_id);
        if !path.exists() {
            return Ok(None);
        }
        self.load_path(&path).map(Some)
    }

    fn load(&self, session_id: &str) -> Result<Journal> {
        self.load_optional(session_id)?
            .with_context(|| format!("session not found: {session_id}"))
    }

    fn load_path(&self, path: &Path) -> Result<Journal> {
        let mut file = File::open(path)?;
        let expected = path.file_stem().and_then(|value| value.to_str());
        read_journal(&mut file, expected, false)
    }

    fn open_locked_session(&self, session_id: &str) -> Result<LockedSession> {
        if !valid_session_id(session_id) {
            bail!("session not found: {session_id}")
        }
        let mut file = open_current_locked(&self.session_path(session_id))
            .with_context(|| format!("opening session journal: {session_id}"))?;
        let journal = read_journal(&mut file, Some(session_id), true)?;
        Ok(LockedSession { file, journal })
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        if self.ephemeral {
            let _ = std::fs::remove_dir_all(&self.root);
            let _ = std::fs::remove_dir_all(&self.attachment_scope);
        }
    }
}

pub struct SessionLock<'a> {
    store: &'a Store,
    session_id: String,
}

impl std::fmt::Debug for SessionLock<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionLock")
            .field("session_id", &self.session_id)
            .finish()
    }
}

impl Drop for SessionLock<'_> {
    fn drop(&mut self) {
        if let Some(locked) = self
            .store
            .locks
            .lock()
            .expect("session lock map poisoned")
            .remove(&self.session_id)
        {
            let _ = locked.file.unlock();
        }
    }
}

pub fn stage_bash_attachment(
    manifest: &Path,
    objects_dir: &Path,
    call_id: i64,
    attachment: &Attachment,
) -> Result<()> {
    let parent = manifest
        .parent()
        .context("attachment manifest has no parent")?;
    ensure_private_dir(parent)?;
    ensure_private_dir(objects_dir)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).mode(0o600);
    let mut file = options.open(manifest)?;
    file.lock()?;
    let prefix = complete_prefix(&mut file, true)?;
    let entries = parse_manifest(&prefix)?;
    if entries
        .iter()
        .filter(|entry| entry.call_id == call_id)
        .count()
        >= MAX_BASH_ATTACHMENTS
    {
        file.unlock()?;
        bail!("Bash emitted more than {MAX_BASH_ATTACHMENTS} attachments")
    }
    let attachment = PersistedAttachment::save(objects_dir, attachment)?;
    file.seek(SeekFrom::End(0))?;
    write_json_line(
        &mut file,
        &ManifestEntry {
            call_id,
            attachment,
        },
    )?;
    file.sync_data()?;
    file.unlock()?;
    Ok(())
}

pub fn read_bash_attachments(manifest: &Path, call_id: i64) -> Result<Vec<PersistedAttachment>> {
    let mut file = match OpenOptions::new().read(true).write(true).open(manifest) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    file.lock()?;
    let entries = parse_manifest(&complete_prefix(&mut file, true)?)?
        .into_iter()
        .filter(|entry| entry.call_id == call_id)
        .collect::<Vec<_>>();
    if entries.len() > MAX_BASH_ATTACHMENTS {
        file.unlock()?;
        bail!("Bash emitted more than {MAX_BASH_ATTACHMENTS} attachments")
    }
    file.unlock()?;
    Ok(entries.into_iter().map(|entry| entry.attachment).collect())
}

fn cleanup_bash_attachments(manifest: &Path, call_id: i64) -> Result<()> {
    let mut file = match OpenOptions::new().read(true).write(true).open(manifest) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    file.lock()?;
    let entries = parse_manifest(&complete_prefix(&mut file, true)?)?;
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    for entry in entries.into_iter().filter(|entry| entry.call_id != call_id) {
        write_json_line(&mut file, &entry)?;
    }
    file.sync_data()?;
    file.unlock()?;
    Ok(())
}

fn complete_prefix(file: &mut File, truncate: bool) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let complete = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |position| position + 1);
    if truncate && complete < bytes.len() {
        file.set_len(complete as u64)?;
    }
    bytes.truncate(complete);
    Ok(bytes)
}

fn parse_manifest(bytes: &[u8]) -> Result<Vec<ManifestEntry>> {
    std::str::from_utf8(bytes)?
        .lines()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str(line)
                .with_context(|| format!("decoding attachment manifest line {}", index + 1))
        })
        .collect()
}

fn write_object_to(objects_dir: &Path, bytes: &[u8]) -> Result<ObjectRef> {
    let sha256 = sha256_hex(bytes);
    let path = objects_dir.join(&sha256);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true).mode(0o600);
    let (mut file, created) = match options.open(&path) {
        Ok(file) => (file, true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (
            OpenOptions::new().read(true).write(true).open(&path)?,
            false,
        ),
        Err(error) => return Err(error.into()),
    };
    file.lock()?;
    let mut existing = Vec::new();
    file.read_to_end(&mut existing)?;
    if existing != bytes {
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(bytes)?;
    }
    file.sync_all()?;
    if created {
        sync_dir(objects_dir)?;
    }
    file.unlock()?;
    Ok(ObjectRef { sha256 })
}

fn read_object_from(objects_dir: &Path, sha256: &str) -> Result<Vec<u8>> {
    let path = objects_dir.join(sha256);
    let mut file = File::open(&path).with_context(|| format!("opening object {sha256}"))?;
    file.lock_shared()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    file.unlock()?;
    if sha256_hex(&bytes) != sha256 {
        bail!("object checksum mismatch: {sha256}")
    }
    Ok(bytes)
}

fn journal_version(file: &mut File) -> Result<u32> {
    file.seek(SeekFrom::Start(0))?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line)?;
    if !line.ends_with('\n') {
        bail!("session journal has no complete meta line")
    }
    let meta: MetaVersion = serde_json::from_str(&line).context("decoding session meta")?;
    if meta.kind != "meta" || meta.format != "mu-session" {
        bail!("unsupported session journal format")
    }
    Ok(meta.version)
}

fn open_current_locked(path: &Path) -> Result<File> {
    loop {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(anyhow::Error::new(SessionBusy));
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        let opened = file.metadata()?;
        let current = std::fs::metadata(path)?;
        if opened.dev() == current.dev() && opened.ino() == current.ino() {
            return Ok(file);
        }
        file.unlock()?;
    }
}

fn read_journal(
    file: &mut File,
    expected_id: Option<&str>,
    truncate_incomplete_tail: bool,
) -> Result<Journal> {
    // Check compatibility before a writer can truncate any bytes.
    let version = journal_version(file)?;
    if version != FORMAT_VERSION {
        return Err(UnsupportedSessionVersion {
            session_id: expected_id.map(str::to_owned),
            found: version,
            supported: FORMAT_VERSION,
        }
        .into());
    }
    let bytes = complete_prefix(file, truncate_incomplete_tail)?;
    if bytes.is_empty() {
        bail!("session journal has no complete meta line")
    }
    let text = std::str::from_utf8(&bytes).context("session journal is not UTF-8")?;
    let mut lines = text.lines();
    let meta: Meta = serde_json::from_str(lines.next().context("missing session meta")?)
        .context("decoding session meta")?;
    if meta.kind != "meta" || meta.format != "mu-session" || meta.version != FORMAT_VERSION {
        bail!("unsupported session journal format")
    }
    if !valid_session_id(&meta.session_id) {
        bail!("invalid session id in journal meta")
    }
    if expected_id.is_some_and(|expected| expected != meta.session_id) {
        bail!("session filename does not match meta id")
    }
    let mut events = Vec::new();
    for (index, line) in lines.enumerate() {
        let event: EventLine = serde_json::from_str(line)
            .with_context(|| format!("decoding session event at line {}", index + 2))?;
        let expected = index as i64 + 1;
        if event.seq != expected {
            bail!(
                "noncontiguous session sequence at line {}: expected {}, found {}",
                index + 2,
                expected,
                event.seq
            )
        }
        events.push(event);
    }
    validate_events(&events)?;
    Ok(Journal {
        session_id: meta.session_id,
        events: events.into(),
    })
}

fn validate_events(events: &[EventLine]) -> Result<()> {
    if !matches!(
        events.first().map(|line| &line.event),
        Some(Event::SystemPrompt { .. })
    ) {
        bail!("session journal is missing its initial system prompt")
    }
    let mut exchanges = HashMap::new();
    let mut calls = HashMap::new();
    let mut starts = HashSet::new();
    // Each result is checked against an existing call and must be unique.
    let mut results = HashSet::new();
    let mut unresolved_prompt = None;
    let mut pending_compaction: Option<(i64, CompactionMode, bool)> = None;
    let mut active_turn = None;
    for (index, line) in events.iter().enumerate() {
        match &line.event {
            Event::SystemPrompt { .. } if line.seq != 1 => {
                bail!("system prompt must be the first event")
            }
            Event::PromptMaterialized { prompt_id } => {
                if calls.len() != results.len() {
                    bail!("new turn starts before prior Bash claims are resolved")
                }
                if pending_compaction.is_some() {
                    bail!("normal turn starts while compaction is incomplete")
                }
                if unresolved_prompt.as_ref() != Some(prompt_id) {
                    bail!("turn references an unknown or consumed queued prompt")
                }
                unresolved_prompt = None;
                active_turn = Some(line.seq);
            }
            Event::CompactionStarted { mode, .. } => {
                if calls.len() != results.len() {
                    bail!("new turn starts before prior Bash claims are resolved")
                }
                if pending_compaction.is_some() {
                    bail!("compaction starts before the prior compaction is applied")
                }
                pending_compaction = Some((line.seq, *mode, false));
                active_turn = Some(line.seq);
            }
            Event::PromptQueued { .. } => {
                if pending_compaction.is_some() {
                    bail!("prompt is queued while compaction is incomplete")
                }
                if unresolved_prompt.is_some() {
                    bail!("multiple unresolved queued prompts")
                }
                unresolved_prompt = Some(line.seq);
            }
            Event::ProviderRequested {
                turn_id, origin, ..
            } => {
                if active_turn.as_ref() != Some(turn_id) {
                    bail!("provider request does not reference the active turn")
                }
                if calls.len() != results.len() {
                    bail!("provider request starts before prior Bash claims are resolved")
                }
                if let Some((_, _, accepted)) = &mut pending_compaction {
                    *accepted = false;
                }
                exchanges.insert(line.seq, (*turn_id, origin.api.as_str()));
            }
            Event::ProviderCompleted {
                exchange_id,
                projection,
                ..
            } => {
                let Some(exchange) = exchanges.remove(exchange_id) else {
                    bail!("provider completion references unknown exchange: {exchange_id}")
                };
                let Projection {
                    resumable,
                    incomplete,
                    native_replay,
                    items,
                    ..
                } = projection;
                if exchange.1 != "test"
                    && native_replay
                        .as_ref()
                        .is_some_and(|native| native.api().name() != exchange.1)
                {
                    bail!("native replay protocol does not match provider request")
                }
                let mut provider_ids = HashSet::new();
                for (call_id, provider_id, arguments) in
                    items.iter().filter_map(PersistedAssistantItem::bash_call)
                {
                    if *resumable {
                        bail!("resumable assistant projection has Bash claims")
                    }
                    if !provider_ids.insert(provider_id) {
                        bail!("duplicate provider call id")
                    }
                    if !serde_json::from_str::<Value>(arguments)
                        .is_ok_and(|arguments| arguments.is_object())
                    {
                        bail!("Bash claim arguments are not a JSON object")
                    }
                    if calls.insert(call_id, arguments).is_some() {
                        bail!("duplicate Bash call id: {call_id}")
                    }
                }
                if let Some((turn_id, _, accepted)) = &mut pending_compaction
                    && turn_id == &exchange.0
                    && assistant_summary(*resumable, *incomplete, items).is_some()
                {
                    *accepted = true;
                }
            }
            Event::ProviderFailed { exchange_id, .. }
            | Event::ProviderInterrupted { exchange_id } => {
                if let Event::ProviderFailed {
                    error_class,
                    request_context_tokens,
                    ..
                } = &line.event
                    && matches!(error_class.as_str(), "context_length" | "request_too_large")
                        != request_context_tokens.is_some()
                {
                    bail!("request context estimate must be present exactly for overflow failures")
                }
                let Some(exchange) = exchanges.remove(exchange_id) else {
                    bail!("provider terminal event references unknown exchange: {exchange_id}")
                };
                if let Some((turn_id, _, accepted)) = &mut pending_compaction
                    && turn_id == &exchange.0
                {
                    *accepted = false;
                }
            }
            Event::AttachmentsOmitted { through, reason } => {
                let prior = &events[..index];
                if !omission_cutoffs(prior, reason).any(|seq| seq == *through) {
                    bail!("invalid attachment omission boundary")
                }
                let failure = match recovery_events(prior).next_back() {
                    Some(Event::ProviderFailed {
                        exchange_id,
                        error_class,
                        ..
                    }) => Some((*exchange_id, error_class.as_str())),
                    _ => None,
                };
                match reason {
                    Omission::UnsupportedInput {
                        exchange_id: Some(id),
                        ..
                    } if failure != Some((*id, "unsupported_input")) => {
                        bail!("audio omission must follow its unsupported input failure")
                    }
                    Omission::RequestTooLarge
                        if !matches!(failure, Some((_, "request_too_large"))) =>
                    {
                        bail!("size omission must follow its size failure")
                    }
                    Omission::Emergency if pending_compaction.is_none() => {
                        bail!("emergency omission outside compaction")
                    }
                    _ => {}
                }
            }
            Event::BashStarted { call_id } => {
                let Some(arguments) = calls.get(call_id) else {
                    bail!("Bash start references unknown call: {call_id}")
                };
                if results.contains(call_id) {
                    bail!("Bash start follows its result: {call_id}")
                }
                let risk = bash_risk(arguments)?;
                if !starts.insert(*call_id) && risk != crate::bash::BashRisk::Readonly {
                    bail!("non-readonly Bash claim has multiple starts: {call_id}")
                }
            }
            Event::BashCompleted {
                call_id,
                outcome,
                exit_code,
                ..
            } => {
                if !calls.contains_key(call_id) {
                    bail!("Bash result references unknown call: {call_id}")
                }
                if !starts.contains(call_id) {
                    bail!("Bash result references an unstarted call: {call_id}")
                }
                if !results.insert(call_id) {
                    bail!("duplicate Bash result: {call_id}")
                }
                if !matches!(outcome.as_str(), "completed" | "error" | "interrupted")
                    || (outcome == "completed") != exit_code.is_some()
                {
                    bail!("Bash result outcome does not match its exit code")
                }
            }
            Event::BashNotAttempted { call_id, .. } => {
                if !calls.contains_key(call_id) {
                    bail!("not-attempted Bash result references unknown call: {call_id}")
                }
                if starts.contains(call_id) {
                    bail!("not-attempted Bash result references a started call: {call_id}")
                }
                if !results.insert(call_id) {
                    bail!("duplicate Bash result: {call_id}")
                }
            }
            Event::CompactionApplied { system_prompt, .. } => {
                let Some((_, mode, accepted)) = pending_compaction.take() else {
                    bail!("compaction application references no pending compaction")
                };
                if !accepted {
                    bail!("compaction application has no accepted summary")
                }
                if system_prompt.trim().is_empty() {
                    bail!("compaction application has an empty system prompt")
                }
                active_turn = (mode == CompactionMode::ContinueTurn).then_some(line.seq);
            }
            _ => {}
        }
    }
    Ok(())
}

fn mounts_from_journal(journal: &Journal) -> Result<crate::mount::Mounts> {
    let (mut mounts, start) = journal
        .events
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, line)| match &line.event {
            Event::CompactionApplied { mounts, .. } => Some((mounts.clone(), i + 1)),
            _ => None,
        })
        .unwrap_or_default();
    for line in &journal.events[start..] {
        match &line.event {
            Event::BashCompleted { mounts: delta, .. }
            | Event::MountsRegistered { mounts: delta } => {
                crate::mount::merge(&mut mounts, delta).context("reconstructing session mounts")?;
            }
            _ => {}
        }
    }
    Ok(mounts)
}

fn latest_active_turn_id(journal: &Journal) -> Option<i64> {
    for line in journal.events.iter().rev() {
        match &line.event {
            Event::PromptMaterialized { .. } | Event::CompactionStarted { .. } => {
                return Some(line.seq);
            }
            Event::CompactionApplied { .. } => return continuation_turn_id(journal, line.seq),
            _ => {}
        }
    }
    None
}

fn context_epoch(journal: &Journal, max_seq: i64) -> u64 {
    journal
        .events
        .iter()
        .filter(|line| line.seq <= max_seq)
        .filter(|line| matches!(line.event, Event::CompactionApplied { .. }))
        .count() as u64
}

#[derive(Clone, Copy)]
struct CompactionProjection {
    trigger: CompactionTrigger,
    mode: CompactionMode,
    before_context_tokens: u64,
    before_context_window: Option<u64>,
}

struct TurnProjection<'a> {
    cwd: &'a str,
    git_worktree_root: Option<&'a str>,
    prompt: &'a PersistedUserContent,
    compaction: Option<CompactionProjection>,
}

impl TurnProjection<'_> {
    fn transcript_prompt(&self) -> TranscriptPrompt {
        let attachments = match self.prompt {
            PersistedUserContent::Text(_) => Vec::new(),
            PersistedUserContent::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    PersistedContentPart::Attachment(item) => Some(item.clone()),
                    PersistedContentPart::Text { .. } => None,
                })
                .collect(),
        };
        TranscriptPrompt {
            text: user_text(self.prompt),
            attachments,
            cwd: self.cwd.to_owned(),
            internal: self.compaction.is_some(),
        }
    }
}

fn queued_prompt(journal: &Journal) -> Option<&EventLine> {
    for line in journal.events.iter().rev() {
        match line.event {
            Event::PromptQueued { .. } => return Some(line),
            Event::PromptMaterialized { .. } => return None,
            _ => {}
        }
    }
    None
}

fn project_turn<'a>(event: &'a Event, journal: &'a Journal) -> Option<TurnProjection<'a>> {
    match event {
        Event::PromptMaterialized { prompt_id } => {
            let Event::PromptQueued {
                cwd,
                git_worktree_root,
                prompt,
                ..
            } = journal.event(*prompt_id)?
            else {
                return None;
            };
            Some(TurnProjection {
                cwd,
                git_worktree_root: git_worktree_root.as_deref(),
                prompt,
                compaction: None,
            })
        }
        Event::CompactionStarted {
            cwd,
            prompt,
            trigger,
            mode,
            before_context_tokens,
            before_context_window,
            ..
        } => Some(TurnProjection {
            cwd,
            git_worktree_root: None,
            prompt,
            compaction: Some(CompactionProjection {
                trigger: *trigger,
                mode: *mode,
                before_context_tokens: *before_context_tokens,
                before_context_window: *before_context_window,
            }),
        }),
        _ => None,
    }
}

fn compaction_start_before(
    journal: &Journal,
    max_seq: i64,
) -> Option<(&EventLine, CompactionProjection)> {
    for line in journal
        .events
        .iter()
        .rev()
        .filter(|line| line.seq <= max_seq)
    {
        match &line.event {
            Event::CompactionStarted {
                trigger,
                mode,
                before_context_tokens,
                before_context_window,
                ..
            } => {
                return Some((
                    line,
                    CompactionProjection {
                        trigger: *trigger,
                        mode: *mode,
                        before_context_tokens: *before_context_tokens,
                        before_context_window: *before_context_window,
                    },
                ));
            }
            Event::CompactionApplied { .. } => return None,
            _ => {}
        }
    }
    None
}

fn elapsed_ms_between(start: &EventLine, end: &EventLine) -> u64 {
    let timestamp = |line: &EventLine| chrono::DateTime::parse_from_rfc3339(&line.at).ok();
    timestamp(start)
        .zip(timestamp(end))
        .map_or(0, |(start, end)| {
            (end - start).num_milliseconds().max(0) as u64
        })
}

fn compaction_summary_before(journal: &Journal, turn_id: i64, max_seq: i64) -> Option<String> {
    let exchange_id = journal
        .events
        .iter()
        .rev()
        .filter(|line| line.seq <= max_seq)
        .find_map(|line| match &line.event {
            Event::ProviderRequested {
                turn_id: request_turn,
                ..
            } if *request_turn == turn_id => Some(line.seq),
            _ => None,
        })?;
    journal
        .events
        .iter()
        .rev()
        .filter(|line| line.seq <= max_seq)
        .find_map(|line| match &line.event {
            Event::ProviderCompleted {
                exchange_id: completed_exchange,
                projection:
                    Projection {
                        resumable,
                        incomplete,
                        items,
                        ..
                    },
                ..
            } if *completed_exchange == exchange_id => {
                assistant_summary(*resumable, *incomplete, items)
            }
            _ => None,
        })
}

fn compaction_checkpoint_for_application(journal: &Journal, seq: i64) -> Result<String> {
    let (start, compaction) = compaction_start_before(journal, seq.saturating_sub(1))
        .context("compaction application has no pending compaction")?;
    let summary = compaction_summary_before(journal, start.seq, seq.saturating_sub(1))
        .context("compaction application has no accepted summary")?;
    Ok(crate::compaction::checkpoint(
        &summary,
        compaction.mode,
        context_epoch(journal, seq),
    ))
}

fn continuation_turn_id(journal: &Journal, seq: i64) -> Option<i64> {
    compaction_start_before(journal, seq.saturating_sub(1))
        .filter(|(_, compaction)| compaction.mode == CompactionMode::ContinueTurn)
        .map(|_| seq)
}

fn resume_was_requested(journal: &Journal, turn_id: i64, after_seq: i64) -> bool {
    for line in journal.events.iter().filter(|line| line.seq > after_seq) {
        match &line.event {
            Event::PromptMaterialized { .. } | Event::CompactionStarted { .. } => return false,
            Event::ProviderRequested {
                turn_id: request_turn,
                ..
            } if *request_turn == turn_id => return true,
            _ => {}
        }
    }
    false
}

fn append_queued_turn_projection(journal: &mut Journal) -> Result<()> {
    let prompt_id = queued_prompt(journal)
        .context("session has no queued prompt")?
        .seq;
    let seq = journal.next_seq();
    Arc::make_mut(&mut journal.events).push(EventLine {
        seq,
        at: now(),
        event: Event::PromptMaterialized { prompt_id },
    });
    Ok(())
}

fn bash_risk(arguments: &str) -> Result<crate::bash::BashRisk> {
    let arguments: Value =
        serde_json::from_str(arguments).context("parsing persisted Bash arguments")?;
    arguments
        .get("risk")
        .and_then(Value::as_str)
        .and_then(|risk| risk.parse().ok())
        .context("persisted Bash claim has no valid risk")
}

fn is_semantic(event: &Event) -> bool {
    matches!(
        event,
        Event::SystemPrompt { .. }
            | Event::PromptMaterialized { .. }
            | Event::CompactionStarted { .. }
            | Event::CompactionApplied { .. }
            | Event::BashCompleted { .. }
            | Event::BashNotAttempted { .. }
            | Event::ProviderCompleted { .. }
    )
}

fn reported_context_tokens_before(journal: &Journal, max_seq: i64) -> Option<u64> {
    // Any later semantic change invalidates the reported total.
    let last = journal.events.iter().rfind(|line| {
        line.seq <= max_seq
            && (is_semantic(&line.event) || matches!(line.event, Event::AttachmentsOmitted { .. }))
    })?;
    let Event::ProviderCompleted {
        exchange_id,
        usage: Some(usage),
        projection,
        ..
    } = &last.event
    else {
        return None;
    };
    let (_, origin, recipe) = journal.provider_request(*exchange_id)?;
    recipe.current_api(origin)?;
    if !projection.has_complete_output() {
        return None;
    }
    usage.context_total()
}

fn hydrate_native_replay(payload: &NativeReplayPayload, origin: &ProviderOrigin) -> NativeReplay {
    NativeReplay {
        provider_id: origin.provider_id.clone(),
        endpoint: origin.endpoint.clone(),
        model: origin.wire_model.clone(),
        payload: payload.clone(),
    }
}

#[derive(Clone, Copy)]
struct ReplayTarget<'a> {
    config: &'a Config,
    model: &'a ResolvedModelRef,
    api: ModelApi,
}

fn context_origin_compatible(
    config: &Config,
    origin: &ProviderOrigin,
    target: &ResolvedModelRef,
) -> bool {
    if origin.wire_model != target.model_id {
        return false;
    }
    if config
        .model_config(&origin.provider_id, &origin.wire_model)
        .is_some()
    {
        config.replay_key(&origin.provider_id, &origin.wire_model)
            == config.replay_key(&target.provider_id, &target.model_id)
    } else {
        origin.provider_id == target.provider_id
    }
}

fn user_text(content: &PersistedUserContent) -> String {
    match content {
        PersistedUserContent::Text(text) => text.clone(),
        PersistedUserContent::Parts(parts) => parts
            .iter()
            .filter_map(|part| match part {
                PersistedContentPart::Text { text } => Some(text.as_str()),
                PersistedContentPart::Attachment(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn location_context(
    previous: Option<(&str, Option<&str>)>,
    cwd: &str,
    git_worktree_root: Option<&str>,
) -> Option<String> {
    if previous == Some((cwd, git_worktree_root)) {
        return None;
    }
    let mut lines = if previous.is_none() {
        vec!["[environment]".to_string()]
    } else {
        vec!["<system-reminder>".to_string()]
    };
    if let Some(root) = git_worktree_root {
        lines.push(format!("git worktree root: {root}"));
    } else if previous.is_some_and(|(_, old_git)| old_git.is_some()) {
        lines.push("git worktree root: (none)".to_string());
    }
    lines.push(format!("current working directory: {cwd}"));
    if previous.is_some() {
        lines.push("</system-reminder>".to_string());
    }
    Some(lines.join("\n"))
}

fn project_session(journal: &Journal) -> Session {
    let mut queued = None;
    let mut cwd = "";
    let mut title = None;
    let mut last_model = None;
    let mut model_from_queue = false;
    for line in journal.events.iter() {
        match &line.event {
            Event::ProviderRequested { origin, .. } => {
                last_model = Some(&origin.canonical_model_ref);
                model_from_queue = false;
            }
            Event::PromptQueued {
                cwd: location,
                model,
                prompt,
                ..
            } => {
                cwd = location.as_str();
                last_model = Some(model);
                model_from_queue = true;
                queued = Some(prompt);
            }
            Event::PromptMaterialized { .. } => {
                let prompt = queued.take().expect("validated prompt");
                title.get_or_insert_with(|| user_text(prompt).chars().take(60).collect());
            }
            _ => {}
        }
    }
    Session {
        id: journal.session_id.clone(),
        cwd: cwd.to_owned(),
        last_model: last_model.cloned(),
        model_from_queue,
        title,
    }
}

fn activity_at(journal: &Journal) -> &str {
    journal
        .events
        .last()
        .expect("validated journal has a system prompt")
        .at
        .as_str()
}

fn valid_session_id(id: &str) -> bool {
    id.len() == 12
        && id.starts_with("ses_")
        && id[4..]
            .bytes()
            .all(|byte| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&byte))
}

fn incomplete_session_initialization(path: &Path) -> Result<bool> {
    // A fresh journal becomes listable only after both meta and system-prompt
    // lines are durable. Listing also hides a genuinely truncated one-line
    // journal; opening that session directly still reports the corruption.
    let bytes = std::fs::read(path)?;
    Ok(bytes.iter().filter(|byte| **byte == b'\n').count() < 2)
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn write_json_line(file: &mut File, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *file, value)?;
    file.write_all(b"\n")?;
    Ok(())
}

pub(crate) fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    crate::random::hex(&Sha256::digest(bytes))
}

fn canonical_sha256(value: &Value) -> String {
    struct HashWriter(Sha256);
    impl Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, value).expect("serializing a JSON value cannot fail");
    crate::random::hex(&writer.0.finalize())
}

#[cfg(test)]
fn test_origin(model: &ResolvedModelRef, api: ModelApi) -> ProviderOrigin {
    ProviderOrigin {
        canonical_model_ref: model.canonical.clone(),
        provider_id: model.provider_id.clone(),
        api: api.name().into(),
        endpoint: match api {
            ModelApi::ChatCompletions => "http://localhost/chat/completions",
            ModelApi::Responses => "http://localhost/responses",
            ModelApi::AnthropicMessages => "https://example.test/v1/messages",
        }
        .into(),
        wire_model: model.model_id.clone(),
        effort: model.effort.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModelConfig, OrderedMap, ProviderConfig};
    use crate::provider::{Message, NativeReplayPayload};

    fn test_session() -> (Store, Session) {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        (store, session)
    }

    fn claim_bash(store: &Store, id: &str, risk: &str, names: &[&str]) -> Vec<i64> {
        let calls = names
            .iter()
            .map(|name| ToolCall {
                id: name.to_string(),
                arguments: serde_json::json!({"title": "inspect", "risk": risk, "command": "true"})
                    .to_string(),
            })
            .collect();
        let message = Message::assistant(None, None, Some(calls), None);
        let (_, ids) = store.append_message_with_bash_calls(id, &message).unwrap();
        ids
    }

    fn complete_bash(
        store: &Store,
        id: &str,
        call_id: i64,
        output: &str,
        attachments: &[PersistedAttachment],
    ) {
        store.start_bash_attempt(id, call_id, false).unwrap();
        store
            .persist_bash_result(
                id,
                BashResultRecord {
                    bash_call_id: call_id,
                    outcome: "completed",
                    exit_code: Some(0),
                    duration_ms: Some(7),
                    mounts: &Default::default(),
                },
                output,
                attachments,
            )
            .unwrap();
    }

    fn answer(store: &Store, id: &str, text: &str) {
        let message = Message::assistant(Some(text.into()), None, None, None);
        store.append_message(id, &message).unwrap();
    }

    fn resumable_answer(store: &Store, id: &str, turn: i64) {
        let exchange = store.start_test_provider_request(id, turn).unwrap();
        store
            .complete_resumable_assistant_exchange(
                id,
                exchange,
                &Message::assistant(None, None, None, None),
                None,
                None,
            )
            .unwrap();
    }

    fn context_test_config(source_key: Option<&str>, target_key: Option<&str>) -> Config {
        let provider = |replay_key: Option<&str>| ProviderConfig {
            endpoint: "http://localhost/chat/completions".into(),
            api_key_env: String::new(),
            models: OrderedMap::from_iter([(
                "model".into(),
                ModelConfig {
                    context_window: Some(200_000),
                    supported_efforts: None,
                    replay_key: replay_key.map(str::to_string),
                },
            )]),
        };
        Config {
            providers: OrderedMap::from_iter([
                ("source".into(), provider(source_key)),
                ("target".into(), provider(target_key)),
            ]),
            output: Default::default(),
            trap: crate::bash::TrapLevel::Off,
            auto_resume: false,
            ..Config::default()
        }
    }

    #[test]
    fn context_tokens_prefer_compatible_provider_anchor_and_estimate_only_the_suffix() {
        let (store, session) = test_session();
        store
            .append_test_agent_exchange(&session.id, "source/model", None, "completed", 100)
            .unwrap();
        let config = context_test_config(Some("shared"), Some("shared"));
        let target = crate::models::resolve_model_ref(&config, "target/model").unwrap();

        assert_eq!(
            store
                .context_tokens(&session.id, &config, &target, ModelApi::ChatCompletions)
                .unwrap(),
            ContextTokenEstimate {
                tokens: 100,
                reported: true
            }
        );
        assert!(
            !store
                .context_tokens(&session.id, &config, &target, ModelApi::Responses)
                .unwrap()
                .reported
        );

        let incompatible = context_test_config(Some("source"), Some("target"));
        let incompatible_target =
            crate::models::resolve_model_ref(&incompatible, "target/model").unwrap();
        assert!(
            !store
                .context_tokens(
                    &session.id,
                    &incompatible,
                    &incompatible_target,
                    ModelApi::ChatCompletions,
                )
                .unwrap()
                .reported
        );

        store
            .start_turn(&session.id, "/tmp", None, &"12345678".into())
            .unwrap();
        let estimate = store
            .context_tokens(&session.id, &config, &target, ModelApi::ChatCompletions)
            .unwrap();
        assert!(!estimate.reported);
        assert!(estimate.tokens > 100);
    }

    #[test]
    fn queued_context_projection_matches_materialized_turn() {
        let (store, session) = test_session();
        store
            .append_test_agent_exchange(&session.id, "source/model", None, "completed", 100)
            .unwrap();
        store
            .queue_prompt(
                &session.id,
                "/other",
                Some("/repo"),
                &"12345678".into(),
                "target/model",
                crate::bash::TrapLevel::All,
            )
            .unwrap();
        assert_eq!(
            store.pending_trap_level(&session.id).unwrap(),
            crate::bash::TrapLevel::All
        );
        assert_eq!(
            store.get_session(&session.id).unwrap().unwrap().cwd,
            "/other"
        );
        let config = context_test_config(Some("shared"), Some("shared"));
        let target = crate::models::resolve_model_ref(&config, "target/model").unwrap();

        let projected = store
            .queued_context_tokens(&session.id, &config, &target, ModelApi::ChatCompletions)
            .unwrap();
        assert!(!projected.reported);
        assert!(projected.tokens > 100, "{projected:?}");

        store.materialize_queued_prompt(&session.id).unwrap();
        let materialized = store
            .audit_events(&session.id)
            .unwrap()
            .into_iter()
            .find(|event| event["type"] == "prompt_materialized")
            .unwrap();
        assert!(materialized["prompt_id"].is_i64());
        for field in ["cwd", "git_worktree_root", "prompt"] {
            assert!(materialized.get(field).is_none(), "unexpected {field}");
        }
        assert_eq!(
            projected,
            store
                .context_tokens(&session.id, &config, &target, ModelApi::ChatCompletions,)
                .unwrap()
        );
    }

    #[test]
    fn incomplete_retained_output_anchors_at_reported_input() {
        let (store, session) = test_session();
        let turn = store
            .start_turn(&session.id, "/tmp", None, &"test".into())
            .unwrap();
        let api = ModelApi::ChatCompletions;
        let request = store.test_request(&session.id, "source/model").unwrap();
        let native = request.json(api).unwrap();
        let exchange = store
            .record_request(&session.id, turn, api, &request, &native)
            .unwrap();
        store
            .complete_assistant_exchange_record(
                &session.id,
                exchange,
                AssistantCompletion {
                    message: &Message::assistant(Some("12345678".into()), None, None, None),
                    native_response: None,
                    usage: Some(&Usage {
                        input_tokens: 80,
                        output_tokens: 20,
                        total_tokens: 100,
                        ..Usage::default()
                    }),
                    resumable: false,
                    response_complete: true,
                    context_output_complete: false,
                },
            )
            .unwrap();
        let config = context_test_config(None, None);
        let target = crate::models::resolve_model_ref(&config, "source/model").unwrap();

        let estimate = store
            .context_tokens(&session.id, &config, &target, ModelApi::ChatCompletions)
            .unwrap();
        assert!(!estimate.reported);
        assert!(estimate.tokens > 80 && estimate.tokens < 100);
    }

    #[test]
    fn context_anchor_uses_recorded_replay_selection_after_config_drift() {
        let (store, session) = test_session();
        let turn = store
            .start_turn(&session.id, "/tmp", None, &"test".into())
            .unwrap();
        let api = ModelApi::Responses;
        let request = store.test_request(&session.id, "target/model").unwrap();
        let native = request.json(api).unwrap();
        let replay_exchange = store
            .record_request(&session.id, turn, api, &request, &native)
            .unwrap();
        store
            .complete_assistant_exchange(
                &session.id,
                replay_exchange,
                &Message::assistant(
                    Some("answer".into()),
                    None,
                    None,
                    Some(NativeReplay {
                        provider_id: "target".into(),
                        endpoint: "http://localhost/responses".into(),
                        model: "model".into(),
                        payload: NativeReplayPayload::ResponsesOutput(vec![
                            serde_json::json!({
                                "type": "reasoning",
                                "encrypted_content": "opaque",
                            }),
                            serde_json::json!({
                                "type": "message",
                                "content": [{"type": "output_text", "text": "answer"}],
                            }),
                        ]),
                    }),
                ),
                None,
                None,
            )
            .unwrap();
        let replay_config = |source_key| {
            let mut config = context_test_config(Some(source_key), Some("shared"));
            for (_, provider) in config.providers.iter_mut() {
                provider.endpoint = "http://localhost/responses".into();
            }
            config
        };
        let config = replay_config("shared");
        let target = crate::models::resolve_model_ref(&config, "source/model").unwrap();
        let mut request = store.test_request(&session.id, "source/model").unwrap();
        request.messages =
            filter_native_replay_for_config(&request.messages, &config, &target, api);
        assert_eq!(native_replay_origins(&request.messages).len(), 1);
        let native = request.json(api).unwrap();
        let exchange = store
            .record_request(&session.id, turn, api, &request, &native)
            .unwrap();
        store
            .complete_assistant_exchange(
                &session.id,
                exchange,
                &Message::assistant(Some("done".into()), None, None, None),
                None,
                Some(&Usage {
                    input_tokens: 180,
                    output_tokens: 20,
                    total_tokens: 200,
                    ..Usage::default()
                }),
            )
            .unwrap();
        assert_eq!(
            store
                .context_tokens(&session.id, &config, &target, ModelApi::Responses)
                .unwrap(),
            ContextTokenEstimate {
                tokens: 200,
                reported: true,
            }
        );

        let config = replay_config("changed");
        let target = crate::models::resolve_model_ref(&config, "source/model").unwrap();
        assert!(
            !store
                .context_tokens(&session.id, &config, &target, ModelApi::Responses)
                .unwrap()
                .reported
        );
    }

    #[test]
    fn projected_compaction_context_matches_applied_journal() {
        let (store, session) = test_session();
        let wrapper = crate::mount::Mount {
            program: "/bin/echo".into(),
            args: vec![],
            cwd: "/tmp".into(),
        };
        let mounts = [("before".into(), wrapper.clone())].into();
        store.register_mounts(&session.id, &mounts).unwrap();
        store
            .start_turn(&session.id, "/tmp", None, &"test".into())
            .unwrap();
        store
            .queue_prompt(
                &session.id,
                "/other",
                Some("/repo"),
                &"queued".into(),
                "source/model",
                crate::bash::TrapLevel::Destructive,
            )
            .unwrap();
        store
            .start_compaction_turn(
                &session.id,
                CompactionStart {
                    cwd: "/tmp",
                    prompt: &"compact".into(),
                    trap: crate::bash::TrapLevel::Reversible,
                    trigger: CompactionTrigger::Manual,
                    mode: CompactionMode::AwaitUser,
                    before_context_tokens: 100,
                    before_context_window: Some(200_000),
                },
            )
            .unwrap();
        assert_eq!(
            store.pending_trap_level(&session.id).unwrap(),
            crate::bash::TrapLevel::Reversible
        );
        answer(&store, &session.id, "summary");
        let config = context_test_config(None, None);
        let target = crate::models::resolve_model_ref(&config, "source/model").unwrap();
        let projected = store
            .projected_compaction_context_tokens(
                &session.id,
                "refreshed system prompt",
                &config,
                &target,
                ModelApi::ChatCompletions,
            )
            .unwrap();

        store
            .apply_compaction(
                &session.id,
                CompactionApplication {
                    system_prompt: "refreshed system prompt".into(),
                    after_context_tokens_estimate: projected,
                    after_context_window: Some(200_000),
                },
            )
            .unwrap();
        assert!(
            matches!(&store.load(&session.id).unwrap().events.last().unwrap().event,
            Event::CompactionApplied { mounts: snapshot, .. } if snapshot == &mounts)
        );
        assert!(store.current_turn_id(&session.id).is_err());
        let after = [("after".into(), wrapper)].into();
        store.register_mounts(&session.id, &after).unwrap();
        let mut expected = mounts;
        crate::mount::merge(&mut expected, &after).unwrap();
        assert_eq!(
            Store::open(&store.root)
                .unwrap()
                .mounts(&session.id)
                .unwrap(),
            expected
        );
        store.materialize_queued_prompt(&session.id).unwrap();

        assert_eq!(
            projected,
            store
                .context_tokens(&session.id, &config, &target, ModelApi::ChatCompletions,)
                .unwrap()
                .tokens
        );
    }

    #[test]
    fn context_preserves_user_and_tool_attachments() {
        let (store, session) = test_session();
        let image = Attachment {
            filename: "image.png".into(),
            media_type: "image/png".into(),
            data: [1, 2, 3].into(),
        };
        let prompt = UserContent::Parts(vec![
            ContentPart::Text {
                text: "before".into(),
            },
            ContentPart::Attachment {
                attachment: image.clone(),
            },
            ContentPart::Text {
                text: "after".into(),
            },
        ]);
        store
            .start_turn(&session.id, "/tmp", None, &prompt)
            .unwrap();
        let call_id = claim_bash(&store, &session.id, "readonly", &["call"])[0];
        let tool = Attachment {
            filename: "result.png".into(),
            media_type: "image/png".into(),
            data: [4, 5, 6].into(),
        };
        complete_bash(
            &store,
            &session.id,
            call_id,
            "result",
            &[PersistedAttachment::save(&store.objects_dir(), &tool).unwrap()],
        );
        let context = store.load_context_messages(&session.id).unwrap();
        let [
            ..,
            Message::User {
                content: UserContent::Parts(parts),
            },
            Message::Assistant { .. },
            Message::Tool {
                content,
                attachments,
                ..
            },
        ] = context.as_slice()
        else {
            panic!("unexpected attachment context: {context:?}")
        };
        assert!(matches!(parts.as_slice(), [
            ContentPart::Text { text: before }, ContentPart::Attachment { attachment }, ContentPart::Text { text: after },
        ] if before == "before" && attachment == &image && after == "after"));
        assert_eq!(content, "result");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0], tool);
        let config = context_test_config(None, None);
        let target = crate::models::resolve_model_ref(&config, "source/model").unwrap();
        let api = ModelApi::ChatCompletions;
        assert_eq!(
            store
                .context_tokens(&session.id, &config, &target, api)
                .unwrap()
                .tokens,
            estimate_messages_tokens(&context, &config, &target, api)
        );
    }

    #[test]
    fn size_repair_during_compaction_survives_reopen_and_overlapping_audio_omission() {
        let (store, session) = test_session();
        let id = &session.id;
        let part = |mime: &str| ContentPart::Attachment {
            attachment: Attachment {
                filename: "input".into(),
                media_type: mime.into(),
                data: mime.as_bytes().into(),
            },
        };
        let image = part("image/png");
        let audio = part("audio/wav");
        let prompt = UserContent::Parts(vec![image, audio.clone()]);
        let first = store.start_turn(id, "/tmp", None, &prompt).unwrap();
        answer(&store, id, "observed");
        let second = store
            .start_turn(id, "/tmp", None, &UserContent::Parts(vec![audio]))
            .unwrap();
        let turn = store
            .start_compaction_turn(
                id,
                CompactionStart {
                    cwd: "/tmp",
                    prompt: &"compact".into(),
                    trap: crate::bash::TrapLevel::Off,
                    trigger: CompactionTrigger::Manual,
                    mode: CompactionMode::ContinueTurn,
                    before_context_tokens: 100,
                    before_context_window: None,
                },
            )
            .unwrap();
        store
            .omit_attachments(
                id,
                Omission::UnsupportedInput {
                    exchange_id: None,
                    detail: "no audio".into(),
                },
            )
            .unwrap();
        let exchange = store.start_test_provider_request(id, turn).unwrap();
        store
            .fail_provider_exchange(
                id,
                exchange,
                ProviderFailure {
                    class: "request_too_large",
                    diagnostic: Value::Null,
                    request_context_tokens: Some(456),
                    partial_response: None,
                    usage: None,
                },
            )
            .unwrap();
        let binding = crate::mount::Mount {
            program: "/bin/echo".into(),
            args: vec![],
            cwd: "/tmp".into(),
        };
        store
            .register_mounts(id, &[("before".into(), binding.clone())].into())
            .unwrap();
        let reopened = Store::open(&store.root).unwrap();
        assert_eq!(
            reopened.pending_overflow(id).unwrap(),
            Some(("request_too_large".into(), 456))
        );
        assert!(
            reopened
                .omit_attachments(id, Omission::RequestTooLarge)
                .unwrap()
        );
        assert!(
            !reopened
                .omit_attachments(id, Omission::RequestTooLarge)
                .unwrap()
        );
        reopened
            .register_mounts(id, &[("after".into(), binding)].into())
            .unwrap();
        assert!(!reopened.pending_compaction(id).unwrap().unwrap().emergency);
        assert!(reopened.pending_overflow(id).unwrap().is_none());
        let events = reopened.audit_events(id).unwrap();
        let cutoffs: Vec<_> = events
            .iter()
            .filter_map(|e| e.get("through").and_then(Value::as_i64))
            .collect();
        assert_eq!(cutoffs, [second, first]);
        let prior = reopened
            .reconstruct_provider_request(id, exchange)
            .unwrap()
            .to_string();
        assert!(prior.contains("image/png"));
        let next = reopened.start_test_provider_request(id, turn).unwrap();
        let current = reopened
            .reconstruct_provider_request(id, next)
            .unwrap()
            .to_string();
        assert!(!current.contains("image/png"));
        assert_eq!(current.matches("Audio omitted:").count(), 2);
        assert_eq!(current.matches("no audio").count(), 1);
        assert_eq!(current.matches("load_media <").count(), 3);
    }

    #[test]
    fn emergency_credit_survives_restart_without_hydrating_omitted_objects() {
        let (store, session) = test_session();
        let id = &session.id;
        store.start_turn(id, "/tmp", None, &"work".into()).unwrap();
        let call = claim_bash(&store, id, "readonly", &["show"])[0];
        let image = Attachment {
            filename: "test.png".into(),
            media_type: "image/png".into(),
            data: vec![1; 1024 * 1024].into(),
        };
        let staged = PersistedAttachment::save(&store.objects_dir(), &image).unwrap();
        complete_bash(&store, id, call, "important result", &[staged]);
        answer(&store, id, "seen");
        store
            .start_turn(id, "/tmp", None, &"continue".into())
            .unwrap();
        store
            .start_compaction_turn(
                id,
                CompactionStart {
                    cwd: "/tmp",
                    prompt: &"compact".into(),
                    trap: crate::bash::TrapLevel::Off,
                    trigger: CompactionTrigger::Emergency,
                    mode: CompactionMode::ContinueTurn,
                    before_context_tokens: 4000,
                    before_context_window: None,
                },
            )
            .unwrap();
        assert!(store.omit_attachments(id, Omission::Emergency).unwrap());
        std::fs::remove_file(store.objects_dir().join(sha256_hex(&image.data))).unwrap();
        let reopened = Store::open(&store.root).unwrap();
        let projection = reopened.load_context_projection(id).unwrap();
        // The transcript also estimates earlier contexts where the object was still visible.
        reopened.transcript_events(id).unwrap();
        assert!((3900..4096).contains(&projection.emergency_saved_tokens));
        assert!(projection.messages.iter().any(|message| matches!(message,
            Message::Tool {content, attachments, ..} if attachments.is_empty() && content.contains("important result") && content.contains("$MU_OBJECTS_DIR"))));
    }

    #[test]
    fn session_listing_selects_by_mtime_and_orders_by_activity() {
        let store = Store::open_memory().unwrap();
        let mut ids = Vec::new();
        for (mtime, at) in [
            (1, "2026-01-03T00:00:00.000Z"),
            (2, "2026-01-02T00:00:00.000Z"),
            (3, "2026-01-01T00:00:00.000Z"),
        ] {
            let session = store.create_session_seeded("system").unwrap();
            let path = store.session_path(&session.id);
            let text = std::fs::read_to_string(&path).unwrap();
            let (meta, event) = text.split_once('\n').unwrap();
            let mut event: EventLine = serde_json::from_str(event.trim_end()).unwrap();
            event.at = at.into();
            std::fs::write(
                &path,
                format!("{meta}\n{}\n", serde_json::to_string(&event).unwrap()),
            )
            .unwrap();
            File::open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime))
                .unwrap();
            ids.push(session.id);
        }

        let listing = store.list_sessions(2).unwrap();
        assert_eq!(
            listing
                .sessions
                .iter()
                .map(|s| (s.id.as_str(), s.updated_at.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (ids[1].as_str(), "2026-01-02T00:00:00.000Z"),
                (ids[2].as_str(), "2026-01-01T00:00:00.000Z"),
            ]
        );

        // Only selected journals are checked; skipped candidates are not backfilled.
        store.set_session_version_for_test(&ids[0], FORMAT_VERSION - 1);
        let listing = store.list_sessions(1).unwrap();
        assert!(listing.sessions.is_empty());
        assert_eq!(listing.skipped[0].session_id.as_ref(), Some(&ids[0]));

        let path = store.session_path(&ids[0]);
        let text = std::fs::read_to_string(&path).unwrap();
        let meta = text.lines().next().unwrap();
        std::fs::write(&path, format!("{meta}\n")).unwrap();
        let listing = store.list_sessions(1).unwrap();
        assert!(listing.sessions.is_empty());
        assert!(listing.skipped.is_empty());

        std::fs::write(&path, format!("{meta}\ninvalid event\n")).unwrap();
        store.set_session_version_for_test(&ids[0], FORMAT_VERSION);
        assert!(store.list_sessions(1).is_err());
        let listing = store.list_sessions(0).unwrap();
        assert!(listing.sessions.is_empty());
        assert!(listing.skipped.is_empty());
        File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(store.list_sessions(2).unwrap().sessions.len(), 2);
    }

    #[test]
    fn unsupported_session_versions_are_reported_without_rewriting() {
        let store = Store::open_memory().unwrap();
        let supported = store.create_session_seeded("system").unwrap();
        let unsupported = store.create_session_seeded("system").unwrap();
        store.select_session(&unsupported.id).unwrap();
        store.set_session_version_for_test(&unsupported.id, FORMAT_VERSION - 1);
        let path = store.session_path(&unsupported.id);
        let before = std::fs::read(&path).unwrap();

        let expected = UnsupportedSessionVersion {
            session_id: Some(unsupported.id.clone()),
            found: FORMAT_VERSION - 1,
            supported: FORMAT_VERSION,
        };
        let error = store.get_session(&unsupported.id).unwrap_err();
        assert_eq!(
            error.downcast_ref::<UnsupportedSessionVersion>(),
            Some(&expected)
        );
        assert!(store.current_session().is_err());
        assert!(store.acquire_session_lock(&unsupported.id).is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
        let listing = store.list_sessions(20).unwrap();
        assert_eq!(listing.sessions.len(), 1);
        assert_eq!(listing.sessions[0].id, supported.id);
        assert_eq!(listing.skipped, [expected]);
    }

    #[test]
    fn transcript_projection_pairs_bash_results_without_native_state() {
        let (store, session) = test_session();
        store
            .start_turn(&session.id, "/tmp", None, &"Run it".into())
            .unwrap();
        let (_, call_ids) = store
            .append_message_with_bash_calls(
                &session.id,
                &Message::Assistant {
                    items: vec![
                        AssistantItem::Reasoning {
                            text: Some("Inspect first.".into()),
                        },
                        AssistantItem::Text {
                            text: "I will run it.".into(),
                        },
                        AssistantItem::BashCall(ToolCall {
                            id: "call-1".into(),
                            arguments: r#"{"title":"Run","command":"printf ok","risk":"readonly"}"#
                                .into(),
                        }),
                        AssistantItem::Text {
                            text: " Finished.".into(),
                        },
                    ],
                    native_replay: None,
                },
            )
            .unwrap();
        complete_bash(&store, &session.id, call_ids[0], "ok", &[]);

        assert_eq!(
            store.transcript_events(&session.id).unwrap(),
            vec![
                TranscriptEvent::User {
                    prompt: TranscriptPrompt {
                        text: "Run it".into(),
                        attachments: Vec::new(),
                        cwd: "/tmp".into(),
                        internal: false,
                    },
                    model: Some("test/model".into()),
                    context: None,
                },
                TranscriptEvent::Assistant {
                    turn_state: "continue".into(),
                    usage: None,
                    items: vec![
                        TranscriptAssistantItem::Reasoning(Some("Inspect first.".into())),
                        TranscriptAssistantItem::Text("I will run it.".into()),
                        TranscriptAssistantItem::BashCall {
                            arguments: r#"{"title":"Run","command":"printf ok","risk":"readonly"}"#
                                .into(),
                            result: Some(TranscriptBashResult {
                                outcome: "completed".into(),
                                output: "ok".into(),
                                attachments: Vec::new(),
                                exit_code: Some(0),
                                duration_ms: Some(7),
                            }),
                        },
                        TranscriptAssistantItem::Text(" Finished.".into()),
                    ],
                    internal: false,
                },
            ]
        );
    }

    #[test]
    fn retry_preserves_pending_calls_and_new_work_abandons_them() {
        let (store, session) = test_session();
        store
            .start_turn(&session.id, "/tmp", None, &"run".into())
            .unwrap();
        let call_ids = claim_bash(&store, &session.id, "readonly", &["first", "second"]);
        store
            .start_bash_attempt(&session.id, call_ids[0], false)
            .unwrap();
        let (manifest, objects) = store.attachment_paths(&session.id).unwrap();
        stage_bash_attachment(
            &manifest,
            &objects,
            call_ids[0],
            &Attachment {
                filename: "uncommitted.png".into(),
                media_type: "image/png".into(),
                data: b"uncommitted".as_slice().into(),
            },
        )
        .unwrap();

        assert_eq!(
            store
                .recover_interrupted_tail_for_retry(&session.id)
                .unwrap(),
            0
        );
        assert_eq!(store.pending_bash_calls(&session.id).unwrap().len(), 2);
        assert_eq!(
            store
                .abandon_interrupted_tail(&session.id, BashNotAttemptedReason::Superseded)
                .unwrap(),
            2
        );
        assert!(store.pending_bash_calls(&session.id).unwrap().is_empty());
        let context = store.load_context_messages(&session.id).unwrap();
        let recovered = context
            .iter()
            .filter_map(|message| match message {
                Message::Tool {
                    attachments,
                    tool_call_id,
                    content,
                } => {
                    assert!(attachments.is_empty());
                    Some((tool_call_id.as_str(), content.as_str()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            recovered,
            [
                ("first", INTERRUPTED_TOOL_RESULT),
                ("second", SUPERSEDED_TOOL_RESULT)
            ]
        );
    }

    #[test]
    fn retry_resolves_an_incomplete_destructive_attempt_without_restarting_it() {
        let (store, session) = test_session();
        store
            .start_turn(&session.id, "/tmp", None, &"run".into())
            .unwrap();
        let call_ids = claim_bash(&store, &session.id, "destructive", &["destructive"]);
        store
            .start_bash_attempt(&session.id, call_ids[0], false)
            .unwrap();

        assert_eq!(
            store
                .recover_interrupted_tail_for_retry(&session.id)
                .unwrap(),
            1
        );
        assert!(store.pending_bash_calls(&session.id).unwrap().is_empty());
        assert!(
            store
                .start_bash_attempt(&session.id, call_ids[0], true)
                .is_err()
        );
        assert!(
            store
                .load_context_messages(&session.id)
                .unwrap()
                .iter()
                .any(|message| matches!(
                    message,
                    Message::Tool {
                        content,
                        tool_call_id,
                        ..
                    } if tool_call_id == "destructive" && content == INTERRUPTED_TOOL_RESULT
                ))
        );
    }

    #[test]
    fn committed_bash_result_cleans_its_manifest_entries() {
        let (store, session) = test_session();
        store
            .start_turn(&session.id, "/tmp", None, &"run".into())
            .unwrap();
        let call_ids = claim_bash(&store, &session.id, "readonly", &["provider-call"]);
        let (manifest, objects) = store.attachment_paths(&session.id).unwrap();
        stage_bash_attachment(
            &manifest,
            &objects,
            call_ids[0],
            &Attachment {
                filename: "image.png".into(),
                media_type: "image/png".into(),
                data: b"image".as_slice().into(),
            },
        )
        .unwrap();
        let attachments = read_bash_attachments(&manifest, call_ids[0]).unwrap();
        complete_bash(&store, &session.id, call_ids[0], "done", &attachments);
        assert!(std::fs::read(manifest).unwrap().is_empty());
    }

    #[test]
    fn object_checksum_mismatch_is_rejected() {
        let store = Store::open_memory().unwrap();
        let object = store.write_object(b"content").unwrap();
        std::fs::write(store.objects_dir().join(&object.sha256), b"corrupt").unwrap();
        assert!(store.read_object(&object).is_err());
    }

    #[test]
    fn request_reconstruction_preserves_envelope_and_checks_checksum() {
        for api in [
            ModelApi::ChatCompletions,
            ModelApi::Responses,
            ModelApi::AnthropicMessages,
        ] {
            let (store, session) = test_session();
            let turn = store
                .start_turn(&session.id, "/tmp", Some("/repo"), &"hello".into())
                .unwrap();
            let mut request = store.test_request(&session.id, "test/model:high").unwrap();
            request.cache_key = Some(format!("mu:{}:agent", session.id));
            let mut native = request.json(api).unwrap();
            native["extra_option"] = serde_json::json!({"nested": [null, false, {}]});
            native["stream"] = Value::Bool(false);
            let exchange = store
                .record_request(&session.id, turn, api, &request, &native)
                .unwrap();
            let reopened = Store::open(&store.root).unwrap();
            assert_eq!(
                reopened
                    .reconstruct_provider_request(&session.id, exchange)
                    .unwrap(),
                native
            );
            let mut journal = reopened.load(&session.id).unwrap();
            let Event::ProviderRequested { request_recipe, .. } =
                &mut Arc::make_mut(&mut journal.events).last_mut().unwrap().event
            else {
                panic!("missing provider request")
            };
            assert_eq!(
                request_recipe.canonical_sha256,
                sha256_hex(serde_json::to_vec(&native).unwrap())
            );
            request_recipe.envelope["extra_option"] = Value::Null;
            assert!(
                reopened
                    .reconstruct_provider_request_from(&journal, exchange)
                    .unwrap_err()
                    .to_string()
                    .contains("checksum mismatch")
            );
        }
    }

    #[test]
    fn processing_request_reconstructs_and_reports_actual_tier() {
        for api in [ModelApi::ChatCompletions, ModelApi::Responses] {
            for processing in [None, Some("fast"), Some("custom")] {
                let (store, session) = test_session();
                let turn = store
                    .start_turn(&session.id, "/tmp", None, &"hello".into())
                    .unwrap();
                let canonical = format!(
                    "test/model:high{}",
                    processing.map_or(String::new(), |p| format!("@{p}"))
                );
                let mut request = store.test_request(&session.id, &canonical).unwrap();
                request.cache_key = Some(format!("test/model:{}:0", session.id));
                let native = request.json(api).unwrap();
                let exchange = store
                    .record_request(&session.id, turn, api, &request, &native)
                    .unwrap();
                let response = serde_json::json!({"service_tier":"default"});
                store
                    .complete_assistant_exchange(
                        &session.id,
                        exchange,
                        &Message::assistant(Some("done".into()), None, None, None),
                        Some(&response),
                        None,
                    )
                    .unwrap();
                let reopened = Store::open(&store.root).unwrap();
                assert_eq!(
                    reopened
                        .reconstruct_provider_request(&session.id, exchange)
                        .unwrap(),
                    native
                );
                assert_eq!(
                    reopened
                        .get_session(&session.id)
                        .unwrap()
                        .unwrap()
                        .last_model
                        .as_deref(),
                    Some(canonical.as_str())
                );
                let tier = reopened.last_provider_tier(&session.id).unwrap().unwrap();
                assert_eq!(tier.model, canonical);
                assert_eq!(tier.requested.as_deref(), processing);
                assert_eq!(tier.actual.as_deref(), Some("default"));
            }
        }
    }

    #[test]
    fn resumed_anthropic_request_reconstructs_derived_continuation() {
        let (store, session) = test_session();
        let turn = store
            .start_turn(&session.id, "/tmp", None, &"work".into())
            .unwrap();
        let first = store
            .start_test_provider_request(&session.id, turn)
            .unwrap();
        let endpoint = "https://example.test/v1/messages";
        store
            .complete_resumable_assistant_exchange(
                &session.id,
                first,
                &Message::assistant(
                    None,
                    None,
                    None,
                    Some(NativeReplay {
                        provider_id: "test".into(),
                        endpoint: endpoint.into(),
                        model: "model".into(),
                        payload: crate::provider::NativeReplayPayload::AnthropicContent(vec![
                            serde_json::json!({
                                "type": "thinking",
                                "thinking": "working",
                                "signature": "sig",
                            }),
                        ]),
                    }),
                ),
                None,
                None,
            )
            .unwrap();

        let api = ModelApi::AnthropicMessages;
        let mut request = store.test_request(&session.id, "test/model:high").unwrap();
        request.messages.push(Message::User {
            content: RESUME_PROMPT.into(),
        });
        let native = request.json(api).unwrap();
        let resumed = store
            .record_request(&session.id, turn, api, &request, &native)
            .unwrap();

        assert_eq!(
            store
                .reconstruct_provider_request(&session.id, resumed)
                .unwrap(),
            native
        );
    }

    #[test]
    fn recorded_replay_selection_reconstructs_exactly_after_model_change() {
        let api = ModelApi::ChatCompletions;
        let (store, session) = test_session();
        let turn = store
            .start_turn(&session.id, "/tmp", None, &"run".into())
            .unwrap();
        let (_, call_ids) = store
            .append_message_with_bash_calls(
                &session.id,
                &Message::assistant(
                    None,
                    Some("trace".into()),
                    Some(vec![ToolCall {
                        id: "provider-call".into(),
                        arguments: r#"{"risk":"readonly","command":"pwd"}"#.into(),
                    }]),
                    Some(NativeReplay {
                        provider_id: "test".into(),
                        endpoint: String::new(),
                        model: "model".into(),
                        payload: serde_json::from_value(serde_json::json!({
                            "api": "chat",
                            "data": {"reasoning_text": "trace", "reasoning_opaque": "token"}
                        }))
                        .unwrap(),
                    }),
                ),
            )
            .unwrap();
        complete_bash(&store, &session.id, call_ids[0], "/tmp", &[]);

        let reopened = Store::open(&store.root).unwrap();
        let mut request = reopened
            .test_request(&session.id, "target/other-model")
            .unwrap();
        let origins = native_replay_origins(&request.messages);
        assert_eq!(origins[0].provider_id, "test");
        request.messages =
            crate::provider::filter_native_replay_for_origins(&request.messages, api, &origins);
        let native = request.json(api).unwrap();
        let assistant = native["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .unwrap();
        assert_eq!(assistant["reasoning_opaque"], "token");
        assert_eq!(assistant["reasoning_text"], "trace");
        let exchange = store
            .record_request(&session.id, turn, api, &request, &native)
            .unwrap();

        assert_eq!(
            Store::open(&store.root)
                .unwrap()
                .reconstruct_provider_request(&session.id, exchange)
                .unwrap(),
            native
        );
    }

    #[test]
    fn old_request_format_invalidates_token_count_but_allows_continuation() {
        let (store, session) = test_session();
        let turn = store
            .start_turn(&session.id, "/tmp", None, &"hello".into())
            .unwrap();
        let request = store.test_request(&session.id, "test/model").unwrap();
        let native = request.json(ModelApi::ChatCompletions).unwrap();
        let recipe = store
            .request_recipe("test.v0", native, Vec::new(), None)
            .unwrap();
        let exchange = store
            .append(
                &session.id,
                Event::ProviderRequested {
                    turn_id: turn,
                    origin: test_origin(&request.model, ModelApi::ChatCompletions),
                    request_recipe: recipe,
                },
            )
            .unwrap();
        store
            .complete_assistant_exchange(
                &session.id,
                exchange,
                &Message::assistant(Some("done".into()), None, None, None),
                None,
                Some(&Usage {
                    total_tokens: 10,
                    ..Usage::default()
                }),
            )
            .unwrap();

        let reopened = Store::open(&store.root).unwrap();
        assert_eq!(
            reported_context_tokens_before(&reopened.load(&session.id).unwrap(), i64::MAX),
            None
        );
        let turn = reopened
            .start_turn(&session.id, "/tmp", None, &"continue".into())
            .unwrap();
        let next = reopened
            .start_test_provider_request(&session.id, turn)
            .unwrap();
        let request = reopened
            .reconstruct_provider_request(&session.id, next)
            .unwrap();
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| { message["role"] == "assistant" && message["content"] == "done" })
        );
    }

    #[test]
    fn invalid_assistant_responses_are_audited_without_accepting_the_message() {
        let call = ToolCall {
            id: "call_1".into(),
            arguments: r#"{"risk":"readonly","command":"pwd"}"#.into(),
        };
        let mismatched = NativeReplay {
            provider_id: "other".into(),
            endpoint: String::new(),
            model: "model".into(),
            payload: NativeReplayPayload::ChatReasoning("trace".into()),
        };
        for message in [
            Message::assistant(None, None, Some(vec![call.clone(), call]), None),
            Message::assistant(Some("answer".into()), None, None, Some(mismatched)),
            Message::User {
                content: "invalid".into(),
            },
        ] {
            let (store, session) = test_session();
            let turn = store
                .start_turn(&session.id, "/tmp", None, &"work".into())
                .unwrap();
            let exchange = store
                .start_test_provider_request(&session.id, turn)
                .unwrap();
            let error = store
                .complete_assistant_exchange(&session.id, exchange, &message, None, None)
                .unwrap_err();
            assert!(store.load_context_messages(&session.id).is_ok());
            assert!(!store.is_session_clean(&session.id).unwrap());
            let events = store.audit_events(&session.id).unwrap();
            let failed = events.last().unwrap();
            assert_eq!(failed["type"], "provider_failed");
            assert_eq!(failed["exchange_id"], exchange);
            assert_eq!(failed["error_class"], "invalid_response");
            assert_eq!(failed["error"]["message"], error.to_string());
            assert!(
                !events
                    .iter()
                    .any(|event| event["type"] == "provider_completed")
            );
        }
    }

    #[test]
    fn incomplete_tail_is_ignored_then_truncated_by_the_next_writer() {
        let (store, session) = test_session();
        let path = store.session_path(&session.id);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(br#"{"seq":2,"#)
            .unwrap();

        assert_eq!(store.load_context_messages(&session.id).unwrap().len(), 1);
        store
            .start_turn(&session.id, "/tmp", None, &"hello".into())
            .unwrap();

        let bytes = std::fs::read(path).unwrap();
        assert!(bytes.ends_with(b"\n"));
        assert_eq!(
            String::from_utf8(bytes)
                .unwrap()
                .matches("\"seq\":2")
                .count(),
            1
        );
    }

    #[test]
    fn session_lock_fails_fast_and_current_pointer_is_last_selected() {
        let store = Store::open_memory().unwrap();
        let first = store.create_session_seeded("system").unwrap();
        let second = store.create_session_seeded("system").unwrap();
        assert!(store.current_session().unwrap().is_none());
        store.select_session(&first.id).unwrap();
        assert_eq!(store.current_session().unwrap().unwrap().id, first.id);
        store.select_session(&second.id).unwrap();
        assert_eq!(store.current_session().unwrap().unwrap().id, second.id);

        let other = Store::open(store.root.as_path()).unwrap();
        let _lock = store.acquire_session_lock(&second.id).unwrap();
        assert!(other.acquire_session_lock(&second.id).is_err());
    }

    #[test]
    fn invalid_session_ids_never_become_paths() {
        let store = Store::open_memory().unwrap();
        assert!(store.get_session("../../outside").unwrap().is_none());
        assert!(store.select_session("../../outside").is_err());
        assert!(store.acquire_session_lock("../../outside").is_err());
    }

    #[test]
    fn manifest_preserves_duplicates_and_enforces_the_limit() {
        let (store, session) = test_session();
        let (manifest, objects) = store.attachment_paths(&session.id).unwrap();
        let attachment = Attachment {
            filename: "same.png".into(),
            media_type: "image/png".into(),
            data: b"image".as_slice().into(),
        };
        for _ in 0..MAX_BASH_ATTACHMENTS {
            stage_bash_attachment(&manifest, &objects, 7, &attachment).unwrap();
        }
        assert!(stage_bash_attachment(&manifest, &objects, 7, &attachment).is_err());
        assert_eq!(
            read_bash_attachments(&manifest, 7).unwrap().len(),
            MAX_BASH_ATTACHMENTS
        );
    }

    #[test]
    fn resumable_completion_is_dirty_and_projects_a_used_resume_prompt() {
        let (store, session) = test_session();
        let turn = store
            .start_turn(&session.id, "/tmp", None, &"work".into())
            .unwrap();
        resumable_answer(&store, &session.id, turn);

        assert!(!store.is_session_clean(&session.id).unwrap());
        assert!(store.resume_reminder_needed(&session.id).unwrap());
        assert!(!store.load_context_messages(&session.id).unwrap().iter().any(
            |message| matches!(message, Message::User { content } if content.text() == RESUME_PROMPT)
        ));

        let resumed = store
            .start_test_provider_request(&session.id, turn)
            .unwrap();
        store
            .interrupt_provider_exchange(&session.id, resumed)
            .unwrap();

        assert!(!store.resume_reminder_needed(&session.id).unwrap());
        assert!(store.load_context_messages(&session.id).unwrap().iter().any(
            |message| matches!(message, Message::User { content } if content.text() == RESUME_PROMPT)
        ));
    }

    #[test]
    fn compaction_requires_the_latest_response_to_be_final() {
        let (store, session) = test_session();
        store
            .start_turn(&session.id, "/tmp", None, &"work".into())
            .unwrap();
        let compaction_turn = store
            .start_compaction_turn(
                &session.id,
                CompactionStart {
                    cwd: "/tmp",
                    prompt: &"checkpoint".into(),
                    trap: crate::bash::TrapLevel::Destructive,
                    trigger: CompactionTrigger::Manual,
                    mode: CompactionMode::AwaitUser,
                    before_context_tokens: 100,
                    before_context_window: Some(1_000),
                },
            )
            .unwrap();
        let partial = store
            .start_test_provider_request(&session.id, compaction_turn)
            .unwrap();
        store
            .complete_assistant_exchange_record(
                &session.id,
                partial,
                AssistantCompletion {
                    message: &Message::assistant(Some("partial".into()), None, None, None),
                    native_response: None,
                    usage: None,
                    resumable: false,
                    response_complete: false,
                    context_output_complete: true,
                },
            )
            .unwrap();
        assert!(
            store
                .pending_compaction_summary(&session.id, compaction_turn)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .apply_compaction(
                    &session.id,
                    CompactionApplication {
                        system_prompt: "refreshed system prompt".into(),
                        after_context_tokens_estimate: 10,
                        after_context_window: Some(1_000),
                    },
                )
                .is_err()
        );

        answer(&store, &session.id, "final");
        assert_eq!(
            store
                .pending_compaction_summary(&session.id, compaction_turn)
                .unwrap()
                .as_deref(),
            Some("final")
        );
    }

    #[test]
    fn new_prompt_supersedes_unused_resume_without_synthetic_message() {
        let (store, session) = test_session();
        let turn = store
            .start_turn(&session.id, "/tmp", None, &"work".into())
            .unwrap();
        resumable_answer(&store, &session.id, turn);

        store
            .start_turn(&session.id, "/tmp", None, &"new direction".into())
            .unwrap();

        let context = store.load_context_messages(&session.id).unwrap();
        assert!(!store.resume_reminder_needed(&session.id).unwrap());
        assert!(!context.iter().any(
            |message| matches!(message, Message::User { content } if content.text() == RESUME_PROMPT)
        ));
        assert!(matches!(
            context.last(),
            Some(Message::User { content }) if content.text() == "new direction"
        ));
    }

    #[test]
    fn emergency_elision_maps_reused_provider_ids_in_context_order() {
        let (store, session) = test_session();
        let mut durable_ids = Vec::new();
        for turn in 0..3 {
            store
                .start_turn(&session.id, "/work", None, &format!("turn {turn}").into())
                .unwrap();
            let call_id = claim_bash(&store, &session.id, "readonly", &["reused-provider-id"])[0];
            if turn == 2 {
                store
                    .persist_bash_not_attempted(
                        &session.id,
                        call_id,
                        BashNotAttemptedReason::Abandoned,
                        "output",
                    )
                    .unwrap();
            } else {
                complete_bash(&store, &session.id, call_id, "output", &[]);
            }
            answer(&store, &session.id, "done");
            durable_ids.push(call_id);
        }

        let projection = store.load_context_projection(&session.id).unwrap();
        let result_indices = projection
            .messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| matches!(message, Message::Tool { .. }).then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(projection.result_call_ids.len(), durable_ids.len());
        assert_eq!(projection.last_input, result_indices.last().copied());
        assert_eq!(
            result_indices
                .iter()
                .map(|index| projection.result_call_ids[index])
                .collect::<Vec<_>>(),
            durable_ids
        );
        let (_, elided_indices) = crate::compaction::emergency_projection(
            projection.messages,
            10_000,
            projection.last_input,
        );
        assert_eq!(elided_indices, result_indices[..2]);
        let journal = store.load(&session.id).unwrap();
        let context = store
            .context_until_with_elisions(&journal, i64::MAX, &HashSet::from([durable_ids[1]]))
            .unwrap();
        let outputs = context
            .iter()
            .filter_map(|message| match message {
                Message::Tool { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            outputs,
            [
                "output",
                crate::compaction::EMERGENCY_OUTPUT_UNAVAILABLE,
                "output"
            ]
        );

        // Skip an already-elided occurrence without rematching its provider ID.
        let (projected, elided_indices) =
            crate::compaction::emergency_projection(context, 10_000, None);
        assert_eq!(elided_indices, [result_indices[0], result_indices[2]]);
        assert_eq!(
            elided_indices
                .iter()
                .map(|index| projection.result_call_ids[index])
                .collect::<Vec<_>>(),
            [durable_ids[0], durable_ids[2]]
        );
        let reconstructed = store
            .context_until_with_elisions(&journal, i64::MAX, &durable_ids.iter().copied().collect())
            .unwrap();
        let request = |messages| Request {
            model: ResolvedModelRef {
                canonical: "test/model".into(),
                provider_id: "test".into(),
                model_id: "model".into(),
                effort: None,
                processing: None,
            },
            cache_key: None,
            messages,
        };
        let projected = request(projected);
        let reconstructed = request(reconstructed);
        for api in [
            ModelApi::ChatCompletions,
            ModelApi::Responses,
            ModelApi::AnthropicMessages,
        ] {
            assert_eq!(
                projected.json(api).unwrap(),
                reconstructed.json(api).unwrap()
            );
        }

        let second_result_seq = journal
            .events
            .iter()
            .find(|line| matches!(line.event, Event::BashCompleted { call_id, .. } if call_id == durable_ids[1]))
            .unwrap()
            .seq;
        for (boundary, call_id) in [
            (i64::MAX, i64::MAX),
            (second_result_seq - 1, durable_ids[1]),
        ] {
            let error = store
                .context_until_with_elisions(&journal, boundary, &HashSet::from([call_id]))
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "emergency Bash elision references no visible tool result"
            );
        }
    }

    #[test]
    fn continued_epoch_owns_its_tool_calls_and_resume_state() {
        let (store, session) = test_session();
        store
            .start_turn(&session.id, "/work", None, &"task".into())
            .unwrap();
        answer(&store, &session.id, "partial");
        store
            .start_compaction_turn(
                &session.id,
                CompactionStart {
                    cwd: "/work",
                    prompt: &"checkpoint prompt".into(),
                    trap: crate::bash::TrapLevel::Destructive,
                    trigger: CompactionTrigger::Hard,
                    mode: CompactionMode::ContinueTurn,
                    before_context_tokens: 1_700,
                    before_context_window: Some(2_000),
                },
            )
            .unwrap();
        answer(&store, &session.id, "summary");
        store
            .apply_compaction(
                &session.id,
                CompactionApplication {
                    system_prompt: "refreshed system prompt".into(),
                    after_context_tokens_estimate: 20,
                    after_context_window: Some(2_000),
                },
            )
            .unwrap();
        let continuation_turn = store.current_turn_id(&session.id).unwrap();

        let call_id = claim_bash(&store, &session.id, "readonly", &["continued-call"])[0];
        complete_bash(&store, &session.id, call_id, "ok", &[]);
        let events = store.audit_events(&session.id).unwrap();
        let [.., request, completion, _, result] = events.as_slice() else {
            panic!("missing Bash exchange")
        };
        assert_eq!(request["turn_id"], continuation_turn);
        assert_eq!(request["seq"], completion["exchange_id"]);
        assert_eq!(completion["projection"]["items"][0]["call_id"], call_id);
        assert_eq!(result["type"], "bash_completed");
        assert_eq!(result["call_id"], call_id);
        assert!(result.get("turn_id").is_none());
        let epoch = |n| {
            store
                .transcript_events_for_epoch(&session.id, Some(n))
                .unwrap()
        };
        assert!(matches!(
            epoch(0).as_slice(),
            [
                ..,
                TranscriptEvent::Assistant { internal: true, .. },
                TranscriptEvent::CompactionApplied { .. }
            ]
        ));
        assert!(
            matches!(epoch(1).as_slice(), [TranscriptEvent::Assistant { internal: false, items, .. }]
            if matches!(items.as_slice(), [TranscriptAssistantItem::BashCall { result: Some(_), .. }]))
        );
        resumable_answer(&store, &session.id, continuation_turn);
        assert!(store.resume_reminder_needed(&session.id).unwrap());
    }
}
