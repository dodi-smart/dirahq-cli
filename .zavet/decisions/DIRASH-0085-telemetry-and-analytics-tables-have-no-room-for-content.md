---
id: DIRASH-0085
title: The telemetry and analytics tables have no column that could hold content
status: active
guards:
  - cli/core/migrations/**
checks:
  - the columns are exactly these and the queue bounds itself :: cargo test -p dira-core --lib store::v2_tests::telemetry_and_analytics
origin: recorded
verified: false
---

## Decision

The baseline holds three tables that later changes fill:

- **`otel_api_requests`**: one attempt at a model request (model, outcome, HTTP status, attempt,
  duration, tokens, the harness's own cost).
- **`otel_tool_calls`**: one finished tool call (tool name, outcome, who allowed it, duration).
- **`analytics_queue`**: an outbox for opt-in, anonymous usage counts.

A receiver reduces each record to these columns before storing it. There is no attributes, body or
"other" column, and an outcome outside the known words is rejected by a `CHECK`.

The queue has a day, not a time, and no session, repo, device or user column. A trigger keeps the
newest 500 rows. Its ids are never reused, so a sender may delete up to the last id it sent.

## Why

These are the readers the tables are shaped for:
- cost and token reconciliation, joining `token_usage` on `request_id` (DIRASH-0084);
- latency, retries and error rates per session, by `(session_id, at)`;
- what one prompt caused, by `prompt_id`;
- a retention prune, by `at`;
- a sender that reads the queue oldest first and deletes what was acknowledged.

Claude Code's telemetry can carry prompts, tool arguments and error text, depending on the user's
settings. A generic attributes column would store them the day someone turned that on (D-0001).

## Rejected

- One generic `otel_records` table with JSON attributes, for the reason above.
- Adding the durations to `events`. Telemetry is optional and arrives apart from the hooks, and
  events are what billing is computed from.
- A cap enforced by the code that writes to the queue. A machine that never sends would depend on it.

## Agent directives

- Never add a free-text or JSON column to the `otel_*` tables.
- `analytics_queue.props` holds closed words and numbers only. Never an id, a path or a name.
- Bind both `at` columns through `StoredAt` (DIRASH-0081).
