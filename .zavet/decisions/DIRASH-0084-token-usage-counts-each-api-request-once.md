---
id: DIRASH-0084
title: Token usage counts each API request once, not each transcript line
status: active
amends: D-0018
guards:
  - cli/core/src/tokens.rs
checks:
  - a request written as several lines counts once :: cargo test -p dira-core --lib tokens::tests::a_request_written_as_several_lines_counts_once
  - a request is stored once across reads and sessions :: cargo test -p dira-core --lib store::v2_tests::a_request
origin: recorded
verified: false
---

## Decision

A `token_usage` row is one API request. `request_id` is the transcript line's `requestId`, else its
`message.id`, and it is unique. Lines without either stand alone, keyed by `uuid`.

- Within one read, `parse_transcript_usage` merges a request's lines and takes the larger of each
  count.
- Across reads, `Store::upsert_token_usage` does the same. If a count grew, the row also moves to
  the end of the rowid order. This amends D-0018: a row the token cursor has passed can come back,
  under the same id.
- `id`, which is the wire id, stays the `uuid` of the request's first line. The contract is
  unchanged.

## Why

Claude Code writes one transcript line per content block and repeats the whole request's usage on
each. Rows were keyed by line. In a real 2.1.357 transcript, 28 lines came from 5 requests, and the
totals were 5.7 times too high (19,263 output tokens against 3,416). The factor grows with parallel
tool calls. A resumed session's transcript also repeats earlier requests.

Usage grows while a response streams, and a read can land in the middle of one, so the first line
is not always the last word.

`request_id` is also what later OpenTelemetry records carry, so the two can be joined.

## Rejected

- **Using `request_id` as the wire id.** It changes what the id means for no gain here.
- **Keeping the first line only.** It undercounts output whenever an early line is partial.
- **Holding a request back until its last line.** Nothing marks the last line.

## Agent directives

- Never key token usage on a transcript line where a request id exists.
- Test data must be synthetic. Never commit a real transcript.
