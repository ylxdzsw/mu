# Mu CLI

Mu runs one agent turn per invocation. It reads a prompt, streams or prints the
selected output, persists completed state, and exits. Run `mu --help` or
`mu <subcommand> --help` for generated option help. `mu --version` (or `-V`)
prints the installed version.

## Run a turn

```text
mu [-s <session-id> | -c] [-m <model>] [-a <file> ...]
   [-o final|concise|detail|full|jsonl] [--no-context] [--automated]
mu [turn options] <prompt-file-or-command>
```

With no positional file or command, Mu reads the complete prompt from stdin.
`-a|--attach` is repeatable and accepts PNG, JPEG, WebP, GIF, WAV, and MP3
files. Mu checks the filename extension, format signature, and basic image
framing, but does not decode or convert the file. Mu imposes no size limit
on these files, but provider limits still apply. Audio requires a Chat
Completions or Responses endpoint and a model that supports audio input.

Inside a live Bash tool call, `load_media < FILE` or `producer | load_media`
attaches one image or recording to the result. It accepts the same formats as
`-a`, with a default limit of 2 MiB per item and up to eight items per Bash
call. Crop, resize, or compress large images and trim long recordings. For
example, to convert the first ten seconds of a clip to mono WAV:

```sh
ffmpeg -v error -i clip.m4a -t 10 -ac 1 -ar 16000 -f wav - | load_media
```

`load_media` success means Mu staged the attachment, not that the model
received it. If the provider rejects the request as too large (HTTP 413), Mu
can omit attachments already sent in a successful request in this epoch and
retry before attempting emergency compaction. This works even with automatic
compaction disabled. New attachments, including all results of a parallel
Bash batch, are not dropped to fit a size limit. If Anthropic Messages or a
recognized provider error rejects audio, Mu can retry without the audio.
Neither retry reruns Bash.

Omission leaves the original bytes in Mu's object store. Switching models
does not restore omitted media. On a model that supports the format, the
agent can follow the omission notice to reload an item with `load_media`.

`--automated` leaves the scope's `current-session` pointer untouched and
suppresses the completion bell. Sessions are still journaled and listed normally.
Session selection and model inheritance are unchanged: `-s` still attaches to
that session, and `-c` still follows the current pointer, but even a replacement
session does not update it. Use an explicit model for predictable automation.
Output density, trapping, and context loading are unchanged.

Automation is invocation-local, not a session property or a model instruction.
Pass `--automated` again when retrying or compacting automated work. A later
normal invocation can select the same session as usual. Piped input and
non-terminal execution do not implicitly enable automation.

Session and model selection:

- No `-s` or `-c`: create a fresh session.
- `-s|--session <id>`: run in that session in the active scope.
- `-c|--continue`: continue the active scope's last selected session.
- `-m|--model provider/model[:effort][@service_tier]`: use a fixed provider.
- `-m|--model model[:effort][@service_tier]`: use ordered provider fallback.
- `--trap off|destructive|reversible|all`: set the turn's Bash trap level.

Parentheses are not valid in model selectors. A prompt showing `(beta)/model`
means that the floating selector `model` is currently using `beta`. Use
`-m beta/model` to pin it there, or `-m model` to keep fallback enabled.

The optional final `@service_tier` suffix sets `service_tier` verbatim on Chat
Completions, Responses, and Messages. Without a suffix Mu omits the field.
`@` is reserved in model IDs and effort strings. Tier names are provider-defined;
zsh and Fish suggest common names after `@` but do not restrict the choice.

For example, `/model openai/gpt-6.3-astra:high@fast` sends `"fast"`;
`mu -m openai/gpt-6.3-astra:high@default` sends `"default"`. Use `@default`,
not `@standard`, for OpenAI standard processing. Anthropic Messages supports
`@standard_only`. Providers may charge more, serve a different tier, or reject
an unsupported value. Mu does not rewrite or remove tiers on retry or fallback.

Continuation, retry, and compaction retain the suffix, and a fresh session may
inherit it through `current-session`. To clear a saved tier, select the model
again with `-m` and no suffix.

The normal interactive `detail`/`full` turn summary shows reported tiers,
including mixed or unknown tiers, and an explicit requested preference.
`final` output remains only the assistant answer.

`--no-context` skips skills (including built-ins and their loading guidance)
and global/project `AGENTS.md` when assembling a system prompt. The system
preamble and `<runtime>` remain. It applies only at session creation or a
successful compaction during this invocation; it does not force compaction or
change an existing epoch's prompt. The resulting prompt persists until the
next compaction, where omitting the flag restores normal injection.
Compaction itself uses the old prompt, and existing conversation/checkpoint
content is not scrubbed. Configuration, `.env`, tools, location reminders, and
explicit prompt/custom-command loading are unchanged.

An explicit `-o|--output` overrides `config.jsonc`:

- `final`: print only the final assistant message after the turn completes.
- `concise`: assistant text plus compact tool activity.
- `detail`: the normal human transcript.
- `full`: complete reasoning and tool details.
- `jsonl`: structured events for live integrations and transcript replay.

`final` is intended for supervisors and scripts. On success, stdout contains
only the final assistant message. Fatal diagnostics, including unrecovered
errors and session-busy errors, go to stderr in every output mode. A trapped
Bash call is the exception: Mu prints its complete command and stdin to stdout
and exits with status 3. Non-final assistant text already streamed before a
failure remains visible.

An explicit refusal reported by a provider is a dedicated failure, detected
from provider refusal signals rather than textual phrase matching. It is not
automatically retried or sent to a fallback provider. Mu records available
native refusal details and usage without accepting assistant content or
executing tools, exits 1 with a stderr diagnostic, and leaves the turn
recoverable by a manual `mu retry`.
Refusal-like prose without a provider refusal signal remains ordinary output;
Mu does not guess from phrases such as "I can't".

An explicitly incomplete response (such as an output token limit) or an
unknown finish reason also fails with exit 1, without automatic retry, fallback,
or tool execution. `final` leaves stdout empty. Previously streamed text in
other modes remains visible but is not accepted as history. Use `mu retry`
to try again, optionally with a different model.

When invoking Mu through an agent's Bash tool, pass multiline or
escaping-sensitive prompt text through the tool's `stdin` field:

```ts
bash({
  title: "Run a focused Mu turn",
  risk: "readonly",
  command: "mu --output final",
  cwd: "/work/project",
  timeout: 600,
  stdin: "Review the current changes and report correctness issues."
})
```

## JSONL events

`mu`, `mu retry`, `mu compact`, and `mu transcript` accept `-o jsonl`. Each
stdout line is one complete UTF-8 JSON object with one event key, flushed
immediately, even on a terminal. Read stdout while Mu runs. Allow long lines:
the complete Bash command and stdin are included and may contain secrets.

```sh
printf '%s' 'Check the build' | mu -o jsonl | jq --unbuffered -c .
mu transcript -o jsonl | jq -r '.bash.command // empty'
```

Example live stream (optional accounting fields omitted):

```jsonl
{"user":{"text":"Check the build","cwd":"/work","model":"test/model","internal":false}}
{"assistant":"I'll check"}
{"assistant":" the build."}
{"preparing":{}}
{"preparing":{"title":"Check build","risk":"readonly"}}
{"response":{"status":"accepted","finish":"tool_calls"}}
{"bash":{"command":"cargo check","title":"Check build","risk":"readonly"}}
{"output":"Finished dev profile\n"}
{"exit":{"code":0,"elapsed_ms":832}}
{"assistant":"The build succeeds."}
{"response":{"status":"accepted","finish":"stop"}}
{"done":{"status":"success"}}
```

- `user` starts a prompt. `internal: true` identifies a compaction prompt.
  A retry can continue an existing turn without another `user`.
- Append `assistant`, `reasoning` (displayable text only), and `output`
  strings without adding separators. Fragment boundaries carry no meaning.
  `thinking` indicates reasoning activity, including opaque reasoning.
- `preparing` replaces a single provisional tool display. Show a spinner for
  `{}`, then the risk-colored title when both fields are complete. Neither
  means execution has started. `{"cancelled":"bash"}` removes the preview.
- `response` closes a provider attempt. Keep the streamed assistant content
  for `accepted` (`finish`: `tool_calls`, `resume`, or `stop`); discard it for
  `discarded`. A tool preview can remain visible across acceptance.
- `bash` replaces any preview with the complete accepted arguments. Calls
  are presented in order, even when executed concurrently. Later calls and
  replay may skip both previews. Combined, redacted `output` is followed by
  `exit` (including nonzero codes) or `failure` (error or unavailable result).
- `user`, `exit`, and `failure` include `attachments` when the prompt or Bash
  result contains media. Each entry has `filename`, `media_type`, `bytes`
  (byte count), and `object` (the full lowercase SHA-256 hash). Read the
  original bytes from `<scope>/objects/<object>`; they are not embedded in
  JSONL. The array preserves order and duplicates, even if a later provider
  request omits the media.
- `trap` replaces any preview with the complete blocked arguments, effective
  cwd, trap level and number of later pending calls. The call did not start.
- `notice`, `retry`, and `compaction` (`started` or `applied`) report progress.
- `done.status` is `success`, `trapped`, `soft_interrupted`, `interrupted`,
  or `failed`. Accounting fields are optional; durations are milliseconds.
  Check the process exit status too. Early errors can produce only stderr,
  and abrupt termination can leave an unterminated final line. Ignore unknown
  events and fields.

Replay uses the same protocol, not a recording of stdout. It emits accepted
content, stored bounded Bash results and `done` for completed user turns.
It does not recreate provisional updates, rejected attempts or original chunk
boundaries. An unresolved historical command has an incomplete result.

## Patch editing

Inside Bash tool calls, `apply_patch` accepts one structured patch as an
argument or through stdin. It preflights the complete patch before applying
changes.

If a patch exceeds 8 KiB of UTF-8 text and cannot find expected source lines
or a context locator, its error includes a reminder to re-read the relevant
file sections and retry as smaller, focused patches. No changes from that
patch were applied. The reminder is advice, not a size limit; other failures
and successful patches do not trigger it. Separate patch calls have separate
preflight boundaries, so keep logically coupled changes together where needed.

## Prompt files and custom commands

A positional name first resolves to a discovered custom command in the active
project, global, or built-in instruction index. If no command matches, it is a
prompt file relative to the invoking directory. Absolute paths and paths
starting with `./` or `../` always select an explicit prompt file. Built-in
subcommand names win exact collisions.

A prompt file may start with a Mu shebang:

```markdown
#!/usr/bin/env -S mu --model openai/gpt-5:high
Summarize the current checkout.
```

The shebang accepts optional `--automated` and `-m|--model <model-ref>` arguments
as separate tokens, in either order. Each option may appear once; other
arguments and `--model=value` are rejected. An invocation model overrides the
shebang; the shebang otherwise overrides the attached session or configured
default. It does not change configuration, but becomes the session's latest
recorded model when the prompt is queued, before provider setup.

Automation is enabled when either the CLI or shebang requests it. For example,
`#!/usr/bin/env -S mu --automated --model openai/gpt-5:high` preserves the
`current-session` pointer whether invoked as a command, an explicit prompt file,
or an executable.

Mu strips the shebang and optional skill frontmatter from discovered commands.
Explicit prompt files strip only the leading shebang, retaining frontmatter.
File-backed turns do not read terminal stdin. Non-terminal stdin, when
non-empty, is appended verbatim after `\n---\n\n` as a custom instruction.

```sh
mu review
printf 'Focus on authentication.' | mu review
```

Executable permission does not affect discovery. Suffixless executable command
files are recommended so they can also be invoked directly through their
shebang, such as `./.mu/review`. In zsh and Fish prompt mode, a discovered
command is invoked by its exact relative path, such as `/review` (or
`/review.md` when that is the filename).

## Management commands

### `mu init [--path <dir>] [--force]`

Create minimal project metadata. It defaults to the current directory and
refuses a nested Mu project unless `--force` is explicit.

### `mu new [--no-context]`

Create a model-free session and print its id. It does not select that session
as `current-session`.

### `mu sessions [--limit <count>] [--json]`

Examine the N most recently modified session journals in the active scope,
then list supported sessions in descending journal activity-time order. The
default limit is 20; `--limit 0` examines none. Displayed timestamps and other
session details come from journal events, not filesystem modification times.

`--json` prints an array in the same order, with `id`, `title`, `last_model`,
and `updated_at` (UTC) for each session. Missing titles and models are `null`.
The zsh and Fish plugins use `mu sessions --json --limit 10` for `/load` Tab
completion. Only session IDs are completed; titles and local activity times
are displayed as descriptions.

Selected journals written in an unsupported version are skipped with a warning;
incompletely initialized journals are also skipped. Neither is backfilled from
older files, so fewer than N sessions may be shown. Warnings and corruption
checks apply only to selected journals.

### `mu transcript [-s <id>] [-o <format>] [--epoch <n>]`

Replay a persisted session without contacting a provider, defaulting to the
last selected session and configured output density. Configuration is loaded
read-only and permissively: replay does not create a missing global config,
load environment files, or require providers to pass runtime validation. With
no config files, the bundled `concise` default applies.
The default replay includes synthetic compaction turns and their derived
trigger/result lines; `final` omits those internals. `--epoch` limits replay to
activity sent under one context-epoch cache key. A compaction request and its
result remain in the old epoch; its checkpoint and continuation use the new
epoch.

### `mu status [selection options] [--json] [--include-*]`

Inspect resolved session, model, context, scope, and output state.
`--include-git`, `--include-session-details`, `--include-models`,
`--include-commands`, and `--include-skills` add their corresponding data.
Status also reports the registered mounts for the selected session, in both
text and JSON output. Plain `mu status` also lists the scope's current-session
mounts if any, labeled with their owning session ID. This does not change its
fresh-turn preview or contact the mounted executors.

`model.canonical` is a reusable `-m` selector; `model.provider_id` is the
resolved provider. `model.display` is for presentation only. `clean` is false
when a prompt is still queued, even before the first provider request.
The model object includes its selected `processing` preference (tier string
or null). `--include-session-details` also reports
`last_provider_tier` for the latest completed exchange: its canonical `model`,
`requested` service tier, and provider-reported `actual` tier. A null actual
tier means unknown; a null requested tier means upstream default. This record
describes the historical exchange, not an invocation model override.

Every Bash tool call receives `MU_SESSION_ID`, identifying the agent session
executing the tool, not the scope's `current-session`. Mu overrides inherited
and `.env` values for the Bash child; nested agents supply their own ID to
their tools. The variable does not implicitly select a session or model.

From the calling agent's scope, inspect its running session:

```bash
mu status -s "$MU_SESSION_ID" --json
```

For a subagent's Bash calls, `MU_PARENT_SESSION_ID` identifies its calling
agent; root invocations explicitly unset it. If the parent journal exists in
the active scope, the subagent's runtime prompt suggests reading it with
`mu transcript -s "$MU_PARENT_SESSION_ID" -o concise`. No parent ID or absolute
journal path is embedded in the prompt, and other scopes are not searched.

An inherited `MU_PARENT_SESSION_ID` blocks ordinary turns, retry, and
compaction, enforcing one level of delegation. Non-agent management commands
remain available. Parentage is invocation-local: resuming a former subagent
directly from a normal shell does not restore its parent environment, although
its saved runtime hint may remain until compaction.

### `mu mount [-s SESSION] [ID -- PROGRAM [ARG...]]`

With no mount arguments, list the mounts registered for the session. Outside a
live Bash call, `-s|--session` selects a session; otherwise `current-session` is
used. Inside a Bash call, Mu uses the calling session, and an explicit session
must match it. Register an executor with `mu mount ID -- PROGRAM [ARG...]`.
IDs contain only ASCII letters, digits, `.`, `_`, and `-`.
Registrations made inside a Bash call are staged for that call and committed
when it completes. A listing in the same call includes staged registrations;
use the mount from a later Bash call.

The registration stores a local argv prefix and the canonical local working
directory. `PROGRAM` is resolved through `PATH`, or relative to that directory
when it contains `/`. Re-registering an identical binding is a no-op; a
different binding for an existing ID is rejected, and there is no removal
operation. The registered command is visible in mount listings and status, so
do not put credentials in its arguments.

In a Bash tool call, set `cwd` to `ID:path` to use that mount. Mu splits at the
first colon and passes the rest of the path unchanged as the wrapper's
penultimate argument; the command script is its final argument. `ID:` passes an
empty path for the executor's default directory. The tool's `stdin`
is forwarded literally to the wrapper. Mu does not run the mounted command
through local Bash; the executor interprets the command. An unknown mount is an
error, never a fallback to local execution. To name a literal local directory
like `deck:logs`, use `./deck:logs`.

Mounts are durable per session across restarts, retries, and compaction. A new
session, including a subagent session, starts without its parent's mounts; pass
the target and wrapper registration recipe if a child needs one. Mount
inventories are not injected into the system prompt or compaction checkpoint.
Use `mu mount` or `mu status` to inspect the live registry; neither probes
whether an executor is online.

### `mu context [--export | --no-context]`

Without `--export`, print the assembled system prompt Mu would use.
`--export` emits user `AGENTS.md`, non-built-in skills, environment-file
guidance, and a pointer to `mu-doc` for a foreign agent. It never contacts a
provider.

`--no-context` previews only the system preamble and runtime. It cannot be
combined with `--export`.

### `mu cat [<prompt-file-or-command>]`

Preview the exact resolved user prompt without contacting a provider or
creating session state. With no target, stdin is the prompt. Interactive output
includes provenance and rendered Markdown; redirected output is the exact
composed prompt.

### `mu retry [selection options] [-o <format>] [--approve] [--trap <level>] [--no-context] [--automated]`

Resume an interrupted turn, defaulting to `current-session`. A queued prompt
remembers its model selection even if provider setup failed. If that selector
is no longer configured, use `-m` to replace it. Retry normalizes the
interrupted provider tail, restores the submitted working directory, resumes
never-started Bash calls, and may retry unresolved readonly attempts before
continuing without a new user prompt. Started higher-risk calls are not
repeated. A clean session is a no-op.
Without `--trap`, retry reuses the persisted turn policy. An explicit value
overrides it only for this invocation.

`--approve` authorizes only the first pending Bash command after interruption
recovery: following a normal trap, the command just displayed. It bypasses that
claim's trap check without changing the stored or effective trap level, then
continues the turn normally. Later pending commands and newly generated commands
still obey the effective level. For example, `mu retry --approve --trap all`
executes the approved command and stops before any subsequent valid command.
Approval does not shift to another command if `--trap` changes which risks match.
It does not bypass validation or rerun started higher-risk commands.

Approval expires with the invocation, including if interrupted before execution.
If no command remains pending after recovery, `--approve` fails with exit 1 and
`no pending Bash command to approve`, without contacting a provider. Mu does not
record whether a pending command was displayed; after a crash or intervening
invocation it approves the current first pending command. Retry without approval
to inspect the next trap. Each trap displays only its blocked command in full,
counts later pending commands, and states that approval covers only this command.

In zsh and Fish prompt mode, `/approve` is shorthand for `mu retry --approve`
with the attached session and existing shell model/trap overrides. It requires
an attached session, accepts no arguments, and changes no shell overrides.

`--no-context` affects only a new system prompt assembled when this invocation
successfully applies compaction, including recovery of an already saved summary.

### `mu compact [-s <id>] [-o <format>] [--trap <level>] [--no-context] [--automated]`

Force compaction for a session, defaulting to `current-session` and the
configured output density. `--output` overrides configuration. Non-terminal
stdin is an optional custom focus instruction.
`--no-context` omits skills and `AGENTS.md` from the new epoch's system prompt,
not from the compaction request itself.

Compaction itself is a persisted synthetic agent turn. If it is interrupted,
that session rejects new prompts and another `mu compact`; use `mu retry` to
finish the pending epoch transition.

Mu reads only version 5 session journals and does not migrate older ones.
An explicitly selected session, or a management command that requires
`current-session`, fails when that journal uses an unsupported version. A
normal unselected turn can ignore an incompatible `current-session`, warn,
and create a new session; `--continue` uses the same fallback because it
does not name a specific journal.

Turn options must not precede a management subcommand.
