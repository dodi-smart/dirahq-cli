---
id: DIRASH-0090
title: Harness telemetry is reduced by an allowlist while it is decoded, and stays on the machine
status: active
amends: DIRASH-0085
guards:
  - cli/core/src/otel/decode.rs
  - cli/core/src/otel/reduce.rs
  - cli/core/src/store/otel.rs
  - cli/dirad/src/otel/receive.rs
checks:
  - no content reaches disk, log, answer, target or cloud :: cargo test -p dirad --test otel no_telemetry_content
  - bad requests are refused and capture goes on :: cargo test -p dirad --test otel refused_and_capture
  - an allowed attribute must have the right shape :: cargo test -p dira-core --lib otel::reduce
origin: session
verified: false
---

## Decision

`dirad` accepts OTLP over HTTP (`/v1/logs`, `/v1/metrics`, `/v1/traces`; protobuf and JSON; gzip)
on the loopback ingress it already has. It is off until `dira otel on`.

**What gets in.** The `Host` must be loopback, a cross-site `Origin` is refused, and the local
bearer is required before any of the body is read. Limits: 8 MB on the wire, 16 MB unpacked,
200,000 elements, 10 seconds to send, four requests at a time. A refusal is a bare status, because a
parse error quotes the body. Only `service.name` `claude-code` and `claude-code-desktop` are read.

**What is kept.** `decode::KEPT` names every attribute that leaves the decoder. A kept value must
also look like what it claims to be: ids are `[A-Za-z0-9_-]`, words come from closed lists, an ARN
becomes `other` because it names a cloud account, an MCP tool becomes `mcp_tool` because its name
says which server the user runs. Anything else is dropped, a later version's attributes included.

**Where it goes.** To three tables, through a queue and a task of their own, so a hook never waits
for telemetry. Pruned with the raw events, and beyond 500,000 rows. No sync code reads them.

**This changes three things DIRASH-0085 states.** `otel_api_requests` gains `source`,
`cache_create_1h` and `fast`, which `dira otel compare` needs to explain a cost. A third table,
`otel_metric_points`, holds delta counters under closed metric and kind words. All three have a
`seq` that is never reused, for forward cursors (DIRASH-0092). There is still no free-text column.

## Why

Claude Code sends the account's email, id and organization with every event, and prompts, tool input
and whole API bodies when the user has those flags on. A denylist would let the next version's
attribute through.

A generated protobuf decoder builds every message before dira could drop any. Two bytes of input can
cost a hundred in memory that way. The hand-written reader walks the buffer and stops at the limit.
It is checked against exports written by Google's own library.

## Rejected

- **A cloud OTLP endpoint.** It would receive the email, and skip device signing.
- **Storing first and filtering on read.** The content would be on the disk.
- **A second port.** Another thing to bind, guard and diagnose.
- **Keeping cumulative metrics.** They cannot be added up. Claude Code sends delta by default.

## Agent directives

- Adding a name to `KEPT` is a decision. Never add one that can hold text a person wrote.
- Never log or return a decode error, a header or an attribute value.
- Never read an `otel_*` table from sync code (D-0001).
- Real captures hold account data. Test fixtures are synthetic or scrubbed.
