---
title: Anonymous usage analytics
version: 2
origin: session
verified: false
confidence: high
date: 2026-12-31
paths:
  - contract/src/analytics.rs
  - cli/core/src/analytics.rs
  - cli/core/src/store/analytics.rs
  - cli/dirad/src/analytics.rs
  - cli/dira/src/analytics.rs
  - docs/TELEMETRY.md
decisions: [D-0001, DIRASH-0079, DIRASH-0085, DIRASH-0097]
---

## Overview

dira counts which command a person ran in a terminal, whether it worked and how long
it took. `docs/TELEMETRY.md` is the text for people and lists every field.

## Behavior

- **Counting.** `main` maps the command to an `AnalyticsCommand` (`counted`), runs it
  and calls `analytics::finish`. That reads the config again, so `dira config set
  analytics.enabled off` is already off, and picks one of four steps: nothing, show
  the notice, count, or forget. Only a terminal on stderr counts as a person.
- **The notice** is shown once, and the command that shows it is not counted.
  `dira onboard` puts it in its plan. `analytics-told` beside the database remembers it.
  Without that directory nothing is shown and nothing counts.
- **Queueing.** `Request::Analytics` reaches the daemon, which checks its own opt-outs
  and appends to `analytics_queue`: a day, a name, and closed words and numbers.
- **Opting out.** `dira` sends `Request::AnalyticsForget` when its own environment opts
  out. The daemon also checks at start, before each event and before each request.
- **Sending.** The first send comes 10 to 30 minutes after a start, then every 3 to 9
  hours. Pages of 100 go out until the queue is empty or a send has to be tried again.

## Interfaces & data

- `POST /api/device/v1/analytics`, `AnalyticsRequest`, answered with `AnalyticsAck`.
  The rules for both sides are in the module comment of `contract/src/analytics.rs`.
- `dira_core::analytics::off`: the one place that knows the opt-outs.
- `meta.analytics_install_id`: a random UUID, deleted with the queue.
- `DIRA_TEST_ANALYTICS=<seconds>` lets a debug build count, for tests. It is not
  compiled into a release.

## Invariants

- Nothing is queued before the notice or while anything opts out.
- No request holds or shares anything that names the device, account or repo.
- At most 500 events, 7 days and 3 tries.
- A command never waits longer than 100 ms, and only after its own output.

## Open Questions

- An error kind would help, if it can be made from types alone.
