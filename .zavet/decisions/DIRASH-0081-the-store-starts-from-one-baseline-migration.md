---
id: DIRASH-0081
title: The store starts from one baseline migration and carries no upgrade code
status: active
amends: DIRASH-0043
guards:
  - cli/core/migrations/**
checks:
  - text order is time order across fraction widths :: cargo test -p dira-core --lib store::tests::event_at_orders_by_time_across_fraction_widths
origin: recorded
verified: false
---

## Decision

The twelve 0.x migrations are one file, `0001_store.sql`. Until 1.0.0 is on `main` it is edited
in place; after that every change is a new migration.

The code that only rewrote older rows is gone: `normalize_stored_at`,
`backfill_rollup_tokens`, their `meta` flags and `TIME_COLUMNS`.

This amends DIRASH-0043. Its rule stands: a TEXT time column that is compared or ordered holds
the fixed-width UTC form and is bound only through `StoredAt` or `RawAt`. Its one-shot rewrite,
its check for that rewrite and its directive to join `TIME_COLUMNS` no longer apply, because no
older row can reach this store (DIRASH-0080).

`0012_zavet_links.sql`, which DIRASH-0071 guards, is part of the baseline too. That decision is
unchanged.

## Why

1.0.0 keeps no data from 0.x, so every upgrade step would be code nothing runs. One file also
shows the whole schema in one place, next to the reason for each table.

## Rejected

- Keeping the twelve files. A new store would still replay backfills over empty tables.
- Continuing the numbering at `0013`. A 0.x file would then be migrated instead of refused.

## Agent directives

- Bind and read time columns as DIRASH-0043 says. New ones are commented `-- StoredAt` or
  `-- RawAt` in the baseline.
- Never add a data repair for 0.x rows.
