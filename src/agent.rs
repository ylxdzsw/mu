use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::bash::{BashRisk, ToolResult};
use crate::compaction;
use crate::config::Config;
use crate::models::ResolvedModelChoice;
use crate::provider::{
    AssistantItem, FinishReason, MAX_PROVIDER_RETRY_AFTER, Message, Provider, ProviderDisposition,
    ProviderError, Request, StreamEvent, ToolCall, ToolCallDelta, Usage, build_provider,
    effective_retry_delay, estimate_messages_tokens, provider_retry_limit,
};
use crate::renderer::{
    BASH_COMMAND_PREVIEW_BYTES, BASH_TITLE_PREVIEW_BYTES, CompactionReport, ELLIPSIS, Renderer,
    trim_to_first_cells,
};
use crate::store::{
    AssistantCompletion, BashNotAttemptedReason, BashResultRecord, CompactionApplication,
    CompactionMode, CompactionStart, CompactionTrigger, Omission, PendingBashCall,
    PendingCompaction, ProviderFailure, ProviderOrigin, RESUME_PROMPT, Store,
};
use crate::system_prompt::SystemPromptSource;
use crate::{OutputFormat, bash};

#[derive(Debug)]
pub struct AutoResumeExhausted {
    pub limit: u32,
}

impl std::fmt::Display for AutoResumeExhausted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "auto-resume exhausted [{0}/{0}]; use /retry to resume, or enter a new prompt to move on",
            self.limit
        )
    }
}

impl std::error::Error for AutoResumeExhausted {}

pub struct TurnResult {
    pub usage: Usage,
    /// Current model-facing context size. This uses the latest compatible
    /// provider-reported request/response usage as an anchor and estimates only
    /// the later suffix, falling back to a full estimate when no anchor exists.
    pub context_tokens: u64,
    pub context_estimated: bool,
    pub context_window: Option<u64>,
    pub final_assistant: Option<String>,
    pub stop: TurnStop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStop {
    Complete,
    SoftInterrupted(usize),
    Trapped(usize),
}

#[derive(Default)]
struct StreamingCommandHeader {
    arguments: String,
    display: CommandHeaderDisplay,
}

#[derive(Default)]
struct CommandHeaderDisplay {
    started: bool,
    title_started: bool,
    title_displayed_bytes: usize,
    title_line_done: bool,
    command_started: bool,
    command_displayed_bytes: usize,
    command_line_done: bool,
    cwd_line_done: bool,
    stdin_started: bool,
    stdin_displayed_bytes: usize,
    stdin_line_done: bool,
}

pub struct AgentLoop<'a> {
    pub config: &'a Config,
    pub system_prompt_source: SystemPromptSource,
    pub model: ResolvedModelChoice,
    pub provider: Box<dyn Provider>,
    pub store: &'a Store,
    pub session_id: &'a str,
    pub renderer: &'a mut Renderer,
}

impl<'a> AgentLoop<'a> {
    #[cfg(test)]
    pub async fn run_turn(&mut self) -> Result<TurnResult> {
        self.run_turn_inner(Vec::new(), None).await
    }

    pub async fn run_queued_turn(&mut self) -> Result<TurnResult> {
        let queued = self
            .store
            .queued_prompt(self.session_id)?
            .ok_or_else(|| anyhow::anyhow!("session has no queued prompt"))?;
        let candidate_tokens = self
            .store
            .queued_context_tokens(
                self.session_id,
                self.config,
                self.model.active_model(),
                self.provider.api(),
            )?
            .tokens;
        if queued.epoch == self.store.context_epoch(self.session_id)?
            && compaction::should_compact(
                self.config,
                CompactionTrigger::Soft,
                candidate_tokens,
                self.model_context_window(),
            )
        {
            self.begin_compaction(
                CompactionTrigger::Soft,
                CompactionMode::AwaitUser,
                candidate_tokens,
                None,
            )?;
        } else if !self.materialize_prompt()? {
            bail!("queued prompt disappeared");
        }
        self.run_turn_inner(Vec::new(), None).await
    }

    fn materialize_prompt(&mut self) -> Result<bool> {
        let Some(id) = self.store.materialize_queued_prompt(self.session_id)? else {
            return Ok(false);
        };
        self.show_prompt(id)?;
        Ok(true)
    }

    fn show_prompt(&mut self, id: i64) -> Result<()> {
        if self.renderer.output_format() == OutputFormat::Jsonl {
            let prompt = self.store.turn_prompt(self.session_id, id)?;
            let model = self.model.active_model();
            let name = if self.model.is_floating() {
                format!("{}/{}", model.provider_id, model.canonical)
            } else {
                model.canonical.clone()
            };
            self.renderer
                .transcript_prompt(Some(&name), None, &prompt)?;
        }
        Ok(())
    }

    pub async fn resume_turn(&mut self, approved_call: Option<i64>) -> Result<TurnResult> {
        let compacting = self.store.pending_compaction(self.session_id)?.is_some();
        if !compacting && self.store.queued_prompt(self.session_id)?.is_some() {
            return self.run_queued_turn().await;
        }
        if let Some((class, before)) = self.store.pending_overflow(self.session_id)? {
            let repaired = class == "request_too_large" && self.recover_request_size()?;
            if !repaired && !compacting && self.config.compaction.enabled {
                self.begin_compaction(
                    CompactionTrigger::Emergency,
                    CompactionMode::ContinueTurn,
                    before,
                    None,
                )?;
            }
        }
        self.run_turn_inner(
            self.store.pending_bash_calls(self.session_id)?,
            approved_call,
        )
        .await
    }

    pub async fn run_manual_compaction(&mut self, focus: Option<&str>) -> Result<TurnResult> {
        // A queued submission belongs after the checkpoint, not in its summary.
        let mode = if self.store.queued_prompt(self.session_id)?.is_some()
            || self.store.is_session_clean(self.session_id)?
        {
            CompactionMode::AwaitUser
        } else {
            CompactionMode::ContinueTurn
        };
        let before = self.current_context_estimate()?.tokens;
        self.begin_compaction(CompactionTrigger::Manual, mode, before, focus)?;
        self.run_turn_inner(Vec::new(), None).await
    }

    async fn run_turn_inner(
        &mut self,
        mut pending_calls: Vec<PendingBashCall>,
        mut approved_call: Option<i64>,
    ) -> Result<TurnResult> {
        let mut active_compaction = self.prepare_compaction()?;
        let mut context = self.load_context()?;
        let mut total_usage = Usage::default();
        let mut header = StreamingCommandHeader::default();
        let mut live_provider_retries = 0;
        let final_assistant = loop {
            if bash::cancellation_requested() {
                bail!("turn interrupted");
            }
            // Live and recovered claims use the same execution and trapping path.
            if !pending_calls.is_empty() {
                let stop = self
                    .execute_pending_bash_calls(
                        &pending_calls,
                        &mut context,
                        &mut header,
                        approved_call.take(),
                    )
                    .await?;
                if stop != TurnStop::Complete {
                    return self.turn_result(total_usage, None, stop);
                }
                pending_calls.clear();
                header.arguments.clear();
            }
            // A live completion and a summary recovered after a crash share the
            // same application and handoff, without another summary request.
            if let Some(state) = &active_compaction
                && self
                    .store
                    .pending_compaction_summary(self.session_id, state.turn_id)?
                    .is_some()
            {
                self.finish_compaction(state)?;
                if state.mode == CompactionMode::AwaitUser && !self.materialize_prompt()? {
                    break None;
                }
                active_compaction = None;
                context = self.load_context()?;
                live_provider_retries = 0;
            }
            // Check once per candidate, not on transient retries or corrective omissions.
            let after_tools = matches!(context.last(), Some(Message::Tool { .. }));
            let mut check_hard = after_tools && self.store.has_unsent_results(self.session_id)?;
            let (exchange_id, stream_result, streamed_header, streamed_text) = loop {
                if bash::soft_interrupt_requested() {
                    return self.turn_result(total_usage, None, TurnStop::SoftInterrupted(0));
                }
                if bash::cancellation_requested() {
                    bail!("turn interrupted");
                }
                if active_compaction.is_none() && std::mem::take(&mut check_hard) {
                    let before = self.current_context_estimate()?.tokens;
                    if compaction::should_compact(
                        self.config,
                        CompactionTrigger::Hard,
                        before,
                        self.model_context_window(),
                    ) {
                        self.begin_compaction(
                            CompactionTrigger::Hard,
                            CompactionMode::ContinueTurn,
                            before,
                            None,
                        )?;
                        active_compaction = self.prepare_compaction()?;
                        context = self.load_context()?;
                    }
                }
                let mut current_partial_output = String::new();
                let mut current_partial_response = None;
                let mut current_usage = None;
                let mut header = StreamingCommandHeader::default();
                let emergency = active_compaction
                    .as_ref()
                    .is_some_and(|state| state.emergency);
                let emergency_context = if emergency {
                    let mut projection = self.store.load_context_projection(self.session_id)?;
                    if self.store.resume_reminder_needed(self.session_id)? {
                        projection.messages.push(resume_message());
                    }
                    Some(projection)
                } else {
                    None
                };
                let request_context = crate::provider::filter_native_replay_for_config(
                    emergency_context
                        .as_ref()
                        .map_or(&context, |projection| &projection.messages),
                    self.config,
                    self.model.active_model(),
                    self.provider.api(),
                );
                let preserved_message = emergency_context
                    .as_ref()
                    .and_then(|projection| projection.last_input);
                let (request_context, elided_call_ids) =
                    if let Some(projection) = &emergency_context {
                        let (messages, elided_indices) = compaction::emergency_projection(
                            request_context,
                            self.config
                                .compaction
                                .hard_headroom_tokens
                                .saturating_sub(projection.emergency_saved_tokens),
                            preserved_message,
                        );
                        let call_ids = elided_indices
                            .iter()
                            .map(|index| projection.result_call_ids[index])
                            .collect::<Vec<_>>();
                        (messages, call_ids)
                    } else {
                        (request_context, Vec::new())
                    };
                let epoch = self.store.context_epoch(self.session_id)?;
                let turn_id = self.store.current_turn_id(self.session_id)?;
                let model = self.model.active_model();
                let request = Request {
                    model: model.clone(),
                    cache_key: Some(format!(
                        "{}:{}:{epoch}",
                        self.config.replay_key(&model.provider_id, &model.model_id),
                        self.session_id
                    )),
                    messages: request_context,
                };
                let native_request = match request.json(self.provider.api()) {
                    Ok(body) => body,
                    Err(error) => {
                        if self.recover_unsupported_input(
                            &request,
                            &error,
                            None,
                            &mut live_provider_retries,
                        )? {
                            context = self.load_context()?;
                            continue;
                        }
                        if error.disposition() == ProviderDisposition::Advance
                            && self.advance_provider(&error.to_string())?
                        {
                            live_provider_retries = 0;
                            context = self.load_context()?;
                            check_hard = after_tools;
                            continue;
                        }
                        return Err(error.into());
                    }
                };
                let recipe = self.store.request_recipe(
                    self.provider.api().request_format(),
                    native_request,
                    crate::provider::native_replay_origins(&request.messages),
                    emergency.then_some(elided_call_ids),
                )?;
                let exchange_id = self.store.start_provider_request(
                    self.session_id,
                    turn_id,
                    ProviderOrigin {
                        canonical_model_ref: request.model.canonical.clone(),
                        provider_id: request.model.provider_id.clone(),
                        api: self.provider.api().name().to_string(),
                        endpoint: self.provider.endpoint().to_string(),
                        wire_model: request.model.model_id.clone(),
                        effort: request.model.effort.clone(),
                    },
                    recipe,
                )?;
                if bash::soft_interrupt_requested() {
                    return self.turn_result(total_usage, None, TurnStop::SoftInterrupted(0));
                }
                let mut renderer_error = None;
                let result = {
                    let mut on_stream_event = |event: StreamEvent| -> Result<(), ProviderError> {
                        if renderer_error.is_some() {
                            return Ok(());
                        }
                        let result = match event {
                            StreamEvent::TextDelta(text) => {
                                current_partial_output.push_str(&text);
                                self.renderer.assistant_text(&text)
                            }
                            StreamEvent::ReasoningStart(visibility) => {
                                self.renderer.reasoning_start(visibility)
                            }
                            StreamEvent::ReasoningDelta(text) => {
                                self.renderer.reasoning_delta(&text)
                            }
                            StreamEvent::ReasoningSummaryDelta { part_index, text } => {
                                self.renderer.reasoning_summary_delta(part_index, &text)
                            }
                            StreamEvent::ReasoningEnd => self.renderer.reasoning_end(None),
                            StreamEvent::ToolCallDelta(delta) => {
                                header.push(self.renderer, delta, self.config.trap)
                            }
                            StreamEvent::FailedResponse { response, usage } => {
                                current_partial_response = Some(response);
                                current_usage = usage;
                                Ok(())
                            }
                            StreamEvent::Tick => self.renderer.thinking_tick(),
                        };
                        if let Err(error) = result {
                            renderer_error = Some(error);
                        }
                        Ok(())
                    };
                    self.provider.stream(&request, &mut on_stream_event).await
                };
                let render_result = (|| {
                    if let Some(error) = renderer_error {
                        return Err(error);
                    }
                    self.renderer.assistant_end()?;
                    match &result {
                        Ok(stream_result) => {
                            let usage = stream_result
                                .usage
                                .as_ref()
                                .map(|u| (u.visible_input_tokens(), u.visible_output_tokens()));
                            self.renderer.reasoning_end(usage)
                        }
                        Err(_) => self.renderer.cancel_live_state(),
                    }
                })();
                if let Err(error) = render_result {
                    self.store
                        .interrupt_provider_exchange(self.session_id, exchange_id)?;
                    return Err(error.into());
                }
                let error = match result {
                    Ok(r) => break (exchange_id, r, header, current_partial_output),
                    Err(error) => error,
                };
                let request_context_tokens = estimate_messages_tokens(
                    &request.messages,
                    self.config,
                    &request.model,
                    self.provider.api(),
                );
                self.store.fail_provider_exchange(
                    self.session_id,
                    exchange_id,
                    ProviderFailure {
                        class: error.class(),
                        diagnostic: error.diagnostic(),
                        request_context_tokens: (error.disposition()
                            == ProviderDisposition::ContextRecovery)
                            .then_some(request_context_tokens),
                        partial_response: current_partial_response
                            .or_else(|| partial_response(&current_partial_output))
                            .as_ref(),
                        usage: current_usage.as_ref(),
                    },
                )?;
                self.renderer.response(None)?;
                if self.recover_unsupported_input(
                    &request,
                    &error,
                    Some(exchange_id),
                    &mut live_provider_retries,
                )? {
                    context = self.load_context()?;
                    continue;
                }
                match error.disposition() {
                    ProviderDisposition::ContextRecovery => {
                        if !emergency
                            && matches!(error, ProviderError::RequestTooLarge { .. })
                            && self.recover_request_size()?
                        {
                            context = self.load_context()?;
                            continue;
                        }
                        if !self.config.compaction.enabled && active_compaction.is_none() {
                            return Err(error.into());
                        }
                        if let Some(state) = active_compaction.as_mut() {
                            if state.emergency {
                                bail!("{} during emergency compaction: {error}", error.class());
                            }
                            state.emergency = true;
                            self.store
                                .omit_attachments(self.session_id, Omission::Emergency)?;
                            self.renderer.compaction_trigger(
                                CompactionTrigger::Emergency,
                                request_context_tokens,
                                state.before_context_window,
                                Some(&format!(
                                    "compaction request exceeded provider limit ({})",
                                    error.class()
                                )),
                            )?;
                            continue;
                        }
                        self.begin_compaction(
                            CompactionTrigger::Emergency,
                            CompactionMode::ContinueTurn,
                            request_context_tokens,
                            None,
                        )?;
                        active_compaction = self.prepare_compaction()?;
                        context = self.load_context()?;
                        continue;
                    }
                    ProviderDisposition::Retry
                        if error
                            .retry_after()
                            .is_none_or(|wait| wait <= MAX_PROVIDER_RETRY_AFTER)
                            && live_provider_retries < provider_retry_limit(&self.model) =>
                    {
                        live_provider_retries += 1;
                        let retry_limit = provider_retry_limit(&self.model);
                        let delay = effective_retry_delay(&error, live_provider_retries);
                        self.renderer.turn_retry(
                            live_provider_retries as u64,
                            retry_limit as u64,
                            delay,
                            &error.to_string(),
                        )?;
                        sleep(delay).await;
                        context = self.load_context()?;
                    }
                    _ => {
                        if !self.model.is_floating()
                            && let Some(wait) = error.retry_after()
                            && wait > MAX_PROVIDER_RETRY_AFTER
                        {
                            bail!(
                                "provider requested retry after {} seconds, exceeding the 60-second limit",
                                wait.as_secs()
                            );
                        }
                        let should_advance = matches!(
                            error.disposition(),
                            ProviderDisposition::Retry | ProviderDisposition::Advance
                        );
                        if should_advance && self.advance_provider(&error.to_string())? {
                            live_provider_retries = 0;
                            context = self.load_context()?;
                            check_hard = after_tools;
                            continue;
                        }
                        bail!("provider error: {error}")
                    }
                }
            };

            if let Some(u) = &stream_result.usage {
                merge_usage(&mut total_usage, u);
            }

            let failure = match &stream_result.finish_reason {
                FinishReason::Refusal(detail) => Some(ProviderError::Refusal {
                    detail: detail.clone(),
                }),
                FinishReason::Incomplete(reason) => Some(ProviderError::Incomplete {
                    reason: reason.clone(),
                }),
                _ => None,
            };
            if let Some(error) = failure {
                self.store.fail_provider_exchange(
                    self.session_id,
                    exchange_id,
                    ProviderFailure {
                        class: error.class(),
                        diagnostic: error.diagnostic(),
                        request_context_tokens: None,
                        partial_response: stream_result.native_response.as_ref(),
                        usage: stream_result.usage.as_ref(),
                    },
                )?;
                self.renderer.response(None)?;
                return Err(error.into());
            }

            // Even a normal stop cannot authorize a streamed tool call.
            let mut accepted_message = stream_result.message;
            let mut context_output_complete = true;
            if !matches!(stream_result.finish_reason, FinishReason::ToolCalls)
                && let Message::Assistant {
                    items,
                    native_replay,
                } = &mut accepted_message
            {
                let before = items.len();
                items.retain(|item| !matches!(item, AssistantItem::BashCall(_)));
                if items.len() != before {
                    *native_replay = None;
                    context_output_complete = false;
                }
            }
            if let Message::Assistant {
                items,
                native_replay: None,
            } = &accepted_message
                && items
                    .iter()
                    .any(|item| matches!(item, AssistantItem::Reasoning { .. }))
            {
                context_output_complete = false;
            }
            let resumable =
                self.config.auto_resume && stream_result.finish_reason == FinishReason::Resume;
            let (_message_id, bash_call_ids) = self.store.complete_assistant_exchange_record(
                self.session_id,
                exchange_id,
                AssistantCompletion {
                    message: &accepted_message,
                    native_response: stream_result.native_response.as_ref(),
                    usage: stream_result.usage.as_ref(),
                    resumable,
                    response_complete: matches!(
                        stream_result.finish_reason,
                        FinishReason::Stop | FinishReason::ToolCalls
                    ),
                    context_output_complete,
                },
            )?;
            let accepted_message = context.push_mut(accepted_message);
            // Some providers deliver text only in the terminal snapshot.
            if self.renderer.output_format() == OutputFormat::Jsonl
                && let Some(text) = accepted_message.assistant_text()
                && let Some(suffix) = text.strip_prefix(&streamed_text)
            {
                self.renderer.assistant_text(suffix)?;
            }
            self.renderer
                .response(Some(match stream_result.finish_reason {
                    FinishReason::ToolCalls => "tool_calls",
                    FinishReason::Resume if resumable => "resume",
                    _ => "stop",
                }))?;
            self.renderer.provider_tier(
                self.model.active_model().processing.as_deref(),
                crate::provider::reported_service_tier(stream_result.native_response.as_ref()),
            );

            match stream_result.finish_reason {
                FinishReason::Refusal(_) | FinishReason::Incomplete(_) => {
                    unreachable!("failed responses are never accepted")
                }
                FinishReason::Stop if active_compaction.is_some() => {
                    if accepted_message
                        .assistant_text()
                        .is_none_or(|summary| summary.trim().is_empty())
                    {
                        bail!("compaction ended without a nonempty assistant summary")
                    }
                    continue;
                }
                FinishReason::Stop => break accepted_message.assistant_text(),
                FinishReason::Resume if !resumable => {
                    if active_compaction.is_some() {
                        bail!("compaction response ended before producing a final summary");
                    }
                    break accepted_message.assistant_text();
                }
                FinishReason::Resume => {
                    if bash::soft_interrupt_requested() {
                        return self.turn_result(total_usage, None, TurnStop::SoftInterrupted(0));
                    }
                    let retry_limit = provider_retry_limit(&self.model);
                    if live_provider_retries >= retry_limit {
                        let reason =
                            format!("auto-resume exhaustion [{retry_limit}/{retry_limit}]");
                        if self.advance_provider(&reason)? {
                            live_provider_retries = 0;
                            context = self.load_context()?;
                            continue;
                        }
                        return Err(AutoResumeExhausted { limit: retry_limit }.into());
                    }
                    live_provider_retries += 1;
                    self.renderer
                        .turn_auto_resume(live_provider_retries as u64, retry_limit as u64)?;
                    context.push(resume_message());
                    continue;
                }
                FinishReason::ToolCalls => {
                    pending_calls = accepted_message
                        .assistant_tool_calls()
                        .into_iter()
                        .cloned()
                        .zip(bash_call_ids)
                        .map(|(call, call_id)| PendingBashCall {
                            call_id,
                            call,
                            attempts: 0,
                        })
                        .collect::<Vec<_>>();
                    if pending_calls.is_empty() {
                        bail!("missing tool calls");
                    }
                    header = streamed_header;
                }
            }

            live_provider_retries = 0;
        };

        self.turn_result(total_usage, final_assistant, TurnStop::Complete)
    }

    fn turn_result(
        &self,
        usage: Usage,
        final_assistant: Option<String>,
        stop: TurnStop,
    ) -> Result<TurnResult> {
        let context = self.current_context_estimate()?;
        Ok(TurnResult {
            usage,
            context_tokens: context.tokens,
            context_estimated: !context.reported,
            context_window: self.model_context_window(),
            final_assistant,
            stop,
        })
    }

    async fn execute_pending_bash_calls(
        &mut self,
        calls: &[PendingBashCall],
        context: &mut Vec<Message>,
        header: &mut StreamingCommandHeader,
        approved_call: Option<i64>,
    ) -> Result<TurnStop> {
        let mut cursor = 0;
        while cursor < calls.len() {
            if bash::cancellation_requested() {
                bail!("turn interrupted");
            }
            if bash::soft_interrupt_requested() {
                return Ok(TurnStop::SoftInterrupted(calls.len() - cursor));
            }

            let pending = &calls[cursor];
            let args = parse_tool_args(&pending.call)?;
            let bash_args = match bash::parse_args(&args) {
                Ok(args) => args,
                Err(error) => {
                    header.finish(self.renderer, &args)?;
                    if bash::soft_interrupt_requested() {
                        return Ok(TurnStop::SoftInterrupted(calls.len() - cursor));
                    }
                    self.renderer.tool_start()?;
                    self.renderer
                        .tool_failed(&error.to_string(), Duration::ZERO)?;
                    let output = format!("error: {error}");
                    self.store.persist_bash_not_attempted(
                        self.session_id,
                        pending.call_id,
                        BashNotAttemptedReason::InvalidArguments,
                        &output,
                    )?;
                    context.push(Message::Tool {
                        content: output,
                        attachments: Vec::new(),
                        tool_call_id: pending.call.id.clone(),
                    });
                    cursor += 1;
                    continue;
                }
            };

            if self.config.trap.traps(bash_args.risk) && approved_call != Some(pending.call_id) {
                self.renderer
                    .trapped_bash(&args, self.config.trap, calls.len() - cursor - 1)?;
                return Ok(TurnStop::Trapped(calls.len() - cursor));
            }

            // A write, a trap or invalid arguments end the current readonly run.
            // Look ahead before starting workers, then drain in provider order.
            let readonly = bash_args.risk == BashRisk::Readonly;
            let mut batch = vec![(pending, args, bash_args)];
            if readonly && !self.config.trap.traps(BashRisk::Readonly) {
                for next in calls[cursor + 1..]
                    .iter()
                    .take(bash::MAX_ACTIVE_PROCESS_GROUPS - 1)
                {
                    let Ok(args) = parse_tool_args(&next.call) else {
                        break;
                    };
                    let Ok(parsed) = bash::parse_args(&args) else {
                        break;
                    };
                    if parsed.risk != BashRisk::Readonly {
                        break;
                    }
                    batch.push((next, args, parsed));
                }
            }
            header.finish(self.renderer, &batch[0].1)?;
            let mut running = Vec::new();
            for (pending, args, parsed) in batch {
                if bash::cancellation_requested() || bash::soft_interrupt_requested() {
                    break;
                }
                let call = self.bash_call_context(pending.call_id)?;
                self.store.start_bash_attempt(
                    self.session_id,
                    pending.call_id,
                    pending.attempts > 0,
                )?;
                let task = bash::start_bash_task(parsed, self.config, self.session_id, call)?;
                running.push((pending, args, task));
            }
            for (index, (pending, args, task)) in running.into_iter().enumerate() {
                if index > 0 {
                    self.renderer.bash_header_full(&args)?;
                }
                for warning in &task.warnings {
                    self.renderer.notice(&format!("[redaction] {warning}"))?;
                }
                self.renderer.tool_start()?;
                let (result, elapsed) = task.finish(self.renderer).await?;
                self.persist_bash_result(pending.call_id, &pending.call, result, elapsed, context)?;
                cursor += 1;
            }
            // Persist interrupted output before stopping, even on the last call.
            if bash::cancellation_requested() {
                bail!("turn interrupted");
            }
        }
        Ok(TurnStop::Complete)
    }

    /// Load the full completed-message history, including the persisted leading
    /// system prompt.
    /// A resumed tool exchange may still have unresolved Bash claims; those
    /// are executed before the next provider request.
    fn load_context(&self) -> Result<Vec<Message>> {
        let mut context = self.store.load_context_messages(self.session_id)?;
        if self.store.resume_reminder_needed(self.session_id)? {
            context.push(resume_message());
        }
        Ok(context)
    }

    fn model_context_window(&self) -> Option<u64> {
        let model = self.model.active_model();
        self.config
            .model_config(&model.provider_id, &model.model_id)
            .and_then(|model| model.context_window)
    }

    fn current_context_estimate(&self) -> Result<crate::store::ContextTokenEstimate> {
        self.store.context_tokens(
            self.session_id,
            self.config,
            self.model.active_model(),
            self.provider.api(),
        )
    }

    fn begin_compaction(
        &mut self,
        trigger: CompactionTrigger,
        mode: CompactionMode,
        before_context_tokens: u64,
        focus: Option<&str>,
    ) -> Result<()> {
        if self.store.pending_compaction(self.session_id)?.is_some() {
            bail!(
                "cannot begin compaction while session compaction is incomplete: {}",
                self.session_id
            )
        }
        let cwd = self
            .store
            .get_session(self.session_id)?
            .ok_or_else(|| anyhow::anyhow!("session not found: {}", self.session_id))?
            .cwd;
        let turn_id = self.store.start_compaction_turn(
            self.session_id,
            CompactionStart {
                cwd: &cwd,
                prompt: &compaction::compaction_prompt(mode, focus),
                trap: if trigger == CompactionTrigger::Manual {
                    self.config.trap
                } else {
                    self.store.pending_trap_level(self.session_id)?
                },
                trigger,
                mode,
                before_context_tokens,
                before_context_window: self.model_context_window(),
            },
        )?;
        self.renderer.compaction_trigger(
            trigger,
            before_context_tokens,
            self.model_context_window(),
            None,
        )?;
        self.show_prompt(turn_id)
    }

    fn prepare_compaction(&self) -> Result<Option<PendingCompaction>> {
        let pending = self.store.pending_compaction(self.session_id)?;
        if pending.as_ref().is_some_and(|state| state.emergency) {
            self.store
                .omit_attachments(self.session_id, Omission::Emergency)?;
        }
        Ok(pending)
    }

    fn finish_compaction(&mut self, pending: &PendingCompaction) -> Result<()> {
        let system_prompt = self.system_prompt_source.build()?;
        let after_context_tokens_estimate = self.store.projected_compaction_context_tokens(
            self.session_id,
            &system_prompt,
            self.config,
            self.model.active_model(),
            self.provider.api(),
        )?;
        let elapsed = DateTime::parse_from_rfc3339(&pending.started_at)
            .ok()
            .and_then(|started| (Utc::now() - started.with_timezone(&Utc)).to_std().ok())
            .unwrap_or_default();
        let new_epoch = self.store.apply_compaction(
            self.session_id,
            CompactionApplication {
                system_prompt,
                after_context_tokens_estimate,
                after_context_window: self.model_context_window(),
            },
        )?;
        self.renderer.compaction_result(&CompactionReport {
            from_epoch: pending.from_epoch,
            to_epoch: new_epoch,
            before_context_tokens: pending.before_context_tokens,
            before_context_window: pending.before_context_window,
            after_context_tokens_estimate,
            after_context_window: self.model_context_window(),
            elapsed,
        })?;
        Ok(())
    }

    fn recover_request_size(&mut self) -> Result<bool> {
        let omitted = self
            .store
            .omit_attachments(self.session_id, Omission::RequestTooLarge)?;
        if omitted {
            self.renderer
                .notice("[mu] request too large; retrying without earlier attachments")?;
        }
        Ok(omitted)
    }

    fn recover_unsupported_input(
        &mut self,
        request: &Request,
        error: &ProviderError,
        exchange_id: Option<i64>,
        retries: &mut u32,
    ) -> Result<bool> {
        let ProviderError::UnsupportedInput { code, detail, .. } = error else {
            return Ok(false);
        };
        // Check the effective request after emergency elision. A corrected
        // request spends a retry but needs no transient backoff.
        let limit = provider_retry_limit(&self.model);
        if *retries >= limit || !request.messages.iter().any(Message::has_audio) {
            return Ok(false);
        }
        *retries += 1;
        let reason = match exchange_id {
            Some(_) => format!(
                "Provider error ({code}): {}",
                &detail[..detail.floor_char_boundary(2048)]
            ),
            None => detail.clone(),
        };
        self.store.omit_attachments(
            self.session_id,
            Omission::UnsupportedInput {
                exchange_id,
                detail: reason,
            },
        )?;
        self.renderer.notice(&format!(
            "[mu] audio input unsupported; retrying without audio [{retries}/{limit}]"
        ))?;
        Ok(true)
    }

    fn advance_provider(&mut self, reason: &str) -> Result<bool> {
        let previous = self.model.active_model().provider_id.clone();
        if !self.model.advance() {
            return Ok(false);
        }
        let next_provider = &self.model.active_model().provider_id;
        self.provider = build_provider(self.config, self.model.active_model())?;
        self.renderer.cancel_live_state()?;
        self.renderer.notice(&format!(
            "[mu] switching provider {previous} -> {next_provider} after {reason}"
        ))?;
        Ok(true)
    }

    fn bash_call_context(&self, bash_call_id: i64) -> Result<bash::CallContext> {
        let (manifest, objects_dir) = self.store.attachment_paths(self.session_id)?;
        Ok(bash::CallContext {
            manifest,
            objects_dir,
            bash_call_id,
            mounts: self.store.mounts(self.session_id)?,
        })
    }

    fn persist_bash_result(
        &mut self,
        bash_call_id: i64,
        call: &ToolCall,
        result: Result<ToolResult>,
        elapsed: Duration,
        context: &mut Vec<Message>,
    ) -> Result<()> {
        // Readonly calls may have staged competing registrations against the same snapshot.
        // Reject a conflict as a tool error, not an unfinished journal claim.
        let result = result.and_then(|result| {
            if !result.mounts.is_empty() {
                crate::mount::merge(&mut self.store.mounts(self.session_id)?, &result.mounts)?;
            }
            let media = result
                .attachments
                .iter()
                .map(|a| self.store.hydrate_attachment(a))
                .collect::<Result<Vec<_>>>()?;
            Ok((result, media))
        });
        let (output, staged, attachments, mounts, outcome, exit_code) = match result {
            Ok((result, media)) => {
                self.renderer.tool_finished(
                    result.exit_code,
                    Some(elapsed),
                    &result.attachments,
                )?;
                (
                    result.output,
                    result.attachments,
                    media,
                    result.mounts,
                    "completed",
                    Some(result.exit_code),
                )
            }
            Err(error) => {
                let message = bash::model_failure_output(&error, &self.config.limits);
                self.renderer.tool_failed(&error.to_string(), elapsed)?;
                (
                    message,
                    Vec::new(),
                    Vec::new(),
                    Default::default(),
                    "error",
                    None,
                )
            }
        };

        self.store.persist_bash_result(
            self.session_id,
            BashResultRecord {
                mounts: &mounts,
                bash_call_id,
                outcome,
                exit_code,
                duration_ms: Some(elapsed.as_millis().min(u64::MAX as u128) as u64),
            },
            &output,
            &staged,
        )?;
        context.push(Message::Tool {
            content: output,
            attachments,
            tool_call_id: call.id.clone(),
        });
        Ok(())
    }
}

fn partial_response(text: &str) -> Option<Value> {
    (!text.is_empty()).then(|| serde_json::json!({"output_text":text}))
}

pub(crate) fn merge_usage(total: &mut Usage, addition: &Usage) {
    total.input_tokens = total.input_tokens.saturating_add(addition.input_tokens);
    total.cache_read_input_tokens = total
        .cache_read_input_tokens
        .saturating_add(addition.cache_read_input_tokens);
    if let Some(cache_write_tokens) = addition.cache_write_input_tokens {
        let current = total.cache_write_input_tokens.unwrap_or_default();
        total.cache_write_input_tokens = Some(current.saturating_add(cache_write_tokens));
    }
    total.output_tokens = total.output_tokens.saturating_add(addition.output_tokens);
    total.reasoning_output_tokens = total
        .reasoning_output_tokens
        .saturating_add(addition.reasoning_output_tokens);
    total.total_tokens = total.total_tokens.saturating_add(addition.total_tokens);
}

fn resume_message() -> Message {
    Message::User {
        content: RESUME_PROMPT.into(),
    }
}

fn parse_tool_args(call: &ToolCall) -> Result<Value> {
    serde_json::from_str(&call.arguments).map_err(|error| {
        anyhow::anyhow!(
            "invalid JSON arguments for tool call `{}`: {error}",
            call.id
        )
    })
}

impl StreamingCommandHeader {
    fn push(
        &mut self,
        renderer: &mut Renderer,
        delta: ToolCallDelta,
        trap: bash::TrapLevel,
    ) -> std::io::Result<()> {
        // Only the first call can stream into the current transcript block.
        // Later headers are rendered from their accepted arguments in order.
        if delta.index != 0 || renderer.output_format() == OutputFormat::Final {
            return Ok(());
        }
        let jsonl = renderer.output_format() == OutputFormat::Jsonl;
        if jsonl {
            // Only preview metadata. The provider already assembles the authoritative arguments.
            if self.display.title_line_done {
                return Ok(());
            }
            if !self.display.started {
                renderer.bash_header_start()?;
                self.display.started = true;
            }
        }
        self.arguments.push_str(&delta.arguments_delta);
        let (args, partial, complete) = header_fields(&self.arguments);
        let finished = |key: &str| {
            args[key]
                .as_str()
                .filter(|_| partial.as_deref() != Some(key))
        };
        let risk = finished("risk");
        if jsonl {
            if let (Some(title), Some(risk)) = (finished("title"), risk) {
                self.display.title_line_done = true;
                if risk.parse().is_ok_and(|risk| !trap.traps(risk)) {
                    renderer.jsonl("preparing", json!({"title": title, "risk": risk}))?;
                }
            }
            return Ok(());
        }
        if !self.display.started
            && trap != bash::TrapLevel::Off
            && risk.map_or(!complete, |s| s.parse().is_ok_and(|risk| trap.traps(risk)))
        {
            return Ok(());
        }
        self.display
            .update(renderer, &args, partial.as_deref(), complete)
    }

    fn finish(&mut self, renderer: &mut Renderer, args: &Value) -> std::io::Result<()> {
        if renderer.output_format() == OutputFormat::Jsonl || !self.display.started {
            return renderer.bash_header_full(args);
        }
        std::mem::take(&mut self.display).update(renderer, args, None, true)
    }
}

// Read complete top-level members and at most one unfinished string. This is
// display-only: execution always parses the complete accepted argument object.
fn header_fields(input: &str) -> (Value, Option<String>, bool) {
    let mut fields = serde_json::json!({});
    let Some(mut rest) = input.trim_start().strip_prefix('{') else {
        return (fields, None, false);
    };
    loop {
        rest = rest.trim_start();
        if rest.starts_with('}') {
            return (fields, None, true);
        }
        let mut keys = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let Some(Ok(key)) = keys.next() else { break };
        let Some(value) = rest[keys.byte_offset()..].trim_start().strip_prefix(':') else {
            break;
        };
        let value = value.trim_start();
        let mut values = serde_json::Deserializer::from_str(value).into_iter::<Value>();
        match values.next() {
            Some(Ok(field)) => fields[&key] = field,
            Some(Err(error)) if error.is_eof() && value.starts_with('"') => {
                // A chunk can end in an escape or between UTF-16 surrogates.
                // Close the string before any incomplete escape pair.
                let mut prefix = value;
                for _ in 0..=2 {
                    if let Ok(text) = serde_json::from_str::<String>(&format!("{prefix}\"")) {
                        fields[&key] = text.into();
                        return (fields, Some(key), false);
                    }
                    let Some((before, _)) = prefix.rsplit_once('\\') else {
                        break;
                    };
                    prefix = before;
                }
                break;
            }
            _ => break,
        }
        rest = value[values.byte_offset()..].trim_start();
        if let Some(next) = rest.strip_prefix(',') {
            rest = next;
        } else {
            return (fields, None, rest.starts_with('}'));
        }
    }
    (fields, None, false)
}

impl CommandHeaderDisplay {
    fn update(
        &mut self,
        renderer: &mut Renderer,
        args: &Value,
        partial: Option<&str>,
        complete: bool,
    ) -> std::io::Result<()> {
        if !self.started {
            renderer.bash_header_start()?;
            self.started = true;
        }
        let finished = |key: &str| args[key].as_str().filter(|_| partial != Some(key));
        let risk = finished("risk");
        if renderer.output_format() == crate::OutputFormat::Concise {
            let title = finished("title");
            if complete || (title.is_some() && risk.is_some()) {
                renderer.concise_tool_ready(title, risk)?;
            }
            return Ok(());
        }
        if !self.title_line_done {
            let title = args["title"].as_str();
            if title.is_none() && !complete {
                return Ok(());
            }
            if !self.title_started {
                renderer.bash_header_title_start()?;
                self.title_started = true;
            }
            if !stream_field(
                renderer,
                title.unwrap_or_default(),
                partial != Some("title"),
                &mut self.title_displayed_bytes,
                Some(BASH_TITLE_PREVIEW_BYTES),
            )? {
                return Ok(());
            }
            renderer.bash_header_title_end()?;
            self.title_line_done = true;
        }
        let full = renderer.output_format() == crate::OutputFormat::Full;
        if !self.command_line_done {
            if risk.is_none() && !complete {
                return Ok(());
            }
            if !self.command_started {
                renderer.bash_header_command_start(risk)?;
                self.command_started = true;
            }
            let command = args["command"].as_str();
            if command.is_none() && !complete {
                return Ok(());
            }
            if !stream_field(
                renderer,
                command.unwrap_or_default(),
                partial != Some("command"),
                &mut self.command_displayed_bytes,
                (!full).then_some(BASH_COMMAND_PREVIEW_BYTES),
            )? {
                return Ok(());
            }
            renderer.bash_header_command_end()?;
            self.command_line_done = true;
        }
        if !self.cwd_line_done {
            if let Some(cwd) = finished("cwd") {
                renderer.bash_header_cwd_line(cwd)?;
            } else if !complete {
                return Ok(());
            }
            self.cwd_line_done = true;
        }
        if !self.stdin_line_done
            && let Some(stdin) = args["stdin"].as_str()
        {
            let done = partial != Some("stdin");
            if full {
                if !self.stdin_started {
                    renderer.bash_header_stdin_full_start()?;
                    self.stdin_started = true;
                }
                stream_field(renderer, stdin, done, &mut self.stdin_displayed_bytes, None)?;
                if done {
                    renderer.bash_header_stdin_full_end()?;
                }
            } else {
                renderer.bash_header_stdin_summary(stdin.len(), done)?;
            }
            self.stdin_line_done = done;
        }
        Ok(())
    }
}

fn stream_field(
    renderer: &mut Renderer,
    value: &str,
    complete: bool,
    displayed: &mut usize,
    preview_bytes: Option<usize>,
) -> std::io::Result<bool> {
    let width = renderer.bash_header_preview_width();
    let visible = if let Some(bytes) = preview_bytes {
        let line = value.split_once('\n').map_or(value, |(first, _)| first);
        match width {
            Some(cells) => trim_to_first_cells(line, cells.saturating_sub(1)),
            None => &line[..line.floor_char_boundary(bytes - ELLIPSIS.len())],
        }
    } else {
        value
    };
    if let Some(delta) = visible.get(*displayed..) {
        renderer.bash_header_delta(delta)?;
    }
    *displayed = visible.len();
    let truncated = visible.len() < value.len();
    if truncated && width != Some(0) {
        renderer.bash_header_delta(ELLIPSIS)?;
    }
    Ok(complete || truncated)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::OutputFormat;
    use crate::config::ProviderConfig;
    use crate::provider::{FinishReason, ProviderError, StreamResult, Usage, UserContent};
    use async_trait::async_trait;
    use serde_json::json;

    struct Script {
        steps: Vec<Result<StreamResult, ProviderError>>,
        seen: Arc<Mutex<Vec<Vec<Message>>>>,
    }

    impl Script {
        fn new(steps: impl IntoIterator<Item = Result<StreamResult, ProviderError>>) -> Self {
            Self {
                steps: steps.into_iter().collect(),
                seen: Default::default(),
            }
        }
    }

    #[async_trait(?Send)]
    impl Provider for Script {
        async fn stream(
            &self,
            request: &Request,
            _: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
        ) -> Result<StreamResult, ProviderError> {
            let mut seen = self.seen.lock().unwrap();
            seen.push(request.messages.clone());
            self.steps[seen.len() - 1].clone()
        }
    }

    fn answer(text: &str) -> StreamResult {
        StreamResult {
            message: Message::assistant(Some(text.into()), None, None, None),
            finish_reason: FinishReason::Stop,
            usage: None,
            native_response: None,
        }
    }

    fn usage(input_tokens: u64, output_tokens: u64) -> Option<Usage> {
        Some(Usage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens + output_tokens,
            ..Usage::default()
        })
    }

    fn resume() -> StreamResult {
        StreamResult {
            message: Message::assistant(None, None, None, None),
            finish_reason: FinishReason::Resume,
            usage: usage(10, 1),
            native_response: None,
        }
    }

    fn tools(calls: &[(&str, Value)]) -> StreamResult {
        let calls = calls
            .iter()
            .map(|(id, args)| ToolCall {
                id: (*id).into(),
                arguments: args.to_string(),
            })
            .collect();
        StreamResult {
            message: Message::assistant(None, None, Some(calls), None),
            finish_reason: FinishReason::ToolCalls,
            usage: None,
            native_response: None,
        }
    }

    fn write_marker(path: &std::path::Path) -> StreamResult {
        tools(&[(
            "call_destructive",
            json!({
                "title": "write marker", "risk": "destructive",
                "command": format!("touch '{}'", path.display()), "stdin": "complete\nstdin",
            }),
        )])
    }

    fn tool_results(store: &Store, id: &str) -> Vec<(String, String)> {
        store
            .load_context_messages(id)
            .unwrap()
            .into_iter()
            .filter_map(|message| match message {
                Message::Tool {
                    content,
                    tool_call_id,
                    ..
                } => Some((tool_call_id, content)),
                _ => None,
            })
            .collect()
    }

    fn test_turn() -> (Store, crate::store::Session) {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        store
            .start_turn(&session.id, "/tmp", None, &"work".into())
            .unwrap();
        (store, session)
    }

    fn test_agent<'a>(
        config: &'a Config,
        store: &'a Store,
        session_id: &'a str,
        renderer: &'a mut Renderer,
        provider: impl Provider + 'static,
    ) -> AgentLoop<'a> {
        AgentLoop {
            config,
            store,
            session_id,
            renderer,
            system_prompt_source: SystemPromptSource::fixed("refreshed system prompt"),
            model: crate::models::resolve_model_choice(config, "test/fake-model").unwrap(),
            provider: Box::new(provider),
        }
    }

    struct RejectThenStopProvider {
        api: crate::provider::ModelApi,
        error: ProviderError,
        failures: usize,
        seen: Arc<Mutex<Vec<Value>>>,
    }

    #[async_trait(?Send)]
    impl Provider for RejectThenStopProvider {
        fn api(&self) -> crate::provider::ModelApi {
            self.api
        }

        async fn stream(
            &self,
            request: &Request,
            _on_event: &mut dyn FnMut(StreamEvent) -> Result<(), ProviderError>,
        ) -> Result<StreamResult, ProviderError> {
            let mut seen = self.seen.lock().unwrap();
            seen.push(request.json(self.api)?);
            if seen.len() <= self.failures {
                return Err(self.error.clone());
            }
            Ok(answer("done"))
        }
    }

    fn spawn_stop_server() -> (String, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let length: usize = reader
                .by_ref()
                .lines()
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
                .filter_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")?
                        .trim()
                        .parse()
                        .ok()
                })
                .last()
                .unwrap();
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"fallback done\"},",
                "\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8(request).unwrap()
        });
        (format!("http://{address}/chat/completions"), handle)
    }

    struct RetryThenStopProvider(std::sync::atomic::AtomicBool);

    #[async_trait(?Send)]
    impl Provider for RetryThenStopProvider {
        async fn stream(
            &self,
            _request: &Request,
            on_event: &mut dyn FnMut(crate::provider::StreamEvent) -> Result<(), ProviderError>,
        ) -> Result<StreamResult, ProviderError> {
            if !self.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
                on_event(StreamEvent::TextDelta("discarded partial".into()))?;
                return Err(ProviderError::RateLimit {
                    retry_after: None,
                    detail: "slow down".into(),
                });
            }
            Ok(answer("done"))
        }
    }

    fn test_config() -> Config {
        crate::config::config_from_value(json!({
            "trap": "off",
            "providers": {"test": {
                "endpoint": "http://localhost/chat/completions",
                "models": {"fake-model": {}}
            }}
        }))
        .unwrap()
    }

    #[test]
    fn streamed_headers_wait_for_risk_and_decode_split_escapes_once() {
        for risk in ["readonly", "destructive"] {
            let (mut renderer, stdout, _) =
                Renderer::with_test_output(OutputFormat::Full, false, false);
            let mut header = StreamingCommandHeader::default();
            let args = r#"{"title":"A\ud834\udd1e","risk":"RISK","command":"echo \"hi\""}"#
                .replace("RISK", risk);
            for (i, c) in args.char_indices() {
                header
                    .push(
                        &mut renderer,
                        ToolCallDelta {
                            index: 0,
                            arguments_delta: c.to_string(),
                        },
                        bash::TrapLevel::Destructive,
                    )
                    .unwrap();
                if risk == "destructive" || i < args.find(",\"command\"").unwrap() - 1 {
                    assert!(stdout.transcript().is_empty());
                }
            }
            if risk == "readonly" {
                header
                    .finish(&mut renderer, &serde_json::from_str(&args).unwrap())
                    .unwrap();
                assert_eq!(stdout.transcript(), "# A𝄞\n$ [readonly] echo \"hi\"\n");
            }
        }
    }

    #[test]
    fn jsonl_previews_before_command_and_stdin() -> Result<()> {
        let (mut renderer, stdout, stderr) =
            Renderer::with_test_output(OutputFormat::Jsonl, true, true);
        let mut header = StreamingCommandHeader::default();
        let mut push = |part: &str| {
            header.push(
                &mut renderer,
                ToolCallDelta {
                    index: 0,
                    arguments_delta: part.into(),
                },
                bash::TrapLevel::Destructive,
            )
        };

        push("")?;
        assert_eq!(stdout.events(), [json!({"preparing":{}})]);
        push(r#"{"risk":"readonly","title":"Check \"the"#)?;
        assert_eq!(stdout.events().len(), 1);
        push(r#" build\"","#)?;
        assert_eq!(
            stdout.events()[1],
            json!({"preparing":{"title":"Check \"the build\"","risk":"readonly"}})
        );
        let args = json!({"risk":"readonly","title":"Check \"the build\"","command":"cat","stdin":"a\n\"b\"".repeat(20000)});
        push(&format!(
            "\"command\":\"cat\",\"stdin\":{}}}",
            args["stdin"]
        ))?;
        assert_eq!(stdout.events().len(), 2);
        header.finish(&mut renderer, &args)?;
        renderer.bash_output("\x1b[31mhello\n\0")?;
        renderer.tool_finished(7, Some(Duration::from_millis(12)), &[])?;
        assert_eq!(
            &stdout.events()[2..],
            &[
                json!({"bash":args}),
                json!({"output":"\x1b[31mhello\n\0"}),
                json!({"exit":{"code":7,"elapsed_ms":12}}),
            ]
        );
        assert!(stderr.transcript().is_empty());
        Ok(())
    }

    #[test]
    fn jsonl_preparation_is_cancelled_or_replaced_by_a_full_trap() -> Result<()> {
        let (mut renderer, stdout, _) = Renderer::with_test_output(OutputFormat::Jsonl, true, true);
        renderer.bash_header_start()?;
        renderer.response(None)?;
        let args = json!({"title":"Blocked","risk":"destructive","command":"cat","stdin":"a\nb"});
        let trap = bash::TrapLevel::Destructive;
        StreamingCommandHeader::default().push(
            &mut renderer,
            ToolCallDelta {
                index: 0,
                arguments_delta: args.to_string(),
            },
            trap,
        )?;
        renderer.trapped_bash(&args, trap, 1)?;
        let events = stdout.events();
        assert_eq!(events.len(), 5);
        assert_eq!(events[1], json!({"cancelled":"bash"}));
        assert_eq!(events[2], json!({"response":{"status":"discarded"}}));
        assert_eq!(events[3], json!({"preparing":{}}));
        assert_eq!(events[4]["trap"]["stdin"], "a\nb");
        assert_eq!(events[4]["trap"]["pending"], 1);
        assert!(events[4]["trap"]["cwd"].as_str().unwrap().starts_with('/'));
        Ok(())
    }

    #[tokio::test]
    async fn jsonl_live_and_replay_share_accepted_events() -> Result<()> {
        use crate::provider::{Attachment, ContentPart};
        use crate::store::{sha256_hex, stage_bash_attachment};

        let store = Store::open_memory()?;
        let session = store.create_session_seeded("system")?;
        let config = test_config();
        let image = Attachment {
            filename: "plot.png".into(),
            media_type: "image/png".into(),
            data: [1, 2, 3].into(),
        };
        let audio = Attachment {
            filename: "audio.wav".into(),
            media_type: "audio/wav".into(),
            data: [4, 5].into(),
        };
        let parts = [image.clone(), audio.clone(), image]
            .map(|attachment| ContentPart::Attachment { attachment });
        store.queue_prompt(
            &session.id,
            "/tmp",
            None,
            &crate::build_prompt_content("work", parts.into()),
            "test/fake-model",
            config.trap,
        )?;
        let (manifest, objects) = store.attachment_paths(&session.id)?;
        stage_bash_attachment(&manifest, &objects, 1, &audio)?;
        let args = json!({"title":"Echo","risk":"readonly","command":"cat; exit 7","stdin":"first\nsecond"});
        let mut call = tools(&[("call", args.clone())]);
        call.usage = usage(10, 4);
        let mut reply = answer("done");
        reply.usage = usage(20, 2);
        let provider = Script::new([Ok(call), Ok(reply)]);
        let (mut renderer, live, _) = Renderer::with_test_output(OutputFormat::Jsonl, false, false);
        let result = test_agent(&config, &store, &session.id, &mut renderer, provider)
            .run_queued_turn()
            .await?;
        renderer.jsonl_success(Some(&result.usage), None, None)?;
        let (mut renderer, replay, _) = Renderer::with_test_output(OutputFormat::Jsonl, true, true);
        crate::replay_transcript(
            &mut renderer,
            &store.transcript_events(&session.id)?,
            OutputFormat::Jsonl,
            |_| None,
        )?;
        let events = replay.events();
        let image = json!({
            "filename": "plot.png", "media_type": "image/png", "bytes": 3,
            "object": sha256_hex([1, 2, 3]),
        });
        let audio = json!({
            "filename": "audio.wav", "media_type": "audio/wav", "bytes": 2,
            "object": sha256_hex([4, 5]),
        });
        assert_eq!(events[0]["user"]["text"], "work");
        assert_eq!(
            events[0]["user"]["attachments"],
            json!([image, audio, image])
        );
        assert_eq!(events[1]["response"]["finish"], "tool_calls");
        assert_eq!(events[2]["bash"], args);
        assert_eq!(events[3]["output"], "first\nsecond");
        assert_eq!(events[4]["exit"]["code"], 7);
        assert_eq!(events[4]["exit"]["attachments"], json!([audio]));
        assert_eq!(events[5]["assistant"], "done");
        assert_eq!(events[6]["response"]["finish"], "stop");
        assert_eq!(events[7]["done"]["status"], "success");
        assert_eq!(events[7]["done"]["input_tokens"], 30);
        assert_eq!(events[7]["done"]["output_tokens"], 6);
        let live = live.events();
        let output: String = live.iter().filter_map(|e| e["output"].as_str()).collect();
        assert_eq!(output, events[3]["output"]);
        let not_output = |e: &&Value| e.get("output").is_none();
        assert!(
            live.iter()
                .filter(not_output)
                .eq(events.iter().filter(not_output))
        );
        Ok(())
    }

    #[tokio::test]
    async fn refusal_is_audit_only_and_manual_retry_recovers() {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        store
            .queue_prompt(
                &session.id,
                "/tmp",
                None,
                &"work".into(),
                "test/fake-model",
                bash::TrapLevel::Off,
            )
            .unwrap();
        let mut config = test_config();
        config.auto_resume = true;
        let mut refusal = tools(&[(
            "unaccepted",
            json!({"command":"pwd", "title":"Do not execute", "risk":"readonly"}),
        )]);
        refusal.finish_reason = FinishReason::Refusal("denied".into());
        refusal.usage = usage(9, 3);
        refusal.native_response = Some(json!({"audit":"native response"}));
        let provider = Script::new([Ok(refusal), Ok(answer("response"))]);
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        assert!(agent.run_queued_turn().await.is_err());
        let events = store.audit_events(&session.id).unwrap();
        let failure = events
            .iter()
            .find(|e| e["type"] == "provider_failed")
            .unwrap();
        assert_eq!(failure["error_class"], "refusal");
        assert_eq!(failure["usage"]["total_tokens"], 12);
        assert!(
            failure["partial_response_json"]
                .as_str()
                .is_some_and(|s| s.len() == 64)
        );
        assert!(
            !events
                .iter()
                .any(|e| e["type"] == "provider_completed" || e["type"] == "bash_started")
        );
        assert!(store.pending_bash_calls(&session.id).unwrap().is_empty());
        assert!(!store.is_session_clean(&session.id).unwrap());
        let result = agent.resume_turn(None).await.unwrap();
        assert_eq!(result.final_assistant.as_deref(), Some("response"));
    }

    #[tokio::test]
    async fn live_provider_retry_completes_turn() {
        let (store, session) = test_turn();
        let config = test_config();
        let (mut renderer, stdout, _) =
            Renderer::with_test_output(OutputFormat::Jsonl, false, false);
        let mut agent = test_agent(
            &config,
            &store,
            &session.id,
            &mut renderer,
            RetryThenStopProvider(false.into()),
        );
        let result = agent.run_turn().await.unwrap();

        let events = stdout.events();
        assert_eq!(events[0]["assistant"], "discarded partial");
        assert_eq!(events[1]["response"]["status"], "discarded");
        assert_eq!(events[2]["retry"]["attempt"], 1);
        assert_eq!(events[3]["assistant"], "done");
        assert_eq!(events[4]["response"]["status"], "accepted");

        // The transient provider error was retried in-process without adding a
        // second user message, and the session is clean after completion.
        assert_eq!(result.final_assistant.as_deref(), Some("done"));
        assert!(store.is_session_clean(&session.id).unwrap());
        let messages = store.load_context_messages(&session.id).unwrap();
        assert_eq!(
            store
                .audit_events(&session.id)
                .unwrap()
                .iter()
                .filter(|event| event["type"] == "prompt_materialized")
                .count(),
            1
        );
        assert_eq!(
            messages.last().and_then(Message::assistant_text).as_deref(),
            Some("done")
        );
        assert!(
            !messages
                .iter()
                .filter_map(Message::assistant_text)
                .any(|content| content.contains("discarded partial"))
        );
        let audit = store.audit_events(&session.id).unwrap();
        assert_eq!(
            audit
                .iter()
                .filter(|event| event["type"] == "provider_requested")
                .count(),
            2
        );
        let failed = audit
            .iter()
            .find(|event| event["type"] == "provider_failed")
            .unwrap();
        assert_eq!(failed["error_class"], "rate_limit");
        assert!(
            failed["partial_response_json"]
                .as_str()
                .is_some_and(|s| s.len() == 64)
        );
    }

    #[tokio::test]
    async fn auto_resume_preserves_response_and_uses_synthetic_user_message() {
        let (store, session) = test_turn();
        let mut config = test_config();
        config.auto_resume = true;
        let provider = Script::new([
            Ok(resume()),
            Ok(StreamResult {
                usage: usage(10, 1),
                ..answer("done")
            }),
        ]);
        let seen = provider.seen.clone();
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        let result = agent.run_turn().await.unwrap();

        assert_eq!(result.final_assistant.as_deref(), Some("done"));
        assert_eq!(result.usage.input_tokens, 20);
        assert_eq!(result.usage.output_tokens, 2);
        assert!(store.is_session_clean(&session.id).unwrap());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(!seen[0].iter().any(
            |message| matches!(message, Message::User { content } if content.text() == RESUME_PROMPT)
        ));
        assert!(matches!(
            seen[1].last(),
            Some(Message::User { content }) if content.text() == RESUME_PROMPT
        ));
        let audit = store.audit_events(&session.id).unwrap();
        assert_eq!(
            audit
                .iter()
                .filter(|event| event["type"] == "provider_completed")
                .count(),
            2
        );
        let completed = audit
            .iter()
            .find(|event| event["type"] == "provider_completed")
            .unwrap();
        assert_eq!(completed["projection"]["resumable"], true);
        assert_eq!(completed["projection"]["incomplete"], true);
        assert!(completed["projection"].get("turn_state").is_none());
    }

    #[tokio::test]
    async fn emergency_compaction_records_the_failed_request_context_size() {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        let prompt = UserContent::Parts(vec![crate::provider::ContentPart::Attachment {
            attachment: crate::provider::Attachment {
                filename: "plot.png".into(),
                media_type: "image/png".into(),
                data: [1, 2, 3].into(),
            },
        }]);
        store
            .start_turn(&session.id, "/tmp", None, &prompt)
            .unwrap();
        let mut config = test_config();
        config.auto_resume = true;
        let provider = Script::new([
            Ok(StreamResult {
                finish_reason: FinishReason::Resume,
                ..answer("partial")
            }),
            Err(ProviderError::ContextLength {
                detail: "test overflow".into(),
            }),
            Ok(answer("summary")),
            Ok(answer("done")),
        ]);
        let seen = provider.seen.clone();
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        let result = agent.run_turn().await.unwrap();

        assert_eq!(result.final_assistant.as_deref(), Some("done"));
        let seen = seen.lock().unwrap();
        assert!(matches!(
            seen[1].last(),
            Some(Message::User { content }) if content.text() == RESUME_PROMPT
        ));
        assert!(seen[2].iter().any(|message| matches!(message, Message::User {content} if content.text().contains("Earlier attachments omitted for emergency compaction"))));
        let expected = estimate_messages_tokens(
            &seen[1],
            &config,
            agent.model.active_model(),
            agent.provider.api(),
        );
        drop(seen);

        let compaction = store
            .audit_events(&session.id)
            .unwrap()
            .into_iter()
            .find(|event| event["type"] == "compaction_started")
            .unwrap();
        assert_eq!(compaction["before_context_tokens"], expected);
    }

    #[tokio::test]
    async fn fixed_auto_resume_exhaustion_is_retryable_and_explicit_retry_resumes() {
        let (store, session) = test_turn();
        let mut config = test_config();
        config.auto_resume = true;
        let model = crate::models::resolve_model_choice(&config, "test/fake-model").unwrap();
        let provider = Script::new(vec![
            Ok(resume());
            provider_retry_limit(&model) as usize + 1
        ]);
        let seen = provider.seen.clone();
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        let error = match agent.run_turn().await {
            Ok(_) => panic!("auto-resume should exhaust its retry quota"),
            Err(error) => error,
        };

        assert!(
            error
                .to_string()
                .contains("use /retry to resume, or enter a new prompt to move on")
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            provider_retry_limit(&agent.model) as usize + 1
        );
        assert!(!store.is_session_clean(&session.id).unwrap());
        assert!(store.resume_reminder_needed(&session.id).unwrap());

        let retry = Script::new([Ok(answer("done"))]);
        let retry_seen = retry.seen.clone();
        agent.provider = Box::new(retry);
        let result = agent.resume_turn(None).await.unwrap();
        assert_eq!(result.final_assistant.as_deref(), Some("done"));
        assert!(store.is_session_clean(&session.id).unwrap());
        assert!(matches!(
            retry_seen.lock().unwrap()[0].last(),
            Some(Message::User { content }) if content.text() == RESUME_PROMPT
        ));
    }

    #[tokio::test]
    async fn floating_auto_resume_exhaustion_advances_provider() {
        let (store, session) = test_turn();
        let mut config = test_config();
        config.auto_resume = true;
        let (fallback_endpoint, server) = spawn_stop_server();
        let first = config.providers.get("test").unwrap().clone();
        let second = ProviderConfig {
            endpoint: fallback_endpoint,
            ..first.clone()
        };
        config.providers = [("test".into(), first), ("second".into(), second)]
            .into_iter()
            .collect();
        let model = crate::models::resolve_model_choice(&config, "fake-model").unwrap();
        let retry_limit = provider_retry_limit(&model);
        let provider = Script::new(vec![Ok(resume()); retry_limit as usize + 1]);
        let seen = provider.seen.clone();
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        agent.model = model;
        let result = agent.run_turn().await.unwrap();
        let seen_request = server.join().unwrap();
        assert_eq!(result.final_assistant.as_deref(), Some("fallback done"));
        assert_eq!(agent.model.active_model().provider_id, "second");
        assert_eq!(seen.lock().unwrap().len(), retry_limit as usize + 1);
        assert!(seen_request.contains(RESUME_PROMPT));
        assert!(store.is_session_clean(&session.id).unwrap());
    }

    #[tokio::test]
    async fn audio_omissions_are_bounded_by_request_and_do_not_rewrite_earlier_batches() {
        use crate::provider::{Attachment, ContentPart, ModelApi, classify_http_error};

        let store = Store::open_memory().unwrap();
        let id = store.create_session_seeded("system").unwrap().id;
        let config = test_config();
        let prompt = UserContent::Parts(vec![ContentPart::Attachment {
            attachment: Attachment {
                filename: "recording.wav".into(),
                media_type: "audio/wav".into(),
                data: [1, 2, 3].into(),
            },
        }]);
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        // Reload the same object on each switch. Local assembly never reaches
        // the provider with audio, even when the previous route allowed it.
        for (batch, api, failures) in [
            (1, ModelApi::Responses, 1),
            (2, ModelApi::AnthropicMessages, 0),
            (3, ModelApi::Responses, 2),
        ] {
            store.start_turn(&id, "/tmp", None, &prompt).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let mut agent = test_agent(
                &config,
                &store,
                &id,
                &mut renderer,
                RejectThenStopProvider {
                    api,
                    error: classify_http_error(
                        400,
                        serde_json::json!({"error": {
                            "code": "subscription_sharing_unsupported_capability",
                            "param": "input", "message": format!("use an API key instead ({batch})")
                        }})
                        .to_string(),
                        None,
                    ),
                    failures,
                    seen: seen.clone(),
                },
            );
            // Even a second rejection without audio must not cause another retry.
            assert_eq!(agent.run_turn().await.is_ok(), failures < 2);
            let seen = seen.lock().unwrap();
            let local = api == ModelApi::AnthropicMessages;
            assert_eq!(seen.len(), if local { 1 } else { 2 });
            if !local {
                assert_eq!(seen[0].to_string().matches("input_audio").count(), 1);
            }
            let repaired = seen.last().unwrap().to_string();
            assert!(!repaired.contains("input_audio"));
            assert_eq!(repaired.matches("Audio omitted:").count(), batch);
            assert_eq!(repaired.matches("use an API key instead (1)").count(), 1);
            if batch >= 2 {
                assert_eq!(
                    repaired
                        .matches("Anthropic Messages does not support audio")
                        .count(),
                    1
                );
            }
        }
        let events = store.audit_events(&id).unwrap();
        let omissions: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "attachments_omitted")
            .collect();
        assert_eq!(omissions.len(), 3);
        assert!(omissions[0]["exchange_id"].is_i64());
        assert!(omissions[1].get("exchange_id").is_none());
        assert!(omissions[2]["exchange_id"].is_i64());
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "provider_requested")
                .count(),
            5
        );
        for event in events {
            if event["type"] == "provider_requested" {
                store
                    .reconstruct_provider_request(&id, event["seq"].as_i64().unwrap())
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn request_size_emergency_recovery_preserves_input_and_reconstructs_requests() {
        use crate::provider::{Attachment, ContentPart, ModelApi};

        for api in [
            ModelApi::ChatCompletions,
            ModelApi::Responses,
            ModelApi::AnthropicMessages,
        ] {
            for (manual, enabled, failures, last_is_user) in [
                (false, true, 1, true),
                (false, true, 1, false),
                (false, true, usize::MAX, true),
                (true, false, usize::MAX, true),
                (false, false, usize::MAX, true),
            ] {
                let store = Store::open_memory().unwrap();
                let session = store.create_session_seeded("system").unwrap();
                let image = Attachment {
                    filename: "plot.png".into(),
                    media_type: "image/png".into(),
                    data: [1, 2, 3].into(),
                };
                let prompt = UserContent::Parts(vec![
                    ContentPart::Text {
                        text: "compare these".into(),
                    },
                    ContentPart::Attachment {
                        attachment: image.clone(),
                    },
                    ContentPart::Attachment {
                        attachment: image.clone(),
                    },
                ]);
                store
                    .start_turn(&session.id, "/tmp", None, &prompt)
                    .unwrap();
                let (_, calls) = store
                    .append_message_with_bash_calls(
                        &session.id,
                        &Message::assistant(
                            None,
                            None,
                            Some(["left", "right"].map(|id| ToolCall {
                                id: id.into(),
                                arguments: r#"{"title":"inspect","risk":"readonly","command":"true"}"#.into(),
                            }).into()),
                            None,
                        ),
                    )
                    .unwrap();
                let staged =
                    crate::store::PersistedAttachment::save(&store.objects_dir(), &image).unwrap();
                for &call_id in &calls {
                    store
                        .start_bash_attempt(&session.id, call_id, false)
                        .unwrap();
                    store
                        .persist_bash_result(
                            &session.id,
                            BashResultRecord {
                                mounts: &Default::default(),
                                bash_call_id: call_id,
                                outcome: "completed",
                                exit_code: Some(0),
                                duration_ms: Some(1),
                            },
                            &"old output".repeat(1000),
                            std::slice::from_ref(&staged),
                        )
                        .unwrap();
                }
                if last_is_user {
                    store
                        .append_message(
                            &session.id,
                            &Message::assistant(Some("observed".into()), None, None, None),
                        )
                        .unwrap();
                    store
                        .start_turn(&session.id, "/tmp", None, &prompt)
                        .unwrap();
                }
                let initial_events = store.audit_events(&session.id).unwrap().len();
                let mut config = test_config();
                config.compaction.enabled = enabled;
                let seen = Arc::new(Mutex::new(Vec::new()));
                let (mut renderer, _, _) =
                    Renderer::with_test_output(OutputFormat::Final, false, false);
                let mut agent = test_agent(
                    &config,
                    &store,
                    &session.id,
                    &mut renderer,
                    RejectThenStopProvider {
                        api,
                        error: ProviderError::RequestTooLarge {
                            status: Some(413),
                            detail: "test request size limit".into(),
                        },
                        failures,
                        seen: seen.clone(),
                    },
                );
                let result = if manual {
                    agent.run_manual_compaction(None).await
                } else {
                    agent.run_turn().await
                };
                assert_eq!(result.is_ok(), failures == 1);
                let emergency = failures > 1 && (enabled || manual);
                let count = if emergency { 3 } else { 2 };
                assert_eq!(seen.lock().unwrap().len(), count);
                let corrected = seen.lock().unwrap()[1].to_string();
                assert_eq!(corrected.matches("image/png").count(), 2);
                assert_eq!(
                    corrected.matches("Image omitted:").count(),
                    if last_is_user { 4 } else { 2 }
                );
                assert_eq!(corrected.matches("Earlier attachments omitted").count(), 1);
                assert!(corrected.contains("load_media <"));
                assert!(corrected.contains(&"old output".repeat(1000)));
                if emergency {
                    let compact = seen.lock().unwrap()[2].to_string();
                    assert_eq!(compact.matches("image/png").count(), 2);
                    assert_eq!(
                        compact.contains(compaction::EMERGENCY_OUTPUT_UNAVAILABLE),
                        last_is_user
                    );
                    assert!(agent.resume_turn(None).await.is_err());
                    let requests = seen.lock().unwrap();
                    assert_eq!(requests.len(), count + 1);
                    assert_eq!(requests[count], requests[count - 1]);
                }
                let audit = store.audit_events(&session.id).unwrap();
                let requests = audit
                    .iter()
                    .skip(initial_events)
                    .filter(|event| event["type"] == "provider_requested")
                    .collect::<Vec<_>>();
                let seen = seen.lock().unwrap();
                assert_eq!(requests.len(), seen.len());
                for (event, native) in requests.iter().zip(seen.iter()) {
                    if let Some(elided) = event["request_recipe"].get("emergency_elided_call_ids") {
                        assert_eq!(
                            *elided,
                            if last_is_user {
                                serde_json::json!(calls)
                            } else {
                                serde_json::json!([])
                            }
                        );
                    }
                    assert_eq!(
                        store
                            .reconstruct_provider_request(
                                &session.id,
                                event["seq"].as_i64().unwrap()
                            )
                            .unwrap(),
                        *native
                    );
                }
                assert_eq!(store.context_epoch(&session.id).unwrap(), 0);
                assert_eq!(
                    audit
                        .iter()
                        .filter(|e| e["type"] == "attachments_omitted")
                        .count(),
                    1
                );
            }
        }
    }

    #[tokio::test]
    async fn plain_readonly_bash_batch_executes_concurrently_but_persists_in_order() {
        let (store, session) = test_turn();
        let tmp = store.objects_dir();
        let config = test_config();
        let barrier = tmp.join("second-started");
        let barrier = barrier.display();
        let mut batch = tools(&[
            (
                "call_first",
                json!({
                    "title": "first", "risk": "readonly", "timeout": 3,
                    "command": format!("printf 'first-%s\n' begin; while [ ! -f '{barrier}' ]; do sleep 0.05; done; printf 'first-%s\n' end"),
                }),
            ),
            (
                "call_second",
                json!({
                    "title": "second", "risk": "readonly", "timeout": 3,
                    "command": format!("printf 'second-%s\n' done; touch '{barrier}'"),
                }),
            ),
        ]);
        batch.usage = usage(100, 20);
        let provider = Script::new([
            Ok(batch),
            Ok(StreamResult {
                usage: usage(130, 10),
                ..answer("done")
            }),
        ]);
        let (mut renderer, stdout, _) =
            Renderer::with_test_output(OutputFormat::Full, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        let result = agent.run_turn().await.unwrap();

        // Turn usage accumulates; context fullness uses the final response.
        assert_eq!(result.usage.input_tokens, 230);
        assert_eq!(result.usage.output_tokens, 30);
        assert_eq!(result.usage.total_tokens, 260);
        assert_eq!(result.context_tokens, 140);
        assert!(!result.context_estimated);

        assert_eq!(result.final_assistant.as_deref(), Some("done"));
        let tool_messages = tool_results(&store, &session.id);
        assert_eq!(tool_messages.len(), 2);
        assert_eq!(tool_messages[0].0, "call_first");
        assert_eq!(tool_messages[0].1, "first-begin\nfirst-end\n[exit code: 0]");
        assert_eq!(tool_messages[1].0, "call_second");
        assert_eq!(tool_messages[1].1, "second-done\n[exit code: 0]");
        let transcript = stdout.transcript();
        for text in ["first-begin", "first-end", "second-done"] {
            assert_eq!(transcript.matches(text).count(), 1, "{transcript}");
        }
        assert!(transcript.find("first-begin").unwrap() < transcript.find("first-end").unwrap());
        assert!(transcript.find("first-end").unwrap() < transcript.find("second-done").unwrap());
    }

    #[tokio::test]
    async fn invalid_readonly_bash_in_batch_persists_error_and_turn_continues() {
        let (store, session) = test_turn();
        let config = test_config();
        let batch = tools(&[
            (
                "call_valid",
                json!({"title": "valid", "risk": "readonly", "command": "printf valid"}),
            ),
            (
                "call_invalid",
                json!({"risk": "readonly", "command": "printf must-not-run"}),
            ),
        ]);
        let provider = Script::new([Ok(batch), Ok(answer("recovered"))]);
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        let result = agent.run_turn().await.unwrap();

        assert_eq!(result.final_assistant.as_deref(), Some("recovered"));
        let tool_messages = tool_results(&store, &session.id);
        assert_eq!(tool_messages.len(), 2);
        assert_eq!(tool_messages[0].0, "call_valid");
        assert!(tool_messages[0].1.contains("valid"));
        assert_eq!(tool_messages[1].0, "call_invalid");
        assert_eq!(
            tool_messages[1].1,
            "error: invalid tool arguments: missing field `title`"
        );
    }

    #[tokio::test]
    async fn explicit_retry_reexecutes_an_incomplete_readonly_attempt_before_provider_contact() {
        let (store, session) = test_turn();
        let batch = tools(&[(
            "call_retry",
            json!({"title":"retry read", "risk":"readonly", "command":"printf retried"}),
        )]);
        let (_, call_ids) = store
            .append_message_with_bash_calls(&session.id, &batch.message)
            .unwrap();
        store
            .start_bash_attempt(&session.id, call_ids[0], false)
            .unwrap();
        assert_eq!(
            store
                .recover_interrupted_tail_for_retry(&session.id)
                .unwrap(),
            0
        );

        let config = test_config();
        let provider = Script::new([Ok(answer("done"))]);
        let seen = provider.seen.clone();
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        let result = agent.resume_turn(None).await.unwrap();
        assert_eq!(result.final_assistant.as_deref(), Some("done"));
        assert!(seen.lock().unwrap()[0].iter().any(|message| {
            matches!(
                message,
                Message::Tool {
                    content,
                    tool_call_id,
                    ..
                } if tool_call_id == "call_retry" && content.contains("retried")
            )
        }));
        let audit = store.audit_events(&session.id).unwrap();
        assert_eq!(
            audit
                .iter()
                .filter(|event| event["type"] == "bash_started")
                .count(),
            2
        );
        assert_eq!(
            audit
                .iter()
                .filter(|event| event["type"] == "bash_completed")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn destructive_trap_approval_executes_pending_claim_without_changing_policy() {
        let (store, session) = test_turn();
        let marker = store.objects_dir().join("marker");
        let mut config = test_config();
        config.trap = bash::TrapLevel::Destructive;
        let provider = Script::new([Ok(write_marker(&marker)), Ok(answer("done"))]);
        let seen = provider.seen.clone();
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        let trapped = agent.run_turn().await.unwrap();
        assert_eq!(trapped.stop, TurnStop::Trapped(1));
        assert!(!marker.exists());
        assert_eq!(
            store.pending_trap_level(&session.id).unwrap(),
            bash::TrapLevel::Destructive
        );
        assert!(
            !store
                .audit_events(&session.id)
                .unwrap()
                .iter()
                .any(|event| event["type"] == "bash_started")
        );

        assert_eq!(
            agent.resume_turn(None).await.unwrap().stop,
            TurnStop::Trapped(1)
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(!marker.exists());
        let approved_call = store.pending_bash_calls(&session.id).unwrap()[0].call_id;
        let completed = agent.resume_turn(Some(approved_call)).await.unwrap();
        assert_eq!(completed.final_assistant.as_deref(), Some("done"));
        assert!(marker.exists());
        assert_eq!(config.trap, bash::TrapLevel::Destructive);
        assert_eq!(
            store.pending_trap_level(&session.id).unwrap(),
            bash::TrapLevel::Destructive
        );
        let audit = store.audit_events(&session.id).unwrap();
        assert_eq!(
            audit
                .iter()
                .filter(|event| event["type"] == "bash_started")
                .count(),
            1
        );
        assert_eq!(
            audit
                .iter()
                .filter(|event| event["type"] == "bash_completed")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn approval_does_not_release_readonly_siblings_or_new_commands() {
        let (store, session) = test_turn();
        let marker = store.objects_dir().join("marker");
        let mut config = test_config();
        config.trap = bash::TrapLevel::All;
        let batch = tools(
            &["first", "second"]
                .map(|id| (id, json!({"title":id, "risk":"readonly", "command":"true"}))),
        );
        let provider = Script::new([Ok(batch), Ok(write_marker(&marker))]);
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        assert_eq!(agent.run_turn().await.unwrap().stop, TurnStop::Trapped(2));
        let pending = store.pending_bash_calls(&session.id).unwrap();
        assert_eq!(pending.len(), 2);
        let result = agent.resume_turn(Some(pending[0].call_id)).await.unwrap();
        assert_eq!(result.stop, TurnStop::Trapped(1));
        let remaining = store.pending_bash_calls(&session.id).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].call_id, pending[1].call_id);
        assert_eq!(remaining[0].attempts, 0);
        assert_eq!(
            agent.resume_turn(None).await.unwrap().stop,
            TurnStop::Trapped(1)
        );

        assert_eq!(
            agent
                .resume_turn(Some(remaining[0].call_id))
                .await
                .unwrap()
                .stop,
            TurnStop::Trapped(1)
        );
        assert!(!marker.exists());
        let new_pending = store.pending_bash_calls(&session.id).unwrap();
        assert_eq!(new_pending.len(), 1);
        assert_ne!(new_pending[0].call_id, remaining[0].call_id);
        assert_eq!(new_pending[0].attempts, 0);
        assert_eq!(
            store.pending_trap_level(&session.id).unwrap(),
            bash::TrapLevel::Destructive
        );
    }

    struct BoundaryCompactionProvider {
        interrupt: bool,
    }

    #[async_trait(?Send)]
    impl Provider for BoundaryCompactionProvider {
        async fn stream(
            &self,
            request: &Request,
            _on_event: &mut dyn FnMut(crate::provider::StreamEvent) -> Result<(), ProviderError>,
        ) -> Result<StreamResult, ProviderError> {
            if self.interrupt {
                assert_eq!(unsafe { libc::raise(libc::SIGQUIT) }, 0);
            }
            let summarizing = request.messages.iter().any(|message| {
                matches!(
                    message,
                    Message::User { content }
                        if content.text().contains("We are replacing the current model context")
                )
            });
            Ok(StreamResult {
                message: Message::assistant(
                    Some(if summarizing { "summary" } else { "done" }.into()),
                    None,
                    None,
                    None,
                ),
                finish_reason: FinishReason::Stop,
                usage: Some(Usage {
                    input_tokens: 10,
                    cache_read_input_tokens: 2,
                    cache_write_input_tokens: Some(3),
                    output_tokens: 5,
                    reasoning_output_tokens: 1,
                    total_tokens: 15,
                }),
                native_response: None,
            })
        }
    }

    #[tokio::test]
    async fn large_tool_result_triggers_in_loop_compaction() {
        let (store, session) = test_turn();
        let mut config = test_config();
        let (_, provider) = config.providers.iter_mut().next().unwrap();
        provider.models.iter_mut().next().unwrap().1.context_window = Some(4_000);
        config.compaction.hard_headroom_tokens = 1_000;
        config.limits.max_line_bytes = 16_000;
        let mut batch = tools(&[(
            "grow",
            json!({
                "title":"grow context", "risk":"readonly", "command":"head -c 15000 /dev/zero | tr '\\0' x"
            }),
        )]);
        batch.usage = usage(10, 5);
        let provider = Script::new([
            Ok(batch),
            Ok(StreamResult {
                usage: usage(1, 1),
                ..answer("summary")
            }),
            Ok(StreamResult {
                usage: usage(10, 5),
                ..answer("done")
            }),
        ]);
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(&config, &store, &session.id, &mut renderer, provider);
        let result = agent.run_turn().await.unwrap();

        // The large result crossed the hard threshold mid-turn.
        assert!(
            store
                .latest_summary_sequence(&session.id)
                .unwrap()
                .is_some()
        );
        // The turn still completed cleanly after compaction.
        assert_eq!(result.usage.total_tokens, 32);
        let messages = store.load_context_messages(&session.id).unwrap();
        assert!(matches!(
            &messages[0],
            Message::System { content } if content == "refreshed system prompt"
        ));
        assert_eq!(
            messages.last().and_then(Message::assistant_text).as_deref(),
            Some("done")
        );
    }

    // SIGQUIT and the cancellation flags are process-wide. Exercise the real
    // handler without interrupting unrelated parallel tests.
    #[test]
    fn soft_interrupt_boundaries() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "agent::tests::signal_scenarios"])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    #[ignore = "invoked only in the signal test subprocess"]
    async fn signal_scenarios() {
        bash::install_signal_forwarder(true);
        soft_compaction_runs_for_new_turns_but_not_retries().await;
        compaction_retry_shares_completion_and_usage_across_modes().await;
    }

    async fn soft_compaction_runs_for_new_turns_but_not_retries() {
        fn seed_history(store: &Store, session_id: &str) {
            for (user, assistant) in [
                ("x".repeat(10_000), "reply one"),
                ("turn two".into(), "reply two"),
                ("turn three".into(), "reply three"),
                ("turn four".into(), "reply four"),
                ("turn five".into(), "reply five"),
                ("turn six".into(), "reply six"),
            ] {
                store
                    .start_turn(session_id, "/tmp", None, &user.into())
                    .unwrap();
                store
                    .append_message(
                        session_id,
                        &Message::assistant(Some(assistant.into()), None, None, None),
                    )
                    .unwrap();
            }
        }

        let store = Store::open_memory().unwrap();
        let mut config = test_config();
        config.compaction.soft_fraction = 0.01;
        let (_, provider) = config.providers.iter_mut().next().unwrap();
        provider.models.iter_mut().next().unwrap().1.context_window = Some(200_000);

        let new_turn_session = store.create_session_seeded("system").unwrap();
        seed_history(&store, &new_turn_session.id);
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut new_turn_agent = test_agent(
            &config,
            &store,
            &new_turn_session.id,
            &mut renderer,
            BoundaryCompactionProvider { interrupt: true },
        );
        new_turn_agent
            .store
            .queue_prompt(
                &new_turn_session.id,
                "/tmp",
                None,
                &UserContent::Text("new request".into()),
                "test/fake-model",
                bash::TrapLevel::Destructive,
            )
            .unwrap();
        let before = store.audit_events(&new_turn_session.id).unwrap().len();
        let compacted = new_turn_agent.run_queued_turn().await.unwrap();
        assert_eq!(compacted.stop, TurnStop::SoftInterrupted(0));
        assert!(compacted.final_assistant.is_none());
        assert_eq!(compacted.usage.total_tokens, 15);
        assert!(!store.is_session_clean(&new_turn_session.id).unwrap());
        assert_eq!(
            store
                .audit_events(&new_turn_session.id)
                .unwrap()
                .iter()
                .skip(before)
                .filter(|event| event["type"] == "provider_requested")
                .count(),
            1
        );
        assert!(
            store
                .latest_summary_sequence(&new_turn_session.id)
                .unwrap()
                .is_some()
        );

        // A new invocation can proceed; a soft interrupt during its final
        // user response is consumed as normal completion.
        bash::reset_cancellation_state();
        let result = new_turn_agent.resume_turn(None).await.unwrap();
        assert!(bash::soft_interrupt_requested());
        assert_eq!(result.stop, TurnStop::Complete);
        assert_eq!(result.final_assistant.as_deref(), Some("done"));
        assert_eq!(compacted.usage.total_tokens + result.usage.total_tokens, 30);
        assert!(store.is_session_clean(&new_turn_session.id).unwrap());
        let retry_session = store.create_session_seeded("system").unwrap();
        seed_history(&store, &retry_session.id);
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut retry_agent = test_agent(
            &config,
            &store,
            &retry_session.id,
            &mut renderer,
            BoundaryCompactionProvider { interrupt: false },
        );
        bash::reset_cancellation_state();
        retry_agent.resume_turn(None).await.unwrap();
        assert_eq!(
            store.latest_summary_sequence(&retry_session.id).unwrap(),
            None
        );
    }

    async fn compaction_retry_shares_completion_and_usage_across_modes() {
        for (mode, queued) in [
            (CompactionMode::AwaitUser, false),
            (CompactionMode::AwaitUser, true),
            (CompactionMode::ContinueTurn, false),
        ] {
            for (durable_summary, interrupt) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let (store, session) = test_turn();
                if mode == CompactionMode::AwaitUser {
                    store
                        .append_message(
                            &session.id,
                            &Message::assistant(Some("previous reply".into()), None, None, None),
                        )
                        .unwrap();
                }
                if queued {
                    store
                        .queue_prompt(
                            &session.id,
                            "/tmp",
                            None,
                            &"queued work".into(),
                            "test/fake-model",
                            bash::TrapLevel::Destructive,
                        )
                        .unwrap();
                }
                let config = test_config();
                let (mut renderer, _, _) =
                    Renderer::with_test_output(OutputFormat::Final, false, false);
                let mut agent = test_agent(
                    &config,
                    &store,
                    &session.id,
                    &mut renderer,
                    BoundaryCompactionProvider { interrupt },
                );
                agent
                    .begin_compaction(CompactionTrigger::Manual, mode, 100, None)
                    .unwrap();
                if durable_summary {
                    store
                        .append_message(
                            &session.id,
                            &Message::assistant(Some("summary".into()), None, None, None),
                        )
                        .unwrap();
                }
                let before = store.audit_events(&session.id).unwrap().len();

                bash::reset_cancellation_state();
                if durable_summary && interrupt {
                    assert_eq!(unsafe { libc::raise(libc::SIGQUIT) }, 0);
                }
                let result = agent.resume_turn(None).await.unwrap();

                let awaiting_user = mode == CompactionMode::AwaitUser && !queued;
                let soft_interrupted = interrupt && !awaiting_user;
                assert_eq!(
                    result.final_assistant.as_deref(),
                    (!awaiting_user && !interrupt).then_some("done")
                );
                assert_eq!(
                    result.stop,
                    if soft_interrupted {
                        TurnStop::SoftInterrupted(0)
                    } else {
                        TurnStop::Complete
                    }
                );
                assert_eq!(
                    store.is_session_clean(&session.id).unwrap(),
                    !soft_interrupted
                );
                assert!(store.queued_prompt(&session.id).unwrap().is_none());
                assert!(store.pending_compaction(&session.id).unwrap().is_none());
                assert_eq!(store.context_epoch(&session.id).unwrap(), 1);
                let messages = store.load_context_messages(&session.id).unwrap();
                assert!(matches!(
                    &messages[0],
                    Message::System { content } if content == "refreshed system prompt"
                ));
                assert!(matches!(
                    &messages[1],
                    Message::User { content } if content.text() == compaction::checkpoint("summary", mode, 1)
                ));

                let calls = u64::from(!durable_summary) + u64::from(!awaiting_user && !interrupt);
                assert_eq!(result.usage.input_tokens, 10 * calls);
                assert_eq!(result.usage.cache_read_input_tokens, 2 * calls);
                assert_eq!(
                    result.usage.cache_write_input_tokens,
                    (calls > 0).then_some(3 * calls)
                );
                assert_eq!(result.usage.output_tokens, 5 * calls);
                assert_eq!(result.usage.reasoning_output_tokens, calls);
                assert_eq!(result.usage.total_tokens, 15 * calls);
                let audit = store.audit_events(&session.id).unwrap();
                assert_eq!(
                    audit
                        .iter()
                        .filter(|event| event["type"] == "compaction_applied")
                        .count(),
                    1
                );
                let requests = audit[before..]
                    .iter()
                    .filter(|event| event["type"] == "provider_requested")
                    .collect::<Vec<_>>();
                assert_eq!(requests.len() as u64, calls);
                for (index, event) in requests.iter().enumerate() {
                    let summarizing = !durable_summary && index == 0;
                    let request = store
                        .reconstruct_provider_request(&session.id, event["seq"].as_i64().unwrap())
                        .unwrap();
                    assert_eq!(
                        request["prompt_cache_key"],
                        format!("test/fake-model:{}:{}", session.id, u64::from(!summarizing))
                    );
                    assert_eq!(
                        request["messages"][0]["content"],
                        if summarizing {
                            "system"
                        } else {
                            "refreshed system prompt"
                        }
                    );
                }
            }
        }
        bash::reset_cancellation_state();
    }

    #[tokio::test]
    async fn incomplete_finish_is_audit_only_and_requires_manual_retry() {
        let (store, session) = test_turn();
        let mut config = test_config();
        config.auto_resume = true;
        let mut reply = answer("partial answer");
        reply.finish_reason = FinishReason::Incomplete("length".into());
        reply.usage = usage(5, 3);
        reply.native_response = Some(json!({"finish_reason":"length"}));
        let Message::Assistant { items, .. } = &mut reply.message else {
            unreachable!()
        };
        items.push(AssistantItem::BashCall(ToolCall {
            id: "truncated".into(),
            arguments: "{".into(),
        }));
        let (mut renderer, _, _) = Renderer::with_test_output(OutputFormat::Final, false, false);
        let mut agent = test_agent(
            &config,
            &store,
            &session.id,
            &mut renderer,
            Script::new([Ok(reply), Ok(answer("complete"))]),
        );
        let error = agent.run_turn().await.err().unwrap();
        assert!(error.to_string().contains("incomplete response: length"));
        assert!(!store.is_session_clean(&session.id).unwrap());
        let events = store.audit_events(&session.id).unwrap();
        let failure = events.last().unwrap();
        assert_eq!(failure["error_class"], "incomplete");
        assert_eq!(failure["usage"]["total_tokens"], 8);
        assert!(failure["partial_response_json"].is_string());
        let messages = store.load_context_messages(&session.id).unwrap();
        assert!(matches!(messages.last(), Some(Message::User { .. })));
        assert!(store.pending_bash_calls(&session.id).unwrap().is_empty());
        let result = agent.resume_turn(None).await.unwrap();
        assert_eq!(result.final_assistant.as_deref(), Some("complete"));
    }
}
