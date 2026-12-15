use std::fmt;
use std::io::Write;
use std::mem::DropGuard;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::config::{Config, LimitsConfig};
use crate::mount::Mounts;
use crate::provider::ToolAttachment;
use crate::redaction::SecretRedactor;
use crate::renderer::Renderer;

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub output: String,
    pub exit_code: i32,
    pub attachments: Vec<ToolAttachment>,
    pub mounts: Mounts,
}

#[derive(Debug)]
struct BashExecutionError {
    reason: String,
    partial_output: String,
    redacted: bool,
}

impl BashExecutionError {
    fn new(reason: String, partial_output: String, redacted: bool) -> Self {
        Self {
            reason,
            partial_output,
            redacted,
        }
    }
}

impl fmt::Display for BashExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for BashExecutionError {}

pub fn resolve_path(path: &str) -> PathBuf {
    std::env::current_dir().unwrap_or_default().join(path)
}

pub(crate) fn model_failure_output(error: &anyhow::Error, limits: &LimitsConfig) -> String {
    let Some(error) = error.downcast_ref::<BashExecutionError>() else {
        return format!("error: {error}");
    };
    let mut message = format!("error: {}", error.reason);
    let partial_output = error.partial_output.trim_end_matches('\n');
    if partial_output.is_empty() {
        return message;
    }
    message.push_str("\npartial output:\n");
    message.push_str(&truncate_bash_output(partial_output, limits));
    if error.redacted {
        message.push_str("\n\n");
        message.push_str(REDACTION_REMINDER);
    }
    message
}

fn truncate_bash_output(output: &str, limits: &LimitsConfig) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let total_lines = lines.len();

    if total_lines <= limits.max_lines
        && output.len() <= limits.max_bytes
        && lines.iter().all(|line| line.len() <= limits.max_line_bytes)
    {
        return output.to_string();
    }

    let preview = build_tail_preview(
        &lines,
        limits.max_lines,
        limits.max_bytes,
        limits.max_line_bytes,
    );

    // The spill is best-effort: by this point the command has already run, so
    // an unavailable runtime directory or disk-full error must degrade to a
    // preview-only note, never fail the tool result.
    let spill_note = match write_spill(output) {
        Ok(spill_path) => format!(
            "full output was written to temporary file {}; it may disappear at any time",
            spill_path.display()
        ),
        Err(error) => {
            format!("full output could not be saved ({error}); only this preview is available")
        }
    };

    let elided_lines = total_lines.saturating_sub(preview.lines().count());
    format!("{preview}\n[… {elided_lines} lines elided; {spill_note}]")
}

fn write_spill(output: &str) -> Result<PathBuf> {
    let directory = crate::paths::runtime_dir()?;
    let (mut file, spill_path) =
        crate::random::create_temp_file(&directory, "spill-bash-", ".txt")?;
    file.write_all(output.as_bytes())?;
    Ok(spill_path)
}

fn build_tail_preview(
    lines: &[&str],
    max_lines: usize,
    max_bytes: usize,
    max_line_bytes: usize,
) -> String {
    let start = lines.len().saturating_sub(max_lines);
    let line_cap = max_line_bytes.min(max_bytes);
    let mut selected = Vec::new();
    let mut used_bytes = 0;
    for line in lines[start..].iter().rev() {
        let truncated_line = truncate_line(line, line_cap);
        let separator_bytes = usize::from(!selected.is_empty());
        if used_bytes + separator_bytes + truncated_line.len() > max_bytes {
            break;
        }
        used_bytes += separator_bytes + truncated_line.len();
        selected.push(truncated_line);
    }
    selected.reverse();
    selected.join("\n")
}

fn truncate_line(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    let Some(budget) = max_bytes.checked_sub("…".len()) else {
        return line[..line.floor_char_boundary(max_bytes)].to_owned();
    };
    let end = line.floor_char_boundary(budget);
    format!("{}…", &line[..end])
}

#[derive(Debug, Deserialize)]
pub struct BashArgs {
    #[serde(rename = "title")]
    _title: String,
    pub risk: BashRisk,
    command: String,
    timeout: Option<std::num::NonZeroU64>,
    cwd: Option<String>,
    stdin: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BashRisk {
    Readonly,
    Reversible,
    Destructive,
}

impl BashRisk {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Readonly => "readonly",
            Self::Reversible => "reversible",
            Self::Destructive => "destructive",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TrapLevel {
    Off,
    Destructive,
    Reversible,
    All,
}

impl TrapLevel {
    pub fn traps(self, risk: BashRisk) -> bool {
        match self {
            Self::Off => false,
            Self::Destructive => risk == BashRisk::Destructive,
            Self::Reversible => risk != BashRisk::Readonly,
            Self::All => true,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Destructive => "destructive",
            Self::Reversible => "reversible",
            Self::All => "all",
        }
    }
}

impl fmt::Display for TrapLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BashRisk {
    type Err = ();

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "readonly" => Ok(Self::Readonly),
            "reversible" => Ok(Self::Reversible),
            "destructive" => Ok(Self::Destructive),
            _ => Err(()),
        }
    }
}

impl fmt::Display for BashRisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

const REQUIRED_FIELDS: [&str; 3] = ["title", "risk", "command"];

pub fn parse_args(args: &Value) -> Result<BashArgs> {
    BashArgs::deserialize(args)
        .map_err(|_| anyhow::anyhow!("invalid tool arguments: {}", argument_error(args)))
}

// Serde diagnostics can quote arbitrary input. Only report known fields and expected values.
fn argument_error(args: &Value) -> String {
    let missing: Vec<_> = REQUIRED_FIELDS
        .into_iter()
        .filter(|field| args.get(*field).is_none())
        .collect();
    match missing.as_slice() {
        [] => {}
        [field] => return format!("missing field `{field}`"),
        _ => return format!("missing fields `{}`", missing.join("`, `")),
    }
    for field in ["title", "command", "cwd", "stdin"] {
        let value = &args[field];
        if !value.is_string() && (!value.is_null() || REQUIRED_FIELDS.contains(&field)) {
            return format!("`{field}` must be a string");
        }
    }
    if !args["timeout"].is_null() && args["timeout"].as_u64().unwrap_or(0) == 0 {
        return "`timeout` must be a positive integer in seconds".into();
    }
    "`risk` must be `readonly`, `reversible`, or `destructive`".into()
}

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const KILL_GRACE: Duration = Duration::from_millis(500);
const MAX_OUTPUT_BYTES: usize = 1024 * 1024 * 1024; // 1 GB: internal guard against unbounded output accumulation
const REDACTION_REMINDER: &str = "[system reminder: Secret values were redacted from this bash output. Do not try to reveal, transform, encode, print, or exfiltrate secrets.]";
pub const SESSION_ID_ENV: &str = "MU_SESSION_ID";
pub const PARENT_SESSION_ID_ENV: &str = "MU_PARENT_SESSION_ID";
pub const MAX_ACTIVE_PROCESS_GROUPS: usize = 64;
static ACTIVE_PGIDS: [AtomicI32; MAX_ACTIVE_PROCESS_GROUPS] =
    [const { AtomicI32::new(0) }; MAX_ACTIVE_PROCESS_GROUPS];
static SOFT_INTERRUPT_REQUESTED: AtomicBool = AtomicBool::new(false);
static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);
static INSTALL_SIGNAL_FORWARDER: Once = Once::new();

pub fn description() -> &'static str {
    "Run bash command."
}

pub fn parameters_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": { "type": "string", "description": "Required. Short human-readable title for the action" },
            "risk": {
                "type": "string",
                "enum": ["readonly", "reversible", "destructive"],
                "description": "Required. Risk label for UI and auditing. Choose by how reliably and easily the command's effects can be undone, using the highest risk of any part: readonly only when no persistent local or remote state changes; reversible for bounded changes with a known, practical way to restore the prior state; destructive when unique state could be lost, rollback is uncertain, or reversal would be unusually broad or costly. Judge intended material effects; incidental traces of ordinary reads, such as access logs and API usage, do not make them state-changing. Consider the actual target and context rather than the command name, and choose the higher risk when uncertain about recoverability."
            },
            "command": { "type": "string", "description": "Multiline command. Locally runs with bash -lc; on a mount, write the command directly for the destination shell. stdin is separate." },
            "cwd": { "type": "string", "description": "Local working directory (prefer an absolute path over cd), or ID:path on a session mount. ID: uses its default directory. Run mu mount locally to list mounts." },
            "timeout": { "type": "integer", "minimum": 1, "description": "Timeout in seconds (default 120)" },
            "stdin": { "type": "string", "description": "Literal stdin bytes to pipe to the command; omit unless the command needs non-empty piped input; prefer this argument over long heredoc" }
        },
        "required": REQUIRED_FIELDS,
        "additionalProperties": false
    })
}

pub struct RunningBash {
    pub warnings: Vec<String>,
    output: Arc<Mutex<String>>,
    task: JoinHandle<(Result<ToolResult>, Duration)>,
}

impl RunningBash {
    pub async fn finish(
        mut self,
        renderer: &mut Renderer,
    ) -> Result<(Result<ToolResult>, Duration)> {
        // Coalesce short writes and keep later calls buffered until their turn.
        loop {
            let done = tokio::time::timeout(Duration::from_millis(25), &mut self.task).await;
            let text = std::mem::take(&mut *self.output.lock().unwrap());
            renderer.bash_output(&text)?;
            if let Ok(result) = done {
                return Ok(result.unwrap_or_else(|error| {
                    (
                        Err(anyhow::anyhow!("bash worker failed: {error}")),
                        Duration::ZERO,
                    )
                }));
            }
        }
    }
}

pub fn start_bash_task(
    args: BashArgs,
    config: &Config,
    session_id: &str,
    call: CallContext,
) -> Result<RunningBash> {
    let redactor = SecretRedactor::from_config(config)?;
    let warnings = redactor.warnings().to_vec();
    let config = config.clone();
    let session_id = session_id.to_string();
    let output = Arc::new(Mutex::new(String::new()));
    let buffer = output.clone();
    let task = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let result = run_bash(args, &config, &session_id, &call, redactor, |text| {
            buffer.lock().unwrap().push_str(&text);
        });
        (result, started.elapsed())
    });
    Ok(RunningBash {
        warnings,
        output,
        task,
    })
}

#[cfg_attr(test, derive(Default))]
pub struct CallContext {
    pub manifest: PathBuf,
    pub objects_dir: PathBuf,
    pub bash_call_id: i64,
    pub mounts: Mounts,
}

fn run_bash(
    args: BashArgs,
    config: &Config,
    session_id: &str,
    call: &CallContext,
    mut redactor: SecretRedactor,
    mut emit: impl FnMut(String),
) -> Result<ToolResult> {
    let timeout_secs = args.timeout.map_or(DEFAULT_TIMEOUT_SECS, |n| n.get());
    let env = &config.env;
    let applets = crate::paths::applets_dir()?;
    let mounted = args.cwd.as_deref().and_then(crate::mount::split_cwd);
    let mut command = if let Some((id, remote_cwd)) = mounted {
        let mount = call
            .mounts
            .get(id)
            .with_context(|| format!("unknown mount: {id}"))?;
        let mut command = Command::new(&mount.program);
        command
            .args(&mount.args)
            .arg(remote_cwd)
            .arg(&args.command)
            .current_dir(&mount.cwd);
        command
    } else {
        let cwd = args
            .cwd
            .as_deref()
            .map(resolve_path)
            .unwrap_or_else(|| PathBuf::from("."));
        match std::fs::metadata(&cwd) {
            Ok(m) if m.is_dir() => (),
            Ok(_) => bail!("working directory is not a directory: {}", cwd.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("working directory does not exist: {}", cwd.display())
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("accessing working directory {}", cwd.display()));
            }
        }
        let mut command = Command::new("bash");
        command
            .arg("-lc")
            .arg(format!(
                "export PATH={}:$PATH\nexec 2>&1\n{}",
                shell_quote(&applets.to_string_lossy()),
                args.command
            ))
            .current_dir(cwd);
        command
    };
    let (stdout, writer) = std::io::pipe()?;
    command
        .envs(env)
        .env(SESSION_ID_ENV, session_id)
        .stdin(if args.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(writer.try_clone()?);
    if mounted.is_some() {
        let path = env
            .get("PATH")
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        command
            .env(
                "PATH",
                std::env::join_paths(std::iter::once(applets).chain(std::env::split_paths(&path)))?,
            )
            .stderr(writer);
    } else {
        command.stderr(Stdio::null());
        drop(writer);
    }
    if let Some(parent_session_id) = std::env::var_os(SESSION_ID_ENV) {
        command.env(PARENT_SESSION_ID_ENV, parent_session_id);
    } else {
        command.env_remove(PARENT_SESSION_ID_ENV);
    }
    let mut handoff = crate::mount::Handoff::create(session_id, &call.mounts)?;
    command
        .env(crate::store::ATTACHMENT_MANIFEST_ENV, &call.manifest)
        .env(
            crate::store::BASH_CALL_ID_ENV,
            call.bash_call_id.to_string(),
        )
        .env(crate::store::OBJECTS_DIR_ENV, &call.objects_dir)
        .env(crate::mount::HANDOFF_ENV, &handoff.path);
    configure_process_group(&mut command);

    if cancellation_requested() {
        return Err(BashExecutionError::new(
            format!("command interrupted by {}", signal_name(last_signal())),
            String::new(),
            redactor.did_redact(),
        )
        .into());
    }

    let mut child = command.spawn().map_err(|error| {
        if error.raw_os_error() == Some(libc::E2BIG) {
            anyhow::anyhow!("command is too large to execute: OS reported argument list too long")
        } else {
            anyhow::anyhow!(error).context(format!(
                "spawning {}",
                command.get_program().to_string_lossy()
            ))
        }
    })?;
    drop(command);
    let child_id = child.id();
    let _active = DropGuard::new(
        set_active_process_group(child_id),
        clear_active_process_group,
    );

    if let Some(stdin) = args.stdin {
        let mut child_stdin = child.stdin.take().context("taking bash stdin")?;
        std::thread::spawn(move || {
            let _ = child_stdin.write_all(stdin.as_bytes());
        });
    }

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut stdout = stdout;
        loop {
            let mut buf = [0u8; 4096];
            match std::io::Read::read(&mut stdout, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let started = Instant::now();
    let mut output = String::new();
    let mut publish = |chunk: String| {
        if !chunk.is_empty() {
            output.push_str(&chunk);
            emit(chunk);
        }
        output.len()
    };
    let outcome = loop {
        if cancellation_requested() {
            break Err(format!(
                "command interrupted by {}",
                signal_name(last_signal())
            ));
        }
        if started.elapsed() >= Duration::from_secs(timeout_secs) {
            break Err(format!("command timed out after {timeout_secs}s"));
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(bytes) => {
                if publish(redactor.redact_chunk(&bytes)) > MAX_OUTPUT_BYTES {
                    break Err(format!(
                        "command killed: output exceeded {} MB limit",
                        MAX_OUTPUT_BYTES / (1024 * 1024)
                    ));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(status) = child.try_wait().context("waiting for bash")? {
                    break Ok(status);
                }
                // A command can close both output streams and keep running.
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    if outcome.is_err() {
        terminate_child_group(child_id, &mut child);
        for bytes in rx.try_iter() {
            if publish(redactor.redact_chunk(&bytes)) > MAX_OUTPUT_BYTES {
                break;
            }
        }
        let _ = child.wait();
    }
    publish(redactor.finish());
    let status = match outcome {
        Ok(status) => status,
        Err(mut reason) => {
            if mounted.is_some() {
                reason.push_str("; the remote command may still be running");
            }
            return Err(BashExecutionError::new(reason, output, redactor.did_redact()).into());
        }
    };
    if cancellation_requested() && status.signal().is_some() {
        return Err(BashExecutionError::new(
            format!("command interrupted by {}", signal_name(last_signal())),
            output,
            redactor.did_redact(),
        )
        .into());
    }
    let exit_code = status.code().unwrap_or(1);
    output.truncate(output.trim_end_matches('\n').len());
    if redactor.did_redact() {
        output.push_str("\n\n");
        output.push_str(REDACTION_REMINDER);
    }
    output.push_str(&format!("\n[exit code: {exit_code}]"));
    Ok(ToolResult {
        output: truncate_bash_output(&output, &config.limits),
        exit_code,
        mounts: handoff.staged()?,
        attachments: crate::store::read_bash_attachments(
            &call.manifest,
            &call.objects_dir,
            call.bash_call_id,
        )?,
    })
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn install_signal_forwarder(soft_interrupt: bool) {
    INSTALL_SIGNAL_FORWARDER.call_once(|| unsafe {
        libc::signal(libc::SIGINT, forward_signal as *const () as usize);
        libc::signal(libc::SIGTERM, forward_signal as *const () as usize);
    });
    if soft_interrupt {
        unsafe {
            libc::signal(libc::SIGQUIT, forward_signal as *const () as usize);
        }
    }
}

extern "C" fn forward_signal(signal: i32) {
    if signal == libc::SIGQUIT {
        SOFT_INTERRUPT_REQUESTED.store(true, Ordering::SeqCst);
        return;
    }
    let already_cancelling = LAST_SIGNAL.swap(signal, Ordering::SeqCst) != 0;
    let mut active = false;
    for pgid in &ACTIVE_PGIDS {
        let pgid = pgid.load(Ordering::SeqCst);
        if pgid > 0 {
            active = true;
            unsafe {
                libc::kill(-pgid, signal);
            }
        }
    }
    if already_cancelling || !active {
        unsafe {
            libc::_exit(128 + signal);
        }
    }
}

pub fn reset_cancellation_state() {
    SOFT_INTERRUPT_REQUESTED.store(false, Ordering::SeqCst);
    LAST_SIGNAL.store(0, Ordering::SeqCst);
}

pub fn soft_interrupt_requested() -> bool {
    SOFT_INTERRUPT_REQUESTED.load(Ordering::SeqCst)
}

pub fn cancellation_requested() -> bool {
    last_signal() != 0
}

/// If a terminating signal was forwarded during this turn, return its number so
/// the process can exit with the shell-conventional `128 + signal` status
/// (e.g. `130` for SIGINT). Returns `None` when no cancellation occurred.
pub fn cancellation_signal() -> Option<i32> {
    let signal = last_signal();
    (signal != 0).then_some(signal)
}

fn last_signal() -> i32 {
    LAST_SIGNAL.load(Ordering::SeqCst)
}

fn signal_name(signal: i32) -> &'static str {
    match signal {
        libc::SIGINT => "SIGINT",
        libc::SIGTERM => "SIGTERM",
        _ => "signal",
    }
}

fn set_active_process_group(child_id: u32) -> Option<usize> {
    let pgid = child_id.cast_signed();
    for (idx, slot) in ACTIVE_PGIDS.iter().enumerate() {
        if slot
            .compare_exchange(0, pgid, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Some(idx);
        }
    }
    None
}

fn clear_active_process_group(slot: Option<usize>) {
    if let Some(slot) = slot {
        ACTIVE_PGIDS[slot].store(0, Ordering::SeqCst);
    }
}

fn configure_process_group(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            }
            Ok(())
        });
    }
}

fn terminate_child_group(child_id: u32, child: &mut std::process::Child) {
    let pgid = -child_id.cast_signed();
    unsafe {
        if libc::kill(pgid, libc::SIGTERM) != 0 {
            let _ = child.kill();
        }
    }
    wait_for_exit(child, KILL_GRACE);
    unsafe {
        if libc::kill(pgid, libc::SIGKILL) != 0 {
            let _ = child.kill();
        }
    }
}

fn wait_for_exit(child: &mut std::process::Child, grace: Duration) {
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProviderConfig, RedactionConfig};

    #[test]
    fn trap_levels_match_declared_risk_thresholds() {
        assert!(!TrapLevel::Off.traps(BashRisk::Destructive));
        assert!(TrapLevel::Destructive.traps(BashRisk::Destructive));
        assert!(!TrapLevel::Destructive.traps(BashRisk::Reversible));
        assert!(TrapLevel::Reversible.traps(BashRisk::Reversible));
        assert!(TrapLevel::Reversible.traps(BashRisk::Destructive));
        assert!(!TrapLevel::Reversible.traps(BashRisk::Readonly));
        assert!(TrapLevel::All.traps(BashRisk::Readonly));
    }

    fn args(command: &str) -> BashArgs {
        BashArgs {
            _title: "test".into(),
            risk: BashRisk::Readonly,
            command: command.into(),
            timeout: std::num::NonZeroU64::new(5),
            cwd: None,
            stdin: None,
        }
    }

    fn run(args: BashArgs, call: &CallContext) -> Result<ToolResult> {
        run_bash(
            args,
            &Config::default(),
            "test-session",
            call,
            SecretRedactor::default(),
            drop,
        )
    }

    fn process_is_running(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }

        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && stat
                .rsplit_once(") ")
                .is_some_and(|(_, status)| status.starts_with('Z'))
        {
            return false;
        }

        true
    }

    #[test]
    fn cwd_and_environment_do_not_persist_between_calls() {
        let tmp = crate::random::create_temp_dir(&std::env::temp_dir(), "mu-bash-").unwrap();

        let mut first = args("cd / && export MU_TEST=works && pwd");
        first.cwd = Some(tmp.display().to_string());
        let first_result = run(first, &CallContext::default()).unwrap();
        assert_eq!(first_result.exit_code, 0);
        assert_eq!(first_result.output, "/\n[exit code: 0]");

        let mut second = args("printf '%s|%s' \"$PWD\" \"${MU_TEST-unset}\"");
        second.cwd = Some(tmp.display().to_string());
        let second_result = run(second, &CallContext::default()).unwrap();
        assert_eq!(second_result.exit_code, 0);
        assert_eq!(
            second_result.output,
            format!("{}|unset\n[exit code: 0]", tmp.display())
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn mount_passes_opaque_arguments_and_literal_stdin() {
        let mount = crate::mount::Mount {
            program: "/bin/bash".into(),
            args: [
                "-c",
                r#"printf '%s\n' "$1" "$2"; cat; printf '!stderr' >&2; exit 7"#,
                "wrapper",
            ]
            .map(String::from)
            .to_vec(),
            cwd: "/".into(),
        };
        let context = CallContext {
            mounts: [("deck".into(), mount)].into(),
            manifest: "/unused/mount-test.jsonl".into(),
            objects_dir: "/unused/objects".into(),
            bash_call_id: 1,
        };
        let script = "printf '%s' \"$HOME\" | sed 's/$/:/'\nexit";
        let path = r"C:\Users\a b";
        let mut request = args(script);
        request.cwd = Some(format!("deck:{path}"));
        request.stdin = Some("literal $HOME\n".into());
        let result = run(request, &context).unwrap();
        assert_eq!(result.exit_code, 7);
        assert_eq!(
            result.output,
            format!("{path}\n{script}\nliteral $HOME\n!stderr\n[exit code: 7]")
        );

        let mut unknown = args("exit 0");
        unknown.cwd = Some("unknown:".into());
        let failure = run(unknown, &context).unwrap_err();
        assert!(failure.to_string().contains("unknown mount"));
    }

    #[test]
    fn bash_prepends_mu_libexec_after_login_initialization() {
        let result = run(args("printf '%s' \"$PATH\""), &CallContext::default()).unwrap();
        let applets = crate::paths::applets_dir().unwrap();
        assert!(
            result
                .output
                .starts_with(&format!("{}:", applets.display()))
        );
    }

    #[tokio::test]
    async fn bash_session_ids_override_config_without_leaking_between_calls() {
        let parent = std::env::var(SESSION_ID_ENV).unwrap_or("unset".into());
        let mut config = Config::default();
        config
            .env
            .insert(SESSION_ID_ENV.into(), "stale-session".into());
        config
            .env
            .insert(PARENT_SESSION_ID_ENV.into(), "stale-parent".into());
        let sessions = ["child-session", "other-session"];
        let tasks = sessions.map(|id| {
            start_bash_task(
                args(r#"printf '%s|%s' "$MU_SESSION_ID" "${MU_PARENT_SESSION_ID-unset}""#),
                &config,
                id,
                CallContext::default(),
            )
            .unwrap()
        });
        let mut renderer = Renderer::with_format(crate::OutputFormat::Final);
        for (task, id) in tasks.into_iter().zip(sessions) {
            let (result, _) = task.finish(&mut renderer).await.unwrap();
            assert_eq!(
                result.unwrap().output,
                format!("{id}|{parent}\n[exit code: 0]")
            );
        }
        assert_eq!(config.env[SESSION_ID_ENV], "stale-session");
    }

    #[test]
    fn bash_attachment_context_exports_manifest_call_and_object_paths() {
        let context = CallContext {
            mounts: Default::default(),
            manifest: PathBuf::from("/tmp/attachments.jsonl"),
            objects_dir: PathBuf::from("/tmp/objects"),
            bash_call_id: 42,
        };
        let result = run(args("printf '%s|%s|%s' \"$MU_ATTACHMENT_MANIFEST\" \"$MU_BASH_CALL_ID\" \"$MU_OBJECTS_DIR\""), &context)
        .unwrap();
        assert_eq!(
            result.output,
            "/tmp/attachments.jsonl|42|/tmp/objects\n[exit code: 0]"
        );
    }

    #[test]
    fn bash_receives_env_and_redacts_configured_values() {
        let mut config = Config {
            providers: [(
                "test".into(),
                ProviderConfig {
                    api_key_env: "OPENAI_API_KEY".into(),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            redaction: RedactionConfig {
                env: vec!["*SECRET".into()],
            },
            ..Default::default()
        };
        config
            .env
            .insert("OPENAI_API_KEY".into(), "provider-secret".into());
        config.env.insert("CUSTOM_SECRET".into(), "tiny".into());
        let mut streamed = String::new();
        let result = run_bash(
            args(r#"printf '%s|%s' "$OPENAI_API_KEY" "$CUSTOM_SECRET""#),
            &config,
            "test-session",
            &CallContext::default(),
            SecretRedactor::from_config(&config).unwrap(),
            |text| streamed.push_str(&text),
        )
        .unwrap();
        assert_eq!(
            streamed,
            "[redacted:OPENAI_API_KEY]|[redacted:CUSTOM_SECRET]"
        );
        assert!(result.output.contains("[redacted:OPENAI_API_KEY]"));
        assert!(result.output.contains("[redacted:CUSTOM_SECRET]"));
        assert!(!result.output.contains("provider-secret"));
        assert!(!result.output.contains("tiny"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn redirected_setsid_command_detaches_with_pid_as_sid() {
        let tmp = crate::random::create_temp_dir(&std::env::temp_dir(), "mu-bg-test-").unwrap();
        let log = tmp.join("output");
        let command = format!(
            "setsid sleep 10 </dev/null >{} 2>&1 & pid=$!; sleep 0.05; sid=$(ps -o sid= -p \"$pid\"); printf '%s %s' \"$pid\" \"$sid\"",
            log.display()
        );
        let started = std::time::Instant::now();
        let result = run(args(&command), &CallContext::default()).unwrap();
        let ids = result
            .output
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .map(|value| value.parse::<i32>().unwrap())
            .collect::<Vec<_>>();
        if let Some(pid) = ids.first() {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = std::fs::remove_dir_all(tmp);

        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn redirected_setsid_command_can_read_tool_stdin() {
        let tmp = crate::random::create_temp_dir(&std::env::temp_dir(), "mu-bg-stdin-").unwrap();
        let output = tmp.join("output");
        let command = format!(
            "setsid sh -c 'cat >\"$1\"' sh {} <&0 >/dev/null 2>&1 &",
            output.display()
        );
        let mut input = args(&command);
        input.stdin = Some("delegated prompt\n".into());
        run(input, &CallContext::default()).unwrap();

        let expected = "delegated prompt\n";
        let contents = (0..40).find_map(|_| {
            let contents = std::fs::read_to_string(&output).ok();
            if contents.as_deref() == Some(expected) {
                return contents;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
            None
        });
        let _ = std::fs::remove_dir_all(tmp);
        assert_eq!(contents.as_deref(), Some(expected));
    }

    #[test]
    fn timeout_kills_background_descendants() {
        let tmp =
            crate::random::create_temp_dir(&std::env::temp_dir(), "mu-bash-descendant-").unwrap();
        let marker = tmp.join("marker");
        let script = format!("sleep 20 & echo $! > {}; sleep 20", marker.display());
        let mut request = args(&script);
        request.timeout = std::num::NonZeroU64::new(1);
        let failure = run(request, &CallContext::default()).unwrap_err();
        assert!(failure.to_string().contains("timed out"));
        let pid_text = std::fs::read_to_string(&marker).unwrap();
        let pid: i32 = pid_text.trim().parse().unwrap();
        let stopped = (0..40).any(|_| {
            if !process_is_running(pid) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            false
        });
        assert!(stopped, "background sleep {pid} survived timeout");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn bash_argument_errors_name_fields_without_echoing_values() {
        let mut args = json!({"command": "private command"});
        let error = |args: &serde_json::Value| super::parse_args(args).unwrap_err().to_string();
        assert_eq!(
            error(&args),
            "invalid tool arguments: missing fields `title`, `risk`"
        );
        args["title"] = json!("inspect");
        assert_eq!(error(&args), "invalid tool arguments: missing field `risk`");
        args["risk"] = json!("readonly");
        args["timeout"] = json!(0);
        assert!(error(&args).contains("positive integer"));
        args["timeout"] = json!(1);
        args["risk"] = json!("private value");
        assert_eq!(
            error(&args),
            "invalid tool arguments: `risk` must be `readonly`, `reversible`, or `destructive`"
        );
    }

    fn tight_limits() -> LimitsConfig {
        LimitsConfig {
            max_lines: 2,
            max_bytes: 10_000,
            max_line_bytes: 10_000,
        }
    }

    fn spill_path(output: &str) -> PathBuf {
        let runtime = crate::paths::runtime_dir().unwrap();
        output
            .split_whitespace()
            .map(|word| PathBuf::from(word.trim_end_matches(';')))
            .find(|path| path.starts_with(&runtime))
            .expect("spill path")
    }

    #[test]
    fn model_failure_keeps_reason_and_bounds_partial_output() {
        let error = anyhow::Error::new(BashExecutionError::new(
            "command timed out after 120s".into(),
            "one\ntwo\nthree\nfour".into(),
            true,
        ));
        let output = model_failure_output(&error, &tight_limits());

        assert!(output.contains("command timed out after 120s"));
        assert!(!output.contains("\none\n"));
        assert!(output.contains("three\nfour"));
        assert!(output.ends_with(REDACTION_REMINDER));

        let spill = spill_path(&output);
        assert_eq!(
            spill.parent().unwrap(),
            crate::paths::runtime_dir().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(&spill).unwrap(),
            "one\ntwo\nthree\nfour"
        );
        let _ = std::fs::remove_file(spill);
    }
}
