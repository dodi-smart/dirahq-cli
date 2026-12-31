---
id: DIRASH-0104
title: A batch id names one signed payload, so a resync goes out in new batches
status: active
amends:
  - DIRASH-0102
guards:
  - cli/dirad/src/chain.rs
checks:
  - one id never names two payloads, and a plain retry keeps both :: cargo test -p dirad --lib the_id_names_the_whole_payload
  - resyncing twice is refused nowhere and counts nothing twice :: cargo test -p dirad --lib resyncing_twice
  - a retry after a lost answer is taken :: cargo test -p dirad --lib a_retry_after_a_lost_answer
  - a later batch at one position sorts after the earlier :: cargo test -p dirad --lib a_later_batch_at_one_position
  - a full resync clears the quarantined chunks and `--from` does not :: cargo test -p dirad --lib only_a_full_resync
origin: session
verified: false
---

## Decision

`Chain::stamp` gives a batch its id last, over everything the batch says: rows, chain position,
client, capture health, day rollups and `generatedAt`. The time part stays the one its builder
drafted, for most batches the newest covered event.

`meta` key `batch_attempt` keeps the place, content hash, id and `generatedAt` of the last stamped batch.
A batch with the same content takes that id and time, so a plain retry is the same bytes, as
DIRASH-0052 already required. Anything else is a new batch at the same `seq`. The cloud lets the
larger id win at one `seq`, so when the new id would sort first, its time moves a millisecond past
the last one.

A full `dira device resync` sends its rows in new batches further along the same chain epoch, and
clears the list of quarantined chunks along with the noted gaps. So do a changed `dataEpoch` and a
link to another generation, which also send everything again.

## Why

The id covered the rows only. The v1 cloud keeps the payload hash of every batch and answers 422
`batch_id_reused` to a known id with another payload. The same rows did go out in another payload:

- after a resync, at a new `seq` with another `prevBatchHash`;
- after a lost answer, with a new `generatedAt`, and perhaps other health or day rollups;
- when a lineage re-send started over after a failure.

Five refusals quarantine a chunk, so a resync could not repair the gap it was run for.

The same rows under a new id are safe. The cloud orders batches by chain epoch, `seq` and id, and
merges each row by its own id: a later batch replaces the claims it overlaps, counts keep the larger
value and are never added. Two batches at one `seq` are the lost-answer case the contract describes,
not a fork.

## Rejected

- **Folding only the chain position into the id.** A retry after a lost answer has the same position
  and another `generatedAt`, so it would still be refused.
- **Storing the whole batch until it is acknowledged.** It is large, and an old copy says less than
  one built now. DIRASH-0079 rejected it for incomplete batches too.
- **A new chain epoch on every resync.** The later `seq` already wins, and an epoch means the chain
  was lost.
- **Having the cloud take a known id with another payload.** Its refusal is what shows a changed
  or forged batch.

## Agent directives

- Call `Chain::stamp` last. Never change a batch between it and the signature.
- Never key daemon state on a drafted batch id being the id on the wire.
- Keep the time part of the id: the cloud's watermark is read from it.
