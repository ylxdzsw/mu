use std::io::{self, IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::OutputFormat;
use crate::provider::{ReasoningVisibility, Usage};
use crate::store::{CompactionTrigger, PersistedAttachment, TranscriptPrompt};

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const ITALIC: &str = "\x1b[3m";
const UNDERLINE: &str = "\x1b[4m";
const STRIKE: &str = "\x1b[9m";
const OSC8_OPEN: &str = "\x1b]8;;";
const OSC8_CLOSE: &str = "\x1b]8;;\x1b\\";
const OSC8_ST: &str = "\x1b\\";
// Palette: regular slots for long text; bright only for short emphasis where
// chosen (reversible risk). OK is always regular green. Code is 256:215.
const RED: &str = "\x1b[31m"; // destructive / error (regular)
const GREEN: &str = "\x1b[32m"; // ok icon + text (regular, non-bright)
const BRIGHT_YELLOW: &str = "\x1b[93m"; // reversible risk (bright)
const BRIGHT_BLUE: &str = "\x1b[94m"; // prompt model
const MAGENTA: &str = "\x1b[35m"; // prompt context
const BLUE: &str = "\x1b[34m"; // H2, links, stdin (regular)
const CYAN: &str = "\x1b[36m"; // H1, readonly, info (regular)
const GRAY: &str = "\x1b[90m"; // meta / quote (bright-black)
const CODE: &str = "\x1b[38;5;215m"; // peach exception
pub(crate) const BASH_COMMAND_PREVIEW_BYTES: usize = 160;
pub(crate) const BASH_TITLE_PREVIEW_BYTES: usize = 120;
const REASONING_TITLE_MAX_WIDTH: usize = 80;
const DEFAULT_TERMINAL_WIDTH: usize = 80;
const TERMINAL_RIGHT_MARGIN: usize = 1;
const WRAP_LOOKBEHIND_CELLS: usize = 5;
const STREAM_WRAP_HOLDOUT_CELLS: usize = WRAP_LOOKBEHIND_CELLS + 2;
const MARKDOWN_RULE_WIDTH: usize = 40;
const MAX_TABLE_COLUMN_WIDTH: usize = 80;
const MIN_TABLE_COLUMN_WIDTH: usize = 3;
const BASH_HEAD_LINE_BUDGET: usize = 3;
const BASH_HEAD_BYTE_BUDGET: usize = 1024;
const BASH_LINE_CAP_BYTES: usize = 120;
const BASH_TAIL_LINE_RESERVE: usize = 2;
const BASH_TAIL_FALLBACK_BYTES: usize = 512;
pub(crate) const ELLIPSIS: &str = "…";

pub struct CompactionReport {
    pub from_epoch: u64,
    pub to_epoch: u64,
    pub before_context_tokens: u64,
    pub before_context_window: Option<u64>,
    pub after_context_tokens_estimate: u64,
    pub after_context_window: Option<u64>,
    pub elapsed: Duration,
}

pub struct Renderer {
    stdout: Box<dyn Write + Send>,
    stderr: Box<dyn Write + Send>,
    stderr_is_terminal: bool,
    stdout_at_line_start: bool,
    trailing_newlines: usize,
    has_committed_stdout: bool,
    styled: bool,
    line_width: Option<usize>,
    markdown: MarkdownStream,
    assistant_block_open: bool,
    live_line: Option<LiveLine>,
    live_line_rendered: bool,
    reasoning: Option<ReasoningState>,
    reasoning_run_started: Option<Instant>,
    reasoning_run_title: Option<String>,
    bash_preview: Option<BashPreviewState>,
    soft_interrupt_line_preserved: bool,
    concise_tool: Option<ConciseToolState>,
    last_committed_was_tool: bool,
    turn_done_bell_min_duration: Option<Duration>,
    requested_tiers: Vec<String>,
    served_tiers: Vec<String>,
    processing_requested: bool,
    format: OutputFormat,
}

fn stdout_terminal_width(stdout: &io::Stdout) -> Option<usize> {
    let mut size = std::mem::MaybeUninit::<libc::winsize>::zeroed();
    // SAFETY: TIOCGWINSZ initializes the winsize pointed to by the third
    // argument and does not retain that pointer.
    let result = unsafe { libc::ioctl(stdout.as_raw_fd(), libc::TIOCGWINSZ, size.as_mut_ptr()) };
    if result != 0 {
        return None;
    }
    // SAFETY: A successful TIOCGWINSZ call initialized the structure.
    let columns = unsafe { size.assume_init() }.ws_col as usize;
    (columns > 0).then_some(columns.saturating_sub(TERMINAL_RIGHT_MARGIN).max(1))
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SharedOutput(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl SharedOutput {
    pub(crate) fn transcript(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    pub(crate) fn events(&self) -> Vec<Value> {
        let output = self.transcript();
        assert!(output.ends_with('\n'));
        output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

#[cfg(test)]
impl Write for SharedOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Renderer {
    pub fn new() -> Self {
        Self::with_format(OutputFormat::Detail)
    }

    pub fn with_format(format: OutputFormat) -> Self {
        Self::with_terminal_bell(format, None)
    }

    pub fn with_terminal_bell(
        format: OutputFormat,
        turn_done_bell_min_duration: Option<Duration>,
    ) -> Self {
        let stdout = io::stdout();
        let styled =
            !matches!(format, OutputFormat::Final | OutputFormat::Jsonl) && stdout.is_terminal();
        let line_width =
            styled.then(|| stdout_terminal_width(&stdout).unwrap_or(DEFAULT_TERMINAL_WIDTH));
        let stderr = io::stderr();
        let stderr_is_terminal = stderr.is_terminal();
        Self::with_outputs(
            format,
            Box::new(stdout),
            Box::new(stderr),
            stderr_is_terminal,
            line_width,
            turn_done_bell_min_duration,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_transcript_output(
        format: OutputFormat,
        stdout: Box<dyn Write + Send>,
        line_width: usize,
    ) -> Self {
        let line_width = (format != OutputFormat::Final).then_some(line_width.max(1));
        Self::with_outputs(
            format,
            stdout,
            Box::new(io::sink()),
            false,
            line_width,
            None,
        )
    }

    fn with_outputs(
        format: OutputFormat,
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
        stderr_is_terminal: bool,
        line_width: Option<usize>,
        turn_done_bell_min_duration: Option<Duration>,
    ) -> Self {
        let line_width = line_width.filter(|_| format != OutputFormat::Jsonl);
        Self {
            stdout,
            stderr,
            stderr_is_terminal,
            stdout_at_line_start: true,
            trailing_newlines: 0,
            has_committed_stdout: false,
            styled: line_width.is_some(),
            line_width,
            markdown: MarkdownStream::new(line_width, format),
            assistant_block_open: false,
            live_line: None,
            live_line_rendered: false,
            reasoning: None,
            reasoning_run_started: None,
            reasoning_run_title: None,
            bash_preview: None,
            soft_interrupt_line_preserved: false,
            concise_tool: None,
            last_committed_was_tool: false,
            turn_done_bell_min_duration,
            requested_tiers: Vec::new(),
            served_tiers: Vec::new(),
            processing_requested: false,
            format,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_output(
        format: OutputFormat,
        stdout_is_terminal: bool,
        stderr_is_terminal: bool,
    ) -> (Self, SharedOutput, SharedOutput) {
        let stdout = SharedOutput::default();
        let stderr = SharedOutput::default();
        let line_width =
            (format != OutputFormat::Final && stdout_is_terminal).then_some(DEFAULT_TERMINAL_WIDTH);
        let renderer = Self::with_outputs(
            format,
            Box::new(stdout.clone()),
            Box::new(stderr.clone()),
            stderr_is_terminal,
            line_width,
            None,
        );
        (renderer, stdout, stderr)
    }

    // Keep text fragments and complete argument objects borrowed, including large stdin.
    pub(crate) fn jsonl(&mut self, kind: &str, data: impl serde::Serialize) -> io::Result<()> {
        debug_assert_eq!(self.format, OutputFormat::Jsonl);
        serde::Serializer::collect_map(
            &mut serde_json::Serializer::new(&mut self.stdout),
            [(kind, data)],
        )?;
        self.stdout.write_all(b"\n")?;
        self.stdout.flush()
    }

    pub(crate) fn jsonl_fields(&mut self, kind: &str, mut data: Value) -> io::Result<()> {
        data.as_object_mut()
            .unwrap()
            .retain(|_, value| !value.is_null());
        self.jsonl(kind, data)
    }

    pub fn markdown_document(&mut self, provenance: &str, text: &str) -> io::Result<()> {
        self.end_reasoning_run()?;
        if !self.styled {
            return self.write_stdout_committed(text);
        }

        let header = self.fit_one_line(&format!("{GRAY}{provenance}{RESET}"));
        self.write_stdout_committed(&format!("{header}\n\n"))?;

        let mut blocks = self.markdown.push(text);
        blocks.extend(self.markdown.finish());
        self.write_assistant_blocks(blocks)?;
        self.assistant_block_open = false;
        self.ensure_line_start()
    }

    pub fn transcript_prompt(
        &mut self,
        model: Option<&str>,
        context_percent: Option<(f64, bool)>,
        prompt: &TranscriptPrompt,
    ) -> io::Result<()> {
        let TranscriptPrompt {
            text,
            attachments,
            cwd,
            internal,
        } = prompt;
        if self.format == OutputFormat::Jsonl {
            return self.jsonl_fields(
                "user",
                json!({
                    "text": text, "cwd": cwd, "model": model, "internal": internal,
                    "attachments": (!attachments.is_empty()).then_some(attachments),
                    "context_percent": context_percent.map(|(pct, _)| pct),
                    "context_estimated": context_percent.map(|(_, estimated)| estimated),
                }),
            );
        }
        self.assistant_end()?;
        self.end_reasoning_run()?;
        self.ensure_block_separator_if_needed()?;
        let model = model.unwrap_or("mu");
        let (blue, magenta, cyan, reset) = if self.styled {
            (BRIGHT_BLUE, MAGENTA, CYAN, RESET)
        } else {
            ("", "", "", "")
        };
        self.write_stdout_committed(&format!("{blue}{model}{reset}"))?;
        if let Some((percent, estimated)) = context_percent {
            let approx = if estimated { "~" } else { "" };
            self.write_stdout_committed(&format!(" {magenta}{approx}{percent:.0}%{reset}"))?;
        }
        self.write_stdout_committed(&format!(" {cyan}{cwd}{reset}\nmu> "))?;
        self.write_stdout_committed(text)?;
        self.ensure_line_start()
    }

    pub fn transcript_final_text(&mut self, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.end_reasoning_run()?;
        self.ensure_block_separator_if_needed()?;
        self.write_stdout_committed(text)?;
        self.ensure_line_start()
    }

    pub fn assistant_text(&mut self, text: &str) -> io::Result<()> {
        if self.format == OutputFormat::Final || text.is_empty() {
            return Ok(());
        }
        if self.format == OutputFormat::Jsonl {
            return self.jsonl("assistant", text);
        }
        self.end_reasoning_run()?;
        if !self.styled {
            if !self.assistant_block_open {
                self.ensure_block_separator_if_needed()?;
                self.assistant_block_open = true;
            }
            return self.write_stdout_committed(text);
        }

        let blocks = self.markdown.push(text);
        let table_live = self.markdown.table_live();
        self.sync_table_live_line(table_live)?;
        self.write_assistant_blocks(blocks)?;
        self.render_live_line()
    }

    pub fn assistant_end(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if !self.styled {
            self.assistant_block_open = false;
            return Ok(());
        }
        let blocks = self.markdown.finish();
        let table_live = self.markdown.table_live();
        self.sync_table_live_line(table_live)?;
        if blocks.is_empty() {
            self.assistant_block_open = false;
            return Ok(());
        }

        self.write_assistant_blocks(blocks)?;
        self.assistant_block_open = false;
        self.render_live_line()
    }

    fn write_assistant_blocks(&mut self, blocks: Vec<String>) -> io::Result<()> {
        for block in blocks {
            if !self.assistant_block_open && strip_ansi(&block).trim().is_empty() {
                continue;
            }
            if !self.assistant_block_open {
                self.ensure_block_separator_if_needed()?;
                self.assistant_block_open = true;
            }
            self.write_committed(&block)?;
        }
        Ok(())
    }

    pub fn reasoning_start(&mut self, visibility: ReasoningVisibility) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.format == OutputFormat::Jsonl {
            return self.jsonl("thinking", json!({}));
        }
        self.assistant_end()?;
        let started = *self.reasoning_run_started.get_or_insert_with(Instant::now);
        self.reasoning = Some(ReasoningState {
            started,
            visibility,
            reasoning_chars: 0,
            summary: String::new(),
            title: None,
            full_output_started: false,
            full_summary_part: None,
        });
        if self.styled && self.format != OutputFormat::Full {
            self.live_line = Some(LiveLine::Thinking);
            self.render_live_line()?;
        }
        Ok(())
    }

    pub fn reasoning_delta(&mut self, text: &str) -> io::Result<()> {
        if self.format == OutputFormat::Final || text.is_empty() {
            return Ok(());
        }
        if self.format == OutputFormat::Jsonl {
            return self.jsonl("reasoning", text);
        }
        let Some(reasoning) = self.reasoning.as_mut() else {
            return Ok(());
        };
        reasoning.reasoning_chars = reasoning
            .reasoning_chars
            .saturating_add(text.chars().count());
        if self.format == OutputFormat::Full {
            return self.full_reasoning_text(text, None);
        }
        if !self.styled {
            return Ok(());
        }
        self.live_line = Some(LiveLine::Thinking);
        self.render_live_line()
    }

    pub fn reasoning_summary_delta(&mut self, part_index: usize, text: &str) -> io::Result<()> {
        if self.format == OutputFormat::Final || text.is_empty() {
            return Ok(());
        }
        if self.format == OutputFormat::Jsonl {
            return self.jsonl("reasoning", text);
        }
        if self.format == OutputFormat::Full {
            return self.full_reasoning_text(text, Some(part_index));
        }
        if part_index != 0 {
            return Ok(());
        }
        let Some(reasoning) = self.reasoning.as_mut() else {
            return Ok(());
        };
        if reasoning.visibility != ReasoningVisibility::Opaque {
            return Ok(());
        }
        if reasoning.title.is_none() {
            reasoning.summary.push_str(text);
            reasoning.title = extract_reasoning_summary_title(&reasoning.summary, false);
            if let Some(title) = &reasoning.title {
                self.reasoning_run_title = Some(title.clone());
            }
        }
        if self.styled {
            self.live_line = Some(LiveLine::Thinking);
            self.render_live_line()?;
        }
        Ok(())
    }

    pub fn thinking_tick(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if !matches!(self.live_line, Some(LiveLine::Thinking)) {
            return Ok(());
        }
        self.render_live_line()
    }

    pub fn reasoning_end(&mut self, usage: Option<(u64, u64)>) -> io::Result<()> {
        let Some(mut reasoning) = self.reasoning.take() else {
            return Ok(());
        };
        if self.format != OutputFormat::Full && reasoning.title.is_none() {
            reasoning.title = extract_reasoning_summary_title(&reasoning.summary, true);
        }
        if let Some(title) = reasoning.title.clone() {
            self.reasoning_run_title = Some(title);
        }
        if self.format == OutputFormat::Concise {
            self.clear_live_line()?;
            self.live_line = None;
            return Ok(());
        }
        if self.format == OutputFormat::Full {
            if reasoning.full_output_started {
                self.ensure_line_start()?;
            }
            return Ok(());
        }
        let tokens = match reasoning.visibility {
            ReasoningVisibility::StreamedTrace => Some(
                usage
                    .map(|(_, completion_tokens)| completion_tokens.to_string())
                    .unwrap_or_else(|| {
                        format!("~{}", approx_tokens_from_chars(reasoning.reasoning_chars))
                    }),
            ),
            ReasoningVisibility::Opaque => None,
        };
        let mut line = format!(
            "{}\n",
            format_thought(
                reasoning.started.elapsed(),
                tokens,
                reasoning.title.as_deref(),
                self.styled,
            )
        );
        if let Some(width) = self.line_width {
            line = truncate_styled_line(&line, width);
        }
        self.live_line = None;
        self.ensure_block_separator_if_needed()?;
        self.write_committed(&line)
    }

    fn end_reasoning_run(&mut self) -> io::Result<()> {
        self.reasoning_end(None)?;
        self.reasoning_run_started = None;
        self.reasoning_run_title = None;
        Ok(())
    }

    pub fn response(&mut self, finish: Option<&str>) -> io::Result<()> {
        if self.format != OutputFormat::Jsonl {
            return Ok(());
        }
        if finish != Some("tool_calls") {
            self.cancel_live_state()?;
        }
        let status = if finish.is_some() {
            "accepted"
        } else {
            "discarded"
        };
        self.jsonl_fields("response", json!({"status": status, "finish": finish}))
    }

    pub fn bash_header_start(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.format == OutputFormat::Jsonl {
            self.live_line = Some(LiveLine::ToolComposition);
            return self.jsonl("preparing", json!({}));
        }
        self.assistant_end()?;
        self.end_reasoning_run()?;
        self.concise_tool = None;
        if self.styled {
            self.live_line = Some(LiveLine::ToolComposition);
            self.render_live_line()?;
        }
        Ok(())
    }

    pub fn bash_header_title_start(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        self.clear_live_line()?;
        self.live_line = None;
        self.ensure_block_separator_if_needed()?;
        if self.styled {
            self.write_committed(&format!("{BOLD}# "))
        } else {
            self.write_committed("# ")
        }
    }

    pub fn bash_header_title_end(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.styled {
            self.write_committed(&format!("{RESET}\n"))
        } else {
            self.write_committed("\n")
        }
    }

    pub fn bash_header_command_start(&mut self, risk: Option<&str>) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.styled {
            self.write_committed(&format!("{}{BOLD}$ ", bash_risk_color(risk)))
        } else {
            match risk {
                Some(risk) => self.write_committed(&format!("$ [{risk}] ")),
                None => self.write_committed("$ "),
            }
        }
    }

    pub fn bash_header_command_end(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.styled {
            if self.format == OutputFormat::Full {
                self.write_committed(RESET)?;
                self.ensure_line_start()
            } else {
                self.write_committed(&format!("{RESET}\n"))
            }
        } else if self.format == OutputFormat::Full && self.stdout_at_line_start {
            Ok(())
        } else {
            self.write_committed("\n")
        }
    }

    pub fn bash_header_stdin_full_start(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.styled {
            self.write_committed(&format!("{BLUE}< {RESET}"))
        } else {
            self.write_committed("< ")
        }
    }

    pub fn bash_header_delta(&mut self, text: &str) -> io::Result<()> {
        if self.format == OutputFormat::Final || text.is_empty() {
            return Ok(());
        }
        self.write_committed(text)
    }

    pub fn bash_header_stdin_full_end(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final || self.stdout_at_line_start {
            return Ok(());
        }
        self.write_committed("\n")
    }

    pub fn concise_tool_ready(
        &mut self,
        title: Option<&str>,
        risk: Option<&str>,
    ) -> io::Result<()> {
        if self.format != OutputFormat::Concise {
            return Ok(());
        }
        self.concise_tool = Some(ConciseToolState {
            title: title
                .filter(|title| !title.is_empty())
                .unwrap_or("bash")
                .to_string(),
            risk: risk.map(str::to_string),
        });
        if self.styled {
            self.live_line = Some(LiveLine::ConciseTool);
            self.render_live_line()?;
        }
        Ok(())
    }

    pub fn bash_header_stdin_summary(&mut self, bytes: usize, complete: bool) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.styled && !complete {
            self.live_line = Some(LiveLine::BashStdin { bytes });
            return self.render_live_line();
        }
        if !complete {
            return Ok(());
        }
        if self.styled {
            self.clear_live_line()?;
            self.live_line = None;
        }
        self.write_stdout_committed(&format!("{}\n", format_stdin_summary(bytes, self.styled)))
    }

    pub fn bash_header_full(&mut self, args: &serde_json::Value) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.format == OutputFormat::Jsonl {
            self.live_line = None;
            return self.jsonl("bash", args);
        }
        let title = args["title"].as_str().unwrap_or_default();
        let command = args["command"].as_str().unwrap_or_default();
        let risk = args["risk"].as_str();
        self.bash_header_start()?;
        if self.format == OutputFormat::Concise {
            self.concise_tool_ready(Some(title), risk)?;
            return Ok(());
        }
        self.bash_header_title_start()?;
        let preview = preview_first_line_for_width(
            title,
            BASH_TITLE_PREVIEW_BYTES,
            self.bash_header_preview_width(),
        );
        self.bash_header_delta(&preview)?;
        self.bash_header_title_end()?;
        self.bash_header_command_start(risk)?;
        if self.format == OutputFormat::Full {
            self.bash_header_delta(command)?;
        } else {
            let preview = preview_first_line_for_width(
                command,
                BASH_COMMAND_PREVIEW_BYTES,
                self.bash_header_preview_width(),
            );
            self.bash_header_delta(&preview)?;
        }
        self.bash_header_command_end()?;
        if let Some(cwd) = args["cwd"].as_str() {
            self.bash_header_cwd_line(cwd)?;
        }
        if let Some(stdin) = args["stdin"].as_str() {
            if self.format == OutputFormat::Full {
                self.bash_header_stdin_full_start()?;
                self.bash_header_delta(stdin)?;
                self.bash_header_stdin_full_end()?;
            } else {
                self.bash_header_stdin_summary(stdin.len(), true)?;
            }
        }
        Ok(())
    }

    pub fn trapped_bash(
        &mut self,
        args: &serde_json::Value,
        trap: crate::bash::TrapLevel,
        later_pending: usize,
    ) -> io::Result<()> {
        self.assistant_end()?;
        self.end_reasoning_run()?;
        self.clear_live_line()?;
        self.live_line = None;
        self.concise_tool = None;
        self.bash_preview = None;
        self.ensure_block_separator_if_needed()?;

        let title = args["title"].as_str().unwrap_or_default();
        let risk = args["risk"].as_str().unwrap_or("unknown");
        let command = args["command"].as_str().unwrap_or_default();
        let raw = args["cwd"].as_str().unwrap_or(".");
        let cwd = if crate::mount::split_cwd(raw).is_some() {
            raw.to_owned()
        } else {
            let path = crate::bash::resolve_path(raw);
            std::fs::canonicalize(&path)
                .unwrap_or(path)
                .display()
                .to_string()
        };

        if self.format == OutputFormat::Jsonl {
            let mut blocked = args.clone();
            blocked["cwd"] = cwd.into();
            blocked["trap"] = json!(trap);
            blocked["pending"] = later_pending.into();
            return self.jsonl("trap", blocked);
        }
        self.write_stdout_committed(&format!("# {title}\n$ [{risk}] {command}"))?;
        if !command.ends_with('\n') {
            self.write_stdout_committed("\n")?;
        }
        self.write_stdout_committed(&format!("@ {cwd}\n"))?;
        if let Some(stdin) = args["stdin"].as_str() {
            self.write_stdout_committed(&format!("< {stdin}"))?;
            if !stdin.ends_with('\n') {
                self.write_stdout_committed("\n")?;
            }
        }
        self.write_stdout_committed(&format!(
            "⊘ trapped before execution · declared {risk}, trap {trap}"
        ))?;
        if later_pending > 0 {
            let commands = if later_pending == 1 {
                "command"
            } else {
                "commands"
            };
            self.write_stdout_committed(&format!(" · {later_pending} later {commands} pending"))?;
        }
        self.write_stdout_committed("\n")
    }

    pub fn bash_header_cwd_line(&mut self, raw_cwd: &str) -> io::Result<()> {
        if self.format == OutputFormat::Final || !should_render_bash_cwd(raw_cwd) {
            return Ok(());
        }
        let line = self.fit_one_line(&format_cwd_line(raw_cwd, self.styled));
        self.write_stdout_committed(&line)
    }

    pub fn cancel_live_state(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.format == OutputFormat::Jsonl && self.live_line.take().is_some() {
            return self.jsonl("cancelled", "bash");
        }
        self.clear_live_line()?;
        self.live_line = None;
        self.reasoning = None;
        self.reasoning_run_started = None;
        self.reasoning_run_title = None;
        self.bash_preview = None;
        self.concise_tool = None;
        Ok(())
    }

    pub fn tool_start(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        self.assistant_block_open = false;
        self.end_reasoning_run()?;
        self.live_line = None;
        self.bash_preview = (self.format == OutputFormat::Detail).then(BashPreviewState::default);
        Ok(())
    }

    pub fn bash_output(&mut self, text: &str) -> io::Result<()> {
        if matches!(self.format, OutputFormat::Final | OutputFormat::Concise) || text.is_empty() {
            return Ok(());
        }
        if self.format == OutputFormat::Jsonl {
            return self.jsonl("output", text);
        }
        let sanitized = strip_ansi(text);
        let Some(preview) = self.bash_preview.as_mut() else {
            return self.write_bash_text(&sanitized);
        };
        preview.raw.push_str(&sanitized);
        let snapshot = compute_bash_preview_snapshot(&preview.raw, false, self.line_width);
        if snapshot.head_rendered.len() > preview.committed_head_len {
            let next = &snapshot.head_rendered[preview.committed_head_len..];
            preview.committed_head_len = snapshot.head_rendered.len();
            self.write_bash_text(next)?;
        }
        if self.styled {
            self.set_omitted_live_line(snapshot.omitted_lines, snapshot.omitted_bytes)?;
        }
        Ok(())
    }

    fn write_bash_text(&mut self, text: &str) -> io::Result<()> {
        if self.styled {
            self.write_committed(&format!("{GRAY}{text}{RESET}"))
        } else {
            self.write_committed(text)
        }
    }

    pub fn tool_finished(
        &mut self,
        exit_code: i32,
        elapsed: Option<Duration>,
        attachments: &[PersistedAttachment],
    ) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            return self.jsonl_fields(
                "exit",
                json!({
                    "code": exit_code, "elapsed_ms": elapsed.map(|d| d.as_millis()),
                    "attachments": (!attachments.is_empty()).then_some(attachments),
                }),
            );
        }
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.format == OutputFormat::Concise {
            return self.commit_concise_tool(&format!("exit {exit_code}"));
        }
        self.finalize_bash_preview()?;
        let text = format_tool(exit_code, elapsed.unwrap_or_default(), self.styled);
        self.ensure_line_start()?;
        self.write_stdout_committed(&terminal_trim_committed_text(&text))
    }

    pub fn tool_failed(&mut self, error: &str, elapsed: Duration) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            return self.jsonl(
                "failure",
                json!({"message": error, "elapsed_ms": elapsed.as_millis()}),
            );
        }
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        if self.format == OutputFormat::Concise {
            return self.commit_concise_tool("error");
        }
        self.finalize_bash_preview()?;
        self.ensure_line_start()?;
        let elapsed = format_duration(elapsed);
        let line = if self.styled {
            format!(
                "{RED}✗ {BOLD}bash failed{RESET}{RED}: {error}{RESET}{DIM} · {elapsed}{RESET}\n"
            )
        } else {
            format!("✗ bash failed: {error} · {elapsed}\n")
        };
        let line = self.fit_one_line(&terminal_trim_committed_text(&line));
        self.write_stdout_committed(&line)
    }

    pub fn notice(&mut self, msg: &str) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            return self.jsonl("notice", msg);
        }
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        self.end_reasoning_run()?;
        self.assistant_block_open = false;
        self.ensure_block_separator_if_needed()?;
        self.write_stdout_committed(&terminal_trim_committed_text(&format!("{msg}\n")))
    }

    pub fn soft_interrupt_complete(&mut self, pending: usize) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            self.cancel_live_state()?;
            return self.jsonl(
                "done",
                json!({"status": "soft_interrupted", "pending": pending}),
            );
        }
        let suffix = match pending {
            0 => String::new(),
            1 => " · 1 Bash command left pending for retry".to_string(),
            count => format!(" · {count} Bash commands left pending for retry"),
        };
        self.notice(&format!("[mu] soft-interrupted{suffix}"))
    }

    pub fn compaction_trigger(
        &mut self,
        trigger: CompactionTrigger,
        context_tokens: u64,
        context_window: Option<u64>,
        reason: Option<&str>,
    ) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            return self.jsonl_fields(
                "compaction",
                json!({
                    "status": "started", "trigger": trigger, "context_tokens": context_tokens,
                    "context_window": context_window, "reason": reason,
                }),
            );
        }
        let context = context_window.map_or_else(
            || format!("{} context tokens", format_number(context_tokens)),
            |window| {
                format!(
                    "{:.1}% context",
                    context_tokens as f64 / window as f64 * 100.0
                )
            },
        );
        let reason = reason.map_or(String::new(), |reason| format!(" — {reason}"));
        self.notice(&format!(
            "[mu] {} compaction triggered at {context}{reason}",
            trigger.as_str()
        ))
    }

    pub fn compaction_result(&mut self, report: &CompactionReport) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            return self.jsonl_fields("compaction", json!({
                "status": "applied", "from_epoch": report.from_epoch, "to_epoch": report.to_epoch,
                "before_context_tokens": report.before_context_tokens,
                "before_context_window": report.before_context_window,
                "after_context_tokens_estimate": report.after_context_tokens_estimate,
                "after_context_window": report.after_context_window, "elapsed_ms": report.elapsed.as_millis(),
            }));
        }
        let line = format_compaction_result(report);
        if self.styled {
            self.notice(&line)
        } else {
            writeln!(self.stderr, "{line}")?;
            self.stderr.flush()
        }
    }

    pub fn transcript_compaction_result(&mut self, report: &CompactionReport) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            return self.compaction_result(report);
        }
        self.notice(&format_compaction_result(report))
    }

    pub fn turn_retry(
        &mut self,
        retry_count: u64,
        max_auto_retries: u64,
        delay: Duration,
        reason: &str,
    ) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            return self.jsonl("retry", json!({
                "attempt": retry_count, "limit": max_auto_retries, "delay_ms": delay.as_millis(), "reason": reason,
            }));
        }
        self.notice(&format!(
            "[mu] retrying [{retry_count}/{max_auto_retries}] in {}s after {reason}",
            delay.as_secs()
        ))
    }

    pub fn turn_auto_resume(&mut self, retry_count: u64, max_auto_retries: u64) -> io::Result<()> {
        if self.format == OutputFormat::Jsonl {
            return self.jsonl(
                "retry",
                json!({"attempt": retry_count, "limit": max_auto_retries, "reason": "auto_resume"}),
            );
        }
        self.notice(&format!(
            "[mu] auto-resuming [{retry_count}/{max_auto_retries}] after incomplete response"
        ))
    }

    pub fn turn_auto_resume_exhausted(&mut self, retry_limit: u64) -> io::Result<()> {
        self.notice(&format!(
            "[mu] auto-resume exhausted [{retry_limit}/{retry_limit}]; \
             use /retry to resume, or enter a new prompt to move on"
        ))
    }

    /// Announce that the turn was interrupted before it finished. This is an
    /// append-only notice: any partial assistant text streamed above was not
    /// persisted to session history (only completed messages are). The session
    /// is now "unclean"; the next prompt continues on top of it, or `mu retry`
    /// resumes it.
    pub fn turn_interrupted(&mut self, reason: &str) -> io::Result<()> {
        // Capture this before emitting the interruption notices. The notices
        // themselves must not make the unsaved-history warning appear.
        let had_committed_output = self.has_committed_stdout;
        if self.format == OutputFormat::Concise
            && (self.concise_tool.is_some()
                || matches!(
                    self.live_line,
                    Some(LiveLine::ToolComposition | LiveLine::ConciseTool)
                ))
        {
            self.commit_concise_tool("error")?;
        }
        self.notice(&format!("[mu] interrupted: {reason}"))?;
        if !had_committed_output {
            return Ok(());
        }
        self.notice(
            "[mu] partial output above is not saved to session history; \
             run `mu retry` to resume or just send another prompt",
        )
    }

    /// Ensure stdout ends on a fresh line so the next shell prompt does not
    /// glue onto the final line of assistant output. Interactive concise output
    /// also keeps the usual blank line before that prompt without a summary.
    pub fn finish_turn(&mut self) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        self.assistant_end()?;
        self.end_reasoning_run()?;
        self.ensure_line_start()?;
        if self.format == OutputFormat::Concise && self.styled && self.has_committed_stdout {
            self.stdout.write_all(b"\n")?;
            self.trailing_newlines = self.trailing_newlines.saturating_add(1);
            self.stdout.flush()?;
        }
        Ok(())
    }

    pub fn provider_tier(&mut self, requested: Option<&str>, served: Option<&str>) {
        self.processing_requested |= requested.is_some();
        let requested = requested.unwrap_or("upstream default");
        for (tiers, tier) in [
            (&mut self.requested_tiers, requested),
            (&mut self.served_tiers, served.unwrap_or("unknown")),
        ] {
            if !tiers.iter().any(|existing| existing == tier) {
                tiers.push(tier.into());
            }
        }
    }

    pub fn jsonl_success(
        &mut self,
        usage: Option<&Usage>,
        context_pct: Option<(f64, bool)>,
        elapsed: Option<Duration>,
    ) -> io::Result<()> {
        self.jsonl_fields("done", json!({
            "status": "success",
            "input_tokens": usage.map(Usage::visible_input_tokens),
            "output_tokens": usage.map(Usage::visible_output_tokens),
            "cache_read_input_tokens": usage.map(|u| u.cache_read_input_tokens),
            "cache_write_input_tokens": usage.and_then(|u| u.cache_write_input_tokens),
            "context_percent": context_pct.map(|(pct, _)| pct),
            "context_estimated": context_pct.map(|(_, estimated)| estimated),
            "elapsed_ms": elapsed.map(|duration| duration.as_millis()),
            "requested_tiers": self.processing_requested.then_some(&self.requested_tiers),
            "served_tiers": self.served_tiers.iter().any(|tier| tier != "unknown").then_some(&self.served_tiers),
        }))
    }

    pub fn turn_summary(
        &mut self,
        input_tokens: u64,
        cache_read_input_tokens: u64,
        cache_write_input_tokens: Option<u64>,
        output_tokens: u64,
        context_pct: Option<(f64, bool)>,
        elapsed: Duration,
    ) -> io::Result<()> {
        if matches!(self.format, OutputFormat::Final | OutputFormat::Concise) {
            return Ok(());
        }
        if !self.stderr_is_terminal {
            return Ok(());
        }
        if self.has_committed_stdout {
            self.stderr.write_all(b"\n")?;
        }
        let mut summary = format_turn_summary(
            input_tokens,
            cache_read_input_tokens,
            cache_write_input_tokens,
            output_tokens,
            context_pct,
            elapsed,
        );
        if self.processing_requested || self.served_tiers.iter().any(|tier| tier != "unknown") {
            summary.push_str(&format!("  tier: {}", self.served_tiers.join(", ")));
            if self.processing_requested {
                summary.push_str(&format!(
                    " (requested: {})",
                    self.requested_tiers.join(", ")
                ));
            }
        }
        if self.styled {
            write!(self.stderr, "{GRAY}{summary}{RESET}\n\n")?;
        } else {
            write!(self.stderr, "{summary}\n\n")?;
        }
        self.stderr.flush()
    }

    pub fn turn_done_bell(&mut self, elapsed: Duration) -> io::Result<()> {
        if self.format == OutputFormat::Final {
            return Ok(());
        }
        let Some(min_duration) = self.turn_done_bell_min_duration else {
            return Ok(());
        };
        if elapsed < min_duration || !self.styled || !self.stderr_is_terminal {
            return Ok(());
        }
        self.stderr.write_all(b"\x07")?;
        self.stderr.flush()
    }

    pub(crate) fn output_format(&self) -> OutputFormat {
        self.format
    }

    pub(crate) fn bash_header_preview_width(&self) -> Option<usize> {
        self.line_width.map(|width| width.saturating_sub(2))
    }

    fn fit_one_line(&self, text: &str) -> String {
        self.line_width
            .map(|width| truncate_styled_line(text, width))
            .unwrap_or_else(|| text.to_string())
    }

    fn full_reasoning_text(&mut self, text: &str, summary_part: Option<usize>) -> io::Result<()> {
        let Some(reasoning) = self.reasoning.as_ref() else {
            return Ok(());
        };
        let starts_new_part = reasoning.full_output_started
            && summary_part.is_some()
            && reasoning.full_summary_part != summary_part;
        if starts_new_part {
            self.ensure_line_start()?;
            self.ensure_blank_line_before_next_block()?;
        } else if !reasoning.full_output_started {
            self.ensure_block_separator_if_needed()?;
        }
        if let Some(reasoning) = self.reasoning.as_mut() {
            reasoning.full_output_started = true;
            if summary_part.is_some() {
                reasoning.full_summary_part = summary_part;
            }
        }
        let text = strip_ansi(text);
        if self.styled {
            self.write_stdout_committed(&format!("{GRAY}{text}{RESET}"))
        } else {
            self.write_stdout_committed(&text)
        }
    }

    fn commit_concise_tool(&mut self, outcome: &str) -> io::Result<()> {
        self.clear_live_line()?;
        self.live_line = None;
        let tool = self.concise_tool.take().unwrap_or(ConciseToolState {
            title: "bash".to_string(),
            risk: None,
        });
        if !self.last_committed_was_tool {
            self.ensure_block_separator_if_needed()?;
        } else {
            self.ensure_line_start()?;
        }
        let line = tool.line(&format!(" · {outcome}"), self.line_width);
        let line = self.fit_one_line(&format!("{line}\n"));
        self.write_stdout_committed(&line)?;
        self.last_committed_was_tool = true;
        Ok(())
    }

    fn ensure_line_start(&mut self) -> io::Result<()> {
        self.clear_live_line()?;
        if self.stdout_at_line_start {
            return Ok(());
        }
        self.write_stdout("\n")
    }

    fn ensure_blank_line_before_next_block(&mut self) -> io::Result<()> {
        self.clear_live_line()?;
        let needed = if self.stdout_at_line_start {
            2usize.saturating_sub(self.trailing_newlines)
        } else {
            2
        };
        if needed == 0 {
            return Ok(());
        }
        self.write_stdout(&"\n".repeat(needed))
    }

    fn ensure_block_separator_if_needed(&mut self) -> io::Result<()> {
        self.clear_live_line()?;
        if !self.has_committed_stdout {
            return Ok(());
        }
        self.ensure_blank_line_before_next_block()
    }

    fn render_live_line(&mut self) -> io::Result<()> {
        let Some(line) = self.format_live_line() else {
            return Ok(());
        };
        if !self.styled {
            return Ok(());
        }
        if self.live_line_rendered {
            self.erase_live_line()?;
        } else if matches!(
            self.live_line,
            Some(LiveLine::Thinking | LiveLine::ToolComposition | LiveLine::ConciseTool)
        ) {
            let continues_concise_tools =
                self.format == OutputFormat::Concise && self.last_committed_was_tool;
            if !continues_concise_tools {
                self.ensure_block_separator_if_needed()?;
            }
        } else if !self.stdout_at_line_start {
            self.write_stdout("\n")?;
        }
        self.stdout.write_all(line.as_bytes())?;
        self.stdout_at_line_start = false;
        self.live_line_rendered = true;
        self.stdout.flush()
    }

    fn clear_live_line(&mut self) -> io::Result<()> {
        if self.live_line_rendered {
            self.erase_live_line()?;
            self.stdout.flush()?;
        }
        Ok(())
    }

    fn erase_live_line(&mut self) -> io::Result<()> {
        if !self.soft_interrupt_line_preserved && crate::bash::soft_interrupt_requested() {
            self.soft_interrupt_line_preserved = true;
            self.stdout.write_all(b"\n")?;
            self.trailing_newlines += 1;
        } else {
            self.stdout.write_all(b"\r\x1b[2K")?;
        }
        self.stdout_at_line_start = true;
        self.live_line_rendered = false;
        Ok(())
    }

    fn format_live_line(&self) -> Option<String> {
        let line = match self.live_line? {
            LiveLine::Thinking => {
                let reasoning = self.reasoning.as_ref()?;
                format_thought(
                    reasoning.started.elapsed(),
                    (reasoning.visibility == ReasoningVisibility::StreamedTrace).then(|| {
                        format!("~{}", approx_tokens_from_chars(reasoning.reasoning_chars))
                    }),
                    self.reasoning_run_title.as_deref(),
                    true,
                )
            }
            LiveLine::ToolComposition => format!("{GRAY}[preparing toolcall]{RESET}"),
            LiveLine::ConciseTool => self.concise_tool.as_ref()?.line("", self.line_width),
            LiveLine::TableBuffering { chars } => {
                let tokens = approx_tokens_from_chars(chars);
                format!("{GRAY}[table ~{tokens} tokens]{RESET}")
            }
            LiveLine::BashOmitted {
                omitted_lines,
                omitted_bytes,
            } => format_omitted_line(omitted_lines, omitted_bytes, true),
            LiveLine::BashStdin { bytes } => format_stdin_summary(bytes, true),
        };
        Some(self.fit_one_line(&line))
    }

    fn sync_table_live_line(&mut self, chars: Option<usize>) -> io::Result<()> {
        if let Some(chars) = chars {
            self.live_line = Some(LiveLine::TableBuffering { chars });
        } else if matches!(self.live_line, Some(LiveLine::TableBuffering { .. })) {
            self.clear_live_line()?;
            self.live_line = None;
        }
        Ok(())
    }

    fn set_omitted_live_line(
        &mut self,
        omitted_lines: usize,
        omitted_bytes: usize,
    ) -> io::Result<()> {
        if omitted_lines == 0 && omitted_bytes == 0 {
            if matches!(self.live_line, Some(LiveLine::BashOmitted { .. })) {
                self.clear_live_line()?;
                self.live_line = None;
            }
            return Ok(());
        }
        self.live_line = Some(LiveLine::BashOmitted {
            omitted_lines,
            omitted_bytes,
        });
        self.render_live_line()
    }

    fn finalize_bash_preview(&mut self) -> io::Result<()> {
        let Some(preview) = self.bash_preview.take() else {
            return Ok(());
        };
        let snapshot = compute_bash_preview_snapshot(&preview.raw, true, self.line_width);
        self.clear_live_line()?;
        self.live_line = None;
        if snapshot.head_rendered.len() > preview.committed_head_len {
            self.write_bash_text(&snapshot.head_rendered[preview.committed_head_len..])?;
        }
        if snapshot.omitted_lines > 0 || snapshot.omitted_bytes > 0 {
            self.ensure_line_start()?;
            let marker =
                format_omitted_line(snapshot.omitted_lines, snapshot.omitted_bytes, self.styled);
            self.write_stdout_committed(&format!("{marker}\n"))?;
        }
        if !snapshot.tail_rendered.is_empty() {
            self.ensure_line_start()?;
            self.write_bash_text(&snapshot.tail_rendered)?;
        }
        Ok(())
    }

    fn write_committed(&mut self, text: &str) -> io::Result<()> {
        if !self.styled {
            return self.write_stdout_committed(text);
        }
        self.clear_live_line()?;
        self.write_stdout_committed(&terminal_trim_committed_text(text))?;
        self.render_live_line()
    }

    fn write_stdout_committed(&mut self, text: &str) -> io::Result<()> {
        self.write_stdout(text)?;
        if !text.is_empty() {
            self.has_committed_stdout = true;
            self.last_committed_was_tool = false;
        }
        Ok(())
    }

    fn write_stdout(&mut self, text: &str) -> io::Result<()> {
        self.stdout.write_all(text.as_bytes())?;
        let visible = strip_ansi(text);
        // A style reset alone does not move the cursor off a fresh line.
        if !visible.is_empty() {
            let body = visible.trim_end_matches('\n');
            self.stdout_at_line_start = body.len() < visible.len();
            if body.is_empty() {
                self.trailing_newlines += visible.len();
            } else {
                self.trailing_newlines = visible.len() - body.len();
            }
        }
        self.stdout.flush()
    }
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

struct MarkdownStream {
    max_width: Option<usize>,
    format: OutputFormat,
    line_wrapper: Option<TerminalLineWrapper>,
    pending_line: String,
    pending_block_separator: bool,
    line_stream: Option<LineStreamState>,
    line_prefix: Option<LineStreamPrefix>,
    inline_stream: InlineStream,
    code_fence: Option<FenceState>,
    table_candidate: Option<String>,
    table_buffer: Option<String>,
}

impl Default for MarkdownStream {
    fn default() -> Self {
        Self::new(None, OutputFormat::Detail)
    }
}

struct TerminalLineWrapper {
    width: usize,
    column: usize,
    pending: String,
}

#[derive(Clone, Copy)]
struct DisplayUnit {
    start: usize,
    end: usize,
    width: usize,
    whitespace: bool,
}

enum OverflowLaneDecision {
    Inapplicable,
    AwaitingWhitespace,
    AtEnd,
    FollowedByWhitespace(usize),
}

impl TerminalLineWrapper {
    fn new(width: usize) -> Self {
        Self {
            width: width.max(1),
            column: 0,
            pending: String::new(),
        }
    }

    fn push(&mut self, text: &str, out: &mut String) {
        for part in text.split_inclusive('\n') {
            let has_newline = part.ends_with('\n');
            let body = part.trim_suffix('\n');
            self.pending.push_str(body);
            self.flush_overflow(out, has_newline);
            if has_newline {
                out.push_str(&self.pending);
                self.pending.clear();
                out.push('\n');
                self.column = 0;
            }
        }
        self.flush_safe(out);
    }

    fn finish(&mut self, out: &mut String) {
        self.flush_overflow(out, true);
        self.emit_raw_prefix(self.pending.len(), out);
    }

    fn flush_overflow(&mut self, out: &mut String, complete: bool) {
        loop {
            let units = display_units(&self.pending);
            let pending_width = display_units_width(&units);
            if self.column.saturating_add(pending_width) <= self.width {
                return;
            }

            let capacity = self.width.saturating_sub(self.column);
            if capacity == 0 && self.column > 0 {
                out.push('\n');
                self.column = 0;
                continue;
            }

            let hard_end = display_prefix_fitting(&units, capacity);
            if let Some(boundary) = opportunistic_whitespace_boundary(&units, hard_end, self.column)
            {
                self.break_at_whitespace(&units, boundary, out);
                continue;
            }

            match overflow_lane_decision(&units, hard_end, self.column, self.width, complete) {
                OverflowLaneDecision::AtEnd => {
                    self.emit_raw_prefix(units.last().unwrap().end, out);
                    return;
                }
                OverflowLaneDecision::FollowedByWhitespace(boundary) => {
                    self.break_at_whitespace(&units, boundary, out);
                    continue;
                }
                OverflowLaneDecision::AwaitingWhitespace => return,
                OverflowLaneDecision::Inapplicable => {}
            }

            let emit_end = if hard_end > 0 {
                units[hard_end - 1].end
            } else if self.column > 0 {
                out.push('\n');
                self.column = 0;
                continue;
            } else {
                units
                    .iter()
                    .position(|unit| unit.width > 0)
                    .map(|idx| units[idx].end)
                    .unwrap_or(self.pending.len())
            };
            self.emit_raw_prefix(emit_end, out);
            if !self.pending.is_empty() {
                out.push('\n');
                self.column = 0;
            }
        }
    }

    fn break_at_whitespace(&mut self, units: &[DisplayUnit], boundary: usize, out: &mut String) {
        let suffix =
            display_suffix_without_leading_whitespace(&self.pending, &units[boundary + 1..]);
        out.push_str(&self.pending[..units[boundary].start]);
        self.pending = suffix;
        out.push('\n');
        self.column = 0;
    }

    fn flush_safe(&mut self, out: &mut String) {
        let units = display_units(&self.pending);
        let pending_width = display_units_width(&units);
        let emit_width = pending_width.saturating_sub(STREAM_WRAP_HOLDOUT_CELLS);
        if emit_width == 0 {
            return;
        }
        let end = display_prefix_fitting(&units, emit_width);
        if end > 0 {
            self.emit_raw_prefix(units[end - 1].end, out);
        }
    }

    fn emit_raw_prefix(&mut self, end: usize, out: &mut String) {
        let emitted = &self.pending[..end];
        self.column += display_units_width(&display_units(emitted));
        out.push_str(emitted);
        self.pending.replace_range(..end, "");
    }
}

fn overflow_lane_decision(
    units: &[DisplayUnit],
    hard_end: usize,
    committed_width: usize,
    wrap_width: usize,
    complete: bool,
) -> OverflowLaneDecision {
    if committed_width.saturating_add(display_units_width(&units[..hard_end])) != wrap_width {
        return OverflowLaneDecision::Inapplicable;
    }
    let Some(overflow) = units.get(hard_end) else {
        return OverflowLaneDecision::Inapplicable;
    };
    if overflow.width != TERMINAL_RIGHT_MARGIN || overflow.whitespace {
        return OverflowLaneDecision::Inapplicable;
    }

    let next = units
        .iter()
        .enumerate()
        .skip(hard_end + 1)
        .find(|(_, unit)| unit.width > 0);
    match next {
        Some((idx, unit)) => {
            if unit.whitespace {
                OverflowLaneDecision::FollowedByWhitespace(idx)
            } else {
                OverflowLaneDecision::Inapplicable
            }
        }
        None if complete => OverflowLaneDecision::AtEnd,
        None => OverflowLaneDecision::AwaitingWhitespace,
    }
}

fn display_units(input: &str) -> Vec<DisplayUnit> {
    let mut units = Vec::new();
    let mut offset = 0;
    while offset < input.len() {
        if input.as_bytes()[offset] == b'\x1b' {
            let end = ansi_sequence_end(input, offset);
            units.push(DisplayUnit {
                start: offset,
                end,
                width: 0,
                whitespace: false,
            });
            offset = end;
            continue;
        }

        let next_escape = input[offset..]
            .find('\x1b')
            .map(|relative| offset + relative)
            .unwrap_or(input.len());
        for (relative, grapheme) in input[offset..next_escape].grapheme_indices(true) {
            let start = offset + relative;
            units.push(DisplayUnit {
                start,
                end: start + grapheme.len(),
                width: display_grapheme_width(grapheme),
                whitespace: grapheme.chars().all(char::is_whitespace),
            });
        }
        offset = next_escape;
    }
    units
}

fn display_grapheme_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        1
    } else {
        UnicodeWidthStr::width(grapheme)
    }
}

fn display_units_width(units: &[DisplayUnit]) -> usize {
    units.iter().map(|unit| unit.width).sum()
}

fn display_prefix_fitting(units: &[DisplayUnit], width: usize) -> usize {
    let mut used = 0;
    for (idx, unit) in units.iter().enumerate() {
        used += unit.width;
        if used > width {
            return idx;
        }
    }
    units.len()
}

fn opportunistic_whitespace_boundary(
    units: &[DisplayUnit],
    hard_end: usize,
    committed_width: usize,
) -> Option<usize> {
    let search_end =
        hard_end + usize::from(units.get(hard_end).is_some_and(|unit| unit.whitespace));
    (0..search_end).rev().find(|idx| {
        let unit = units[*idx];
        unit.whitespace
            && committed_width.saturating_add(display_units_width(&units[..*idx])) > 0
            && display_units_width(&units[(idx + 1).min(hard_end)..hard_end])
                <= WRAP_LOOKBEHIND_CELLS
    })
}

fn display_suffix_without_leading_whitespace(input: &str, units: &[DisplayUnit]) -> String {
    let mut out = String::new();
    for unit in units {
        if unit.width == 0 {
            out.push_str(&input[unit.start..unit.end]);
        } else if !unit.whitespace {
            out.push_str(&input[unit.start..]);
            break;
        }
    }
    out
}

#[derive(Clone, Copy)]
struct FenceState {
    kind: char,
    width: usize,
    has_content: bool,
}

#[derive(Clone, Copy)]
enum LineStreamState {
    Prose,
    Heading { level: HeadingLevel },
    Quote,
}

struct LineStreamPrefix {
    raw: String,
    rendered: String,
}

#[derive(Default)]
struct InlineStream {
    pending: String,
    base_styles: Styles,
    previous_source_char: Option<char>,
    format: OutputFormat,
}

impl InlineStream {
    fn new(format: OutputFormat) -> Self {
        Self {
            format,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy)]
enum LiveLine {
    Thinking,
    ToolComposition,
    ConciseTool,
    TableBuffering {
        chars: usize,
    },
    BashOmitted {
        omitted_lines: usize,
        omitted_bytes: usize,
    },
    BashStdin {
        bytes: usize,
    },
}

struct ReasoningState {
    started: Instant,
    visibility: ReasoningVisibility,
    reasoning_chars: usize,
    summary: String,
    title: Option<String>,
    full_output_started: bool,
    full_summary_part: Option<usize>,
}

struct ConciseToolState {
    title: String,
    risk: Option<String>,
}

impl ConciseToolState {
    fn line(&self, suffix: &str, width: Option<usize>) -> String {
        let Some(width) = width else {
            return format!("=> {}{suffix}", self.title);
        };
        let fixed = UnicodeWidthStr::width("=> ") + UnicodeWidthStr::width(suffix);
        let title = truncate_visible_text(&self.title, width.saturating_sub(fixed));
        let color = bash_risk_color(self.risk.as_deref());
        format!("{color}=> {title}{suffix}{RESET}")
    }
}

#[derive(Default)]
struct BashPreviewState {
    raw: String,
    committed_head_len: usize,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct BashPreviewSnapshot {
    head_rendered: String,
    tail_rendered: String,
    omitted_lines: usize,
    omitted_bytes: usize,
}

impl MarkdownStream {
    fn new(max_width: Option<usize>, format: OutputFormat) -> Self {
        Self {
            max_width,
            format,
            line_wrapper: max_width.map(TerminalLineWrapper::new),
            pending_line: String::new(),
            pending_block_separator: false,
            line_stream: None,
            line_prefix: None,
            inline_stream: InlineStream::new(format),
            code_fence: None,
            table_candidate: None,
            table_buffer: None,
        }
    }

    fn emit_wrappable(&mut self, text: &str, out: &mut Vec<String>) {
        if text.is_empty() {
            return;
        }
        if let Some(wrapper) = self.line_wrapper.as_mut() {
            let mut rendered = String::new();
            wrapper.push(text, &mut rendered);
            if !rendered.is_empty() {
                out.push(rendered);
            }
        } else {
            out.push(text.to_string());
        }
    }

    fn finish_wrappable(&mut self, out: &mut Vec<String>) {
        let Some(wrapper) = self.line_wrapper.as_mut() else {
            return;
        };
        let mut rendered = String::new();
        wrapper.finish(&mut rendered);
        if !rendered.is_empty() {
            out.push(rendered);
        }
    }

    fn emit_verbatim(&mut self, text: &str, out: &mut Vec<String>) {
        self.finish_wrappable(out);
        if !text.is_empty() {
            out.push(text.to_string());
        }
    }

    fn push(&mut self, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for part in text.split_inclusive('\n') {
            self.pending_line.push_str(part);
            if part.ends_with('\n') {
                let line = std::mem::take(&mut self.pending_line);
                self.push_complete_line(&line, &mut out);
            }
        }
        self.push_partial_line(&mut out);
        out
    }

    fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.line_stream.is_some() {
            if !self.pending_line.is_empty() {
                let text = std::mem::take(&mut self.pending_line);
                self.push_line_stream_text(&text, &mut out);
            }
            self.finish_line_stream(&mut out);
        } else if !self.pending_line.is_empty() {
            let line = std::mem::take(&mut self.pending_line);
            self.push_line(&line, false, &mut out);
        }
        self.flush_table_candidate(&mut out);
        self.flush_table_buffer(&mut out);
        self.flush_pending_block_separator(&mut out);
        if self.code_fence.take().is_some() {
            self.emit_verbatim(RESET, &mut out);
        }
        self.finish_wrappable(&mut out);
        if let Some(wrapper) = self.line_wrapper.as_mut() {
            wrapper.column = 0;
        }
        out
    }

    fn table_live(&self) -> Option<usize> {
        self.table_buffer
            .as_ref()
            .map(|table| table.chars().count())
    }

    fn push_complete_line(&mut self, line: &str, out: &mut Vec<String>) {
        if self.line_stream.is_some() {
            let (body, _) = split_line_ending(line);
            if !body.is_empty() {
                self.push_line_stream_text(body, out);
            }
            self.finish_line_stream(out);
            return;
        }
        self.push_line(line, true, out);
    }

    fn push_partial_line(&mut self, out: &mut Vec<String>) {
        if self.pending_line.is_empty()
            || self.code_fence.is_some()
            || self.table_candidate.is_some()
            || self.table_buffer.is_some()
        {
            return;
        }

        if self.line_stream.is_some() {
            let text = std::mem::take(&mut self.pending_line);
            self.push_line_stream_text(&text, out);
            return;
        }

        if !self.pending_line.trim().is_empty() {
            self.flush_pending_block_separator(out);
        }

        let Some((state, prefix_len, rendered_prefix)) =
            classify_streaming_line(&self.pending_line)
        else {
            return;
        };
        self.inline_stream.base_styles = line_stream_base_styles(state);
        self.line_stream = Some(state);
        self.line_prefix = Some(LineStreamPrefix {
            raw: self.pending_line[..prefix_len].to_string(),
            rendered: rendered_prefix,
        });
        let rest = self.pending_line[prefix_len..].to_string();
        self.pending_line.clear();
        if !rest.is_empty() {
            self.push_line_stream_text(&rest, out);
        }
    }

    fn push_line_stream_text(&mut self, text: &str, out: &mut Vec<String>) {
        let mut rendered = String::new();
        let heading = matches!(self.line_stream, Some(LineStreamState::Heading { .. }));
        self.inline_stream.push(text, heading, &mut rendered);
        if rendered.is_empty() {
            return;
        }
        let mut combined = self.take_rendered_line_prefix();
        combined.push_str(&rendered);
        self.emit_wrappable(&combined, out);
    }

    fn take_rendered_line_prefix(&mut self) -> String {
        self.line_prefix
            .take()
            .map(|prefix| prefix.rendered)
            .unwrap_or_default()
    }

    fn finish_line_stream(&mut self, out: &mut Vec<String>) {
        let Some(state) = self.line_stream.take() else {
            return;
        };
        let heading = matches!(state, LineStreamState::Heading { .. });
        let mut rendered = String::new();
        self.inline_stream.finish(heading, &mut rendered);
        if !heading
            && rendered.is_empty()
            && let Some(mut prefix) = self.line_prefix.take()
        {
            prefix.raw.push('\n');
            self.emit_wrappable(&prefix.raw, out);
            return;
        }
        let mut combined = self.take_rendered_line_prefix();
        combined.push_str(&rendered);
        if matches!(
            state,
            LineStreamState::Heading { .. } | LineStreamState::Quote
        ) {
            combined.push_str(RESET);
        }
        if heading {
            self.pending_block_separator = true;
        }
        combined.push('\n');
        self.emit_wrappable(&combined, out);
    }

    fn push_line(&mut self, line: &str, complete: bool, out: &mut Vec<String>) {
        self.resolve_pending_block_separator(line, out);
        if let Some(fence) = self.code_fence {
            if is_closing_fence(line, fence) {
                self.code_fence = None;
                let mut closing = RESET.to_string();
                if !fence.has_content {
                    closing.push('\n');
                }
                self.emit_verbatim(&closing, out);
            } else {
                self.code_fence.as_mut().unwrap().has_content = true;
                self.emit_verbatim(line, out);
            }
            return;
        }

        if let Some(fence) = opening_fence(line) {
            self.flush_table_candidate(out);
            self.flush_table_buffer(out);
            self.code_fence = Some(fence);
            self.emit_verbatim(CODE, out);
            return;
        }

        if let Some(table) = self.table_buffer.as_mut() {
            if complete && line.contains('|') {
                table.push_str(line);
                return;
            }
            self.flush_table_buffer(out);
        }

        if let Some(mut candidate) = self.table_candidate.take() {
            if complete && is_table_delimiter_line(line) {
                candidate.push_str(line);
                self.table_buffer = Some(candidate);
                return;
            }
            self.push_non_table_line(&candidate, out);
        }

        if complete && is_table_candidate_line(line) {
            self.table_candidate = Some(line.to_string());
            return;
        }

        self.push_non_table_line(line, out);
    }

    fn push_non_table_line(&mut self, line: &str, out: &mut Vec<String>) {
        if line.trim().is_empty() {
            self.emit_wrappable(line, out);
            return;
        }
        if is_heading_line(line) {
            let rendered = render_markdown(line, self.max_width, self.format);
            // Defer the blank line in case the source already supplies one.
            let body = rendered.trim_end_matches(RESET).trim_end_matches('\n');
            self.emit_wrappable(&format!("{body}\n"), out);
            self.pending_block_separator = true;
            return;
        }
        if is_thematic_break(line.trim()) {
            let rendered = render_markdown(line, self.max_width, self.format);
            self.emit_wrappable(&rendered, out);
            return;
        }
        self.emit_wrappable(&render_inline_line(line, self.format), out);
    }

    fn flush_table_candidate(&mut self, out: &mut Vec<String>) {
        if let Some(candidate) = self.table_candidate.take() {
            self.push_non_table_line(&candidate, out);
        }
    }

    fn flush_table_buffer(&mut self, out: &mut Vec<String>) {
        if let Some(table) = self.table_buffer.take() {
            let rendered = render_markdown(&table, self.max_width, self.format);
            self.emit_verbatim(&rendered, out);
        }
    }

    fn resolve_pending_block_separator(&mut self, line: &str, out: &mut Vec<String>) {
        if !self.pending_block_separator {
            return;
        }
        self.pending_block_separator = false;
        if !line.trim().is_empty() {
            self.emit_wrappable("\n", out);
        }
    }

    fn flush_pending_block_separator(&mut self, out: &mut Vec<String>) {
        if self.pending_block_separator {
            self.pending_block_separator = false;
            self.emit_wrappable("\n", out);
        }
    }
}

fn fence_marker(line: &str) -> Option<FenceState> {
    let first = line.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = line.chars().take_while(|ch| *ch == first).count();
    (count >= 3).then_some(FenceState {
        kind: first,
        width: count,
        has_content: false,
    })
}

fn opening_fence(line: &str) -> Option<FenceState> {
    let trimmed = line.trim_start();
    let leading = line.len().saturating_sub(trimmed.len());
    if leading > 3 {
        return None;
    }
    fence_marker(trimmed)
}

fn is_closing_fence(line: &str, fence: FenceState) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= fence.width && trimmed.chars().all(|ch| ch == fence.kind)
}

fn is_table_candidate_line(line: &str) -> bool {
    if !line.contains('|') {
        return false;
    }
    let (body, _) = split_line_ending(line);
    let trimmed = body.trim_start_matches(' ');
    !is_heading_line(trimmed) && parse_list_marker(trimmed).is_none() && !trimmed.starts_with('>')
}

fn is_table_delimiter_line(line: &str) -> bool {
    let trimmed = line.trim().trim_matches('|').trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.split('|').all(|cell| {
        let cell = cell.trim();
        let hyphens = cell.chars().filter(|ch| *ch == '-').count();
        hyphens >= 3
            && cell
                .chars()
                .all(|ch| ch == '-' || ch == ':' || ch.is_whitespace())
    })
}

fn classify_streaming_line(line: &str) -> Option<(LineStreamState, usize, String)> {
    let trimmed_start = line.trim_start_matches(' ');
    let leading = line.len().saturating_sub(trimmed_start.len());

    if line.trim().is_empty()
        || (leading <= 3
            && (starts_possible_fence(trimmed_start) || trimmed_start.starts_with('|')))
    {
        return None;
    }

    if let Some((level, rest)) = parse_heading_marker(line)
        && rest.starts_with([' ', '\t'])
    {
        let prefix_len = line.len() - rest.trim_start_matches([' ', '\t']).len();
        return Some((
            LineStreamState::Heading { level },
            prefix_len,
            heading_styles(level).concat(),
        ));
    }

    if leading <= 3 && trimmed_start.starts_with('>') {
        let rest = trimmed_start.trim_start_matches('>');
        let space = rest.chars().next()?;
        let prefix_len = line.len() - rest.len()
            + if space.is_whitespace() {
                space.len_utf8()
            } else {
                0
            };
        return Some((LineStreamState::Quote, prefix_len, QUOTE_STYLES.concat()));
    }

    if let Some((marker, rest)) = parse_list_prefix(line) {
        // A bare bullet or partial checkbox may still become a task item.
        if TASK_MARKERS.iter().any(|(raw, _)| raw.starts_with(rest)) {
            return None;
        }
        return Some((LineStreamState::Prose, line.len() - rest.len(), marker));
    }

    if is_ambiguous_line_prefix(line) {
        return None;
    }

    Some((LineStreamState::Prose, 0, String::new()))
}

fn line_stream_base_styles(state: LineStreamState) -> Styles {
    match state {
        LineStreamState::Prose => &[],
        LineStreamState::Heading { level } => heading_styles(level),
        LineStreamState::Quote => QUOTE_STYLES,
    }
}

fn starts_possible_fence(line: &str) -> bool {
    let Some(first) = line.chars().next() else {
        return false;
    };
    if first != '`' && first != '~' {
        return false;
    }
    let count = line.chars().take_while(|ch| *ch == first).count();
    count >= 3 || count == line.chars().count()
}

fn is_ambiguous_line_prefix(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let leading = line.len().saturating_sub(trimmed.len());
    if leading > 3 {
        return false;
    }
    if trimmed.chars().all(|ch| ch == '#') && trimmed.chars().count() <= 6 {
        return true;
    }
    if matches!(trimmed, "-" | "+" | "*" | ">" | ">>" | ">>>") {
        return true;
    }
    if trimmed.len() >= 2
        && ['-', '*', '_']
            .into_iter()
            .any(|mark| trimmed.chars().all(|ch| ch == mark || ch.is_whitespace()))
    {
        return true;
    }
    trimmed
        .trim_suffix(['.', ')'])
        .bytes()
        .all(|ch| ch.is_ascii_digit())
}

fn is_thematic_break(line: &str) -> bool {
    line.len() >= 3
        && ['-', '*', '_']
            .into_iter()
            .any(|mark| line.chars().all(|ch| ch == mark || ch.is_whitespace()))
}

fn is_heading_line(line: &str) -> bool {
    parse_heading_marker(line.trim_end_matches(['\r', '\n']))
        .is_some_and(|(_, rest)| rest.is_empty() || rest.starts_with([' ', '\t']))
}

fn parse_heading_marker(line: &str) -> Option<(HeadingLevel, &str)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let rest = trimmed.trim_start_matches('#');
    let level = HeadingLevel::try_from(trimmed.len() - rest.len()).ok()?;
    Some((level, rest))
}

fn split_line_ending(line: &str) -> (&str, &str) {
    line.strip_suffix('\n')
        .map(|body| (body, "\n"))
        .unwrap_or((line, ""))
}

fn render_inline_line(line: &str, format: OutputFormat) -> String {
    let (body, ending) = split_line_ending(line);
    if let Some((marker, rest)) = parse_list_prefix(body)
        && let Some(rendered) = render_inline_markdown(rest, format, &[])
    {
        return format!("{marker}{rendered}{ending}");
    }
    let mut rest = body.trim_start_matches(' ');
    if body.len() - rest.len() <= 3 && rest.starts_with('>') {
        while let Some(after_marker) = rest.strip_prefix('>') {
            rest = after_marker.trim_prefix(' ');
        }
        if let Some(rendered) = render_inline_markdown(rest, format, QUOTE_STYLES) {
            return format!("{}{rendered}{RESET}{ending}", QUOTE_STYLES.concat());
        }
    }
    render_inline_markdown(body, format, &[])
        .map(|rendered| format!("{rendered}{ending}"))
        .unwrap_or_else(|| line.to_owned())
}

fn parse_list_marker(line: &str) -> Option<(String, &str)> {
    let (marker, rest) = if let Some(rest) = line.strip_prefix(['-', '+', '*']) {
        ("• ".to_owned(), rest)
    } else {
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let (number, rest) = line.split_at(digits);
        let rest = rest.strip_prefix(['.', ')'])?;
        (format!("{number}. "), rest)
    };
    rest.starts_with(char::is_whitespace)
        .then(|| (marker, rest.trim_start()))
}

const TASK_MARKERS: [(&str, &str); 3] = [("[ ] ", "[ ] "), ("[x] ", "[✓] "), ("[X] ", "[✓] ")];

fn parse_list_prefix(line: &str) -> Option<(String, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let (marker, rest) = parse_list_marker(trimmed)?;
    let mut prefix = "  ".repeat((line.len() - trimmed.len()) / 2);
    prefix.push_str(&marker);
    for (raw, rendered) in TASK_MARKERS {
        if let Some(body) = rest.strip_prefix(raw) {
            prefix.push_str(rendered);
            return Some((prefix, body));
        }
    }
    Some((prefix, rest))
}

fn render_inline_markdown(
    markdown: &str,
    format: OutputFormat,
    base_styles: Styles,
) -> Option<String> {
    render_inline_events(
        Parser::new_ext(markdown, Options::ENABLE_STRIKETHROUGH),
        format,
        base_styles,
    )
}

fn render_inline_events<'a>(
    events: impl IntoIterator<Item = Event<'a>>,
    format: OutputFormat,
    base_styles: Styles,
) -> Option<String> {
    let mut out = String::new();
    let mut inline = InlineRenderer::new(format, base_styles);
    for event in events {
        if !matches!(
            event,
            Event::Start(Tag::Paragraph) | Event::End(TagEnd::Paragraph)
        ) && !inline.render(&mut out, event)
        {
            return None;
        }
    }
    (inline.styles.len() == base_styles.len() && inline.links.is_empty()).then_some(out)
}

impl InlineStream {
    fn push(&mut self, text: &str, heading: bool, out: &mut String) {
        self.pending.push_str(text);
        loop {
            let end = self.content_end(heading);
            if end == 0 {
                return;
            }
            let plain = self.pending[..end]
                .find(['*', '_', '`', '[', '!', '~', '\\'])
                .unwrap_or(end);
            let consumed = if plain > 0 {
                out.push_str(&self.pending[..plain]);
                plain
            } else if let Some((rendered, consumed)) = self.render_prefix(end) {
                out.push_str(&rendered);
                consumed
            } else {
                return;
            };
            self.previous_source_char = self.pending[..consumed].chars().next_back();
            self.pending.replace_range(..consumed, "");
        }
    }

    fn finish(&mut self, heading: bool, out: &mut String) {
        self.pending.truncate(self.content_end(heading));
        if !self.pending.is_empty() {
            let (source, _, previous) = self.with_context();
            let rendered = render_inline_markdown(&source, self.format, self.base_styles);
            if let Some(tail) = rendered
                .as_deref()
                .and_then(|text| text.strip_prefix('x')?.strip_prefix(previous))
            {
                out.push_str(tail);
            } else {
                out.push_str(&self.pending);
            }
        }
        self.pending.clear();
        self.base_styles = &[];
        self.previous_source_char = None;
    }

    fn content_end(&self, heading: bool) -> usize {
        if !heading {
            return self.pending.len();
        }
        // Hold a possible ATX closing sequence until the line finishes.
        let body = self.pending.trim_end_matches([' ', '\t']);
        let before_hashes = body.trim_end_matches('#');
        if before_hashes.ends_with([' ', '\t'])
            || (before_hashes.is_empty() && self.previous_source_char.is_none())
        {
            before_hashes.trim_end_matches([' ', '\t']).len()
        } else {
            body.len()
        }
    }

    fn render_prefix(&self, limit: usize) -> Option<(String, usize)> {
        let mut chars = self.pending.chars();
        let first = chars.next()?;
        let next = chars.next();
        match first {
            '\\' => {
                let next = next?;
                return if next.is_ascii_punctuation() {
                    Some((next.to_string(), 2))
                } else {
                    Some((first.to_string(), 1))
                };
            }
            '!' if next? != '[' => return Some((first.to_string(), 1)),
            '~' if next?.is_whitespace() => return Some((first.to_string(), 1)),
            '_' if self.previous_source_char.is_some_and(char::is_alphanumeric) => {
                let rest = self.pending.trim_start_matches('_');
                if rest.starts_with(char::is_alphanumeric) {
                    let end = self.pending.len() - rest.len();
                    return Some((self.pending[..end].to_owned(), end));
                }
            }
            _ => {}
        }

        let (source, start, _) = self.with_context();
        let mut events = Parser::new_ext(&source, Options::ENABLE_STRIKETHROUGH)
            .into_offset_iter()
            .filter(|(event, range)| {
                range.end > start
                    && !matches!(
                        event,
                        Event::Start(Tag::Paragraph) | Event::End(TagEnd::Paragraph)
                    )
            });
        let (event, range) = events.next()?;
        if range.start != start || range.end - start > limit {
            return None;
        }
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {}
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) | Event::Code(_) => {
                // Another delimiter in the next delta can extend this closing run.
                if source[range.end..].trim_start_matches(first).is_empty() {
                    return None;
                }
            }
            _ => return None,
        }
        let mut span = vec![event];
        for (event, next) in events.take_while(|(_, next)| next.start < range.end) {
            // An unmatched backtick may open code that consumes this span's closing marker.
            if matches!(event, Event::Text(_)) && source[next].contains('`') {
                return None;
            }
            span.push(event);
        }
        Some((
            render_inline_events(span, self.format, self.base_styles)?,
            range.end - start,
        ))
    }

    fn with_context(&self) -> (String, usize, char) {
        // Force paragraph context, while retaining the preceding character's
        // effect on delimiter flanking without treating it as markup again.
        let previous = self.previous_source_char.unwrap_or(' ');
        let mut source = String::from("x");
        if previous.is_ascii_punctuation() {
            source.push('\\');
        }
        source.push(previous);
        let start = source.len();
        source.push_str(&self.pending);
        (source, start, previous)
    }
}

type Styles = &'static [&'static str];
const QUOTE_STYLES: Styles = &[DIM, ITALIC];
const LINK_STYLES: Styles = &[UNDERLINE, BLUE];

fn heading_styles(level: HeadingLevel) -> Styles {
    match level {
        HeadingLevel::H1 => &[BOLD, UNDERLINE, CYAN],
        HeadingLevel::H2 => &[BOLD, BLUE],
        HeadingLevel::H3 => &[BOLD],
        HeadingLevel::H4 => &[UNDERLINE],
        HeadingLevel::H5 => &[BOLD, DIM],
        HeadingLevel::H6 => &[ITALIC, DIM],
    }
}

struct MarkdownLink {
    url: String,
    label_start: usize,
}

struct InlineRenderer {
    format: OutputFormat,
    styles: Vec<&'static str>,
    links: Vec<MarkdownLink>,
}

impl InlineRenderer {
    fn new(format: OutputFormat, base_styles: Styles) -> Self {
        Self {
            format,
            styles: base_styles.to_vec(),
            links: Vec::new(),
        }
    }

    // Both complete blocks (including table cells) and streaming spans use
    // the same inline rules. A block event makes a standalone span invalid.
    fn render(&mut self, out: &mut String, event: Event<'_>) -> bool {
        match event {
            Event::Start(Tag::Emphasis) => self.push(out, &[CYAN]),
            Event::Start(Tag::Strong) => self.push(out, &[BOLD]),
            Event::Start(Tag::Strikethrough) => self.push(out, &[STRIKE]),
            Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                self.pop(out, 1)
            }
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                // OSC 8 links cannot nest. A linked image uses the enclosing link's target.
                if self.links.is_empty() {
                    self.push(out, LINK_STYLES);
                    out.push_str(&open_hyperlink(&dest_url));
                }
                self.links.push(MarkdownLink {
                    url: dest_url.into_string(),
                    label_start: out.len(),
                });
            }
            Event::End(tag @ (TagEnd::Link | TagEnd::Image)) => {
                self.end_link(out, tag == TagEnd::Image)
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => out.push_str(&text),
            Event::Code(code) => {
                out.push_str(CODE);
                out.push_str(&code);
                out.push_str(RESET);
                out.extend(self.styles.iter().copied());
            }
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            _ => return false,
        }
        true
    }

    fn push(&mut self, out: &mut String, styles: Styles) {
        self.styles.extend_from_slice(styles);
        out.extend(styles.iter().copied());
    }

    fn pop(&mut self, out: &mut String, count: usize) {
        for _ in 0..count {
            self.styles.pop();
            out.push_str(RESET);
            out.extend(self.styles.iter().copied());
        }
    }

    fn end_link(&mut self, out: &mut String, image: bool) {
        let MarkdownLink { url, label_start } = self.links.pop().unwrap();
        if image && out.len() == label_start {
            let path = url.split(['?', '#']).next().unwrap();
            let name = path.rsplit('/').next().unwrap();
            out.push_str(if name.is_empty() { &url } else { name });
        }
        if !self.links.is_empty() {
            return;
        }
        out.push_str(OSC8_CLOSE);
        self.pop(out, LINK_STYLES.len());
        if self.format != OutputFormat::Concise {
            let open = open_hyperlink(&url);
            out.push_str(&format!("{DIM} ({open}{url}{OSC8_CLOSE}){RESET}"));
        }
        out.extend(self.styles.iter().copied());
    }
}

#[derive(Default)]
struct TableState {
    alignments: Vec<Alignment>,
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn render_markdown(markdown: &str, max_width: Option<usize>, format: OutputFormat) -> String {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut out = String::new();
    let mut inline = InlineRenderer::new(format, &[]);
    let mut lists = Vec::new();
    let mut table = TableState::default();
    let mut row = Vec::new();
    let mut cell = None;

    for event in Parser::new_ext(markdown, options) {
        let target = cell.as_mut().unwrap_or(&mut out);
        match event {
            Event::Start(Tag::Heading { level, .. }) => inline.push(target, heading_styles(level)),
            Event::Start(Tag::BlockQuote(_)) => inline.push(target, QUOTE_STYLES),
            Event::Start(Tag::CodeBlock(_)) => {
                if !target.is_empty() && !target.ends_with('\n') {
                    target.push('\n');
                }
                inline.push(target, &[CODE]);
            }
            Event::End(TagEnd::Paragraph) if lists.is_empty() => target.push_str("\n\n"),
            Event::End(tag @ (TagEnd::Heading(_) | TagEnd::BlockQuote(_) | TagEnd::CodeBlock)) => {
                let count = match tag {
                    TagEnd::Heading(level) => heading_styles(level).len(),
                    TagEnd::BlockQuote(_) => QUOTE_STYLES.len(),
                    _ => 1,
                };
                inline.pop(target, count);
                target.push_str("\n\n");
            }
            Event::Start(Tag::List(start)) => {
                if !lists.is_empty() && !target.ends_with('\n') {
                    target.push('\n');
                }
                lists.push(start);
            }
            Event::Start(Tag::Item) => {
                target.push_str(&"  ".repeat(lists.len() - 1));
                if let Some(Some(next)) = lists.last_mut() {
                    target.push_str(&format!("{next}. "));
                    *next += 1;
                } else {
                    target.push_str("• ");
                }
            }
            Event::End(TagEnd::Item) if !target.ends_with('\n') => target.push('\n'),
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                if lists.is_empty() {
                    target.push('\n');
                }
            }
            Event::Start(Tag::Table(alignments)) => table.alignments = alignments,
            Event::Start(Tag::TableCell) => cell = Some(String::new()),
            Event::End(TagEnd::TableCell) => row.push(normalize_table_cell(&cell.take().unwrap())),
            Event::End(TagEnd::TableHead) => table.header = std::mem::take(&mut row),
            Event::End(TagEnd::TableRow) => table.rows.push(std::mem::take(&mut row)),
            Event::End(TagEnd::Table) => {
                out.push_str(&render_table(&table, max_width));
                table = TableState::default();
            }
            Event::Rule => {
                let width = max_width
                    .unwrap_or(MARKDOWN_RULE_WIDTH)
                    .min(MARKDOWN_RULE_WIDTH);
                target.push_str(&"─".repeat(width));
                target.push_str("\n\n");
            }
            Event::TaskListMarker(done) => target.push_str(if done { "[✓] " } else { "[ ] " }),
            Event::FootnoteReference(name) => target.push_str(&format!("[{name}]")),
            event => {
                inline.render(target, event);
            }
        }
    }
    if !inline.styles.is_empty() || !out.ends_with(RESET) {
        out.push_str(RESET);
    }
    out
}

fn normalize_table_cell(cell: &str) -> String {
    cell.lines()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn render_table(table: &TableState, max_width: Option<usize>) -> String {
    let cols = table
        .header
        .len()
        .max(table.rows.iter().map(Vec::len).max().unwrap_or(0))
        .max(table.alignments.len());
    if cols == 0 {
        return String::new();
    }

    let mut natural_widths = vec![MIN_TABLE_COLUMN_WIDTH; cols];
    for row in std::iter::once(&table.header).chain(table.rows.iter()) {
        for (idx, cell) in row.iter().enumerate() {
            natural_widths[idx] = natural_widths[idx].max(visible_text_width(cell));
        }
    }

    let widths = match max_width {
        Some(max_width) => {
            let Some(widths) = allocate_table_widths(&natural_widths, max_width) else {
                return render_stacked_table(table, cols, max_width.max(1));
            };
            widths
        }
        None => natural_widths,
    };
    render_table_grid(table, &widths)
}

fn render_table_grid(table: &TableState, widths: &[usize]) -> String {
    let mut out = String::new();
    out.push_str(&render_table_row(&table.header, widths, &table.alignments));
    out.push_str(&render_table_separator(widths, &table.alignments));
    for row in &table.rows {
        out.push_str(&render_table_row(row, widths, &table.alignments));
    }
    out.push('\n');
    out
}

fn allocate_table_widths(natural_widths: &[usize], max_width: usize) -> Option<Vec<usize>> {
    // A grid needs a leading bar plus two spaces and a bar per column.
    let framing = 1 + 3 * natural_widths.len();
    let content_budget = max_width.checked_sub(framing)?;
    if content_budget < MIN_TABLE_COLUMN_WIDTH * natural_widths.len() {
        return None;
    }
    let mut widths = natural_widths
        .iter()
        .map(|width| (*width).clamp(MIN_TABLE_COLUMN_WIDTH, MAX_TABLE_COLUMN_WIDTH))
        .collect::<Vec<_>>();
    let total = widths.iter().sum::<usize>();
    for _ in content_budget..total {
        *widths.iter_mut().max()? -= 1;
    }
    debug_assert!(framing + widths.iter().sum::<usize>() <= max_width);
    Some(widths)
}

fn render_stacked_table(table: &TableState, cols: usize, max_width: usize) -> String {
    let has_body = !table.rows.is_empty();
    let labels: Vec<_> = (0..cols)
        .map(|idx| {
            table
                .header
                .get(idx)
                .filter(|label| has_body && !label.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("Column {}", idx + 1))
        })
        .collect();
    let records: &[Vec<String>] = if has_body {
        &table.rows
    } else {
        std::slice::from_ref(&table.header)
    };

    let label_width = labels
        .iter()
        .map(|label| visible_text_width(label))
        .max()
        .unwrap_or(MIN_TABLE_COLUMN_WIDTH)
        .min((max_width / 3).max(MIN_TABLE_COLUMN_WIDTH));
    let value_width = records
        .iter()
        .flat_map(|row| row.iter())
        .map(|value| visible_text_width(value))
        .max()
        .unwrap_or(MIN_TABLE_COLUMN_WIDTH);

    let widths = allocate_table_widths(&[label_width, value_width], max_width);
    let mut out = String::new();
    for row in records {
        for (col, label) in labels.iter().enumerate() {
            let value = row.get(col).cloned().unwrap_or_default();
            if let Some(widths) = &widths {
                let alignment = table
                    .alignments
                    .get(col)
                    .copied()
                    .unwrap_or(Alignment::None);
                out.push_str(&render_table_row(
                    &[label.clone(), value],
                    widths,
                    &[Alignment::Left, alignment],
                ));
            } else {
                let label = if max_width > 1 {
                    format!("{label}:")
                } else {
                    label.clone()
                };
                for cell in [label, value] {
                    for line in wrap_table_cell(&cell, max_width) {
                        out.push_str(&line);
                        out.push('\n');
                    }
                }
            }
        }
        out.push('\n');
    }
    out
}

fn render_table_row(row: &[String], widths: &[usize], alignments: &[Alignment]) -> String {
    let cells = widths
        .iter()
        .copied()
        .enumerate()
        .map(|(idx, width)| wrap_table_cell(row.get(idx).map(String::as_str).unwrap_or(""), width))
        .collect::<Vec<_>>();
    let height = cells.iter().map(Vec::len).max().unwrap_or(1);
    let mut out = String::new();

    for line_idx in 0..height {
        out.push('|');
        for (idx, width) in widths.iter().copied().enumerate() {
            let cell = cells[idx].get(line_idx).map(String::as_str).unwrap_or("");
            out.push(' ');
            out.push_str(&pad_table_cell(
                cell,
                width,
                alignments.get(idx).copied().unwrap_or(Alignment::None),
            ));
            out.push(' ');
            out.push('|');
        }
        out.push('\n');
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TableTextStyle {
    sgr: Vec<String>,
    hyperlink: Option<String>,
}

#[derive(Clone, Debug)]
struct StyledGrapheme {
    text: String,
    width: usize,
    whitespace: bool,
    style: TableTextStyle,
    controls: String,
}

fn wrap_table_cell(cell: &str, width: usize) -> Vec<String> {
    if visible_text_width(cell) <= width {
        return vec![cell.to_string()];
    }

    let units = styled_graphemes(cell);
    wrap_styled_graphemes(&units, width)
        .into_iter()
        .map(render_styled_graphemes)
        .collect()
}

fn styled_graphemes(input: &str) -> Vec<StyledGrapheme> {
    let mut units = Vec::new();
    let mut style = TableTextStyle::default();
    let mut controls = String::new();
    let mut offset = 0;

    while offset < input.len() {
        if input.as_bytes()[offset] == b'\x1b' {
            let end = ansi_sequence_end(input, offset);
            let sequence = &input[offset..end];
            if sequence.starts_with("\x1b[") && sequence.ends_with('m') {
                if sequence == RESET || sequence == "\x1b[m" {
                    style.sgr.clear();
                } else {
                    style.sgr.push(sequence.to_string());
                }
            } else if sequence.starts_with(OSC8_OPEN) {
                if sequence == OSC8_CLOSE {
                    style.hyperlink = None;
                } else {
                    style.hyperlink = Some(sequence.to_string());
                }
            } else {
                controls.push_str(sequence);
            }
            offset = end;
            continue;
        }

        let next_escape = input[offset..]
            .find('\x1b')
            .map(|relative| offset + relative)
            .unwrap_or(input.len());
        for grapheme in input[offset..next_escape].graphemes(true) {
            units.push(StyledGrapheme {
                text: grapheme.to_string(),
                width: UnicodeWidthStr::width(grapheme),
                whitespace: grapheme.chars().all(char::is_whitespace),
                style: style.clone(),
                controls: std::mem::take(&mut controls),
            });
        }
        offset = next_escape;
    }

    if !controls.is_empty()
        && let Some(last) = units.last_mut()
    {
        last.controls.push_str(&controls);
    }
    units
}

fn ansi_sequence_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    match bytes.get(start + 1) {
        Some(b'[') => bytes[start + 2..]
            .iter()
            .position(|byte| (b'@'..=b'~').contains(byte))
            .map(|relative| start + 3 + relative)
            .unwrap_or(input.len()),
        Some(b']') => {
            let mut idx = start + 2;
            while idx < bytes.len() {
                if bytes[idx] == b'\x07' {
                    return idx + 1;
                }
                if bytes[idx] == b'\x1b' && bytes.get(idx + 1) == Some(&b'\\') {
                    return idx + 2;
                }
                idx += 1;
            }
            input.len()
        }
        Some(_) => input.ceil_char_boundary(start + 2),
        None => input.len(),
    }
}

fn wrap_styled_graphemes(units: &[StyledGrapheme], width: usize) -> Vec<&[StyledGrapheme]> {
    let mut lines = Vec::new();
    let mut idx = 0;

    while idx < units.len() {
        let mut hard_end = idx;
        let mut used = 0usize;
        while hard_end < units.len() {
            let next = units[hard_end].width;
            if next > 0 && used.saturating_add(next) > width.max(1) {
                break;
            }
            used = used.saturating_add(next);
            hard_end += 1;
        }
        if hard_end == idx {
            hard_end += 1;
        }
        if hard_end == units.len() {
            lines.push(&units[idx..]);
            break;
        }

        let search_end =
            hard_end + usize::from(units.get(hard_end).is_some_and(|unit| unit.whitespace));
        let boundary = (idx..search_end).rev().find(|boundary| {
            units[*boundary].whitespace
                && styled_graphemes_width(&units[idx..*boundary]) > 0
                && styled_graphemes_width(&units[(boundary + 1).min(hard_end)..hard_end])
                    <= WRAP_LOOKBEHIND_CELLS
        });
        if let Some(boundary) = boundary {
            lines.push(&units[idx..boundary]);
            idx = boundary + 1;
            while idx < units.len() && units[idx].whitespace {
                idx += 1;
            }
        } else {
            lines.push(&units[idx..hard_end]);
            idx = hard_end;
        }
    }
    if lines.is_empty() {
        lines.push(&[]);
    }
    lines
}

fn styled_graphemes_width(units: &[StyledGrapheme]) -> usize {
    units.iter().map(|unit| unit.width).sum()
}

fn render_styled_graphemes(units: &[StyledGrapheme]) -> String {
    let mut out = String::new();
    let mut active = TableTextStyle::default();

    for unit in units {
        if unit.style != active {
            if active.hyperlink.is_some() {
                out.push_str(OSC8_CLOSE);
            }
            if active.sgr != unit.style.sgr {
                if !active.sgr.is_empty() {
                    out.push_str(RESET);
                }
                for sgr in &unit.style.sgr {
                    out.push_str(sgr);
                }
            }
            if let Some(hyperlink) = &unit.style.hyperlink {
                out.push_str(hyperlink);
            }
            active = unit.style.clone();
        }
        out.push_str(&unit.controls);
        out.push_str(&unit.text);
    }

    if active.hyperlink.is_some() {
        out.push_str(OSC8_CLOSE);
    }
    if !active.sgr.is_empty() {
        out.push_str(RESET);
    }
    out
}

fn render_table_separator(widths: &[usize], alignments: &[Alignment]) -> String {
    let mut out = String::from("|");
    for (idx, width) in widths.iter().copied().enumerate() {
        let segment = match alignments.get(idx).copied().unwrap_or(Alignment::None) {
            Alignment::Left => format!(":{}", "-".repeat(width - 1)),
            Alignment::Center => format!(":{}:", "-".repeat(width - 2)),
            Alignment::Right => format!("{}:", "-".repeat(width - 1)),
            Alignment::None => "-".repeat(width),
        };
        out.push(' ');
        out.push_str(&segment);
        out.push_str(" |");
    }
    out.push('\n');
    out
}

fn pad_table_cell(cell: &str, width: usize, alignment: Alignment) -> String {
    let visible = visible_text_width(cell);
    let padding = width.saturating_sub(visible);
    let (left, right) = match alignment {
        Alignment::Right => (padding, 0),
        Alignment::Center => (padding / 2, padding - (padding / 2)),
        Alignment::Left | Alignment::None => (0, padding),
    };
    format!("{}{}{}", " ".repeat(left), cell, " ".repeat(right))
}

fn visible_text_width(text: &str) -> usize {
    UnicodeWidthStr::width(strip_ansi(text).as_str())
}

fn file_target(url: &str) -> Option<reqwest::Url> {
    use reqwest::Url;

    if let Some(path) = url.strip_prefix("sandbox:/") {
        return Url::parse(&format!("file:///{path}")).ok();
    }
    if url.is_empty() || url.starts_with(['#', '?']) || url.starts_with("//") {
        return None;
    }
    if let Ok(parsed) = Url::parse(url) {
        return (parsed.scheme() == "file").then_some(parsed);
    }
    let base = Url::from_directory_path(std::env::current_dir().ok()?).ok()?;
    base.join(url).ok()
}

fn open_hyperlink(url: &str) -> String {
    let target = file_target(url);
    let uri = target.as_ref().map_or(url, reqwest::Url::as_str);
    format!("{OSC8_OPEN}{uri}{OSC8_ST}")
}

fn format_tool(exit_code: i32, elapsed: Duration, styled: bool) -> String {
    let elapsed = format_duration(elapsed);
    if styled {
        let (color, icon) = if exit_code == 0 {
            (GREEN, "✓")
        } else {
            (RED, "✗")
        };
        format!("{color}{icon} exit {exit_code}{RESET}{DIM} · {elapsed}{RESET}\n")
    } else {
        let icon = if exit_code == 0 { "✓" } else { "✗" };
        format!("{icon} exit {exit_code} · {elapsed}\n")
    }
}

fn bash_risk_color(risk: Option<&str>) -> &'static str {
    match risk {
        Some("readonly") => CYAN,
        Some("reversible") => BRIGHT_YELLOW,
        Some("destructive") => RED,
        _ => DIM,
    }
}

fn format_duration(duration: Duration) -> String {
    if duration.as_secs() == 0 {
        return format!("{}ms", duration.as_millis());
    }
    format!("{:.1}s", duration.as_secs_f64())
}

fn format_stdin_summary(bytes: usize, styled: bool) -> String {
    let suffix = if bytes == 1 { "byte" } else { "bytes" };
    if styled {
        format!("{BLUE}< [stdin {bytes} {suffix}]{RESET}")
    } else {
        format!("< [stdin {bytes} {suffix}]")
    }
}

fn format_cwd_line(raw_cwd: &str, styled: bool) -> String {
    if styled {
        format!("{DIM}@{RESET} {GRAY}{raw_cwd}{RESET}\n")
    } else {
        format!("@ {raw_cwd}\n")
    }
}

fn should_render_bash_cwd(raw_cwd: &str) -> bool {
    if crate::mount::split_cwd(raw_cwd).is_some() {
        return true;
    }
    let pwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let resolved = pwd.join(raw_cwd);
    crate::paths::lexical_normalize(&resolved) != crate::paths::lexical_normalize(&pwd)
}

fn format_thought(
    elapsed: Duration,
    output_tokens: Option<String>,
    title: Option<&str>,
    styled: bool,
) -> String {
    let elapsed = format_duration(elapsed);
    let tokens = output_tokens
        .map(|tokens| format!(", {tokens} tokens"))
        .unwrap_or_default();
    let title = title.map(|title| format!(" {title}")).unwrap_or_default();
    if styled {
        format!("{GRAY}[thought {elapsed}{tokens}]{title}{RESET}")
    } else {
        format!("[thought {elapsed}{tokens}]{title}")
    }
}

fn extract_reasoning_summary_title(summary: &str, finalized: bool) -> Option<String> {
    for raw_line in summary.split_inclusive('\n') {
        let terminated = raw_line.ends_with('\n');
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if !terminated && !finalized {
            return None;
        }
        return parse_reasoning_summary_title(line)
            .map(|title| truncate_visible_text(&title, REASONING_TITLE_MAX_WIDTH));
    }
    None
}

fn parse_reasoning_summary_title(line: &str) -> Option<String> {
    let title = if line.starts_with("**") && line.ends_with("**") && line.len() > 4 {
        let inner = &line[2..line.len() - 2];
        (!inner.contains("**")).then_some(inner)
    } else {
        let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
        if !(1..=6).contains(&hashes) || line.as_bytes().get(hashes) != Some(&b' ') {
            return None;
        }
        let mut inner = line[hashes + 1..].trim();
        if let Some(without_hashes) = inner.trim_end_matches('#').strip_suffix(' ') {
            inner = without_hashes.trim_end();
        }
        Some(inner)
    }?;
    let normalized = title.split_whitespace().collect::<Vec<_>>().join(" ");
    (!normalized.is_empty()).then_some(normalized)
}

fn truncate_visible_text(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let budget = max_width.saturating_sub(UnicodeWidthStr::width(ELLIPSIS));
    let mut out = trim_to_first_cells(text, budget).to_owned();
    out.push_str(ELLIPSIS);
    out
}

fn truncate_styled_line(text: &str, max_width: usize) -> String {
    let newline = text.ends_with('\n');
    let body = text.trim_suffix('\n');
    if visible_text_width(body) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return if newline {
            "\n".to_string()
        } else {
            String::new()
        };
    }

    let budget = max_width.saturating_sub(UnicodeWidthStr::width(ELLIPSIS));
    let units = styled_graphemes(body);
    let mut kept = Vec::new();
    let mut width = 0usize;
    for unit in units {
        if unit.width > 0 && width.saturating_add(unit.width) > budget {
            break;
        }
        width = width.saturating_add(unit.width);
        kept.push(unit);
    }
    let mut out = render_styled_graphemes(&kept);
    out.push_str(ELLIPSIS);
    if newline {
        out.push('\n');
    }
    out
}

fn format_omitted_line(omitted_lines: usize, omitted_bytes: usize, styled: bool) -> String {
    if styled {
        format!("{GRAY}[… omitted {omitted_lines} lines, {omitted_bytes} bytes]{RESET}")
    } else {
        format!("[… omitted {omitted_lines} lines, {omitted_bytes} bytes]")
    }
}

fn approx_tokens_from_chars(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

fn terminal_trim_committed_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if let Some(body) = line.strip_suffix('\n') {
            out.push_str(body.trim_end_matches([' ', '\t']));
            out.push('\n');
        } else {
            out.push_str(line);
        }
    }
    out
}

fn preview_first_line_for_width(text: &str, max_bytes: usize, max_cells: Option<usize>) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default();
    let multiline = lines.next().is_some();
    let prefix = match max_cells {
        Some(0) if multiline || UnicodeWidthStr::width(first) > 0 => return String::new(),
        Some(width) if multiline || UnicodeWidthStr::width(first) > width => {
            trim_to_first_cells(first, width - UnicodeWidthStr::width(ELLIPSIS))
        }
        None if first.len() > max_bytes
            || (multiline && !first.is_empty() && !first.ends_with(ELLIPSIS)) =>
        {
            &first[..first.floor_char_boundary(max_bytes - ELLIPSIS.len())]
        }
        _ => return first.to_owned(),
    };
    format!("{prefix}{ELLIPSIS}")
}

fn compute_bash_preview_snapshot(
    text: &str,
    finalizing: bool,
    max_cells: Option<usize>,
) -> BashPreviewSnapshot {
    let (complete, trailing) = text.split_at(text.rfind('\n').map_or(0, |idx| idx + 1));
    let trailing = if finalizing || trailing.trim().is_empty() {
        trailing.trim_end()
    } else {
        trailing
    };
    let complete = terminal_trim_committed_text(complete);
    let mut lines: Vec<_> = complete
        .split_inclusive('\n')
        .skip_while(|line| line.trim().is_empty())
        .collect();
    if trailing.is_empty() {
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
    }

    let mut snapshot = BashPreviewSnapshot::default();
    let mut head_count = 0;
    for &line in lines.iter().take(BASH_HEAD_LINE_BUDGET) {
        let (rendered, kept) = preview_line(line, max_cells, PreviewEdge::Head);
        if snapshot.head_rendered.len() + rendered.len() > BASH_HEAD_BYTE_BUDGET {
            break;
        }
        snapshot.omitted_bytes += line.len() - kept;
        snapshot.head_rendered.push_str(&rendered);
        head_count += 1;
    }

    let remaining = &lines[head_count..];
    // If reserving the tail would hide just one complete line, show it instead.
    snapshot.omitted_lines = if !finalizing {
        remaining.len()
    } else if remaining.len() <= BASH_TAIL_LINE_RESERVE + 1 {
        0
    } else {
        remaining.len() - BASH_TAIL_LINE_RESERVE
    };
    let (omitted, tail) = remaining.split_at(snapshot.omitted_lines);
    snapshot.omitted_bytes += omitted.iter().map(|line| line.len()).sum::<usize>();
    if !finalizing {
        snapshot.omitted_bytes += trailing.len();
        return snapshot;
    }

    for &line in tail {
        let (rendered, kept) = preview_line(line, max_cells, PreviewEdge::Tail);
        snapshot.omitted_bytes += line.len() - kept;
        snapshot.tail_rendered.push_str(&rendered);
    }
    let mut head_kept = 0;
    if head_count == 0 && !trailing.is_empty() {
        (snapshot.head_rendered, head_kept) = preview_line(trailing, max_cells, PreviewEdge::Head);
    }
    if head_kept < trailing.len() {
        let fallback = trim_to_last_bytes(&trailing[head_kept..], BASH_TAIL_FALLBACK_BYTES);
        let (rendered, kept) = preview_line(fallback, max_cells, PreviewEdge::Tail);
        snapshot.omitted_bytes += trailing.len() - head_kept - kept;
        snapshot.tail_rendered.push_str(&rendered);
    }
    snapshot
}

enum PreviewEdge {
    Head,
    Tail,
}

// Return the rendered line and the number of source bytes it represents,
// including the newline but excluding any added ellipsis.
fn preview_line(line: &str, max_cells: Option<usize>, edge: PreviewEdge) -> (String, usize) {
    let (body, ending) = split_line_ending(line);
    let fits = match max_cells {
        Some(width) => UnicodeWidthStr::width(body) <= width,
        None => body.len() <= BASH_LINE_CAP_BYTES,
    };
    if fits {
        return (line.to_owned(), line.len());
    }
    let cells = max_cells.map(|width| width - UnicodeWidthStr::width(ELLIPSIS));
    let bytes = BASH_LINE_CAP_BYTES - ELLIPSIS.len();
    match edge {
        PreviewEdge::Head => {
            let prefix = match cells {
                Some(width) => trim_to_first_cells(body, width),
                None => &body[..body.floor_char_boundary(bytes)],
            };
            (
                format!("{prefix}{ELLIPSIS}{ending}"),
                prefix.len() + ending.len(),
            )
        }
        PreviewEdge::Tail => {
            let suffix = match cells {
                Some(width) => trim_to_last_cells(body, width),
                None => trim_to_last_bytes(body, bytes - ending.len()),
            };
            (
                format!("{ELLIPSIS}{suffix}{ending}"),
                suffix.len() + ending.len(),
            )
        }
    }
}

fn trim_to_last_bytes(text: &str, max_bytes: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(max_bytes))..]
}

pub(crate) fn trim_to_first_cells(text: &str, max_cells: usize) -> &str {
    let mut width = 0;
    for (idx, grapheme) in text.grapheme_indices(true) {
        width += UnicodeWidthStr::width(grapheme);
        if width > max_cells {
            return &text[..idx];
        }
    }
    text
}

fn trim_to_last_cells(text: &str, max_cells: usize) -> &str {
    let mut width = 0;
    for (idx, grapheme) in text.grapheme_indices(true).rev() {
        width += UnicodeWidthStr::width(grapheme);
        if width > max_cells {
            return &text[idx + grapheme.len()..];
        }
    }
    text
}

fn strip_ansi(mut input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    while let Some(start) = input.find('\x1b') {
        out.push_str(&input[..start]);
        input = &input[ansi_sequence_end(input, start)..];
    }
    out.push_str(input);
    out
}

fn format_turn_summary(
    input_tokens: u64,
    cache_read_input_tokens: u64,
    cache_write_input_tokens: Option<u64>,
    output_tokens: u64,
    context_pct: Option<(f64, bool)>,
    elapsed: Duration,
) -> String {
    let ctx = context_pct
        .map(|(percent, estimated)| format!("{}{percent:.0}%", if estimated { "~" } else { "" }))
        .unwrap_or_else(|| "?".into());
    let mut cache = Vec::new();
    if cache_read_input_tokens > 0 {
        cache.push(format!(
            "+{} cache read",
            format_number(cache_read_input_tokens)
        ));
    }
    if let Some(cache_write_input_tokens) = cache_write_input_tokens {
        cache.push(format!(
            "+{} cache write",
            format_number(cache_write_input_tokens)
        ));
    }
    let cache = if cache.is_empty() {
        String::new()
    } else {
        format!(" ({})", cache.join(", "))
    };
    format!(
        "[mu] tokens: {} in{cache} / {} out  context: {ctx}  time: {}",
        format_number(input_tokens),
        format_number(output_tokens),
        format_duration(elapsed),
    )
}

fn format_compaction_result(report: &CompactionReport) -> String {
    let before = report.before_context_window.map_or_else(
        || format_number(report.before_context_tokens),
        |window| {
            format!(
                "{:.1}%",
                report.before_context_tokens as f64 / window as f64 * 100.0
            )
        },
    );
    let after = report.after_context_window.map_or_else(
        || format!("~{}", format_number(report.after_context_tokens_estimate)),
        |window| {
            format!(
                "~{:.1}%",
                report.after_context_tokens_estimate as f64 / window as f64 * 100.0
            )
        },
    );
    format!(
        "[mu] compacted epoch {} → {}: context {before} → {after} (~{} tokens) · {}",
        report.from_epoch,
        report.to_epoch,
        format_number(report.after_context_tokens_estimate),
        format_duration(report.elapsed)
    )
}

fn format_number(number: u64) -> String {
    let mut buffer = std::fmt::NumBuffer::new();
    let digits = number.format_into(&mut buffer);
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, byte) in digits.bytes().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(byte as char);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use serde_json::json;
    use unicode_width::UnicodeWidthChar;

    #[test]
    fn trapped_bash_is_complete_in_every_output_format() {
        let command = format!("printf first\nprintf '{}'", "x".repeat(200));
        let stdin = format!("line one\n{}", "y".repeat(200));
        let args = json!({
            "title": "Dangerous operation",
            "risk": "destructive",
            "command": command,
            "cwd": "relative/path",
            "stdin": stdin,
        });
        for format in [
            OutputFormat::Final,
            OutputFormat::Concise,
            OutputFormat::Detail,
            OutputFormat::Full,
        ] {
            for (later_pending, suffix) in [
                (0, ""),
                (1, " · 1 later command pending"),
                (2, " · 2 later commands pending"),
            ] {
                let (mut renderer, stdout, stderr) =
                    Renderer::with_test_output(format, false, false);
                renderer
                    .trapped_bash(&args, crate::bash::TrapLevel::Destructive, later_pending)
                    .unwrap();
                let output = stdout.transcript();
                assert!(output.contains(&command), "{format:?}: {output:?}");
                assert!(output.contains(&stdin), "{format:?}: {output:?}");
                assert_eq!(
                    output.lines().last().unwrap(),
                    format!(
                        "⊘ trapped before execution · declared destructive, trap destructive{suffix}"
                    )
                );
                assert_eq!(stderr.transcript(), "");
            }
        }
    }

    #[test]
    fn markdown_renderer_bounds_complete_grid_to_terminal_width() {
        let markdown = format!(
            "| First | Second | Third |\n| --- | --- | --- |\n\
             | {} | short | {} |\n| {} | another value | tail |\n",
            "a".repeat(90),
            "x".repeat(50),
            "b".repeat(70),
        );
        for max_width in [40, 60, 80] {
            let plain = strip_ansi(&render_markdown(
                &markdown,
                Some(max_width),
                OutputFormat::Detail,
            ));
            assert_visible_lines_fit(&plain, max_width);
            assert_table_grid_aligned(&plain);
        }
    }

    #[test]
    fn streaming_wrapper_is_chunk_partition_invariant() {
        let text = "alpha wonderful world, then abcdefghijkl and done";
        let whole = wrap_terminal_chunks(&[text], 12);
        let chunks = text.graphemes(true).collect::<Vec<_>>();
        let split = wrap_terminal_chunks(&chunks, 12);

        assert_eq!(split, whole);
        assert_visible_lines_fit(&whole, 12);
        assert_eq!(
            whole.replace(char::is_whitespace, ""),
            text.replace(char::is_whitespace, "")
        );
    }

    #[test]
    fn streaming_wrapper_preserves_ansi_and_hyperlink_sequences() {
        let open = open_hyperlink("https://example.com");
        let styled = format!("{BOLD}alpha wonderful{RESET} {open}linked text{OSC8_CLOSE}");
        let wrapped = wrap_terminal_chunks(&[&styled], 10);
        let plain = strip_ansi(&wrapped);

        assert_visible_lines_fit(&plain, 10);
        assert_eq!(wrapped.matches(BOLD).count(), 1);
        assert_eq!(wrapped.matches(&open).count(), 1);
        assert_eq!(wrapped.matches(OSC8_CLOSE).count(), 1);
        assert_eq!(
            plain.replace(char::is_whitespace, ""),
            "alphawonderfullinkedtext"
        );
    }

    #[test]
    fn wrapped_table_cells_close_and_reopen_styles_and_links() {
        let link = open_hyperlink("https://example.com");
        for (open, close) in [(BOLD, RESET), (link.as_str(), OSC8_CLOSE)] {
            let cell = format!("{open}abcdefgh{close}");
            assert_eq!(
                wrap_table_cell(&cell, 4),
                [format!("{open}abcd{close}"), format!("{open}efgh{close}")]
            );
        }
    }

    #[test]
    fn markdown_stream_streams_prose_list_heading_and_quote_before_newline() {
        let mut stream = MarkdownStream::default();

        assert_eq!(strip_ansi(&stream.push("hello").concat()), "hello");
        assert_eq!(stream.push("\n").concat(), "\n");

        assert_eq!(stream.push("- ").concat(), "");
        assert_eq!(strip_ansi(&stream.push("item").concat()), "• item");
        assert_eq!(stream.push("\n").concat(), "\n");

        let heading_start = stream.push("## ").concat();
        assert_eq!(heading_start, "");
        let heading_title = stream.push("Title").concat();
        assert!(heading_title.contains(BOLD), "{heading_title:?}");
        assert_eq!(strip_ansi(&heading_title), "Title");
        assert_eq!(strip_ansi(&stream.push("\n").concat()), "\n");

        let quote = stream.push("> quoted").concat();
        assert_eq!(strip_ansi(&quote), "\nquoted");
        assert!(quote.contains(DIM), "{quote:?}");
        assert!(quote.contains(ITALIC), "{quote:?}");
        assert!(!quote.contains('│'), "{quote:?}");
        assert_eq!(strip_ansi(&stream.push("\n").concat()), "\n");
    }

    #[test]
    fn markdown_stream_formats_headings_and_nested_code_across_chunks() {
        for (markdown, expected) in [
            (
                "### 1. Name: I’d choose `mount`, with `bind` second\n\nNext.\n",
                format!(
                    "{BOLD}1. Name: I’d choose {CODE}mount{RESET}{BOLD}, with {CODE}bind{RESET}{BOLD} second{RESET}\n\nNext.\n"
                ),
            ),
            (
                "### `mount`\n\nNext.\n",
                format!("{BOLD}{CODE}mount{RESET}{BOLD}{RESET}\n\nNext.\n"),
            ),
            (
                "**`mu mount deck -- connector-exec steamdeck`** communicates the idea well.\n",
                format!(
                    "{BOLD}{CODE}mu mount deck -- connector-exec steamdeck{RESET}{BOLD}{RESET} communicates the idea well.\n"
                ),
            ),
            (
                "Run **`printf '**'` now**.\n",
                format!("Run {BOLD}{CODE}printf '**'{RESET}{BOLD} now{RESET}.\n"),
            ),
        ] {
            for (split, _) in markdown.char_indices() {
                let mut stream = MarkdownStream::default();
                let actual: String = [
                    stream.push(&markdown[..split]),
                    stream.push(&markdown[split..]),
                    stream.finish(),
                ]
                .into_iter()
                .flatten()
                .collect();
                assert_eq!(actual, expected, "{markdown:?} split at byte {split}");
            }
        }
    }

    #[test]
    fn markdown_stream_matches_whole_lines_at_character_boundaries() {
        let url = "https://example.com/a_(b)";
        let link = format!("See [**docs**]({url}) next.\n");
        let styled_link = format!("{}{BOLD}docs", open_hyperlink(url));
        let quote_tail = format!("{RESET}{DIM}{ITALIC} in the quote.");
        for (markdown, plain, styled) in [
            (link.as_str(), "See docs next.\n", styled_link.as_str()),
            (
                "See ![**plot**](sandbox:/tmp/plot.png) next.\n",
                "See plot next.\n",
                "\x1b]8;;file:///tmp/plot.png\x1b\\",
            ),
            (
                "Read *outer **inner** tail* now.\n",
                "Read outer inner tail now.\n",
                BOLD,
            ),
            ("Keep ~~old~~ for now.\n", "Keep old for now.\n", STRIKE),
            ("- [x] **done**\n", "• [✓] done\n", BOLD),
            ("Show \\*literal\\* here.\n", "Show *literal* here.\n", ""),
            (
                "The literal [ marker and **bold** example.\n",
                "The literal [ marker and bold example.\n",
                BOLD,
            ),
            ("### Title ###\n\nNext.\n", "Title\n\nNext.\n", BOLD),
            (
                "> Keep `cargo test` in the quote.\n",
                "Keep cargo test in the quote.\n",
                quote_tail.as_str(),
            ),
            ("```sh\necho hi\n```", "echo hi\n", CODE),
        ] {
            let mut stream = MarkdownStream::new(None, OutputFormat::Concise);
            let whole = [stream.push(markdown), stream.finish()]
                .into_iter()
                .flatten()
                .collect::<String>();
            assert_eq!(strip_ansi(&whole), plain, "{markdown:?}");
            assert!(whole.contains(styled), "{whole:?}");

            let mut actual = String::new();
            for ch in markdown.chars() {
                actual.extend(stream.push(ch.encode_utf8(&mut [0; 4])));
            }
            actual.extend(stream.finish());
            assert_eq!(actual, whole, "{markdown:?}");
        }
    }

    #[test]
    fn terminal_links_resolve_files_without_rewriting_visible_destinations() {
        let detail = render_markdown(
            "[report](sandbox:/tmp/report.pdf)",
            None,
            OutputFormat::Detail,
        );
        assert_eq!(detail.matches("file:///tmp/report.pdf").count(), 2);
        assert_eq!(
            strip_ansi(&detail).trim(),
            "report (sandbox:/tmp/report.pdf)"
        );
        let table = render_markdown(
            "| Image |\n| --- |\n| ![](./plot.png) |\n",
            None,
            OutputFormat::Concise,
        );
        let target =
            reqwest::Url::from_file_path(std::env::current_dir().unwrap().join("plot.png"))
                .unwrap();
        assert!(table.contains(target.as_str()));
        assert!(strip_ansi(&table).contains("plot.png"));
        assert_eq!(
            open_hyperlink("/tmp/a b.png"),
            open_hyperlink("file:///tmp/a%20b.png")
        );
    }

    #[test]
    fn concise_markdown_links_keep_the_target_hidden_but_clickable() {
        let url = "https://example.com/docs";
        let (mut renderer, output, _) =
            Renderer::with_test_output(OutputFormat::Concise, true, true);
        renderer.assistant_text("[docs](").unwrap();
        renderer.assistant_text(url).unwrap();
        renderer.assistant_text(")\n").unwrap();
        renderer.assistant_end().unwrap();
        let transcript = output.transcript();
        assert_eq!(strip_ansi(&transcript), "docs\n");
        assert!(transcript.contains(&open_hyperlink(url)), "{transcript:?}");

        let concise_table = strip_ansi(&render_markdown(
            "| Name |\n| --- |\n| [docs](https://example.com/docs) |\n",
            None,
            OutputFormat::Concise,
        ));
        assert_eq!(concise_table.matches("https://example.com/docs").count(), 0);
        assert!(concise_table.contains("docs"), "{concise_table:?}");
    }

    #[test]
    fn terminal_markdown_streams_lists_and_code_but_buffers_tables() {
        let (mut renderer, output, _) =
            Renderer::with_test_output(OutputFormat::Detail, true, true);
        renderer.assistant_text("- one\n").unwrap();
        assert_eq!(strip_ansi(&output.transcript()), "• one\n");
        renderer.assistant_text("```sh\n").unwrap();
        renderer.assistant_text("echo hi\n").unwrap();
        assert_eq!(strip_ansi(&output.transcript()), "• one\necho hi\n");
        renderer.assistant_text("```\n").unwrap();

        renderer.assistant_text("| Name | Value |\n").unwrap();
        assert!(renderer.markdown.table_live().is_none());
        assert!(renderer.format_live_line().is_none());
        renderer.assistant_text("| --- | ---: |\n").unwrap();
        let live = renderer.markdown.table_live().unwrap();
        assert!(live > 0);
        let indicator = renderer.format_live_line().unwrap();
        assert!(indicator.contains("[table ~") && indicator.contains("tokens"));
        renderer.assistant_text("| a | 1 |\n").unwrap();
        assert!(renderer.markdown.table_live().unwrap() > live);
        let before = output.transcript();
        assert!(!before.contains("Name") && !before.contains("```"));

        renderer.assistant_text("\n").unwrap();
        assert!(renderer.markdown.table_live().is_none());
        assert!(renderer.format_live_line().is_none());
        let plain = strip_ansi(&output.transcript()[before.len()..]).replace('\r', "");
        assert!(plain.contains("| Name | Value |"), "{plain:?}");
        assert!(plain.contains("| a    |     1 |"), "{plain:?}");
        assert_table_grid_aligned(&plain);
    }

    #[test]
    fn markdown_stream_keeps_intraword_underscores_literal_across_chunks() {
        for chunks in [
            vec!["CAP_SYS_ADMIN"],
            vec!["CAP_", "SYS_", "ADMIN"],
            vec!["CAP", "_", "SYS", "_", "ADMIN"],
        ] {
            let mut stream = MarkdownStream::default();
            let mut rendered = String::new();
            for chunk in chunks {
                rendered.extend(stream.push(chunk));
            }
            rendered.extend(stream.finish());
            assert_eq!(rendered, "CAP_SYS_ADMIN\n");
        }
    }

    fn assert_table_grid_aligned(rendered: &str) {
        let table_lines = rendered
            .lines()
            .filter(|line| line.starts_with('|') && line.ends_with('|'))
            .collect::<Vec<_>>();
        assert!(table_lines.len() >= 3, "{rendered:?}");

        let first_bar_columns = bar_columns(table_lines[0]);
        let first_width = UnicodeWidthStr::width(table_lines[0]);
        for line in table_lines {
            assert_eq!(bar_columns(line), first_bar_columns, "{rendered:?}");
            assert_eq!(UnicodeWidthStr::width(line), first_width, "{rendered:?}");
        }
    }

    fn bar_columns(line: &str) -> Vec<usize> {
        let mut columns = Vec::new();
        let mut width = 0;
        for ch in line.chars() {
            if ch == '|' {
                columns.push(width);
            }
            width += UnicodeWidthChar::width(ch).unwrap_or(0);
        }
        columns
    }

    fn wrap_terminal_chunks(chunks: &[&str], width: usize) -> String {
        let mut wrapper = TerminalLineWrapper::new(width);
        let mut out = String::new();
        for chunk in chunks {
            wrapper.push(chunk, &mut out);
        }
        wrapper.finish(&mut out);
        out
    }

    fn assert_visible_lines_fit(text: &str, width: usize) {
        for line in text.lines() {
            assert!(UnicodeWidthStr::width(line) <= width, "{line:?}");
        }
    }

    #[test]
    fn opaque_reasoning_commits_title_or_timer_without_tokens() {
        for (summary, suffix) in [
            (None, "]\n"),
            (
                Some("**Inspecting renderer state**\n\nDetails"),
                "] Inspecting renderer state\n",
            ),
        ] {
            let (mut renderer, output, _) =
                Renderer::with_test_output(OutputFormat::Detail, false, false);
            renderer
                .reasoning_start(ReasoningVisibility::Opaque)
                .unwrap();
            if let Some(summary) = summary {
                renderer.reasoning_summary_delta(0, summary).unwrap();
            }
            renderer.reasoning_end(Some((20, 7))).unwrap();
            let transcript = output.transcript();
            assert!(transcript.starts_with("[thought "), "{transcript:?}");
            assert!(transcript.ends_with(suffix), "{transcript:?}");
            assert!(!transcript.contains("Details"), "{transcript:?}");
            assert!(!transcript.contains("token"), "{transcript:?}");
        }
    }

    #[test]
    fn compaction_trigger_and_result_are_separate_committed_lines() {
        let (mut renderer, output, _) =
            Renderer::with_test_output(OutputFormat::Detail, true, true);

        renderer
            .compaction_trigger(CompactionTrigger::Hard, 170_800, Some(200_000), None)
            .unwrap();
        renderer
            .compaction_result(&CompactionReport {
                from_epoch: 3,
                to_epoch: 4,
                before_context_tokens: 170_800,
                before_context_window: Some(200_000),
                after_context_tokens_estimate: 37_200,
                after_context_window: Some(200_000),
                elapsed: Duration::from_millis(2_400),
            })
            .unwrap();

        let raw = strip_ansi(&output.transcript());
        assert!(
            raw.contains("[mu] hard compaction triggered at 85.4% context\n"),
            "{raw:?}"
        );
        assert!(
            raw.ends_with(
                "[mu] compacted epoch 3 → 4: context 85.4% → ~18.6% (~37,200 tokens) · 2.4s\n"
            ),
            "{raw:?}"
        );
        assert!(renderer.live_line.is_none());
    }

    #[test]
    fn interruption_reports_reason_and_unsaved_output_only_when_present() {
        let (mut renderer, output, _) =
            Renderer::with_test_output(OutputFormat::Detail, false, false);

        renderer.turn_interrupted("cancelled").unwrap();
        assert_eq!(output.transcript(), "[mu] interrupted: cancelled\n");

        let (mut renderer, output, _) =
            Renderer::with_test_output(OutputFormat::Detail, false, false);
        renderer.assistant_text("partial output\n").unwrap();
        renderer.turn_interrupted("cancelled").unwrap();

        let transcript = output.transcript();
        assert!(transcript.contains("partial output\n"), "{transcript:?}");
        assert!(
            transcript.contains("partial output above is not saved to session history"),
            "{transcript:?}"
        );
    }

    #[test]
    fn full_tool_keeps_complete_command_stdin_and_output() {
        let command_output = (1..=8)
            .map(|line| format!("line{line}\n"))
            .collect::<String>();
        for (tty, risk, ending) in [(false, "[readonly] ", ""), (true, "", "\n")] {
            let (mut renderer, output, _) =
                Renderer::with_test_output(OutputFormat::Full, tty, tty);
            renderer
                .bash_header_full(&json!({
                    "title": "Run script",
                    "risk": "readonly",
                    "command": format!("printf one\nprintf two{ending}"),
                    "stdin": "alpha\nbeta",
                }))
                .unwrap();
            renderer.tool_start().unwrap();
            renderer.bash_output(&command_output).unwrap();
            renderer
                .tool_finished(0, Some(Duration::from_millis(5)), &[])
                .unwrap();
            let expected = format!(
                "# Run script\n$ {risk}printf one\nprintf two\n< alpha\nbeta\n{command_output}✓ exit 0 · 5ms\n"
            );
            let transcript = strip_ansi(&output.transcript());
            assert!(transcript.ends_with(&expected), "{transcript:?}");
            assert!(!transcript.contains("omitted"));
        }
    }

    #[test]
    fn detail_preview_counts_hidden_bytes_without_rewriting_streamed_head() {
        let text = "\nab界cd\nb\nc\nd\ne\nf\ng\n";
        let live = compute_bash_preview_snapshot(text, false, Some(4));
        let done = compute_bash_preview_snapshot(text, true, Some(4));
        assert_eq!(live.head_rendered, "ab…\nb\nc\n");
        assert_eq!(done.head_rendered, live.head_rendered);
        assert_eq!(done.tail_rendered, "f\ng\n");
        assert_eq!(done.omitted_lines, 2);
        let short = compute_bash_preview_snapshot("abcdef", true, Some(4));
        assert_eq!(short.head_rendered, "abc…");
        assert_eq!(short.tail_rendered, "def");
        assert_eq!(short.omitted_bytes, 0);
        assert_eq!(done.omitted_bytes, "界cd".len() + "d\ne\n".len());
    }

    #[test]
    fn processing_summary_reports_downgrades_and_unknown_without_final_output() {
        for format in [OutputFormat::Detail, OutputFormat::Final] {
            let (mut renderer, stdout, stderr) = Renderer::with_test_output(format, false, true);
            renderer.provider_tier(Some("fast"), Some("default"));
            renderer.provider_tier(Some("fast"), None);
            renderer
                .turn_summary(1, 0, None, 1, None, Duration::from_millis(1))
                .unwrap();
            assert!(stdout.transcript().is_empty());
            if format == OutputFormat::Final {
                assert!(stderr.transcript().is_empty());
            } else {
                assert!(
                    stderr
                        .transcript()
                        .contains("tier: default, unknown (requested: fast)")
                );
            }
        }
    }
}
