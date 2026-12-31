---
id: DIRASH-0102
title: "The contract is 1.0.0: one route prefix, a hash chain per device, count-only stats and no version gates"
status: active
supersedes: [DIRASH-0052, DIRASH-0067, DIRASH-0076]
amends: [DIRASH-0084]
guards:
  - contract/src/lib.rs
  - contract/src/routes.rs
  - cli/dirad/src/chain.rs
  - cli/dirad/src/meeting_sync.rs
  - cli/core/src/sync/meetings.rs
checks:
  - all device traffic shares one prefix :: cargo test -p dira-contract all_device_traffic_shares_one_prefix
  - the wire carries no content fields :: cargo test -p dira-contract wire_contract_carries_no_content_fields
  - links are the only lineage on the wire :: cargo test -p dira-contract links_are_the_only_lineage_on_the_wire
  - an ack must say how much is missing :: cargo test -p dira-contract an_ack_must_say_how_much_is_missing
  - the meta names its generation :: cargo test -p dira-contract meta_must_name_its_generation
  - the chain advances only on ack and restarts an epoch :: cargo test -p dirad --lib chain
  - a grown token row makes a new batch :: cargo test -p dira-core --lib a_grown_token_row_is_a_new_batch
  - the clip matches the cloud's cases and never keeps time inside the region :: cargo test -p dira-core --lib sync::meetings
  - a restatement clips a straddling day-ledger row like the cloud :: cargo test -p dira-core --lib a_restatement_clips_a_straddling_row_like_the_cloud
origin: session
verified: false
---

## Decision

Combines DIRASH-0052, DIRASH-0067 and DIRASH-0076. `SCHEMA_VERSION` is `1.0.0`. It shares nothing with the 0.x
contract, which had reached 2.3.0.

- **Routes.** Every device request, the claim included, goes to `/api/device/v1/…`, listed in
  `contract/src/routes.rs`. Nothing calls `/api/v1/…`.
- **No version-dependent rule.** There is no capability list. Applying `windows` to the device's claims in every
  workspace is part of the contract. A receiver never derives a rule from a minor version.
- **One acknowledgement.** Ingest and knowledge both answer `SyncAck`: the `batchId` it answers and `recordsMissing`,
  both required. DIRASH-0079 says what each means.
- **The chain.** Every `AttestationBatch` carries `seq`, `prevBatchHash` and `chainEpoch`. The hash is lowercase hex
  SHA-256 of the JCS payload of the previous acknowledged batch, `""` at seq 0. The daemon stamps the chain before
  signing and advances it only on an acknowledgement, never for a batch set aside. A local wipe (`nuke`), a new link or
  a changed `dataEpoch` starts a new epoch at seq 0. The state is `batch_seq`, `batch_prev_hash` and `chain_epoch` in
  `meta`. Lineage re-sends (DIRASH-0103) and meeting restatements use the same chain.
- **Facts beside the time**, all optional:
  - on the batch: `client`, `captureHealth` (deltas since the last acknowledged report, per daemon process) and
    `dayRollups`;
  - on a session: `stats`, counts only: tool calls by category, files touched, agent lines added and removed, subagent
    starts, compactions, permission prompts and the approval wait, capped at 30 min. For Claude Code the writer counts
    files, lines and compactions at capture time from the tool input and keeps path hashes only (DIRASH-0083 says how
    compactions are counted). Failed turns and failed tool calls do not cross;
  - on the meta: `acceptEncodings`. Bodies are zstd only when the cloud lists it.
- **Day rollups** are built from what acknowledged batches carried, in the `day_*` tables. They cover 40 days, at most
  60 ride one batch, and a changed day goes out again with a higher `revision`.
- **Lineage of decisions.** `links` is the only lineage field on a decision. `supersedes` and `correctedBy` are not on
  the wire. The local store keeps one of each for display.
- **Token rows.** `tokenUsage` has a `requestId`. A row can arrive again under the same `id` with larger counts. The
  receiver keeps the larger of each count and never adds them. The batch id covers token rows and their counts.
- **Meeting restatements** run whenever the store holds meetings.
  - When a batch with `windows` is acknowledged, the `day_intervals` ledger clips every row that overlaps the restated
    region (the windows plus the batch's intervals) with `clip_outside`, which mirrors the cloud's `clipClaim`
    (cloud D-0186).
  - A change whose padded read reaches a compacted day, or days the 40-day ledger no longer holds, sends its records
    alone, with no intervals and no window.
  - Compaction never prunes the padded range of a change still waiting to be sent.
  - A meeting slice with no event around it takes the identity of the latest event before the read's end.

A field the producer does not measure is omitted, never zero-filled. Not measured today: `testRuns` (Claude Code's Bash
result has no exit status, and scraping its output text was rejected), `linesAdded` and `linesRemoved` on an artifact
(they need a numstat at capture) and `workspaceHint` (the device has no workspace id).

## Why

The 1.0 cloud starts empty and every device links again, so nothing needs the old shapes. A 0.x cloud still accepts
contract version 1 from very old devices. With the same routes, it would take 1.0.0 batches and misread them. On a
prefix it does not have, it answers 404.

The chain makes a device's history tamper-evident: a dropped, altered or reordered batch breaks a hash the cloud
recomputes. Day rollups let the cloud check its daily facts against what the device holds. The stats answer what people
ask of the dashboard, still as counts only (D-0001).

A cloud that lost part of a batch had no way to say so, and one that did not know could not be told from one that had
everything. A required count settles both.

The batch id once ignored token rows. Every batch with only token rows had the same id, and a grown row sat in a batch
the cloud had already seen, so both were dropped as duplicates.

The cloud compares each signed day rollup with the device's claims by ids and seconds. If the ledger dropped whole rows
while the cloud clipped them, every restatement would raise `day_rollup_mismatch`. A window over compacted days would
rebuild no work there and delete claims the cloud rightly holds.

Nothing reads failures yet. Tool results will come from telemetry, which counts them per call.

## Rejected

- **Continuing at 3.0.0.** The number would promise a migration that does not exist.
- **Bringing a capability back when needed.** A kill switch belongs in the cloud: it can refuse.
- **Sending subagent starts and failures as records.** A count answers the only question asked.
- **A session-level model mix.** `tokenUsage[].model` already carries it per turn.
- **An interrupt count.** No hook signals interrupts. Only scraping transcript text could.
- **A "human lines" field.** It would claim more precision than the data has. The cloud derives commit lines minus
  agent lines and labels it an estimate.
- **An untyped `meetings` slot.** `meetings[]` is typed.
- **A chain over every channel.** Presence, knowledge and billing are not attestations and stay unchained.
- **Gating meeting sync on `modules.meetings`.** After the module is turned off, a flush would stop clipping around a
  meeting the cloud still bills.
- **Settling sooner than `2 × idle_seconds` after a meeting ends.** The overlay reads events ±idle around the meeting,
  and they may still land until that read has passed.
- **Splitting restatement slices at UTC midnight.** Flush intervals are not split either, and both sides file a row on
  its start day.

## Agent directives

- A new route goes into `routes.rs` and nowhere else. Never write a device path as a string.
- New fields are optional and omitted when unmeasured. Populate each in `wire_contract_carries_no_content_fields` and
  in the signing vectors.
- Never advance the chain except on an acknowledged attestation batch. Stamp before signing.
- Keep `clip_outside` equal to the cloud's `clipClaim`. Change both, with their shared cases, together.
- Never declare a window over a range whose raw events may be compacted or whose ledger days were pruned.

## Verification

The checks above cover the shared clip cases, a 5000-case property and the ledger test built on the cloud's
two-workspace fixture. A 200,000-case differential run of `clip_outside` against `clipClaim` found no mismatch. That
harness is not checked in.

## Open questions

- If someone retracts a meeting after its days were compacted, the change goes out records-only, and the meeting's
  slices stay billed on the cloud. Either the cloud stops billing claims of a retracted meeting, or the device sends a
  window over exactly that meeting's span. Neither is decided.
