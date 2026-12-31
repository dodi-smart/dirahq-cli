---
title: Harness sources and hook ingestion
version: 7
origin: session
verified: false
confidence: high
date: 2026-12-31
paths:
  - cli/sources/src/**
  - cli/dira/src/init.rs
  - cli/dira/src/headless.rs
  - cli/dira/src/autostart.rs
  - cli/dirad/src/spool.rs
  - cli/dirad/src/http.rs
  - contract/src/lib.rs
decisions: [D-0001, DIRASH-0047, DIRASH-0049, DIRASH-0083, DIRASH-0102, DIRASH-0103]
---

## Overview

How AI coding harnesses report to dira: each harness pushes lifecycle hooks
(`dira hook <id>` over the stdin→socket shim, or HTTP `POST /hooks/{id}`), and
a per-harness source in `cli/sources` normalizes the payload into the shared
`EventKind` vocabulary. No log tailing; the daemon stamps arrival timestamps.

## Behavior

- Supported sources: claude (default), codex, gemini, cursor, opencode
  (HTTP plugin), grok (grok-build), generic (harness-neutral JSON). `Manual`
  is a pseudo-harness for `dira start`, outside the sources crate.
- In a headless run (`DIRA_HEADLESS` truthy, or `GITHUB_ACTIONS=true` with
  `DIRA_HEADLESS` unset) the `dira hook` shim withholds every hook that
  normalizes to a human signal and forwards the rest. A CI agent's prompt
  therefore opens no human-engaged interval, while its session, agent
  wall-clock, tools and tokens are captured as before (`prompts` reads 0).
  The capture probe never withholds. See DIRASH-0047.
- A hook is stored or spooled, never dropped (DIRASH-0049).
  - The shim normalizes each hook once and sends the normalized record
    (`Request::IngestRecord`, the spool's `Record` format) with its
    `observed_at`. The raw payload never crosses the pipe. Live and spooled
    hooks reach the writer through one path (`control::admit_and_enqueue` →
    `spool::enqueue`), which is also where capture-probe admission lives. An
    older daemon that answers `unknown variant` gets the record spooled
    instead. The legacy `IngestHook` (raw payload) is still accepted from
    older shims.
  - A delivery that fails (daemon down, busy, or timed out) is normalized in
    the shim and written to `spool/` beside the database, one file per event.
    The raw payload never touches disk.
  - When nothing is listening, the shim asks the supervisor (logon task,
    launchd, systemd --user) to start the daemon, or spawns it bare where
    there is none, through `spawn_background`, so the daemon never holds the
    pipe the harness reads the hook's stdout from. At most once per 30 s, never elevated, never in a debug
    build.
  - The daemon spills to the same spool when its ingest queue is full, and
    replays the spool at startup, the moment it spills, every 2 s while records
    remain and on a 5-minute backstop, while the queue has room,
    keeping each event's original time. Over 100,000 records the oldest go,
    and are counted as dropped.
- The HTTP route needs the daemon's bearer token and refuses a cross-origin
  `Origin`. OpenCode's plugin holds that token, so `dira init opencode` makes
  it when the daemon never ran (`Store::bearer`); both read the same one.
- Alias spelling lives ONLY in `canonical_harness_id()`. `dira init` and hook
  dispatch both resolve through it, so accepted spellings can never drift.
- A source returns `None` for unknown events or malformed payloads; the daemon
  acks silently so a harness never retries. This is also the cross-harness
  defense: grok-build can replay Claude/Cursor hook configs (compat layer),
  and those camelCase envelopes simply normalize to `None` in the other
  sources.
- Claude Code reports twelve events. `StopFailure` is a stop,
  `PostToolUseFailure` ends its tool call, `SubagentStart` opens a span that
  the subagent's `SubagentStop` ends, and `PostCompact` is only counted. None of
  their error text, messages, summaries or tool input is read. A Claude Code
  older than 2.1.101 is wired with the first eight, because it ignored a whole
  settings file over one unknown event name (DIRASH-0083).
- A Claude Code `Notification` counts as a permission prompt only when its type
  is `permission_prompt` or `elicitation_dialog`, or when it has no type.
- `dira init grok` writes a dedicated `~/.grok/hooks/dira.json` (grok-build
  merges every `*.json` in `~/.grok/hooks/`; user scope is always trusted,
  project scope would prompt for folder trust). Grok's envelope is camelCase
  (`hookEventName`, `sessionId`, `workspaceRoot`) with snake_case event
  values (`user_prompt_submit`); `cwd` falls back to `workspaceRoot`.
- Grok's `transcriptPath` (an ACP `updates.jsonl`) is forwarded through
  `Normalized` like any other harness's transcript path. The daemon's
  `capture_tokens` (`cli/dirad/src/writer.rs`) selects a harness-specific
  parser: `Harness::Grok` uses `dira_core::tokens::parse_grok_updates_usage`,
  which reads `_x.ai/session/update` envelopes and extracts `usage` only from
  `turn_completed` records, keyed by the update's `_meta.eventId` (falling
  back to `prompt_id` + envelope timestamp). The offset/dedup machinery is
  shared with Claude's transcript capture. Only the per-line parser differs.
  `signals.json` was investigated as an alternative (diffing its counters)
  and dropped: it carries no token counters at all, so `updates.jsonl` is the
  only source of per-turn usage.

## Interfaces & data

- `HarnessSource` trait: `harness()` (contract enum tag), `id()` (wire id),
  `normalize(payload) -> Option<Normalized>`. Registered in `registry()`.
- `Normalized` carries only metadata: session_id, kind, cwd, tool name,
  optional transcript path, and the optional lifecycle reasons `source` /
  `reason`, plus boxed orchestration `hints` and `facts`. Prompt text is never
  read. Tool arguments and outputs are read only by the Claude source, only to
  derive `hints` (repo evidence, a spawned child's host id) and `facts` (lines
  added and removed, a path hash), and never leave `normalize` (D-0001,
  DIRASH-0102, DIRASH-0103).
- `hints.host_session` comes from the `dira_env` object the `dira hook` shim
  injects from `CLAUDE_CODE_HOST_SESSION_ID`. The harness never sets
  `dira_env`, and a payload without it (old shim, HTTP hook) is accepted.
- `source` / `reason` are Claude Code's `SessionStart.source` (`startup`,
  `resume`, `clear`, `compact`, `fork`) and `SessionEnd.reason` (`clear`,
  `resume`, `logout`, `prompt_input_exit`, `bypass_permissions_disabled`,
  `other`). Every other source sets both `None`. Nothing accounts on them.
  They ride the writer's ingest debug line. They exist because dropping them
  made a launcher spawn and a real session indistinguishable at the ingress,
  which is what kept issue #74 invisible. The fix for that issue gates on
  observed activity instead, so it stays harness-independent.
- Adding a harness touches: contract `Harness` enum (+ `just contract`),
  the source module + `lib.rs` registry/aliases, `init.rs` writer,
  `main.rs` init dispatch/help, README table. The daemon needs no changes.

## Invariants

- Metadata that crosses the wire is routinely non-ASCII: notes, branch names,
  labels, and U+FFFD from a lossy transcript decode. So the cross-language
  signing vector carries Cyrillic, a non-BMP emoji (a surrogate pair on the JS
  side) and U+FFFD. A JCS disagreement on string escaping rejects the whole
  batch, not one field, so this is pinned by a fixture rather than asserted in
  a comment.
- Only metadata crosses ingestion; hook payload content fields are ignored.
- Every unknown event/payload is a silent ack: never an error to the
  harness, never a retry loop.
- `dira hook <id>` always exits 0 and writes nothing to stdout. That is the
  *harness* contract, and it is unchanged. A **transport** failure (the daemon
  could not be reached, or refused the connection) additionally leaves a durable
  local breadcrumb that `dira status` shows. "Never tell the harness" had
  been implemented as "never tell anyone", so a dead capture channel was
  indistinguishable from a healthy one for days. A **semantic** non-result
  (unknown harness, unaccounted event kind) stays silent everywhere. See D-0016.
- Nothing answers an ingest `Ok` unless the event is queued or spooled
  (`dirad::spool::enqueue` is the only path into the writer queue for a hook).
- The contract `Harness` enum is the wire's source of truth; schema artifacts
  are regenerated, never hand-edited.

## Open Questions

- Should `dira init` warn when grok-build's Claude/Cursor compat replay is
  enabled (double-fire is harmless but noisy in daemon logs)?
