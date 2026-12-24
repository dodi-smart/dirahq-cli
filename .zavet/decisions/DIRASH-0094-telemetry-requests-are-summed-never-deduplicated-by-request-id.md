---
id: DIRASH-0094
title: Telemetry events are summed, never deduplicated by request id, and a difference is explained
status: active
guards:
  - cli/core/src/otel/compare.rs
  - cli/core/src/otel/reduce.rs
checks:
  - the reasons always add up to the difference :: cargo test -p dira-core --lib otel::compare
  - a resent export is stored once :: cargo test -p dirad --test otel a_resent_export
origin: session
verified: false
---

## Decision

- **A row is one event.** One request can log several `api_request` events, for attempts that failed
  or were cancelled. Each has its own tokens and cost, so all of them count.
- **A resend is recognised by the event, not the request.** The key is a hash of the session, name,
  time, sequence number and ids. `event.sequence` restarts with the process, so it never stands
  alone.
- **`api_retries_exhausted` is not stored.** It repeats the final `api_error`.
- **Cost and token metrics are never added to the events.** They count the same requests again. They
  are kept only so a forward target gets them.
- **`dira otel compare` joins the two sources on `request_id`** and puts every difference under a named
  reason. The reasons always add up to the difference, which a property test holds it to.

## Why

The two sources disagree for good reasons, and a bare difference looks like a bug. In real 2.1.357
sessions the token counts were identical for every request. The cost was not, and the reason named
was one-hour cache writes, which dira priced at the five-minute rate. DIRASH-0087 fixed that at the
source, and the same sessions now agree on cost too.

This also settles the question the receiver was built to answer. Telemetry is good enough to use:
its counts and costs match what dira works out itself. Using it for the synced figures needs a
contract change and its own decision.

## Rejected

- **Keeping the last event per request.** It loses attempts that were paid for.
- **Replacing dira's estimate with the reported cost now.** Telemetry is opt-in, so the figures would
  change with a setting.
- **An "unexplained" line.** It is where a bug would hide.

## Agent directives

- Never deduplicate `otel_api_requests` by `request_id`.
- Never add `otel_metric_points` cost or tokens to event totals.
- A new kind of difference gets its own `Reason`.
