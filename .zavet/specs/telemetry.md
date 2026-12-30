---
title: Harness telemetry (OpenTelemetry)
version: 2
origin: session
verified: false
confidence: high
date: 2026-12-31
paths:
  - cli/core/src/otel/**
  - cli/core/src/store/otel.rs
  - cli/dirad/src/otel/**
  - cli/dira/src/otel_cmd/**
decisions: [D-0001, DIRASH-0031, DIRASH-0085, DIRASH-0090, DIRASH-0091, DIRASH-0092, DIRASH-0093, DIRASH-0094]
---

## Overview

Claude Code can report each model request and tool call as OpenTelemetry. dira
receives that on its loopback ingress, keeps numbers, names and ids, compares it
with what the transcripts say, and can pass it on to the user's own collectors.
Off by default. Nothing of it reaches the dira cloud.

## Behavior

- **Path of an export:** `dirad::otel::receive` checks host, origin, bearer,
  type and size, unpacks and decodes on a blocking thread
  (`dira_core::otel::decode`), reduces (`otel::reduce`), queues, and answers 200.
  One task writes the queue to the store and wakes the forward lanes. A full
  queue or four requests in progress answer 503 with `Retry-After`.
- **Three tables:** `otel_api_requests` (events `api_request`, `api_error`),
  `otel_tool_calls` (`tool_result`, and a `tool_decision` that refused), and
  `otel_metric_points` (delta counters). Everything else is dropped.
- **Who allowed a tool call** is on `tool_decision`, and only sometimes on the
  `tool_result` after it, so the store task joins the two by `tool_use_id`, in
  memory. After a daemon restart the source of a call in flight is unknown.
- **Times:** the record's own, unless it is missing, older than 30 days or more
  than an hour ahead. Then it is the time of arrival, so every row gets pruned.
- **Config:** `[otel]` in `config.toml` holds `enabled` and `targets.<name>`. The
  daemon reads it at start and on `Request::Otel { Reload }`, which every
  `dira otel` command that changes it sends. No restart is needed.
- **A lane** (one signal to one target) drains, then waits for new rows. After a
  failure it backs off, and a reload cuts that short.
- **A lane's place.** Reduced rows wait behind a cursor per lane. Adding a target
  again, for example with a corrected key, keeps the cursor. Only removing the
  target forgets it.
- **Target headers** are read from the keychain when a lane first sends and at
  once on a reload. After a failed send they are read again, but at most every
  five minutes, because each read can open a system dialog.
- **`dira otel compare`** sets the telemetry's cost beside dira's own estimate,
  which prices one-hour cache writes at their own rate.
- **`dira status`** adds a line while telemetry is on, and names a lane that
  fails. `dira doctor` has `otel.receiver`: off is a skip, never a warning.

## Notes

- Seen with Claude Code 2.1.357: int64 attributes come as JSON numbers, tool
  durations and `success` as strings, `query_source` is `sdk` for `claude -p`.
- `dirad/tests/data` holds one real export per signal with every content flag on.
  Ids are made up and each value dira does not keep is a sentinel.
