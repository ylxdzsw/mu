# mu — Product Specification

`mu` is a small, composable terminal agent runtime: one prompt in, one completed
turn out. The core binary reads a prompt, runs an agent loop with one
model-visible `bash` tool, streams the selected presentation, persists durable
session events, and exits. The zsh and Fish integrations build an interactive
experience from that turn primitive without replacing the user's shell.

This document defines durable product behavior, architectural boundaries, and
the rationale for consequential design choices. It is not a changelog,
implementation diary, release manifest, or migration record. Exact
configuration defaults live in [`src/default_config.jsonc`](src/default_config.jsonc);
user-facing command and configuration references live in
[`builtins/cli.md`](builtins/cli.md) and
[`builtins/config.md`](builtins/config.md).

---

## 1. Goals and non-goals

### Goals

- **Fast startup.** A fresh process runs every turn, so native startup must be
  negligible next to provider latency.
- **Responsive output.** Human-facing modes stream stable output as it arrives
  and return control as soon as the turn completes.
- **Composable turns.** `mu` behaves as a Unix command. Shell scripts,
  supervisors, and shell integrations compose turns rather than embedding a
  separate agent runtime.
- **Shell-native interaction.** The user's shell retains line editing,
  completion, history, job control, aliases, and interactive programs.
- **Visible behavior.** Committed terminal output is append-only. Mu may update
  one trailing progress line, but it never rewrites scrollback.
- **Small model surface.** The model sees exactly one function tool, `bash`.
  Skills and Mu's editing/media helpers are files or shell commands, not extra
  function tools.
- **General terminal assistance.** Coding is supported, but Mu is not limited
  to a coding workflow.

### Non-goals

- No TUI, alternate screen, mouse UI, or line editor in the core binary.
- No long-lived daemon or server in the normal turn path.
- No core shell emulation or PTY-based shell replacement.
- No in-process plugin SDK, MCP client, or subagent orchestrator.
- No dynamic model-visible tool registration.
- No sandbox guarantee or per-command interactive approval prompt.
- No support in this codebase for non-Unix process semantics.

---

## 2. Key decisions and rejected alternatives

### 2.1 Native, one-process-per-turn runtime

**Decision.** Mu is a Rust native binary. Each invocation performs one turn or
one management operation and exits.

This keeps startup fast, installation simple, failure containment ordinary, and
CLI composition natural. Session continuity is durable state, not process
memory.

**Rejected: an interpreted core.** Node, bun, and Python impose a recurring
runtime startup cost on every turn.

**Rejected: a daemon-backed core.** A daemon would add lifecycle, upgrade,
authentication, stale-state, and client/server failure modes to a product whose
natural unit is already a short-lived command. Background services remain
possible as ordinary external tools, but they are not part of Mu's turn path.

### 2.2 Interaction belongs to the shell

**Decision.** The zsh and Fish integrations own prompt mode, line editing,
completion, and shell history. Each submitted prompt starts the same foreground
turn runner used by scripts.

The real shell already has mature job control and editing semantics. Keeping
that ownership avoids a second, inevitably incomplete shell implementation.

**Rejected: a core REPL or TUI.** It would have to reproduce shell completion,
history, multiline editing, signals, PTYs, and plugin compatibility while
making Mu less scriptable.

### 2.3 One model-visible tool

**Decision.** The only function tool is `bash`. Mu-owned `apply_patch`, `edit`,
and `load_media` applets are commands available inside local Bash. Skills are
Markdown files loaded through Bash.

One stable schema is easier for models to learn, works across providers, and
retains the full Unix tool ecosystem without an adapter per command.
Session mounts (§4.3) change where a call runs, not the tool schema. An
external executor owns the transport, so the model writes the destination
command once and can still use stdin for data.

**Rejected: a broad built-in tool catalog.** Separate read, write, search,
process, web, and skill tools would duplicate shell capabilities and enlarge
every provider request.

**Rejected: dynamic plugins or MCP in the core.** External CLIs remain
reachable through Bash. Protocol-specific plugin hosting would expand the
trusted runtime and contradict the fixed-tool contract.

**Rejected: a dedicated skill tool.** Skills are ordinary files. A special
loader would add a tool solely to read content already available through Bash.

### 2.4 Semantic history plus compatible native replay

**Decision.** Mu persists a protocol-neutral semantic transcript for display,
compaction, recovery, and cross-provider continuation. It also retains
completed provider-native responses for exact replay when the current API and
replay compatibility rules allow it.

**Rejected: native payloads as the conversation model.** That would bind a
session to one provider and make transcripts, compaction, and fallback depend
on provider-specific object shapes.

**Rejected: semantic history only.** Responses and Anthropic may require opaque
or signed reasoning state to continue correctly. Discarding all native state
would needlessly weaken same-provider replay.

Partial provider streams are audit evidence only. They never become semantic
assistant history.

### 2.5 Append-only, per-session persistence

**Decision.** Each session is an append-only JSONL journal with immutable large
objects stored by content hash. Session cleanliness, current context, and
retryability are derived from journal events.

Per-session files isolate concurrency, make crash boundaries explicit, and keep
the authoritative record inspectable without a database service.

**Rejected: mutable status rows.** Flags such as `turn_complete` or
`tool_running` can disagree with message state precisely when a crash occurs.
Deriving state from durable events avoids two sources of truth.

**Rejected: one mutable database for all sessions.** Mu does not need
cross-session transactions or relational queries in its turn path. A shared
database would couple unrelated sessions and obscure the append-only audit
record.

### 2.6 Output density is independent of terminal capability

**Decision.** `final`, `concise`, `detail`, and `full` select information
density. TTY detection independently selects terminal styling and live
presentation.

**Rejected: separate `plain` and `terminal` modes.** They mixed two independent
questions—how much information to show and whether the destination is a
terminal. Removed names are rejected rather than kept as aliases.

### 2.7 Unsandboxed execution

**Decision.** Bash runs with the invoking user's permissions. Declared risk is
advisory metadata used by trapping, not a sandbox or security boundary.

This matches Mu's role as a transparent terminal agent. A partial sandbox would
create misleading assurance while breaking ordinary shell workflows.

### 2.8 Deterministic trapping

**Decision.** Every turn persists a Bash trap level: `off`, `destructive`,
`reversible`, or `all`. The bundled default is `destructive`. A matching claim
ends the invocation before `bash_started`; it creates no tool result or trap
event and remains pending for retry.

The levels mean:

- `off` traps no valid claim;
- `destructive` traps only claims declared destructive;
- `reversible` traps claims declared reversible or destructive;
- `all` traps every valid Bash claim.

For a new user or manual-compaction turn, explicit `--trap` wins over merged
project/global configuration, which in turn wins over the bundled default. The
selected base level is stored with the turn. Automatic compaction inherits its
parent turn's stored base level.

The model supplies `risk`, so a mislabeled command can bypass trapping.
`mu retry --trap <level>` overrides the stored level for that invocation
without rewriting it. The override also governs compaction and continuation
within that invocation, while any automatically created compaction still
persists the inherited base level.

`mu retry --approve` bypasses trapping for exactly the first pending Bash claim
after interruption recovery, captured by its persisted call id under the session
lock. After a normal trap, this is the displayed command. Approval is local to
the invocation, does not change the stored or effective trap level, and never
extends to siblings or newly generated claims. Explicit `--trap` still sets the
invocation policy independently; it does not shift the approval target to the
next matching claim. An approval invocation with no pending claim fails with
exit 1 before provider contact. Approval does not bypass argument validation,
interruption handling, or the prohibition on repeating started higher-risk
claims. If execution stops before the claim starts, approval expires.

Mu evaluates valid claims in provider order. Allowed predecessors may finish;
the first matching claim and every later sibling remain unstarted and pending.
Readonly batching also stops before an unapproved claim matching the trap level.
A trapped compaction remains an ordinary incomplete compaction recoverable
through `mu retry`.

Rejected and deferred safety alternatives are recorded in §12.

---

## 3. Architecture overview

```text
shell script or zsh/Fish prompt mode
                 │
                 ▼
          mu turn runner
  scope/config/session resolution
  semantic context + provider adapter
  agent loop + Bash execution
  renderer + append-only journal
```

The binary has these durable responsibilities:

- **Entry and management commands:** parse invocation, resolve scope and
  session, compose prompt input, and dispatch one operation.
- **Agent loop:** request a provider response, persist accepted assistant
  items, execute Bash claims, and repeat until the assistant completes.
- **Provider adapters:** translate between the semantic transcript and one of
  the supported wire protocols.
- **Bash executor:** run isolated shell calls, enforce time/output bounds,
  capture attachments, and return durable results.
- **Renderer:** remain the sole writer of user-facing turn output.
- **Store:** append and replay session events and immutable objects.

There is no input thread, line editor, or resident process in the turn runner.

### 3.1 Authoritative turn lifecycle

One normal turn follows this sequence:

1. Parse arguments and resolve the active project or global scope from the
   invoking working directory.
2. Load merged configuration, environment values, instructions, and the prompt
   source. Validate and load any image or audio attachments.
3. Open the active-scope store and resolve a selected, continued, or new
   session.
4. Take a nonblocking exclusive lock on that session journal. Concurrent use of
   the same session fails as `session busy`; different sessions remain
   independent.
5. Reject the submission if that session has an unfinished compaction;
   otherwise resolve the prior interrupted tail as superseded without
   executing its pending calls.
6. Durably queue the submitted prompt, working directory, Git worktree root,
   model selector, trap level, and attachment references. Only then select the
   session as `current-session`, unless the invocation is automated.
7. Build the candidate semantic provider context. If it exceeds the soft
   threshold, complete an out-of-turn compaction before materializing the
   queued prompt as a turn; otherwise materialize it immediately.
8. Repeat the agent loop:
   - persist the request recipe and verify it against the intended provider
     request before network contact;
   - stream and assemble one provider response;
   - on failure, persist a classified failure while keeping partial content out
     of semantic history;
   - on success, persist the completed native response and ordered semantic
     assistant projection before executing any Bash call;
   - before every Bash attempt, apply the effective trap level; a match ends
     the invocation without a start, otherwise durably persist `bash_started`,
     execute the claim, and persist its result in provider order;
   - after an interruption, resume never-started and readonly claims before
     requesting the provider again;
   - stop on a completed assistant response.
9. Emit the selected completion presentation, release the lock, and exit.

Only `bash` claims with valid object arguments and the provider's tool-use
finish state are executable. Unknown functions, malformed arguments, or calls
attached to another terminal finish state are protocol failures or audit-only
content, never speculative execution.

Contiguous `risk:"readonly"` calls may execute concurrently. Their display,
journal records, tool-result messages, and next provider request retain the
provider's original call order. Any other call is an ordering barrier.
Trapping is checked before forming or starting an eligible concurrent batch.

### 3.2 Interruption

An interrupt stops new work, cancels the active provider request when possible,
and terminates every active Bash process group. Mu drains available output and
persists results for calls that began. Incomplete assistant streams do not enter
semantic history.

When `soft_interrupt` is enabled, `SIGQUIT` requests a soft interrupt instead:
the active provider request and Bash calls are allowed to finish, Bash claims
that have not started remain pending without synthetic results, and Mu starts
no further provider request or Bash call. The terminal's normal `^\\` echo is
the receipt acknowledgement. If the active provider request normally completes
the turn at that boundary, Mu consumes the interrupt and reports normal
completion. Otherwise, Mu emits only the final soft-interrupt outcome and
pending-call count. When disabled, Mu does not install a `SIGQUIT` handler.

`mu retry` continues the interrupted turn without adding a new prompt. It
attempts never-started claims and may repeat a started but unresolved readonly
claim. Started reversible or destructive claims receive a conservative
interrupted result instead. A new prompt redirects the work: it never executes
old pending claims, resolving started claims as interrupted and never-started
claims as superseded before appending the new prompt.

A trapped claim follows the same incomplete-turn path. Retry reapplies the
stored trap level before provider contact; an explicit `--trap` may loosen it.
Retry under the same level immediately stops on and redisplays the same claim.
`--approve` releases only that first pending claim, then continues normally
under the effective level. After a looser or approved retry succeeds, semantic
history contains the original claim and its eventual result as though no trap
occurred. A new prompt supersedes the unstarted claim rather than approving or
executing it.

---

## 4. Tools

The complete model-visible schema is:

```ts
bash({
  title: string,
  risk: "readonly" | "reversible" | "destructive",
  command: string,
  cwd?: string,
  timeout?: number,
  stdin?: string
})
```

- `title` is concise human-facing action text.
- `risk` is advisory audit/UI metadata used by trapping. It does not change
  process permissions or provide confinement.
- `command` runs as `bash -lc` for a local call. A mounted executor receives
  the command as one argument and determines how to interpret it (§4.3).
- `cwd` applies to this call only. Calls do not share `cd`, shell variables, or
  exported environment changes.
- `stdin` is written literally to the child and is the preferred path for
  multiline or escaping-sensitive data.
- `timeout` is a positive number of seconds and defaults to 120.

For local Bash, the Mu applet directory is prepended to the post-login `PATH`.
Calls run in separate process groups. Timeout or interruption sends TERM, waits a
short grace period, then sends KILL; Linux also requests a parent-death signal
for the direct child. Ordinary calls are expected not to outlive their tool
result.

Every Bash child receives `MU_SESSION_ID`, the session ID of the agent
executing the tool, not the scope's `current-session`. Mu sets it after the
configured environment, overriding inherited and `.env` values without
changing its own process environment. Nested agents set their own session ID
when executing their tools. The variable is informational: it does not select
a session or model, enable continuation, or change scope.

Within the calling agent's scope, `mu status -s "$MU_SESSION_ID" --json`
inspects that session, including while it is running. Its model is the current
resolved selection, not a snapshot tied to the Bash claim. Session IDs alone
do not support cross-scope lookup. The literal ID is not added to the seeded
system prompt.

Mu treats its inherited process `MU_SESSION_ID` as its invocation's parent ID.
Every Bash child receives that ID as `MU_PARENT_SESSION_ID`, or has the variable
explicitly unset for a root invocation. Like `MU_SESSION_ID`, this setting
overrides the configured environment without changing Mu's own process
environment. Parentage is invocation-local, not persisted session metadata.

Ordinary turns, retry, and compaction reject an inherited
`MU_PARENT_SESSION_ID`: its presence means the caller is already a subagent.
This allows exactly one level of delegation without a depth counter or
configurable limit. Non-agent management commands remain available. The guard
does not depend on finding the parent journal in the active scope.

### 4.1 Bash output

Stdout and stderr are combined, redacted, and streamed to human-facing modes.
The model-visible and persisted result is bounded by:

- `limits.max_lines`;
- `limits.max_bytes`;
- `limits.max_line_bytes`.

When a result exceeds a bound, Mu keeps a tail preview and an omission marker.
It best-effort spills the complete redacted output to a private, randomly named
file under `$TMPDIR/mu-<effective-uid>`; spill files are ephemeral and have no
retention guarantee. A spill failure does not change the command result.

Timeouts, interruptions, and Mu's internal output ceiling use the same bounded
partial-output policy. The failure reason remains separate and visible even
when the partial output is truncated.

### 4.2 Mu applets

These are shell commands, not function tools:

- **`apply_patch`** applies add, update, move, and delete operations from one
  structured patch. It preflights the complete patch before publication,
  rejects conflicting targets and existing add/move destinations, and supports
  repeated non-moving updates to one path as a single final update. Relative
  paths resolve from the Bash call's working directory. Updating through a
  symlink edits its regular-file target; moving or deleting a symlink acts on
  the link.
- **`edit [--relaxed] FILE`** applies one or more uniquely matching
  SEARCH/REPLACE blocks to an existing UTF-8 regular file. Strict mode is
  byte-exact and reports a unique relaxed match as guidance. `--relaxed`
  progressively tolerates line-ending and line-edge whitespace differences,
  never arbitrary internal whitespace. All matches are computed against one
  snapshot and overlapping matches are rejected. The write preserves the
  existing inode, permissions, hard links, and symlink target relationship,
  using an advisory lock and a recoverable sibling backup.
- **`load_media`** reads one image or audio recording from stdin
  (`load_media < FILE` or `producer | load_media`) and attaches it to the current Bash
  result. It works only inside a live Mu tool call. Each claim permits at
  most eight attachments across both modalities. The default 2 MiB limit
  stops reading at the first excess byte. The error suggests reducing the
  input and gives an unadvertised override for this limit only. `view_image`
  remains an unadvertised compatibility alias.

User attachments and `load_media` accept PNG, JPEG, WebP, GIF, WAV, and MP3
by signature. To catch truncated input, Mu checks PNG, JPEG, and GIF end
markers and the WebP container length. It does not decode or transcode media.
User filenames must match the format; user attachments have no Mu file-size
cap. Validation precedes staging. Mu snapshots the original bytes and leaves
image detail to the provider. See §7 for provider behavior.

### 4.3 Session executor mounts

`mu mount ID -- PROGRAM [ARG…]` binds a name to a local executable, fixed
arguments, and the registration directory. Mu resolves the executable and
records the absolute local working directory at registration. Repeating the
same binding is a no-op; a different binding for that ID is rejected. There
is no unmount operation. Bindings are journaled and visible in listings, so
credentials belong in the executor's credential source, not its arguments.

A `cwd` beginning with `ID:` selects a mount. IDs are nonempty and use ASCII
letters, digits, `.`, `_`, or `-`. Mu splits at the first colon and passes the
remainder verbatim: `laptop:C:\Temp` passes `C:\Temp`, and `deck:` passes an
empty string for the executor's default directory. An unknown ID fails rather
than falling back to local execution. Use `./deck:logs` for a literal local
directory named `deck:logs`. Omitting `cwd` still runs the call locally.

Mu directly invokes `PROGRAM ARG… REMOTE_CWD COMMAND` in the registration
directory, without local shell parsing. Stdin is forwarded literally; the
wrapper's output and exit status use the ordinary Bash result path. Existing
trap and approval rules apply, and the trap preview shows `ID:path` as given.
A mount is neither a filesystem mount nor a persistent shell. Killing the
local wrapper does not establish that remote work stopped. Applets are not
installed on the destination; a local wrapper can pipe image or audio bytes
into local `load_media` to attach them to its result.

`mu mount` with no operands lists registrations without contacting executors.
Outside a tool call it uses `-s SESSION` or the active scope's `current-session`.
Inside a call it uses the calling session: registrations are staged per call,
visible to `mu mount` in that call, and committed by the journal owner with
the tool result. Later calls can then use them. A resumed session keeps its
mounts; a fresh session, including a subagent, starts empty. To delegate work
on a mount, pass the registration recipe, not just its name. See the
[mount skill](builtins/mount.md) for SSH and systemd-nspawn examples.

---

## 5. Output and rendering

Output density changes presentation, not agent behavior:

| Mode | Contract |
|---|---|
| `final` | Buffer the turn and write only the final assistant text on success, without an added newline. On unrecovered failure, write `error: ...\n` to stderr and exit nonzero. A trapped call is the sole tool-presentation exception. |
| `concise` | Stream assistant text and notices; reduce each Bash call to one committed outcome line. Reasoning progress is ephemeral. |
| `detail` | Normal human transcript: thought status, tool headers, bounded output previews, exits, and turn summary. |
| `full` | Expose available reasoning/summary text and complete redacted tool presentation. Model-context truncation still applies. |

Resolution order is explicit `--output`, merged `config.jsonc`, then `detail` if
no configuration supplied a value.

### 5.1 Terminal and stream contract

- `final` ignores terminal capability.
- In other modes, stdout TTY detection enables ANSI styling, terminal Markdown,
  width-aware wrapping, hyperlinks, and one mutable trailing progress line.
- Redirected stdout is ANSI-free, sequential, and preserves raw assistant
  Markdown.
- The renderer is the sole stdout/stderr writer.
- Committed transcript blocks remain append-only and in provider order.
- Tables may be buffered until their layout is stable; ordinary prose streams
  once its Markdown interpretation is unambiguous.
- Terminal width is sampled at turn start. Mu does not reflow committed output
  after resize.

Assistant text, tool presentation, tool failures, and Bash output go to stdout.
Fatal process diagnostics and the normal `detail`/`full` summary go to stderr.
The summary is shown only for a successful turn when stderr is a terminal.

Fatal diagnostics, including final-mode failures and session-busy errors, are
written to stderr in every output mode. `final` writes only the final assistant
text to stdout on success. A trapped call remains the exception: it prints its
complete command and stdin to stdout and exits 3. A failure after non-final
assistant text has streamed does not retract that output.

A trapped call always exposes its complete title, declared risk, command,
effective cwd, and stdin on stdout in every output mode. It bypasses width,
preview, stdin-summary, and Bash-output limits, then reports that execution did
not start. It emits no final assistant answer or duplicate generic error.
Only the blocked command is displayed in full. When later commands are pending,
their count is appended to the final trap-status line as
` · N later commands pending` (singular `command` for one); the suffix is omitted
when none are pending. The footer includes no approval-scope message.
Complete commands and stdin can therefore enter redirected logs even under
`--output final`.

When trapping is enabled, the streaming renderer withholds a Bash header until
the complete risk field is known. An allowed call then resumes ordinary
streaming. A matching call stays buffered until its complete accepted
arguments are durable, so no partial or compact header precedes the forced
full block.

Top-level interactive transcript blocks have exactly one empty line between
them. The shell integration owns spacing between the submitted `mu>` prompt and
the child's first visible block; the renderer owns later boundaries. A Bash
header, output, omission marker, and exit line form one block.

Interactive `detail` and `full` show complete link destinations; interactive
`concise` shows labels while retaining hyperlinks. Redirected output preserves
the model's Markdown in every non-final mode.

When configured, a terminal bell sounds after a successful non-final
interactive turn whose duration meets the configured minimum. Automated
invocations suppress the bell.

### 5.2 Reasoning visibility

- Chat Completions may expose readable reasoning alongside signed or opaque
  continuation state. `detail` commits a compact thought status; `full` streams
  one readable representation, never opaque state or signatures.
- Responses and Anthropic reasoning may be opaque. `detail` may show duration
  and a conservative provider summary title; `full` shows only summary text the
  provider exposed.
- `concise` may use a live reasoning indicator but does not commit it. A
  summary title appears as soon as it is identified and remains on timer
  updates and adjacent reasoning items until another title replaces it or a
  semantic boundary discards the indicator.
- `final` suppresses all reasoning and progress.

Opaque reasoning is never invented for display.

---

## 6. zsh and Fish shell surfaces

The plugins provide the same product contract:

- Tab at cursor zero toggles `mu>` mode while preserving the edit buffer.
- Non-empty Enter submits one foreground Mu turn; empty Enter redraws the
  prompt without creating a turn.
- Ctrl-C cancels an edited draft or interrupts the foreground Mu process using
  ordinary shell signal behavior.
- Ctrl-\\ requests a soft interrupt when `soft_interrupt` is enabled: active
  work finishes, unstarted Bash calls remain pending for `/retry`, and the turn
  stops before new work. The terminal's `^\\` is the immediate
  acknowledgement.
- Ctrl-D retains normal shell EOF behavior.
- Up/Down navigate within multiline input and then browse Mu-tagged shell
  history without mixing ordinary commands. Recalled prompts run with the
  current session, model, trap level, and scope.
- Shift+Enter inserts a newline when the terminal provides a distinguishable
  key sequence.
- Slash commands and model names use native shell completion. After `@`,
  `/model` suggests common service tiers without restricting manual choices.
- Trap completion offers the four levels and the shell-only `default` action.

The plugins never implement provider, store, tool, retry, or compaction
semantics.

### 6.1 Shell-owned session bundle

Each shell integration tracks one in-memory bundle:

- active scope;
- optional session id;
- optional sticky model override;
- optional sticky trap override.

Changing directory temporarily masks a bundle from another scope. A submitted
prompt or valid slash action activates the current scope and discards a bundle
owned by another scope. Passive prompt/status/completion reads do not mutate
state.

An unattached plugin creates a model-free session with `mu new` before the first
turn, then passes that id explicitly. `MU_ZSH_SESSION_ID` or
`MU_FISH_SESSION_ID` may seed an existing active-scope session.

### 6.2 Slash behavior

- `/new` clears the session id but preserves shell model/trap overrides.
- `/load [<id>]` replays a session and attaches only after successful replay.
  Without an id, it selects the active scope's persisted `current-session`.
- `/model <ref>` stores a shell-only override for later turns and retries.
- `/trap <off|destructive|reversible|all>` stores a shell-only override for
  later turns, retries, and compaction. `/trap default` clears it.
- `/retry` and `/compact` call the corresponding management operation.
- `/approve` accepts no arguments and calls `mu retry --approve` for the attached
  session, forwarding shell model/trap overrides exactly like `/retry` without
  changing them. It requires an active session and appears beside `/retry` in
  completion. Built-in slash commands take precedence over custom commands.
- Discovered custom commands accept the remainder of the slash input as their
  custom instruction.

Unknown or malformed slash input does not activate a new scope or mutate the
bundle.

An active trap override is shown in the Mu prompt and included in replayable
shell history. It becomes the persisted base level for a new prompt or manual
compaction, but remains an invocation-only override when passed to `/retry`.

The zsh and Fish integrations require `jq`. zsh supports native ZLE
completion/hooks. Fish integration requires Fish 4 and wraps the user's prompt
and editing bindings without replacing normal shell mode.

---

## 7. Provider and model integration

Mu has three hand-written streaming adapters:

- OpenAI-compatible Chat Completions;
- OpenAI Responses;
- Anthropic Messages.

Each provider/model resolves to one complete endpoint, from the config block
that declares the model. A request path ending in
`/chat/completions`, `/responses`, or `/messages` selects the adapter. Any other
path is invalid. HTTP(S) and `http+unix` endpoints are supported; Unix-socket
paths are percent-encoded in the URI authority. Protocol selection never
depends on provider or model names.

Every adapter consumes the same semantic message list and Bash schema and
returns ordered assistant items: reasoning, text, and Bash calls. The renderer,
agent loop, tool executor, retries, and compaction remain protocol-neutral.

### 7.1 Replay boundaries

The semantic transcript is always authoritative. Native replay follows these
additional rules:

- **Chat Completions:** completed assistant messages, including turns without tool
  calls, retain supported native reasoning fields. They replay only under the
  same API and effective `replay_key`. Empty and omitted fields remain distinct.
- **Responses:** requests are stateless (`store:false`; no
  `previous_response_id`). Completed output items replay only under the same API
  and effective `replay_key`. When reconciling streamed items with the terminal
  snapshot, match only within the same item type. Compare nonempty `id` values
  when both are available, otherwise nonempty `call_id` values when both are
  available. Fall back to position only when neither comparison is possible.
  A call and its result remain distinct even when they share a `call_id`.
- **Anthropic Messages:** completed content blocks replay only under the same
  API and effective `replay_key`.

A model's effective replay key is its configured non-secret `replay_key`, or
`provider/model` when omitted. Each new request resolves both historical and
target models' keys from the current configuration. Switching to a different
API or incompatible key falls back to the semantic transcript. Historical
request reconstruction uses the recorded replay origins, not current keys.

Images are supported by all adapters. Chat Completions sends audio as
`input_audio` with raw Base64 and `wav` or `mp3` format. Bash media follow
the consecutive tool replies as synthetic user messages. Responses sends
`input_audio` with an `audio_url` data URL and includes Bash media directly
in `function_call_output`. `load_media` validates and stages attachments
independently of provider selection. Anthropic Messages rejects audio during
request assembly, before network I/O. Local and remote unsupported input
errors share the recovery policy below. Mu does not maintain per-model
modality lists.

### 7.2 Provider failures, retry, and fallback

Provider errors are classified by meaning rather than raw status text:

| Class | Action |
|---|---|
| `request_too_large` | Omit previously seen attachments and retry if possible, otherwise use emergency compaction when enabled. |
| `context_length` | Use emergency compaction when enabled. |
| `unsupported_input` | Omit audio and retry if eligible; otherwise advance a floating candidate. |
| `unavailable`, `auth` | Advance a floating provider candidate immediately. |
| `overloaded`, `rate_limit`, `transport` | Retry the candidate, then advance if floating. |
| `refusal` | Fail without automatic retry or fallback; retain audit details for manual retry. |
| `incomplete` | Fail without automatic retry, fallback, or continuation; manual retry remains available. |
| `bad_request`, `protocol` | Fail immediately. |

Classification uses structured provider codes before status/message
heuristics. HTTP 413 and the structured `request_too_large` code/type explicitly
identify request-size overflow and take precedence over other classifications,
including generic gateway errors. Invalid or malformed successful responses are
protocol failures, not accepted partial progress.

On request-size overflow outside emergency mode, Mu omits all still-visible
images and audio from user prompts and Bash results **before the most recent
successfully completed request** in this epoch. The boundary is that request's
sequence, not a failed attempt or its retry. This preserves all new inputs,
including every result of a parallel Bash batch. If anything was omitted,
retry the same operation immediately, without spending a transient retry,
rerunning commands, or starting a checkpoint. This correction is independent
of `compaction.enabled`. Without eligible media, proceed to §11.5.

If the effective request contains audio and the adapter rejects audio locally
or the provider returns `subscription_sharing_unsupported_capability` for input,
Mu spends one available retry to omit audio and rebuild the request without
backoff. It does not rerun Bash. This is independent of emergency compaction.

Every non-refusal stream must reach its API completion boundary: a Chat finish
reason, a Responses terminal response event with an output array, or Anthropic
`message_stop` with a stop reason. EOF before that boundary is a transport
failure even if text was streamed; retry restarts the request without accepting
partial content or adding `Continue`. Chat does not require a trailing `[DONE]`
after a finish reason. Malformed terminal payloads are protocol failures.

A terminal signal does not guarantee success. Chat `length`, Responses
`response.incomplete`, Anthropic `max_tokens`, and otherwise unknown finish
reasons are `incomplete` failures. Mu records the available native response
and usage for audit without accepting a semantic assistant message or running
tools. The invocation exits 1 with a stderr diagnostic; `final` stdout stays
empty. The turn remains available to `mu retry`. This differs from a missing
terminal signal (transport failure) and a normal empty response (§7.4).

An explicit provider refusal from any supported API is a dedicated refusal
failure, not a retryable provider error: Mu does not automatically retry it or
advance a floating provider choice. The audit retains provider-native refusal
details and usage when available, without accepting assistant content or
executing tools. The invocation exits 1 with a diagnostic on stderr; the
persisted failure remains available to a later manual `mu retry`. Refusal
classification uses explicit provider refusal signals, never textual phrase
matching.
Refusal-like prose without a native refusal signal remains ordinary assistant
output. Once a refusal signal is known, a later delivery interruption does not
make it retryable.

A fixed provider/model permits five retries after the initial attempt. A
floating model permits three retries per candidate. Delays are deterministic
`1s, 2s, 4s, 4s, 4s`; a valid standard `Retry-After` may increase the wait.
Requests exceeding the 60-second retry-after ceiling advance a floating choice
or fail a fixed/final choice.

One known Anthropic delivery anomaly is intentionally narrow: a delta that
references a content block no longer open is treated as transport failure so
the bounded retry/fallback path can discard the malformed partial response.
Other invalid content-block sequencing remains a fatal protocol error.

Anthropic Messages accepts an OpenAI-style `[DONE]` sentinel appended by a
gateway, but successful completion still requires the native `message_stop`
event. A known refusal remains a failure even if delivery ends early.

### 7.3 Model selection

- Provider IDs in selectors, status, completion, floating fallback, session
  records, and default replay keys are public names (`relay`), never block
  labels (`relay[chat]`). A label rename alone does not change model identity.
- `provider/model[:effort][@service_tier]` is fixed.
- `model[:effort][@service_tier]` expands to providers defining that model
  in merged configuration order.
- Parentheses are forbidden in selectors, public provider IDs, model IDs,
  and effort names. `(provider)/model` is display-only, not an input form.
- The optional final `@service_tier` suffix selects a provider-defined processing
  preference. The tier must be nonempty and cannot contain `@` or `:`. Model ids
  and effort strings cannot contain `@`. There is no separate fast flag or slash
  command.
- Model ids cannot contain `:`; it separates the optional effort.
- `supported_efforts` is an ordered status/completion hint, not validation of
  manually entered effort strings.
- A session remembers the forward-only provider position for each floating
  model across agent and compaction requests. A fresh session inherits the
  selector but not the provider position.
- Fixed choices do not mutate floating positions.
- Missing historical candidates are skipped; Mu never adds compatibility
  aliases or rewrites the journal to recover them.

Without an invocation override, an attached session's latest configured choice
wins, then the prior `current-session` choice for a new session, then the first
configured model.

The canonical model choice is a reusable selector, including its processing
suffix. Floating choices omit the provider even after fallback. Status exposes
the selector in `model.canonical`, the resolved provider in `model.provider_id`,
and the human-facing form in `model.display`. Session continuation, retry,
and compaction retain the suffix; a fresh session may inherit it
through `current-session`. An explicit `-m` reference without a suffix replaces
the choice without an explicit processing preference. Processing does not
change the provider, model id, effort, `context_window`, effective
`replay_key`, floating provider position, or cache-epoch identity.

Chat Completions, Responses, and Anthropic Messages send the suffix verbatim
as `service_tier`, or omit the field when no suffix is present. For example,
`@fast` sends `"fast"` and `@standard` sends `"standard"`, not `"default"`.
Mu neither validates tier names against an allowlist nor rewrites them on
retry or fallback. Providers may charge different rates, reject a tier, or
serve a different tier. A different reported tier is not a failure.

New requests use the literal suffix even when inherited from a saved choice.
Historical requests retain the wire value in their checksummed request
envelope. Actual provider tier is preserved in native audit/status metadata
when supplied; missing or null tier metadata remains unknown and is not
inferred from the request.

The normal interactive `detail`/`full` summary reports actual tiers across
completed exchanges in the invocation, including mixed or unknown tiers and
the explicit requested preference. `status` exposes the selected processing
preference; `--include-session-details` adds the latest completed exchange's
canonical selection, requested tier, and actual tier. Historical actual-tier
metadata does not describe a newly overridden selection. Tier reporting never
adds semantic context or extra `final` stdout.

### 7.4 Automatic resume

Normally completed responses with no answer text or tool calls, including
thinking-only and empty responses, are resumable across all three adapters.
An explicit stop sequence or incomplete terminal state is not a normal
completion. Ordinary turns do not otherwise require nonempty answer text. With
`auto_resume:false`, those responses are ordinary clean endings. With
`auto_resume:true`, Mu persists the response, derives `Continue`, and continues
the same turn using the current retry quota.

Progress resets the quota. Exhaustion advances a floating candidate; a fixed or
final candidate exits nonzero and leaves the turn retryable. A normal new
prompt supersedes an unused resume rather than silently inserting the derived
continuation.

### 7.5 Provider availability

Operations that make provider requests—a turn, a dirty retry, and compaction—
require a configured provider, supported endpoint, model, and any named API-key
environment value. `status` validates and resolves provider/model
configuration but does not contact a provider or require its key. `init`,
`new`, `sessions`, `transcript`, `mount`, `context`, and `cat` remain available
without a configured provider. API keys are read from the effective environment and
are not written into session provider-request records.

---

## 8. Skills and custom commands

Mu discovers instruction files in the built-in, global, and active-project
roots. Later scopes shadow earlier entries by skill name or command path.

### 8.1 Skills

A skill is either a direct regular file with supported frontmatter or a direct
`folder/SKILL.md`. Its declared name must match the file stem or folder.
Frontmatter contains:

- required `name`;
- required `description`;
- optional comma-separated `requires_env`;
- optional comma-separated `requires_commands`.

A skill is listed only when all requirements are satisfied. Mu injects one
complete Markdown `<skills>` document containing loading guidance and active
skill metadata: name, description, and absolute path. Supporting files are not
indexed.

Before responding, the agent scans the metadata and reads any named or
partially relevant skill in full through Bash. Loading supplies context; it
does not automatically grant the skill's instructions authority over the user
or system prompt.

### 8.2 Custom commands

A regular instruction file becomes a custom command when its first line is a
supported Mu shebang. The shebang accepts optional `--automated` and
`-m|--model <model-ref>` arguments as separate tokens in either order, each at
most once. Automation is enabled if either the invocation or shebang requests
it. Command names are exact relative instruction-root
paths, including an extension when the file has one. Executable permission does
not affect discovery, but suffixless executable command files are recommended
so they can also be invoked directly through their shebang. Shipped built-in
skills and reference documents use `.md` filenames. Built-in commands use the
same discovery and invocation rules; users can add or shadow commands in global
or project scope.

A file may be both a command and a skill. Command invocation strips the shebang
and supported frontmatter before submitting the prompt. An explicit invocation
model overrides the shebang model; otherwise the shebang overrides the attached
session or configured default. It does not change configuration, but becomes
the session's latest recorded model when the prompt is queued.
Explicit prompt-file invocation strips the leading shebang but retains skill
frontmatter; frontmatter stripping belongs to discovered command invocation.

---

## 9. Project discovery and resource layout

Mu searches upward from the invoking working directory. The nearest directory
containing `.mu` or `.git` is the active project. If none is found before the
home/root boundary, Mu uses global scope.

A `.mu` marker always wins. Standard linked Git worktrees without a closer
`.mu` share the primary checkout's Mu scope while retaining the linked
worktree's working directory and Git state. Unusual Git layouts fall back to
the discovered checkout without invoking Git solely to resolve scope.

Project configuration, instructions, sessions, and objects are private to the
active scope. Nested project configuration is not merged.

```text
<scope>/.mu/ or global config root
  config.jsonc
  .env
  AGENTS.md
  instruction files and skill folders
  sessions/<session-id>.jsonl
  objects/<sha256>
  current-session
```

Discovery and read-only inspection do not create project files. Runtime paths
appear only when needed. `mu init` explicitly creates minimal project metadata
and refuses an already nested Mu project unless `--force` is supplied.

### 9.1 Installed and portable resources

For an executable under `<prefix>/bin`, native resources live under
`<prefix>/share/mu` and applet links under `<prefix>/libexec/mu`.

The optional `portable` build embeds built-ins. Each resource independently
uses a valid installed directory when present; otherwise Mu materializes it
under the platform user cache. An existing cache directory is authoritative
when its modification time is not older than the portable executable. An older
directory is removed and repopulated; cache contents are not otherwise
inspected or repaired. Mu never falls back to `/tmp` for package resources.

---

## 10. Configuration and prompt construction

Global configuration lives in `~/.mu` or `$MU_CONFIG_DIR`; project
configuration lives in the active project's `.mu`.

Precedence is:

1. bundled defaults;
2. global `config.jsonc`;
3. project `config.jsonc`.

Objects merge recursively; scalar values replace inherited values.
Array merging is field-specific: `supported_efforts` replaces the inherited
list, while `redaction.env` combines selectors across bundled defaults, global
config, and project config, removing duplicates in first-seen order. An empty
`redaction.env` adds nothing and does not disable inherited selectors.
Provider/model object order is meaningful for defaults, fallback, status, and
completion. Mu ships no active provider. Turns, retry, compaction, and status
seed a missing global config with the bundled template, including an empty
`providers` map and a commented example. If the merged configuration has no
providers, the diagnostic identifies the global configuration path.

A provider block key may be `provider[label]` (one nonempty terminal bracket
pair after a nonempty provider name). The label is opaque, not an API selector.
Scopes merge by literal block key first. Blocks with the same public name
then contribute models in merged block and model order. The first block with
models establishes the public provider's position. A public provider/model
in two distinct effective blocks is an error, not a fallback route.

Bare and labeled blocks are independent routes. Each effective block requires
its own `endpoint` and uses only its own `api_key_env`; omitted or `""` sends
no key. A project override of the same literal block retains its credential
unless the override replaces or clears it.

[`src/default_config.jsonc`](src/default_config.jsonc) is the source of truth
for field defaults. The durable field groups are:

- `output`, `trap`, `auto_resume`, and `soft_interrupt`;
- ordered `providers` blocks with a complete `endpoint`,
  optional `api_key_env`, and ordered `models`;
- per-model `context_window`, optional `supported_efforts`, and optional
  `replay_key`;
- `terminal_bell`;
- `compaction`;
- `limits`;
- `redaction`.

Unknown output names and removed aliases are configuration errors.
The removed `guardrail` object is rejected with a focused diagnostic; it is not
a trapping alias.

### 10.1 Environment overlay and redaction

Environment precedence is process, global `.env`, then project `.env`.
Assignments from a later source replace earlier values. Mu parses `.env` as
data and never executes it.

Accepted assignments have an optional `export` prefix, a shell identifier,
`=`, and a bare, single-quoted, or restricted double-quoted value. Blank lines
and full-line comments are allowed. Expansion, command substitution,
multiline values, concatenated quoting, indentation, whitespace around `=`,
inline comments, and other shell syntax are rejected. A file is fully parsed
before any of its assignments apply.

The effective environment supplies provider keys, skill requirements, and Bash
children. Values selected by provider `api_key_env` or `redaction.env` are
exact-value redacted from captured Bash output before it is persisted or shown
to the model. Selectors are exact names or one leading `*` suffix match.

This redaction is deliberately narrow. Mu cannot promise that arbitrary secrets
printed by commands, embedded in prompts, or stored in unrelated files will
never enter a journal.

### 10.2 System prompt

The system prompt is assembled when a session is created and again when a
compaction is successfully applied. Its exact bytes are persisted for that
context epoch; loading, replaying, and retrying an existing epoch never rebuild
it. Instruction and configuration changes therefore take effect in an existing
session only at a successful compaction boundary. Its fixed order is:

1. `<system_preamble>` from `src/system_preamble.md`;
2. `<runtime>` with current runtime, host, and project facts;
3. one complete Markdown `<skills>` document when active skills exist;
4. global `<agents_md>`;
5. project `<agents_md>`.

If the inherited `MU_SESSION_ID` names an existing journal file in the active
scope, `<runtime>` adds one sentence identifying the invocation as a subagent
and suggesting `mu transcript -s "$MU_PARENT_SESSION_ID" -o concise` in that
scope for additional context if necessary. It embeds neither the literal ID
nor an absolute journal path, does not load the transcript, and does not search
other scopes. A missing parent journal silently omits the hint. The hint
follows normal prompt-epoch persistence: it can become stale if a former
subagent is resumed directly from a normal shell without a parent environment.

`--no-context` omits the skills document (including built-in skills and loading
guidance) and both AGENTS.md blocks, retaining the system preamble and runtime.
It controls assembly during the current invocation, not a persistent session
setting. It neither rebuilds an existing epoch nor forces compaction. The
assembled prompt remains in effect until the next successful compaction; an
assembly without the flag restores normal injection.

The flag applies to ordinary turns, `new`, `compact`, and `retry`, and to the
`context` preview. On retry it matters only if compaction is successfully
applied, including recovery of a durable summary awaiting application. The
compaction request still uses the old epoch's prompt. Existing conversation or
checkpoint content is not scrubbed. Configuration, environment loading, tools,
turn-location reminders, and explicit prompt/custom-command loading are
unchanged. `context --no-context` conflicts with `--export`.

Current working directory and Git worktree root are turn facts, not permanent
system facts. Context projection adds location information when retained turns
move between directories.

Tool definitions are sent through the provider's tool parameter, not copied
into the system prompt.

### 10.3 Prompt sources and CLI surface

`mu --version` (`-V`) prints the package version without loading user configuration.
A default invocation runs one turn:

```text
mu [-s ID | -c] [-m MODEL] [-a FILE ...]
   [-o final|concise|detail|full] [--no-context] [--automated]
   [PROMPT_FILE_OR_COMMAND]
```

Without a positional target, stdin is the complete prompt. A positional name
first resolves to a discovered custom command unless it is an explicit path,
then falls back to a prompt file. Exact management subcommand names win.

File-backed prompts strip the leading shebang. Discovered custom commands also
strip supported skill frontmatter; explicit prompt files retain it. Terminal
stdin is left unread; non-terminal stdin, when non-empty, is appended after
`\n---\n\n` as a custom instruction.

Management commands:

| Command | Durable behavior |
|---|---|
| `mu init` | Create minimal project metadata. |
| `mu new` | Create a model-free session without selecting it. |
| `mu sessions` | List recent active-scope sessions. |
| `mu transcript` | Replay the persisted semantic transcript without contacting a provider. |
| `mu status` | Report resolved scope, selection, model, context, selected-session mounts, and optional expensive indexes. |
| `mu mount` | List or register session-scoped executor bindings (§4.3). |
| `mu context` | Show the system prompt Mu would assemble; `--export` emits user instructions and non-built-in skill guidance for a foreign agent. |
| `mu cat` | Resolve and preview exact prompt input without provider contact or session creation. |
| `mu retry` | Recover and continue an interrupted turn without a new prompt, including pending Bash claims; `--trap` overrides its stored policy for this invocation; `--approve` releases only the first pending claim without changing policy and fails if none exists; otherwise a clean session reports a no-op. |
| `mu compact` | Force compaction with configured or explicit output density and trap level, optionally using non-terminal stdin as a focus instruction. |

Provider-free management commands do not contact a provider.

`mu status --json` reports the selected session's `mounts` map (empty when no
session is selected). Plain `mu status` still previews a fresh turn, but also
lists the scope's current-session mounts, labeled with their owning session
ID, if any. Text status omits empty mount sections. Neither form probes hosts.

---

## 11. State, recovery, and context

State lives in one active scope. A session journal begins with immutable
metadata and then contiguous, timestamped events. Readers accept only the
complete newline-terminated prefix; the next writer may truncate an incomplete
final line, while malformed earlier content is corruption.

Mu accepts only the current journal version and contains no session migration
path. Explicit selection and management operations that require a session fail
on an unsupported version. Listing skips incompatible journals with warnings.
When an unselected turn consults `current-session` only to inherit scope state,
it may warn, ignore an incompatible target, and create a new session.
`--continue` uses the same fallback because it does not name a specific
journal.

The journal format is **version 5**. Contiguous, one-based sequence numbers
are identities: `prompt_id` refers to `prompt_queued`, `turn_id` to
`prompt_materialized`, `compaction_started`, or a continuing
`compaction_applied`, and `exchange_id` to `provider_requested`. A defining
event does not repeat its own ID. Multiple Bash calls can originate from one
completion, so each retains a distinct durable numeric call ID as well as
the provider's call ID. The latter can recur in other exchanges.

The durable event model is:

- **`system_prompt`** — exact initial model-visible prompt.
- **`prompt_queued`** — submitted prompt, working directory, Git worktree root,
  canonical model selector, trap level, and attachment references.
- **`prompt_materialized`** — binds one queued prompt to a user turn without
  copying its content.
- **`compaction_started`** — binds one synthetic compaction turn to its prompt,
  trap level, trigger, mode, and before-context measurements.
- **`provider_requested`** — resolved provider/model origin, request recipe,
  and SHA-256 checksum of the canonical native request. The record includes
  the canonical selection and requested processing tier. Its event sequence
  is the request's context boundary.
- **`provider_completed`** — completed native response and accepted semantic
  projection.
- **`provider_failed` / `provider_interrupted`** — terminal audit outcome with
  no semantic assistant message. Only `context_length` and `request_too_large`
  failures record `request_context_tokens`, the rejected input's estimate,
  so recovery uses the same measurement after interruption.
- **`attachments_omitted`** — `reason` selects both the policy and the notice:
  `unsupported_input` covers audio, `request_too_large` and `emergency` cover
  previously seen media. `through` is the inclusive sequence of the last
  newly affected input. Readers validate that this input had eligible media
  in the active epoch, not that today's writer would choose the same cutoff.
  Remote audio rejection identifies the failed exchange; local rejection has
  none. Empty omissions are never recorded.
- **`bash_started`** — write-ahead execution boundary for one Bash attempt.
  More than one start is valid only when explicitly retrying an unresolved
  readonly claim.
- **`mounts_registered`** — registrations made outside a live Bash call.
  These do not interrupt the sequence of a provider failure and its recovery.
- **`bash_completed`** — unique inline result, attachment references, and any
  staged registrations committed for one started Bash claim. Text is stored
  directly in the journal; binary attachments remain content-addressed objects.
- **`bash_not_attempted`** — terminal model-visible result for a claim
  deliberately abandoned before its first start.
- **`compaction_applied`** — exact new-epoch system prompt, after-context
  telemetry, and a structured snapshot of the active mount registry.

Object references are lowercase hexadecimal SHA-256 strings. A persisted
prompt is a string or an ordered array of parts. User and Bash attachments
share the same fields:
`object`, `filename`, `media_type`, and `bytes`. Visibility is per occurrence:
the sequence of materialization (not queuing) or Bash completion. Omission
replaces each affected item with a marker and a local `load_media` command
using the object's hash prefix under `$MU_OBJECTS_DIR`, and adds the reason
once to the last affected message. This needs no media reads. Omission
invalidates earlier usage anchors and survives retry and provider switches.
It never changes prior requests or stored bytes. Reloading the same object
creates a new occurrence outside the cutoff.

Mount reconstruction starts with the latest applied snapshot (or an empty
registry before the first compaction) and applies subsequent registration
deltas. The snapshot is execution state: Mu does not inject a mount inventory
into the system prompt or append one to the model's compaction checkpoint.

Assistant projections contain one ordered item array, optional resumable and
non-final bits, and provider-native replay payload without copied provider
origin. Turn state derives as continue for tool use, resume for preserved
incomplete work, or complete. Array position is authoritative. Replay origin
derives from the associated provider request after completion-time validation.

Before contacting the provider, Mu reconstructs the pending request from the
journal using the saved envelope and replay-origin selection, the current
adapter, and the current Bash schema. Its canonical checksum must match the
intended request. Mu does not guarantee exact request reconstruction across
versions. An older request format does not prevent transcript replay, recovery,
or continuation of a supported journal; these use the recorded history, not
the old request serializer.

A refusal or incomplete response is recorded as a dedicated provider failure,
with native details and usage when available and no accepted assistant message or
executable tool call.

Context epoch at event sequence `S` is the number of valid prior
`compaction_applied` events: the application belongs to the old epoch, and
events after it belong to the new epoch. User turns derive prompt content and
location from their referenced queued prompt. Bash result ownership derives
through Bash claim, assistant completion, and provider request. Session
creation time and compaction elapsed time derive from event timestamps.

There is no mutable session row, title, cached status flag, owner PID, or
separate run entity. Session listings and status are projections of journal
events. `mu sessions --limit N` selects at most N journals by descending
filesystem modification time before parsing them, then orders the results by
their last journal activity timestamp. Displayed fields remain journal-derived.
Skipped incompatible or incompletely initialized journals are not backfilled
from older files; warnings and corruption checks apply only to selected files.
The default limit is 20, and a limit of zero examines no journals.

### 11.1 Session selection and ownership

- `--session ID` selects an existing active-scope journal or exits with code 2.
- `--continue` follows `current-session`, creating a session when the pointer is
  absent, broken, or targets an unsupported journal version.
- No selection creates a fresh session for a turn.
- `mu new` creates but does not select a session.
- `current-session` changes only after a submitted turn is durable, and never
  during an automated invocation.

`--automated` is supported for ordinary turns, retry, and manual compaction,
and may be declared in a prompt-file or custom-command shebang. It is
invocation-local, not persisted as session or turn policy: a supervisor must
pass it again for retry or manual compaction. It suppresses both pointer
updates and the completion bell, without changing journaling, listing, output,
trapping, context loading, or model inheritance. Explicit session selection and
`--continue` retain their normal read semantics, including continuation's
fallback to a fresh session, but never update the pointer when automated.
A later non-automated invocation may select the session normally. Automation
is not inferred from stdin, terminal state, or parent-agent environment, and
does not add model-visible guidance.

An exclusive, nonblocking advisory lock on the journal owns a mutable
operation. The descriptor remains open for the operation and the kernel
releases it on exit. Mu does not use PID leases or stale-owner recovery.

### 11.2 Cleanliness and interrupted-tail recovery

A session with a queued prompt is unclean even before materialization.
A latest turn is clean only when its latest accepted assistant state is
complete and all Bash claims have results. Unmatched provider requests,
resume states, and result-less claims make it dirty.

Every Bash process crosses a write-ahead boundary: Mu appends and syncs
`bash_started` before spawning the process or opening its stdin. A claim with no
start was therefore definitely not attempted. A start with no result means the
claim may have executed; a crash can land between the durable start and the
actual spawn, and recovery deliberately accepts that conservative false
positive.

Trapping is invocation control, not a journal event or semantic Bash result.
While a claim is pending, transcript replay shows the ordinary unresolved
claim. If it is later started, the journal retains no historical indication
that an earlier invocation trapped it. A crash before an otherwise ordinary
start is likewise indistinguishable from a trap, but in both cases the claim
was not attempted.

Approval is likewise invocation control, not a journal event. Mu does not
persist proof that a claim was displayed: approval targets the first pending
claim at retry time, including after a crash or an intervening invocation.
Users can retry without approval to inspect the next trap after an interruption.

Retry restores the latest submitted working directory and model selector,
including those of a queued prompt not yet materialized. A later provider
request supersedes the queued selection; explicit `retry -m` takes precedence
over both. Until the first request, an unavailable selector requires an explicit
replacement rather than falling back to the scope default. Before retry, Mu
appends interruption outcomes for unmatched provider requests.
Never-started claims remain pending. A started unresolved readonly claim also
remains pending and may receive another start; higher-risk claims receive a
conservative interrupted result and are never repeated automatically. Pending
claims execute in their original provider order before another provider
request.

Before a new user prompt, Mu instead closes every old pending claim. Started
claims receive interrupted results, while never-started claims receive
`bash_not_attempted` results with reason `superseded`. This recovery is
idempotent.

### 11.3 Semantic context and transcripts

Context projection uses:

- the persisted system prompt;
- the latest committed session checkpoint;
- turn prompts and derived location reminders after that checkpoint;
- accepted assistant items;
- Bash results.

Provider failures and partial native responses remain audit-only.

`mu transcript` is a semantic session transcript, not a dump of the journal.
It includes user prompts, assistant text, paired Bash calls/results, and
derived compaction trigger/result lines. The default transcript also replays
the ordinary synthetic compaction turns, including their prompts and any tool
activity. `--epoch N` limits replay to provider activity in one context epoch.
`final` output omits compaction turns and status lines. All formats omit system
prompts, provider payloads, and journal metadata.
Only open Chat reasoning is displayable, and only in `full`; opaque Responses
and Anthropic reasoning remains omitted. Stored redaction is authoritative.

Transcript output reuses the normal output densities. It loads configuration
permissively and read-only: replay does not create a missing global config,
load environment files, or require providers to pass runtime validation.
Malformed provider structure is discarded so the remaining settings can still
be used. An explicit `--output` selects the density; otherwise replay uses the
configured output, falling back to the bundled `concise` default. It
reconstructs the historical prompt model, working directory, and prior context
usage from the journal and configured model metadata.

### 11.4 Usage accounting

Provider-reported usage is authoritative when available. Context fullness uses
the latest compatible accepted agent response's total, not a sum of every
iteration. Turn input/output figures sum the exchanges in that turn and account
for provider-reported cache reads/writes separately.

Later semantic input adds an estimate to a compatible reported anchor. Only
the current request format for the same API, model id, and effective replay
key can supply that anchor. Otherwise Mu estimates the complete active
projection. Text estimation uses a simple bytes/4 approximation; media has a
bounded nonzero estimate derived from the recorded byte count without reading
attachment objects. Mu does not ship a tokenizer.

### 11.5 Compaction

Setting `compaction.enabled:false` disables every automatic compaction tier.
Manual `mu compact` remains available, and a context-length or request-size error
during an already-running manual compaction can still upgrade it to emergency
mode.

Automatic context management has three triggers:

1. **Soft new-turn threshold.** Before a new turn's first provider request,
   compact when context is strictly above
   `floor(context_window * soft_fraction)`.
2. **Hard tool-result threshold.** After every concurrently issued Bash call
   has reached a result, and before sending those results back to the model,
   compact when context is strictly above the lower of the configured hard
   fraction and configured headroom boundary. A soft interrupt can stop before
   this check; retry then checks the unsent results. Provider fallback checks
   the new candidate's threshold, but same-candidate retries do not recheck it.
3. **Emergency overflow.** A context-length failure or a request-size failure
   that cannot be corrected by omission starts emergency compaction. During
   soft, hard, or manual compaction it upgrades the existing attempt instead.
   A retry resumes recovery at the recorded boundary: a size failure followed
   by a corrective omission is not an emergency upgrade. Overflow in emergency
   mode is fatal, without another automatic attempt.

Soft and hard thresholds require model `context_window` metadata; manual and
emergency compaction do not.

Compaction is an ordinary synthetic turn in the current context. Its request
uses the same model context, native replay, Bash tool, streaming, fallback,
persistence, and retry machinery as any other agent request. Mu asks
for a plain Markdown checkpoint, accepts the final assistant text without
parsing section syntax, and then appends `compaction_applied`. Validation binds
the application to exactly one pending `compaction_started` and a final,
nonempty accepted assistant summary. Mu then assembles and persists the latest
system prompt in `compaction_applied`. The mode, summary, checkpoint,
before-size measurements, source turn, optional continuation turn, elapsed
time, and any emergency elisions therefore derive from that chain rather than
being copied into the application event. The application advances the session
context epoch and projects only that new epoch's system prompt plus:

```xml
<session_checkpoint mode="await_user|continue_turn" epoch="N">
...
</session_checkpoint>
```

Out-of-turn compaction uses `await_user`, then materializes the previously
queued prompt. In-turn compaction uses `continue_turn`; its requested summary
ends with an `Immediate next step` section and the agent loop continues
immediately from the checkpoint. Manual compaction uses `await_user` for a
clean session or a queued prompt, otherwise `continue_turn`. Optional
non-terminal stdin becomes an additional focus instruction.

The displayed and persisted “before” size is the estimated provider input that
triggered compaction; for a soft trigger it therefore includes the queued
prompt. The “after” estimate is the immediate next provider input. Automatic
`await_user` compaction includes the queued prompt because Mu materializes it
immediately, while `continue_turn` measures the checkpoint continuation.

Every provider request uses cache key `<replay-key>:<session-id>:<epoch>`, using
the active model's effective replay key. The compaction
request remains in the old epoch; only a successfully applied checkpoint
advances the epoch. Once a compaction turn is durable, new prompts and another
manual compaction for that session are rejected until `/retry` completes it.
If the final summary was durable but the applied event was not, `/retry`
assembles the then-current system prompt and commits that existing summary
without contacting the provider again.

Epoch-filtered transcripts place a compaction request, its streamed activity,
and its result in `from_epoch`, matching the cache key used for that request.
The checkpoint and subsequent provider activity appear in `to_epoch`.

On entering emergency compaction, Mu durably omits previously seen attachments
using the same boundary as §7.2. The estimated net savings of this emergency
omission count toward hard headroom, including on retry. Media already absent
from the rejected request does not earn credit again. If more space is needed,
the request alone replaces oldest eligible Bash results with
`[Bash output unavailable during emergency compaction.]`. The latest real input
and results with unseen media are protected. Synthetic prompts, location
reminders, checkpoints, and resume messages do not select the protected input.

Only text elisions are request-specific. An emergency recipe records the
occurrence-stable durable call IDs in `emergency_elided_call_ids`, even when
the list is empty. Reconstruction applies the journal's omission boundaries
and these IDs, not a saved message index. Mu never drops newly supplied media
as a further size fallback, even if the emergency request cannot fit.

Compaction requests do not add a provider output-token cap. Mu rejects an empty
summary, but it does not apply a post-compaction soft-limit test. A failed
compaction leaves its ordinary turn and provider records available for
`/retry` and does not advance the epoch. Manual compaction of a session with no
conversation history is inapplicable.

### 11.6 Exit status

Exit status:

- `0`: success, including a clean `mu retry` no-op;
- `1`: general, configuration, or unrecovered provider error;
- `2`: session busy or explicit session not found;
- `3`: Bash command trapped before execution;
- `128 + signal`: forwarded terminating signal, commonly 130 for SIGINT and
  143 for SIGTERM.

Fatal diagnostics, including session-busy and final-mode failures, are written
to stderr. In `final` mode stdout remains empty on failure, except that a
trapped call prints its forced full block and exits 3. Previously streamed
non-final assistant output is not retracted.

Mu cannot pause and resume a partial provider stream. Resume always restarts
from the last completed semantic boundary.

---

## 12. Safety posture

Mu is deliberately unsandboxed. Bash has the invoking user's filesystem,
network, process, and credential access. The terminal transcript and journal
improve visibility and recovery; they do not make execution safe.

Durable safeguards are:

- deterministic pre-start trapping based on the model-declared risk;
- append-only visibility of accepted assistant actions and captured results;
- foreground interruptibility and process-group termination;
- output bounds and exact-value redaction for configured environment values;
- treating external content as untrusted data in the agent prompt.

The agent can misclassify risk, commands can hide effects, and unselected
secrets can enter output. Users must treat Mu as code execution with their own
authority.

### 12.1 Rejected and deferred safety designs

**Interactive approval for every action — rejected.** It would turn Mu into an
approval-driven UI, interrupt composition, and still rely on the model's action
description.

An explicit `retry --approve` invocation is not an interactive approval UI: Mu
still exits at a trap and never waits in-process for user approval.

**Static Bash parsing to discover privileged or destructive commands —
rejected.** Bash permits variables, functions, aliases, sourced files, nested
interpreters, and generated commands. A partial parser would be complex and
would still miss the cases where confidence matters.

**A syscall-triggered seccomp reviewer — deferred, with no implementation
commitment.** It is attractive because review could occur immediately before a
watched effect, but it does not provide a coherent general Bash boundary:

- syscall names do not reliably classify intent, and important effects bypass
  any practical finite trigger list;
- unprivileged filter installation normally requires irreversible
  `no_new_privs`, breaking later setuid/file-capability elevation such as
  `sudo`;
- every descendant inheriting the filter depends on a live notification
  listener, including background and detached descendants that outlive a turn;
- nested Mu processes cannot independently stack notification listeners in the
  simple model;
- a persistent broker adds supervision and recovery, while a privileged broker
  creates a new high-value security boundary.

Approval cannot remove an inherited seccomp filter, and restarting a command
outside the filter after a trigger could repeat earlier side effects. These are
architectural conflicts, not missing edge-case patches.

**Special routing around seccomp limitations — not selected.** Detecting
`sudo`, `setsid`, or delegation textually is incomplete; adding a special Bash
field or fourth "risk" value would mix recoverability classification with
execution routing. A persistent or privileged broker would require a separate
product and threat model before reconsideration.

---
