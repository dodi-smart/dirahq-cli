---
id: DIRASH-0093
title: dira's own metrics go out under dira.*, per target, with projects hashed
status: active
guards:
  - cli/dirad/src/otel/signals.rs
checks:
  - the catalogue is dira.* only and never names a project unasked :: cargo test -p dirad --lib otel::signals
  - only a target that asked gets them :: cargo test -p dirad --test otel dira_signals
origin: session
verified: false
---

## Decision

A target added with `--dira-signals` also gets, once a minute:

| Metric | Unit | What it is |
|---|---|---|
| `dira.time.human` | s | time the person was engaged today, meetings aside |
| `dira.time.agent` | s | time agents worked today, summed over sessions |
| `dira.time.meeting` | s | meeting time today |
| `dira.leverage` | 1 | agent time per unit of human time, meetings counted as human time |
| `dira.autonomy.agent_time_per_prompt` | s | agent time per human prompt |
| `dira.autonomy.unasked_ratio` | 1 | share of finished tool calls that ran without asking the person |

The time metrics are cumulative since the start of the day, per project, and not monotonic: a late
event or a corrected meeting can lower them. They carry `dira.bucket` (`project`, `orchestration` or
`no_project`) and `dira.project.id`, a hash salted on this device. `--project-names` adds
`dira.project.name`. A number that cannot be worked out is absent, never 0.

They come from the code behind `dira status`, so the two agree. There is no queue: a target that was
away gets the current totals.

## Why

How long a person worked is about the person. It goes nowhere unless they ask, target by target.

An unsalted hash of `github.com/org/repo` can be reversed by hashing guesses. The price is that two
devices give one project different ids. Whoever needs to join them can turn names on.

Under `claude_code.*`, dira's numbers would be added to Claude Code's own.

## Rejected

- **The OpenTelemetry SDK.** It adds a dependency tree to build six numbers.
- **A Prometheus endpoint.** Another listener, and no way to reach a hosted collector.
- **A cost metric.** The reduced events already carry the cost. A second one invites adding them up.

## Agent directives

- Never export a dira number under `claude_code.*`.
- Renaming a metric or changing its unit breaks dashboards. Add a new name instead.
