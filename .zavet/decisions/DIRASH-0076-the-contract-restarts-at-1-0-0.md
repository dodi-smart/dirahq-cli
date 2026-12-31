---
id: DIRASH-0076
title: The contract restarts at 1.0.0, on its own routes, with links as the only lineage
status: superseded
superseded-by: DIRASH-0102
supersedes: DIRASH-0071
amends:
  - DIRASH-0052
  - DIRASH-0067
  - DIRASH-0084
guards:
  - contract/src/lib.rs
  - contract/src/routes.rs
checks:
  - all device traffic shares one prefix :: cargo test -p dira-contract all_device_traffic_shares_one_prefix
  - links are the only lineage on the wire :: cargo test -p dira-contract links_are_the_only_lineage_on_the_wire
  - an ack must say how much is missing :: cargo test -p dira-contract an_ack_must_say_how_much_is_missing
  - a grown token row makes a new batch :: cargo test -p dira-core --lib a_grown_token_row_is_a_new_batch
origin: recorded
verified: false
---

## Decision

`SCHEMA_VERSION` is `1.0.0`. It shares nothing with the 0.x contract, which had reached 2.3.0.

- **Routes.** Every device request, the claim included, goes to `/api/device/v1/…`, listed in
  `contract/src/routes.rs`. Nothing calls `/api/v1/…`.
- **Lineage.** `links` is the only lineage field on a decision. `supersedes` and `correctedBy` are
  gone from the wire. The local store keeps one of each for display.
- **No version-dependent rule.** `ServerMeta.capabilities` is gone, and with it the
  `restatement-windows` gate of DIRASH-0067. Applying `windows` in every workspace is part of the
  contract. A receiver never derives a rule from a minor version. The check DIRASH-0067 names,
  `server_meta_roundtrips_camel_case`, is gone with the field. Its replacement is
  `cargo test -p dira-contract meta_must_name_its_generation`.
- **One acknowledgement.** Ingest and knowledge both answer `SyncAck`: the `batchId` it answers and
  `recordsMissing`, both required (DIRASH-0079 says what each means).
- **Token rows.** `requestId` joins `tokenUsage`. A row can arrive again under the same `id` with
  larger counts. The receiver keeps the larger of each count and never adds them. The batch id now
  covers token rows and their counts.
- **What an event is worth.** `SubagentStart` reaches the wire as `stats.subagents` and compactions
  as `stats.compactions`. Failed turns and failed tool calls do not cross.

## Why

The new cloud starts empty and every device links again, so nothing needs the old shapes. A 0.x
cloud still accepts contract version 1 from very old devices. With the same routes, it would take
1.0.0 batches and misread them. On a prefix it does not have, it answers 404.

A cloud that lost part of a batch had no way to say so, and one that did not know could not be told
from one that had everything. Making the count required settles both.

The batch id ignored token rows. Every batch that carried only token rows had the same id, and a
grown row was in a batch the cloud had already seen, so both were dropped as duplicates.

Nothing reads failures yet. Tool results will come from telemetry, which counts them per call.

## Rejected

- **Continuing at 3.0.0.** The number would promise a migration that does not exist.
- **Sending subagent starts and failures as records.** A count answers the only question asked.
- **Adding a capability back when needed.** A kill switch belongs in the cloud: it can refuse.

## Agent directives

- A new route goes into `routes.rs` and nowhere else. Never write a device path as a string.
- New fields are optional and omitted when unmeasured. Populate each in
  `wire_contract_carries_no_content_fields` and in the signing vectors.
