---
name: mu-history
description: Search earlier conversations, recover details missing after compaction, and debug subagent activity using Mu session transcripts.
---

# Mu history

Use `mu transcript -o jsonl` rather than parsing journal files. Replay is
read-only, contacts no provider, and includes history before compaction.
Search for the missing detail first; don't reload the whole session.

## Choose a session

Run in the session's original project or global scope. Always pass `-s`:
the last selected session may belong to another agent.

- This conversation: `-s "$MU_SESSION_ID"`.
- From a subagent, its caller: `-s "$MU_PARENT_SESSION_ID"` when set.
- A child or previous session: use its recorded ID. If unknown, check
  `mu sessions --json --limit 20` for a matching title and time, then verify
  the opening prompt before relying on it.

## Find and read a passage

Start with recent user requests, excluding synthetic compaction prompts:

```bash
mu transcript -s "$MU_SESSION_ID" -o jsonl |
  jq -r 'select(.user.internal == false) | [input_line_number, .user.text[:160]] | @tsv' |
  tail -20
```

Search both sides of the conversation for a distinctive phrase:

```bash
mu transcript -s "$MU_SESSION_ID" -o jsonl |
  jq -r --arg q 'cache key' '
    (.user.text // .assistant // empty) as $text
    | select($text | test($q; "i"))
    | [input_line_number, keys[0], $text[:200]] | @tsv' |
  tail -20
```

Read the matching lines in full, adjusting the range around the hit:

```bash
mu transcript -s "$MU_SESSION_ID" -o jsonl |
  sed -n '40,44p' | jq -r '.user.text // .assistant // empty'
```

Line numbers refer to this replay, not journal IDs. If narrowing to one
epoch, use the same `--epoch N` for search and retrieval. The compaction
summary belongs to the old epoch; continuation starts in the new one.
Prefer the user's own words over summaries. Check for later changes rather
than treating old instructions as a new request.

## Inspect tool activity

Substitute the child's ID to debug a delegation. List call titles, nonzero
exits and failures without dumping commands or stdin, which can contain secrets:

```bash
mu transcript -s "$MU_SESSION_ID" -o jsonl |
  jq -r 'select(.bash or .failure or (.exit and .exit.code != 0))
    | [input_line_number, .bash.title // .failure.outcome // .exit.code] | @tsv' |
  tail -30
```

Inspect the relevant range as above, selecting `.bash.command` or `.output`
as needed. Stored output is bounded. An `incomplete` result can be a call
that's still running, including the transcript query itself.

For media, inspect `.user.attachments`, `.exit.attachments` or
`.failure.attachments`. In the same scope, use `load_media < "$MU_OBJECTS_DIR/<object>"`
with the selected entry's `object` hash. See [CLI reference](cli.md) for the
full event format and media limits.
