# Mu configuration

This is the reference for Mu configuration, environment overlays, durable
instructions, custom commands, skills, scope, and precedence. For turn and
management-command invocation, read [the Mu CLI reference](cli.md).

## First steps

Before editing, inspect the active setup instead of guessing:

```bash
mu status --json --include-models --include-commands --include-skills
```

Then read the relevant files from the active scopes:

- Global config directory: `~/.mu`, or `$MU_CONFIG_DIR` when set.
- Project config directory: `<project>/.mu` when the current directory resolves
  to a project.
- Built-ins: the directory containing `mu-doc.md`, normally `/usr/share/mu`;
  portable builds may materialize it in the user cache.

`mu` discovers a project by walking upward from the invoking `pwd` until it
finds `.mu` or `.git`. The walk stops before the user's home directory and
before filesystem root. If no project is found, `mu` uses global scope.

## Precedence

- Config: global `config.jsonc`, then project `.mu/config.jsonc` as a deep
  overlay.
- Environment: process environment, then global `.env`, then project `.mu/.env`.
- Instruction index: built-ins, then global `.mu`, then project `.mu`; later
  scopes shadow earlier skills or commands with the same name.
- Prompt guidance: `<system_preamble>`, then `<runtime>`, then the `<skills>`
  Markdown document, then global and project `<agents_md>` blocks.

Bash runtime metadata overrides the environment overlay: `MU_SESSION_ID` is
always set to the tool-executing agent's session ID, regardless of inherited
or `.env` values. `MU_PARENT_SESSION_ID` is set to the Mu process's inherited
`MU_SESSION_ID`, or explicitly unset when that variable is absent. Mu's own
process environment is unchanged. These IDs do not implicitly select a session
or model. See the [`mu status` reference](cli.md) for lookup.

Use project files for repository-specific behavior. Use global files for the
user's personal defaults. Avoid editing built-ins unless the user is changing
the installed `mu` package or this repository's shipped defaults.

## Config JSONC

`config.jsonc` accepts comments and trailing commas. Turns, `status`, `retry`,
and `compact` create a missing global config with an empty `providers` map
and a commented example. `init`, `new`, `sessions`, `transcript`, `mount`,
`context`, and `cat` do not. Project config from
`mu init` is only an overlay stub. Omitted fields inherit from bundled defaults.
Objects merge recursively across scopes; scalars replace
inherited values. `supported_efforts` replaces the inherited list, while
`redaction.env` combines selectors from bundled defaults, global config, and
project config, removing duplicates.

`mu transcript` is a read-only exception: it does not create a missing global
config or load `.env` files, and provider validation errors do not prevent it
from using settings such as `output`.

Mu ships no active provider. On first use, `mu status` reports the config
path if none is configured. Uncomment the example, replace the model ID, and
set the named key in your environment or the adjacent `.env`. Run `mu status`
again to check selection. Existing configs are never overwritten; if you used
the former keyless OpenCode example, replace it yourself.

Complete shape, with bundled defaults and an illustrative provider/model block:

```jsonc
{
  "output": "concise",            // final | concise | detail | full | jsonl
  "trap": "destructive",          // off | destructive | reversible | all
  "auto_resume": false,           // continue completed responses with no answer or tool calls
  "soft_interrupt": true,         // Ctrl+\\ finishes active work, leaves pending calls, then stops
  "providers": {
    "openai": {
      "endpoint": "https://api.openai.com/v1/responses", // HTTP(S) URL or http+unix URI
      "api_key_env": "OPENAI_API_KEY",                   // empty means no key
      "models": {
        "gpt-5.6-terra": {
          "context_window": 1050000, // compaction and status denominator
          "supported_efforts": ["none", "low", "medium", "high", "xhigh", "max"],
          "replay_key": "openai-gpt-5.6" // optional native-replay group
        }
      }
    }
  },
  "terminal_bell": { "enabled": true, "min_duration_ms": 10000 },
  "compaction": {
    "enabled": true,
    "soft_fraction": 0.80,
    "hard_fraction": 0.90,
    "hard_headroom_tokens": 32000
  },
  "limits": {
    "max_lines": 2000,
    "max_bytes": 51200,
    "max_line_bytes": 10240
  },
  "redaction": {
    "env": ["*_API_KEY", "*_API_TOKEN", "*_AUTH_TOKEN", "*_ACCESS_TOKEN"]
  }
}
```

At least one provider and model are required. Endpoint paths must end in
`/chat/completions`, `/responses`, or `/messages`; the suffix selects the API.
Each effective provider block requires an `endpoint`; `api_key_env` and all model
metadata are optional.
HTTP over a Unix socket uses one endpoint string with the socket path
percent-encoded as the authority:
`http+unix://%2Frun%2Flocal-ai.sock/v1/responses`. This connects to
`/run/local-ai.sock`, requests `/v1/responses` with `Host: localhost`, and
ignores DNS and proxy configuration. Without `context_window`, percentage
reporting and proactive compaction are unavailable. `output` is overridden by
CLI `--output`.
`trap` is the default Bash trapping level for new user and compaction turns.
`destructive` traps only claims declared destructive, `reversible` also traps
reversible claims, `all` traps every Bash claim, and `off` traps none. Declared
risk is model-supplied advisory metadata, not a security boundary.
`auto_resume` preserves normally completed thinking-only or empty responses
without tool calls across all three APIs and continues the same turn with a
derived user `Continue` message. Attempts share the provider retry quota.
Exhaustion advances a floating provider candidate;
a fixed or final candidate leaves the turn incomplete for `/retry`. A normal
new prompt supersedes the pending resume without inserting the derived message.
When disabled, resumable responses are ordinary clean turn endings.
Streams missing their API completion boundary instead fail as transport errors
and retry the request without preserving partial content or adding `Continue`.
Malformed terminal payloads are protocol failures. Explicitly incomplete
responses and unknown finish reasons fail without automatic continuation,
retry, or fallback, regardless of `auto_resume`.
Set `compaction.enabled` to `false` to disable automatic soft-threshold,
hard-threshold, and emergency-overflow compaction. This does not disable
attachment omission or explicit `mu compact`.
Automatic threshold compaction requires a model `context_window` and runs only
when context tokens are strictly greater than the applicable threshold. Manual
and emergency compaction do not require that metadata. Before a new turn's first
provider request, `compaction.soft_fraction` sets the graceful threshold to
`floor(context_window * soft_fraction)`. The submitted prompt is queued while
Mu generates that out-of-turn checkpoint, then materialized afterward. After
all concurrent Bash calls finish and before their results are sent back, the
hard threshold is the lower of `floor(context_window * hard_fraction)` and
`context_window.saturating_sub(hard_headroom_tokens)`. If the provider changes
before it accepts the results, Mu checks the new candidate's threshold.
Both fractions must be greater than zero and at most one.

Compaction asks the active model to summarize the exact current context as a
normal persisted agent turn, then replaces the model-facing history with the
system prompt and a session checkpoint. Each successful checkpoint increments
the session context epoch; provider cache keys have the form
`<replay-key>:<session-id>:<epoch>`, using the active model's effective replay key
(configured `replay_key`, or `provider/model` when omitted).

On a request-size error outside emergency mode, Mu first omits images and
audio already seen in a successful request in this epoch. If anything was
omitted, Mu retries immediately without rerunning Bash. Omission persists
across retries and model switches; the original objects remain available.

A context-length error or uncorrected request-size error triggers emergency
compaction when enabled, or upgrades an ongoing compaction, including a manual
one. Emergency compaction omits previously seen media and counts only the
new savings toward `hard_headroom_tokens`. If needed, that request also
replaces the oldest eligible Bash outputs with placeholders. It protects the
latest real input and any results containing unseen media. Another overflow
during emergency compaction is fatal. Compaction requests do not add a provider
output-token cap; `hard_headroom_tokens` must be greater than zero.

Context accounting uses the latest compatible provider-reported usage and
estimates only later messages. Compatibility requires the same API and model
id, a compatible effective `replay_key`, and the same native replay selection
as the historical request. A reported total is used only when the accepted
assistant output is fully represented in replay; otherwise Mu anchors at the
reported input and estimates retained output and later messages. With no
compatible report, Mu estimates the full context. Estimated percentages have a
`~` prefix.

The limits bound the model-visible preview of bash output by lines, total bytes,
and bytes per line. The bell sounds only for turns lasting at least
`min_duration_ms`.

### Grouping models under one provider

Use a terminal `[label]` on provider block keys when one provider serves models
through different endpoints:

```jsonc
"providers": {
  "relay": {
    "endpoint": "https://relay.example/v1/responses",
    "api_key_env": "RELAY_KEY",
    "models": { "gpt-a": {}, "gpt-b": {} }
  },
  "relay[chat]": {
    "endpoint": "https://relay.example/v1/chat/completions",
    "api_key_env": "RELAY_KEY",
    "models": { "deepseek": {} }
  }
}
```

Select `relay/deepseek`, not `relay[chat]/deepseek`. Labels name config blocks
only; the URL still selects the API. A bare `relay` block is optional and
behaves like any labeled block. To use the same key on two routes, specify the
same environment variable name in both. If a block has no `api_key_env` after
overlays, or sets it to `""`, that route sends no key.

Project config overrides the **literal** block key. For example,
`"providers": { "relay[chat]": { "endpoint": "https://new.example/v1/chat/completions" } }`
changes only the chat route, retaining its models **and credential**. Clear or
replace the key when redirecting to a host that should not receive it. A model
can appear in only one effective block per public provider. The first block
with models establishes the provider's position; models from later blocks
are appended in order.

A literal provider ID formerly named `relay[chat]` now selects as `relay`;
existing journal entries are not renamed.

### Model selection

Model references use `provider/model[:effort][@service_tier]` for a fixed
provider or `model[:effort][@service_tier]` for ordered provider fallback.
Parentheses are reserved in selectors, provider IDs, model IDs and effort
names. A bare model includes every provider defining that model id; a session
remembers its position per model. A fresh session inherits the selector, not
the previous session's provider position. Fixed selections do not move it.
Provider and model object order controls the default model, fallback, status,
and completion order, with project entries before inherited global entries.
Effort strings are provider-defined; `supported_efforts` is
only an ordered status/completion hint. Model ids cannot contain `:` because it
separates the effort suffix. The optional final `@service_tier` suffix is
passed through verbatim. `@` is reserved in model IDs and effort strings.
This per-reference preference adds no
configuration field or default and does not change context metadata, effective
`replay_key`, floating provider position, or cache-epoch identity; see [the CLI
reference](cli.md) for examples.

`replay_key` is a non-empty, non-secret compatibility label, defaulting to
`provider/model`. All adapters share native state only within the same API and
effective key. Sharing a key allows signed or opaque reasoning to be sent
across models and endpoints; use it only for compatible targets. A different
API or key uses semantic history without modifying the session journal.
Mu resolves both sides of this comparison from the current configuration,
so changing the grouping also affects replay of earlier responses.

## Environment

Use `.env` for secrets and host-specific values. Mu parses it as data, never as
shell code:

```text
("export" whitespace)? NAME "=" VALUE
NAME  = [A-Za-z_][A-Za-z0-9_]*
VALUE = bare [A-Za-z0-9_./:@%+,=-]*, single-quoted, or double-quoted
```

Blank lines and full-line comments are accepted; assignments cannot be
indented or contain spacing around `=`, inline comments, or trailing syntax.
Single quotes are literal. Double quotes allow only `\"`, `\\`, `\$`, and
escaped backticks; expansion, concatenated quoting, multiline values, and other
shell syntax are rejected. LF/CRLF and a final line without newline are valid.
Invalid UTF-8, NUL, and lone carriage returns are rejected. Each file is applied
atomically and its last duplicate wins.

The effective environment is passed to bash and used for API keys and skill
requirements. Values named by `api_key_env` or `redaction.env` are redacted
before bash output is stored or shown to the model. Redaction selectors are
case-sensitive exact names or one leading `*` plus a non-empty suffix. Selectors
accumulate across bundled defaults, global config, and project config; `[]`
adds nothing and does not disable inherited selectors. Empty selected values
are ignored.

## AGENTS.md

`AGENTS.md` is durable guidance appended to the system prompt. Global
`AGENTS.md` in the global config directory (`$MU_CONFIG_DIR` or `~/.mu`) loads
first. Project `.mu/AGENTS.md` loads after it and should hold repository-specific
conventions, verification commands, review rules, and other guidance that
should apply on every turn in that project.

Keep `AGENTS.md` short. Put reusable task workflows in skills instead.

The CLI flag `--no-context` omits both AGENTS.md blocks and all skill guidance
when a system prompt is assembled, retaining the system preamble and runtime.
It applies only to assembly during that invocation (session creation or
successful compaction), not to an existing epoch's persisted prompt. It is not
a config or session setting; later assembly without the flag restores normal
injection. Configuration, environment loading, and custom commands are unchanged.

## Custom commands

A custom command is a regular instruction file whose first line contains a
common `mu` shebang:

```markdown
#!/usr/bin/env -S mu --model openai/gpt-5:high
Summarize the current checkout and suggest the next release note.
```

The shebang accepts optional `--automated` and `-m|--model <model-ref>` arguments
as separate tokens in either order, each at most once; other arguments and
`--model=value` are rejected on invocation. `--automated` preserves
`current-session` and suppresses the completion bell for that invocation, with
no change to model inheritance, output, trapping, or context loading. Either
the CLI or shebang can enable it; it is not a persistent session setting. Use
`env -S` with arguments. Commands are discovered by their exact relative `.mu`
path, including an extension when present. A file may be both a command and a
skill; command execution strips the shebang and skill frontmatter. Executable
permission does not affect discovery, but a suffixless executable file is the
recommended convention because it can also be run directly:

```sh
chmod +x .mu/review
mu review
./.mu/review
```

See [the Mu CLI reference](cli.md) for invocation, argument precedence, prompt
input, and `mu cat`.

## Skills

A skill is a regular instruction file with optional `mu` shebang followed by
YAML-style frontmatter. The parser supports single-line `name`, `description`,
`requires_env`, and `requires_commands` scalars; it is not general YAML.

Prefer a flat file when the skill consists only of instructions:

```text
.mu/my-skill.md
```

```markdown
---
name: my-skill
description: Use when the user asks for a focused workflow.
requires_env: API_TOKEN, ORG_ID
requires_commands: gh, jq
---

Workflow instructions.
```

Use `requires_env` when a skill only works with specific environment variables,
and `requires_commands` when it needs CLIs on `PATH`. Each key is optional and
comma-separated; every listed env var must be non-empty and every listed command
must be an executable regular file on the effective `PATH`. Environment names
use shell identifier syntax; command names allow ASCII letters, digits, `_`,
`-`, and `.`, but no `/`. Requirements are AND-only and gate only the skill
role: a command in the same file remains callable. An inactive higher-scope
skill does not shadow an active lower-scope skill.

Use the folder form when the skill bundles supporting scripts, references,
examples, or assets, or when external Open Skills compatibility is an explicit
goal. Do not create a directory merely to hold one `SKILL.md`:

```text
.mu/my-skill/SKILL.md
```

The skill name must match the flat file stem or the parent directory of
`SKILL.md`. It is 1-64 bytes, starts with a lowercase ASCII letter or digit, and
otherwise allows those characters plus `_` and `-`. Description is 1-256 bytes
and should say what the skill does and when it triggers.

Mu injects only active skill name, description, and absolute path. Before
responding, the agent scans that list and must read a named or even partially
relevant skill in full. Loading is context acquisition, not mandatory
obedience; the agent decides whether its instructions apply. Relative paths in
a skill resolve from the skill file's directory.

Discovery scans built-in, global, then project roots; later active entries
shadow the same skill name or command path. Each root scans its direct regular
files plus direct `folder/SKILL.md` files; supporting files below skill folders
are not indexed. Names are ASCII alphanumeric plus `_`, `-`, and `.`, cannot
start with `.` or `-`, and symlinks are not followed. `AGENTS.md` is excluded
because Mu loads it separately.

In skill examples, pass multiline or escaping-sensitive command input through
the Bash tool's `stdin` argument. Keep it out of the command string and omit
`stdin` when the command needs no input.

## Project initialization

`mu init` creates a minimal project scope:

- `.mu/`
- `.mu/config.jsonc`
- `.mu/.gitignore`

It intentionally does not create `.env`, `AGENTS.md`, `sessions/`, or
`objects/`; runtime state appears only when Mu needs it. By default it refuses
to create a nested `mu` project inside another discovered project; use
`--force` only when the user explicitly wants a nested project.

## Verification

After editing `mu` setup, prefer cheap structured checks:

```bash
mu status --json --include-models --include-commands --include-skills
mu context
mu cat <prompt-file-or-command>
```
