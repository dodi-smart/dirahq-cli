---
id: DIRASH-0071
title: A decision carries every lineage link it declares, on the wire too
status: superseded
superseded-by: DIRASH-0076
guards:
  - cli/core/migrations/0012_zavet_links.sql
  - cli/core/testdata/zavet-dialect/expected/decision-links.tsv
checks:
  - link parsing and lineage agree with the plugin :: cargo test -p dira-core --test zavet_dialect
origin: recorded
verified: true
---

## Decision

dira stores every `supersedes`, `superseded-by`, `corrected-by` and `amends`
pointer a record declares, as an ordered list of `{kind, to}`. The knowledge
channel sends the list as `links` (contract 2.3.0). `dira zavet why` follows it
to the record that holds today and names the ones to read with it.

`supersedes` and `correctedBy` stay on the wire with their old meaning.

## Why

Each of those two fields holds one id. A record corrected three times kept only
its last correction, and nothing said two were lost. `superseded-by` was never
read, so a chain edited from the old side only looked unbroken.

The cloud verifies the signature over the raw request bytes and its schema
drops unknown fields, so an older cloud accepts the new field and ignores it.
That is why `links` is not gated on a cloud capability.

## Rejected

- Making `correctedBy` a list. It breaks every cloud that reads a string.
- A links table. Links are always read with their record or for a whole repo.
- Deriving `amends` from prose. The author states it or it is not there.

## Agent directives

- Never remove `supersedes` or `correctedBy` within 2.x.
- Change the lineage rules in the plugin's `lineage_table` and in
  `dira_core::zavet::lineage` together, and extend the `lineage/` graph of the shared corpus.
- Add a link kind to `LINK_KINDS`, the shared corpus and the plugin at once.

## Verification

The check above. That an older cloud ignores the field rests on its
`signedPayloadBytes`, which only the cloud repo's own tests cover.
