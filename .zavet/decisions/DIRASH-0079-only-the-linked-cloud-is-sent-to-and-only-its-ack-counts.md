---
id: DIRASH-0079
title: A device sends only to the cloud generation it is linked to, and only that cloud's own answer moves a cursor
status: active
amends:
  - DIRASH-0049
  - DIRASH-0067
guards:
  - cli/dirad/src/cloud.rs
  - cli/dirad/src/quarantine.rs
  - cli/core/src/sync/gaps.rs
  - cli/core/src/sync/meta.rs
  - cli/core/src/sync/handshake.rs
checks:
  - no sender talks to a 0.x cloud or another generation :: cargo test -p dirad --test cloud_gate no_sender
  - a 404 or 410 never counts towards quarantine :: cargo test -p dirad --lib a_404_or_410_never_counts
  - only a typed refusal from the right cloud sets a batch aside :: cargo test -p dirad --lib only_a_typed_refusal
  - a success that acknowledges nothing leaves the batch owed :: cargo test -p dirad --lib a_success_that_acknowledges_nothing
  - a record the cloud cannot store blocks nothing and is kept :: cargo test -p dirad --lib a_poisoned_record_blocks_nothing
  - events behind a gap are not compacted :: cargo test -p dirad --test maintenance events_behind_a_gap
  - a new generation forgets what the old cloud acknowledged :: cargo test -p dira-core --lib a_new_generation_forgets
origin: recorded
verified: false
---

## Decision

`GET /api/device/v1/meta` names the cloud's `generation`, an opaque value made with its database.
Linking stores it beside the device id.

- **One gate.** Sync, knowledge, presence and billing all ask `cloud::Gate::open` first. It lets
  them send only when the meta was read in the last ten minutes and names the stored generation.
  Every envelope repeats the generation, so a cloud replaced in between refuses with
  `wrong_generation`.
- **No cloud, no sending.** 404, 410 and a meta that is not one mean `cloud_missing`. Sync pauses
  and asks again. Another generation means `wrong_generation`. Sync pauses until the right cloud is
  back or the person links again.
- **What acknowledges a batch.** A 2xx with a `SyncAck` for that `batchId`. Any other 2xx
  acknowledges nothing.
- **Records the cloud could not store.** With `recordsMissing` above 0 the batch goes out again with
  backoff, five times in all, about half a minute. Then the daemon moves on and notes the gap in
  `sync_gaps`: stream, place, batch, count and the oldest event behind it. Those events are not
  compacted. `dira status` and `dira doctor` show the count, and a full `dira device resync` sends
  everything again and clears it.
- **What sets a batch aside.** Five refusals in a row with 413, or with 400 or 422 and a typed
  `error`. Before each one is counted, the meta is read again and must name the right generation.
  This amends DIRASH-0049, which counted every 4xx but 401 and 403.
- **Linking to another generation** forgets every acknowledgement, so all the device still holds is
  sent again under a new chain epoch. `dira device link` does it without an unlink when the last
  sync ended in `wrong_generation`, `unknown_device` or `runner_revoked`.
- **A revoked runner token** answers signed requests with 403 `runner_revoked`. Sync stops until the
  device is linked again.

There is no capability gate left. Meeting restatements go to every 1.x cloud, which amends
DIRASH-0067.

## Why

The new cloud replaces the old one at the same address. For a while that address can answer 404,
serve the old cloud, or serve the new one to a device linked to the old. Five 404s used to
quarantine a chunk, and the daemon moved past it. Repeated, that skips the whole backlog.

A 200 from a proxy or a parked domain used to count as an acknowledgement with every field
defaulted, so the cursors moved and the data was gone from the queue.

The device id cannot tell two clouds apart: another cloud answers `unknown_device`, which says to
link again, when waiting may be right.

One record the cloud can never store would otherwise hold back every later batch. Dropping it
quietly would hide the loss, so it is kept and shown.

## Rejected

- **Sending a batch again until nothing is missing.** One poisoned record would stop sync for good.
- **Keeping a copy of the incomplete batch.** Receivers keep the latest rollup, so an old copy could
  overwrite a newer one. A resync builds it again from the events.
- **Reading the meta before every request.** The generation in the envelope closes the ten-minute gap.
- **Relinking by itself.** Which cloud gets the history is the person's choice.
- **Using `dataEpoch` for this.** It means the same cloud lost data, and re-sends without asking.

## Agent directives

- A new sender goes through `Gate::open` and reads failures with `cloud::refusal`.
- Never treat a 2xx as an acknowledgement without its typed body.
- A new sender passes its acknowledgement to `cloud::settle`.
- Never call `note_rejection` outside `cloud::set_aside`.
