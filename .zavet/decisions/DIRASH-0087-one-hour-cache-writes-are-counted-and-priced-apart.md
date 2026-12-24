---
id: DIRASH-0087
title: One-hour cache writes are counted as a part of all cache writes and priced at their own rate
status: active
amends: DIRASH-0084
guards:
  - cli/core/src/tokens.rs
  - cli/core/src/pricing.rs
  - cli/core/pricing/cache-write-1h.json
checks:
  - the split is read, merged and priced :: cargo test -p dira-core --lib one_hour_cache_writes_are_read_and_priced_apart
  - the rates are the published ones :: cargo test -p dira-core --lib one_hour_cache_writes_have_their_own_rate
  - a row whose split grew is sent again :: cargo test -p dira-core --lib a_request_that_grew_after_it_was_synced
origin: recorded
verified: false
---

## Decision

`tokenUsage.cacheCreate1h` says how many of the `cacheCreate` tokens were written to be kept for one
hour. It is a part of that count, never added to it and never larger.

- **Merging.** The larger value wins, like the other counts of DIRASH-0084. A row whose split grew
  goes out again under its own id.
- **Source.** `usage.cache_creation.ephemeral_1h_input_tokens` in the Claude Code transcript. A
  harness that does not report it stores 0, and 0 is left off the wire.
- **Price.** `cli/core/pricing/cache-write-1h.json` holds Anthropic's published one-hour rates, kept
  by hand. A model missing there costs twice its input price, or nothing when its five-minute
  writes are free.

## Why

Claude Code keeps much of its cache for an hour. Such a write costs twice the input price, and a
five-minute one 1.25 times. dira priced all of them at the five-minute rate, so the token counts
matched the provider's and the cost did not.

## Rejected

- **Two separate counts.** Every sum over `cacheCreate` would then miss a part.
- **The rate in `models.json`.** That file is generated, and only the five-minute rate is in it.
- **The rate in `overrides.json`.** An override replaces the whole entry and would freeze the other
  prices too.

## Agent directives

- Never add `cacheCreate1h` to `cacheCreate` or to a token total.
- When a new Claude model ships, add its published rate to the file.
