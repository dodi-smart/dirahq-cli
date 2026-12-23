---
id: DIRASH-0082
title: Compaction keeps the human signals, so it never changes a report
status: active
guards:
  - cli/core/src/store/history.rs
  - cli/core/src/report.rs
  - cli/dirad/src/meetings.rs
checks:
  - compaction never changes a report :: cargo test -p dira-core --lib store::history
  - a sweep changes nothing the user sees, an old meeting included :: cargo test -p dirad --test maintenance a_sweep
origin: recorded
verified: false
---

## Decision

For any log, `dira report --all` and `--project` say the same before and after `Store::compact`.
There is one report function (`report::build_merged`); without history it is the plain report.

- **One read.** `Store::timeline` returns the live events and the history from one snapshot, so a
  sweep between two reads cannot show an event twice.
- **Human time.** Compaction copies each human signal (time, session, project) to
  `human_signals`. Reports count gaps over those and the live events together.
- **Agent time.** `session_history` holds one row per session: the seconds so far, the last
  compacted event (whose gap to the next one is still open), the first repo, and the evidence for
  the orchestrator verdict (DIRASH-0044), not the verdict.
- **Windows read raw events only.** Retention is at least 9 days, so `--today` and `--week`
  never reach a compacted day.
- **`--project X` is X's lines in the full report.** It used to recount X's events alone and
  gave a different figure.
- A session with no human signal and no agent activity is not counted (issue #74), compacted
  or not.

`session_rollup_daily` is gone. Its token columns copied `token_usage`, which is never compacted.

## Why

Human time is de-duplicated over every session at once. The daily rollup summed it per session,
so two overlapping sessions with 180 s between them became 240 s, and a gap across UTC midnight
was lost (issue #216). Meetings made it worse: their minutes are taken out of work when the report is
built, and a sum has no minutes to take out. The daemon therefore stopped showing meetings older than
retention, which changed the report again.

## Rejected

- **Attributing each counted gap to a (day, session, project) row**, as the issue proposed. It
  fixes the example. It still cannot overlay a meeting that is confirmed or moved later, or take
  an event replayed late from the spool.
- **Storing merged spans.** Each gap is credited in whole seconds, so merging gaps changes totals.
- **Keeping the human events in `events`.** Every other reader of that table would see a session
  with its tool calls missing.

## Not covered

The sync path rebuilds a session's rollup from live events only, as before. A session older than
retention can therefore sync less agent time than the local report shows.

A sweep changes no report, but it settles three things that an unswept log would leave open:
- agent time is counted under the idle and span limits in force at the sweep;
- a hook replayed later than retention adds no agent time inside time already counted (its human
  time is exact);
- a session that had done nothing is forgotten, so if it resumes later its first repo is the new one.

## Cost

About 110 bytes per human signal, kept for good. A hundred prompts a day is 4 MB a year. A manual
session ticks every 30 s, so eight tracked hours a day is about 40 MB a year. A retention setting
below 9 days now acts as 9.

## Agent directives

- Never store a sum of human time. Store what it is computed from.
- A new fact that decides a session's report line belongs in `session_history`, and in the
  property test's generator.
- Compaction must exclude probe sessions (DIRASH-0023).
