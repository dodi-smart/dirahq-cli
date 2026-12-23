---
id: DIRASH-0083
title: Claude Code failures, subagent starts and compactions are captured as metadata, by version
status: active
amends: DIRASH-0052
guards:
  - cli/sources/src/claude_code.rs
checks:
  - no hook content reaches the store or the spool :: cargo test -p dirad --test hook_content
  - a compaction announced twice counts once :: cargo test -p dira-core --lib store::v2_tests::a_compaction_announced_twice_counts_once
  - an old Claude Code goes without the newer events :: cargo test -p dira --bin dira newer_events
origin: recorded
verified: false
---

## Decision

`dira init` also wires four Claude Code events:

| Hook | Recorded as |
|---|---|
| `StopFailure` | a stop. Claude Code sends it instead of `Stop` |
| `PostToolUseFailure` | the end of the tool call. Its `tool_input` is dropped unread |
| `SubagentStart` | `EventKind::SubagentStart`: agent activity that opens a span |
| `PostCompact` | a count in `session_facts`, never an event |

- **One compaction counts once.** Claude Code announces it as `PostCompact` and again as
  `SessionStart` with `source = compact`. The two are counted in separate columns and read as the
  larger one. This amends DIRASH-0052, which counted the second only.
- **By version.** A Claude Code older than 2.1.101 gets the previous eight events, and doctor asks
  it for no more. So does one that does not say its version. With no `claude` on
  `PATH` it is taken to be current.
- **A committed file says so.** A project's `.claude/settings.json` is read by teammates and cloud
  machines whose versions this machine cannot know. `dira cloud init` always
  writes all twelve. When `dira init` or `dira cloud init` adds the
  newer events to one, it prints that everyone there needs 2.1.101 or newer.
- The hook record keeps its format, so a 0.15 daemon and a 1.0 `dira hook` understand each other
  during an upgrade. An event the other side does not know is spooled.

## Why

A turn that ends on an API error and a tool call that fails sent dira nothing, so their last
stretch of work was not counted.

`SubagentStart` arrives inside the call that spawned the subagent. If it did not open a span it
would close the caller's, and a subagent that thinks for 20 minutes before its first tool call
would lose 15 of them.

Taking the larger count needs no time window and no order. It is right when only one of the two
is wired, and when a hook is replayed late from the spool.

Claude Code's changelog, 2.1.101: "an unrecognized hook event name in `settings.json` no longer
causes the entire file to be ignored". `StopFailure` exists from 2.1.78, so an older Claude Code
would have lost every hook, and the user's permissions with them.

## Rejected

- **Counting `PostCompact` alone.** An install that has not run `dira init` again would count none.
- **Ignoring a second signal within some seconds.** A replayed hook breaks it.
- **Storing the error type, agent type or compaction trigger.** Nothing reads them yet, and an
  agent's name is the user's own text.

## Agent directives

- Never read `error`, `error_details`, `last_assistant_message`, `compact_summary` or a failed
  call's `tool_input`.
- A new Claude Code event goes at the end of `CLAUDE_EVENTS`, with the version it needs.
