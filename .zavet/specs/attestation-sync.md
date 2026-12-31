---
title: Attestation sync and session rollups
version: 18
origin: session
verified: false
confidence: high
date: 2026-12-31
paths:
  - cli/core/src/sync/batch.rs
  - cli/core/src/store.rs
  - cli/core/src/store/history.rs
  - cli/core/src/store/reset.rs
  - cli/core/src/stored_at.rs
  - cli/dirad/src/sync.rs
  - cli/dirad/src/state.rs
  - cli/dirad/src/writer.rs
  - cli/dirad/src/chain.rs
  - cli/core/src/tokens.rs
  - cli/dirad/src/cloud.rs
  - cli/core/src/sync/meta.rs
  - cli/core/src/sync/handshake.rs
  - cli/core/src/sync/gaps.rs
  - cli/core/src/sync/meetings.rs
  - cli/dirad/src/meeting_sync.rs
  - cli/dirad/src/quarantine.rs
decisions: [D-0001, D-0006, D-0018, D-0020, DIRASH-0025, DIRASH-0043, DIRASH-0046, DIRASH-0049, DIRASH-0062, DIRASH-0063, DIRASH-0077, DIRASH-0079, DIRASH-0081, DIRASH-0082, DIRASH-0083, DIRASH-0084, DIRASH-0086, DIRASH-0087, DIRASH-0102, DIRASH-0103, DIRASH-0104, DIRASH-0105]
---

## Overview

How the daemon turns locally-stored events into signed attestation batches:
the cursor-windowed flush, deterministic chunking, and the two kinds of
`SessionRollup`, terminal (ended) and partial (still-live), including how
rollups keep their `prompts`/`branch`/wall-clock when a session outlives a
single flush window (issue #40).

## Behavior

- **Which cloud is sent to (DIRASH-0079).** Every sender opens
  `dirad::cloud::Gate` first. It needs a configured URL, a linked device, and a
  `GET /api/device/v1/meta` read in the last ten minutes that names the
  generation the device was linked to.

  | What answers | Health kind | Then |
  |---|---|---|
  | 404, 410, or a meta that is not one | `cloud_missing` | pause on the backoff ladder |
  | another generation | `wrong_generation` | pause; every tick reads the meta again |
  | a 2xx without a `SyncAck` for this batch | `transient` | the batch stays owed |
  | `recordsMissing` above 0 | `records_missing` | sent again, five times in all; then the gap is noted and sync goes on |
  | 403 `runner_revoked` | `runner_revoked` | stop until `dira login` or `dira device link` |

  A noted gap (`sync_gaps`, DIRASH-0079) keeps the events behind it from being
  compacted, shows in `dira status` and `dira doctor`, and closes when the cloud
  stores the batch or on a full `dira device resync`.

  Nothing is lost in any of them. Linking to another generation blanks every
  cursor and starts a new chain epoch (`identity::bind_device`).
- **The signing key (DIRASH-0077, DIRASH-0086).** Batches are signed with the
  RFC 10073 composite under the context `dira/v1/batch`. While the keychain has
  not handed the key over, the tick records `waiting_for_key` and sends nothing.
- **The hash chain (DIRASH-0102).**
  - **Fields.** Every attestation batch, including lineage re-sends, carries
    `seq`, `prevBatchHash` (SHA-256 of the previous acknowledged batch's JCS
    payload, `""` at seq 0) and `chainEpoch`, plus `client`.
  - **When.** The chain is stamped before signing and advances only on an
    acknowledgement. A retry takes the same `seq` again. A quarantined chunk does
    not advance it.
  - **The batch id (DIRASH-0104).** Stamping also names the batch after all it
    says: its rows, its place in the chain, health, day rollups and time. The
    cloud refuses a `batchId` it holds with another payload
    (`batch_id_reused`), so no id may ever name two. A retry with nothing new to
    say is the last batch again, id and `generatedAt` included. With anything
    new it is another batch at the same `seq`, and the cloud takes both. The
    larger id wins there, so the daemon makes the later one larger.
  - **Reset.** `nuke`, a changed `dataEpoch` and a new link start a new epoch at
    seq 0. A chain on which nothing was acknowledged goes on after a new link.
  - **State.** Kept in `meta` as `batch_seq`, `batch_prev_hash` and
    `chain_epoch`. `batch_attempt` holds the last stamped batch's place, content
    hash, id and time.
- **Resync.** A full `dira device resync` blanks every cursor, the noted gaps and
  the list of quarantined chunks, and sends everything the device still holds. The
  rows go out in new batches further along the same chain epoch. The cloud merges
  each row by its own id and the later place wins, so a resync can be repeated: it
  counts nothing twice and fills what was missing. The cloud keeps the larger
  counts, but takes `role`, `repos` and `workspaceRef` as sent: for a session
  whose first events are compacted, those come from what is left. `--from <id>` moves the event
  cursor only and keeps both lists.
- **A reset during a flush (DIRASH-0105).** A resync, `resync --from`, a new link,
  `nuke` and a changed `dataEpoch` each add one to `sync_resets` in `meta`, in the
  transaction that makes the reset. A sender notes the number when it opens the
  gate, and compares it before each request and in every write that follows an
  answer. When it moved, the flush ends without advancing anything and another one
  is asked for. That is no failure: no error is recorded and nothing backs off. The
  number is in `meta` because a new link is written by another process. Meeting
  restatements, the lineage re-send and the knowledge channel do the same.
- **Producer fields.**
  - **`captureHealth`.** The first chunk of each flush carries spool and
    quarantine deltas since the last acknowledged report.
  - **`stats`.** Session rollups carry `stats` derived from the event log:
    tool calls by category (`dira_core::stats::tool_category`, MCP server
    names never sent), subagents (by their start signals where the harness
    sends them, else by the calls), permission prompts, and the approval wait
    capped at 30 min. Manual sessions carry none.
  - **zstd.** Ingest bodies are zstd only when the last meta listed
    it in `acceptEncodings`.
  - **Claude Code session facts.** The writer records lines added/removed,
    compactions (once each, though announced twice, DIRASH-0083) and
    touched-file path hashes per session at capture time,
    before coalescing (`session_facts`, `session_paths`). Sync
    adds them to Claude Code rollups.
  - **Day rollups.** Each acknowledged batch is recorded per UTC day and repo
    in the `day_*` tables, keyed by wire id so re-sends replace themselves.
    Changed days ride the next flush's first chunk as `dayRollups`; on ack
    their revision advances. Days older than 40 days are pruned, and `nuke`
    clears all of it.

- A flush reads events in `(META_SYNC_CURSOR, until]`, splits the window into
  chunks only at > idle breaks (never inside a billable interval), POSTs each
  chunk, and advances the cursor per `SyncAck`. The final chunk carries the
  partial rollups; its ack marks partials sent. Row cursors do NOT ride that
  flag. Each chunk advances the artifact and token watermarks it carried, on
  its own ack (D-0020).
- Token rows ride `META_TOKEN_CURSOR`, a `token_usage.rowid` watermark, on
  exactly the artifact cursor's discipline. They are NOT selected by the
  `at`-span of the window's events, and they participate in the flush gate, so
  a caught-up event log still drains a compute backlog. Both properties are
  load-bearing (D-0018): a turn is discovered by the `Stop` that *follows* it,
  so its transcript timestamp always sorts below the window's own first event,
  and the old `at`-window selection therefore skipped ~97% of captured compute
  permanently. Nothing recorded that a row had never been sent, so no later
  flush reconsidered it. `nuke` and a full `dira device resync` both blank the
  cursor; for `nuke` that is required, not tidy, because emptying the table
  lets SQLite re-issue rowid 1 beneath a surviving watermark.
- Upstream of that cursor, `capture_tokens` reads each transcript from a
  per-file byte watermark (`token_offset:<session>[:<sidecar stem>]`, or
  `token_offset:sidecar:<path hash>` for a sidecar beside the transcripts of
  several sessions) paired with a prologue fingerprint (`token_fp:`, FNV-1a over the first ≤4 KiB).
  The offset says WHERE to resume; the fingerprint says WHICH file it refers
  to, because a length comparison alone cannot see a transcript replaced by a
  different file of equal-or-greater length. An ABSENT fingerprint
  is recorded and never triggers a re-read. `nuke` clears
  both key families.
- The tail is read as BYTES and decoded lossily, and the new watermark is the
  last newline in those raw bytes. `read_to_string` was all-or-nothing on
  UTF-8, so one invalid byte aborted the capture before the watermark advanced
  and that session re-read the same bad tail forever; and once a lossy decode
  is in play, an index into the decoded string is no longer a file offset
  (U+FFFD is 3 bytes per 1–3 replaced). Watermark read/write failures log at
  `warn`. A watermark that silently stops advancing is what made a 97%
  compute loss invisible for weeks.
- Artifacts and token rows are spread across those chunks, at most
  `CHUNK_ARTIFACTS` / `CHUNK_TOKENS` each, with extra artifact-/token-only
  chunks appended when the backlog outlasts the event chunks. Spreading
  rather than capping the store read is what keeps those cursors honest.
  Each chunk advances its stream's watermark only to the high rowid IT
  carried, so the cursor can never move past a row that was not sent, and a
  drain that dies part-way keeps everything the cloud accepted. Gating those
  cursors on the final chunk instead made progress depend on an unbounded
  run of consecutive successes: 48,601 token rows is 49 chunks against the
  cloud's 30/min ingest budget, so the drain was throttled at chunk 31,
  recorded nothing, and restarted at row 1 forever (issue #88, D-0020). A
  long drain now paces its POSTs to stay inside that budget. Artifacts are
  the fat rows (`touched_paths`, `blobs`); unbounded, a `dira device resync`
  built one body out of the whole backlog and was rejected `413` (issue
  #71). The ceiling is the platform's request-body limit, not a cloud
  policy, so construction is the only place it can be respected.
- A session ships when it has agent time, engaged time or a prompt. The prompt
  keeps a session of under a second: its engaged time may only be known in a
  later window, and would arrive with no session to belong to.
- A session whose entire life is lifecycle events is not a session. The live
  registry marks `had_signal` on the first human signal OR agent activity.
  That is deliberately the union, so an agent-only run is real on its first
  tool call. `SessionRegistry::active` reports only sessions that are
  `!ended`, have shown a signal, and are not stale. Staleness matters
  because `ended` is not a latch and a crashed harness never sends
  `SessionEnd`: without the bound such a session is broadcast as live
  indefinitely. Nothing is evicted, so a session that resumes is reported
  again with `started_at` and its counters intact (issue #74).
- Terminal rollups are emitted by the chunk whose slice contains the
  session's `SessionEnd`/`ManualStop`, but are aggregated over the session's
  FULL retained event history (`Store::events_for_sessions`, bounded by the
  window's `until` id), not just the tail window. Prompts, branch,
  `started_at`, and clamped `agent_wall_seconds` cover the whole
  session. Best-effort: compaction prunes events that are both synced and
  past retention, so a session outliving retention rolls up from what
  remains (still a superset of the tail window).
- Compaction (`Store::compact`) deletes synced events past retention and never
  changes a report (DIRASH-0082). It keeps each human signal in
  `human_signals` and one `session_history` row per session: agent seconds, the
  last event, the first repo and the orchestration evidence.
  `report::build_merged` counts human time over the kept and the live signals
  together and continues each session's agent time from its history.
- Compaction takes whole UTC days. The cutoff is aligned down to its midnight,
  and further down to the day of the oldest unsynced event, so the compacted
  part is always the log up to one instant, recorded in `meta` as
  `compacted_before`. Retention is at least 9 days whatever `retention_days`
  says, so `--today` and `--week` read raw events only.
- `token_usage` rows are never compacted. One row is one API request
  (DIRASH-0084): the lines a transcript repeats a request's usage on are
  merged, within a read and across reads. A row whose counts grew after it was
  sent moves to the end of the rowid order and is sent again under its id. The part
  of the cache writes kept for one hour is counted apart, inside the whole
  (`cacheCreate1h`, DIRASH-0087).
- "Ended" is decided from the window slice ONLY, never from history: a live
  session's history can carry stale `SessionEnd`s (Claude Code emits one on
  compaction), and a history-derived end would fabricate a false terminal
  rollup. When both a stale and a real end exist, `(at, id)`-sorted merging
  makes the latest end win.
- A rollup's `branch` is the one the work landed on, by one rule shared by
  the partial and the ended rollup (`sync::SessionBranch`): among events in
  the session's own (first-seen) repo, or all events when it has none, the
  latest branch that is not trunk (`main`/`master`/`develop`/`trunk`) or
  `HEAD`, else the latest branch at all. Code-tab worktrees start on a
  throwaway `claude/*` branch and push from another, so the start branch
  never matched a commit ref or a PR head. An event whose repo came from
  tool evidence takes its branch from that repo's root, not the cwd.
- Partial rollups describe still-live sessions from the daemon's in-memory
  registry: rolling clamped `active_seconds`, a live `prompts` counter,
  and the session branch. The registry is a pure
  reduction over events, so daemon-restart hydration replays it back for
  free.
- A non-ended session with active time ships a partial whenever its
  rollup's lineage would differ from the last partial sent, whatever its age
  (issue #179). "Lineage" is `SessionLineage::wire`'s `LineageWire`:
  `repoCanonical`, `role`, `parentSession`, `repos`, `workspaceRef`,
  `trigger` and `triggerName`, the one projection both batch builders use. First sight counts as a change, so
  the cloud has a sessions row within a flush instead of an hour later. A
  plain session reaching a second repo changes nothing on its wire and ships
  nothing. Re-sends for growth alone still wait for `partial_rollup_after`
  and need new `active_seconds`. `partial_rollup_after = 0` still disables
  partials.
- Lineage rule changes re-send ended rollups once (DIRASH-0103).
  `orchestration::LINEAGE_RULES_VERSION` (2) is compared with the `meta` key
  `lineage_rules_version` (missing = 0). When the build is newer, the sync task
  rebuilds the final rollup of every session that ended in the last 30 days
  (`Store::ended_sessions_since`: latest event is a `session_end`) through
  `build_lineage_resend_rollups`, and POSTs sessions-only batches
  (`build_lineage_resend_batches`: empty intervals, tokens and artifacts, no
  cursor moved). Never a partial: it has no end, so the cloud can reopen
  the session. The marker is written only after every chunk was acked; an
  unlinked device or missing cloud URL is a silent no-op. It runs after a healthy
  flush, paced and backed off like a drain, and never blocks normal sync.
- An acked partial pins `last_partial = (active_seconds, wire)` from the
  `PartialSession` that was sent, not from the registry at ack time, so a
  change that lands mid-flush ships on the next one.

## Interfaces & data

- `dira_core::sync::build_chunked_batches(events, tokens, artifacts,
  partials, device_id, idle, agent, now, seed, history, meetings)`. `history`
  feeds ONLY `build_sessions`; intervals and `batch_id_for_chunk` depend only
  on the window and the rows the chunk carries, so a drafted batch id is the
  same with or without history. `Chain::stamp` keeps the draft's time part and
  replaces the rest. `meetings` are the counted meetings that work is clipped
  around.
- `Store::events_for_sessions(session_ids, until)`. Per-id queries ride
  `idx_events_session_at`; no cross-session ordering guarantee.
- History merging dedups by event id (ULID, the events PK) against the chunk
  slice, which also includes same-window events sitting in other chunks.
- `dira_core::sync::parse_ack(body, batch_id)` reads every acknowledgement and
  refuses anything that is not one for that batch. `accepted`/`duplicates` are
  `Option`: an absent count renders `-` in the flush log, never `0` (issue #72).
- `SessionRollup` lineage fields, all optional: `role`
  (`orchestrator`), `parentSession`, `repos` and `workspaceRef`. They come
  from `orchestration::SessionLineage`, the one fold both `build_sessions` and
  the live registry use for partials. An orchestrator's `repoCanonical` is
  always absent. An ordinary session omits all four, except that a
  child keeps `parentSession` (DIRASH-0103).
- A spawner (a session that spawned from its
  own repo) keeps `repoCanonical` and also sends `repos`. `role`, `repos` and
  `workspaceRef` are authoritative: a rollup that omits one tells the
  cloud to clear it (DIRASH-0103).
- `SessionRollup` also has the optional `trigger`
  (`scheduled`) and `triggerName`, the slug of the Claude Desktop scheduled task
  (`[a-z0-9][a-z0-9_-]*`, at most 64 chars). The slug is sent only when it
  names an existing `~/.claude/scheduled-tasks/<slug>/` directory, never prompt
  text (DIRASH-0046, an exception to D-0001 for that identifier). Both fold
  first-non-null per session through `SessionLineage`, are stamped on events
  (`events.trigger`, `events.trigger_name`) and are never
  retracted: absent means "not triggered or unknown" and a later rollup that
  omits them clears nothing. A trigger seen by the live registry counts as a
  lineage change, so a partial ships it. `LINEAGE_RULES_VERSION` is unchanged:
  past events carry no trigger, so there is nothing to re-send.
- Meetings ride `AttestationBatch.meetings[]` and an
  optional `Interval.meetingId`. A `Meeting` is content-free (closed enums,
  times, buckets, booleans, ids, workspace refs, an HMAC series key) and is
  upserted by `(deviceId, id)` with a monotonic `version`; a retraction is a
  record with `state: retracted` (DIRASH-0062). A meeting's time rides
  intervals the device has already overlaid with its work (DIRASH-0063), so a
  reader still sums `humanSeconds` once. Flushes clip their work around the
  counted meetings and send no meeting slice; every meeting change is sent as a
  restatement (`dirad/src/meeting_sync.rs`) once its padded read has settled
  (meeting end plus `2 × idle_seconds`).
  `AttestationBatch.windows[]` are ranges the batch restates in full for its
  device. The cloud clips the device's claims in the region (windows plus the
  batch's intervals) in every workspace (cloud D-0186), and the acked-batch
  ledger (`day_intervals`) clips the same way (`clip_outside`), so signed day
  rollups keep matching the claims. A change whose read reaches a compacted
  day, or days older than the ledger, sends its records alone, with no window.
  Sync is on when meetings exist, and nothing gates it (DIRASH-0102).

## Invariants

- A token turn's repo comes from that turn's own `cwd`, not from the event that
  triggered the capture pass (DIRASH-0025). Attribution is per turn because one
  unresolved `Stop` would otherwise mark every turn since the last watermark
  repo-less, and repo-less compute is invisible rather than merely unlabelled.
- A row is written with no project only when the turn's cwd, the triggering
  event, and the session's sticky project are all unavailable. Every such
  row is counted (`dira status --detailed` shows it) and logged at `debug`,
  never silently dropped.
- `TokenTurn.cwd` is capture-time provenance only. It never reaches the
  `token_usage` table, the contract, or the wire.
- Nothing content-bearing crosses the wire. Rollups are metadata only
  (D-0001); the flush path performs no foreground network I/O outside the
  sync task (D-0006).
- Cloud merge semantics the rollups rely on: per `session_id` the rollup from
  the newer batch in the device's chain wins, and the larger of each count is
  kept. Full-history aggregation is what keeps the terminal rollup's counts at
  or above the last partial's.
- A retried chunk after compaction may carry slightly different rollup
  content, under another `batchId`. Either version is right: records are
  upserts.
- What the cloud acknowledged before a reset never moves a cursor, the chain, a
  gap, the quarantine list or the day ledger after it (DIRASH-0105).
- One `batchId` names one signed payload (DIRASH-0104). Nothing changes a batch
  between `Chain::stamp` and the signature.
- The time part of a `batchId` is the newest event the batch covers, or 0 when it
  has rows but no event. A meeting restatement takes the end of its window, and a
  batch of day rollups alone takes the time it was made. The cloud's watermark is
  read from it.
- Exactly one chunk per flush carries `is_last`, and it is the final one.
  The partial-sent watermark hangs off it, so a second `is_last` would mark
  partials sent mid-drain. No row cursor does (D-0020).
- No batch may exceed the request-body ceiling by construction. A `413` is
  therefore evidence of one pathological record, not of backlog size, and
  gets its own `SyncError` + `payload_too_large` health kind so it is never
  mistaken for a retryable failure.
- A chunk that this device's own cloud rejects for its content (413, or 400/422
  with a typed error) five times in a row is quarantined (DIRASH-0049). The meta
  is read again before each rejection counts (DIRASH-0079). The event,
  artifact and token cursors advance to that chunk's high-water marks, and its
  bounds and reason are appended to the `sync_quarantine` meta list (newest
  100 kept). Nothing else ever counts, least of all a 404 or another cloud.
  Before this, one malformed row stopped the event cursor for good.
- Event ids come from one process-wide monotonic ULID generator
  (`dira_core::model::new_event_id`), so id order is mint order. A random
  within-millisecond ULID could put an event behind the `(cursor, until]`
  window and skip it forever.
- `events.at`, `token_usage.at` and `artifacts.authored_at` are stored
  fixed-width UTC (`…SS.fffffffffZ`), so text order is time order
  (DIRASH-0043). Every `ORDER BY at` and every `at` bound (hydrate replay,
  sync seeds, the compaction cutoff, token report totals) depends on this.
  Binds go through `StoredAt`/`RawAt` only. Reads for the wire go through
  `display_at`, so the wire keeps plain RFC 3339.

## Open Questions

- Sessions that outlive retention lose pre-retention prompts from the
  terminal rollup. `human_signals` still holds them and could backfill the
  count if this ever matters in practice.
