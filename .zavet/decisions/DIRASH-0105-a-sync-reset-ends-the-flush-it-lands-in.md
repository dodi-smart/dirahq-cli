---
id: DIRASH-0105
title: A sync reset is counted in the store, and what was sent before it advances nothing
status: active
guards:
  - cli/core/src/store/reset.rs
checks:
  - a reset from any process stops every late write :: cargo test -p dira-core --lib nothing_learned_before_a_reset
  - a reset during a flush sends everything again :: cargo test -p dirad --lib reset_tests
  - so does one during a knowledge flush :: cargo test -p dirad --lib a_resync_during_a_flush_sends_the_knowledge_again
origin: session
verified: false
---

## Decision

Five things reset sync: a full `dira device resync`, `resync --from`, a new link, `nuke`, and a
cloud whose `dataEpoch` changed. Each is one `SyncReset` transaction in
`cli/core/src/store/reset.rs`. Starting one adds one to the `meta` key `sync_resets`.

`Gate::open` reads that number before anything else and keeps it in the `Link`. Everything a sender
learns from the cloud is written by `cloud::advance` (or a store function that takes the same
`ResetMark`): cursors, the batch chain, gaps, quarantine, the day ledger, the cached epoch and
watermark. It compares the number and writes in one transaction. When the number moved, nothing is
written and the sender gets `SyncError::Reset`.

`Reset` is not a failure. The flush ends, no error or backoff is recorded, and another flush is
asked for. The number is also compared before each request, so no more of an old window goes out.

`SyncReset::forget_acknowledgements` holds the only list of what a reset forgets.

## Why

A flush reads the cursors, waits for the cloud, and writes how far it got. A resync in that time
blanked the cursors, and the answer then put the old ones back: the resync the user asked for sent
nothing. A new link lost its full re-send the same way, and the old `seq` landed in the new chain
epoch, which the cloud reports as a gap. `nuke` had its own copy of the list and forgot the
quarantine, so `dira doctor` went on warning about chunks whose events were gone.

Ending the flush loses nothing. The cloud merges rows by their own ids, and a second batch at one
`seq` is the lost-answer case (DIRASH-0104).

## Rejected

- **A lock around the flush.** `dira login` and `dira device link` write from another process, and a
  resync would wait for a whole drain.
- **A counter in memory.** It does not see another process either.
- **Comparing the cursor with the value read at the start.** A cursor that was already blank looks
  untouched, and the chain, gaps and knowledge cursors would each need their own comparison.
- **Restarting the chain on every resync.** DIRASH-0104 keeps the epoch, because the chain was not
  lost.

## Agent directives

- Never write a cursor, the chain or any other sign of "the cloud has this" with `meta_set`. Use
  `cloud::advance` with the `since` of the link it was learned over.
- Read the `ResetMark` before the state it protects, never after.
- A new kind of reset goes through `Store::begin_reset`. A new key that says what the cloud has goes
  into `SyncReset::forget_acknowledgements`.
