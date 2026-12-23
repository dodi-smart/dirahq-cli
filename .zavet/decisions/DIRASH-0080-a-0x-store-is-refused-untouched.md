---
id: DIRASH-0080
title: A dira 0.x store is refused before anything opens it, and never touched
status: active
amends: DIRASH-0035
guards:
  - cli/core/src/store/compat.rs
  - cli/dirad/src/refused.rs
checks:
  - a 0.15.0 store is byte-identical after a refusal :: cargo test -p dira-core --lib store::compat
  - the daemon waits beside an old store and starts when it is gone :: cargo test -p dirad --test refused_store
  - dira and doctor say it without a daemon :: cargo test -p dira --test old_store_e2e
origin: recorded
verified: false
---

## Decision

dira 1.0 starts a new store. `Store::open` and `Store::open_readonly` refuse a file 1.0 did
not write with `Error::PreV1Store`, which names the path and the manual step: move the file
and its `-wal` and `-shm` away. Nothing writes, migrates, renames or deletes it.

- **The mark.** A 1.0 store carries SQLite's `application_id` (`"dira"`), set on an empty
  database before its first table exists. A file with tables and no mark is refused.
- **The probe reads bytes, not SQL.** `store/compat.rs` reads the header of page 1 from the
  main file and, when that says nothing, from the last committed page-1 frame in the WAL.
- **`dirad` stays up.** In front of an old file it keeps the control socket, answers `Ping`
  and `DaemonInfo` (the message is its `storage_warning`), spools the hooks it is given
  (DIRASH-0049), refuses the rest with the message, looks again every 5 s and starts
  normally once the file and its sidecars are gone. It has no HTTP ingress meanwhile and says so.
- **`dira` asks the file itself**, so commands and `dira doctor` say it with no daemon running.
  `dira daemon start` refuses to start one that could only wait. `restart` does not, because
  `dira update --rollback` uses it to bring back a daemon that can read the file.

This adds to DIRASH-0035. A 1.0 store from a newer binary is still `SchemaNewer`, with its
`dira update` advice, which would be wrong for a 0.x file.

## Why

The migrations were squashed into one baseline, so sqlx reports a 0.x file as holding unknown
migrations. That read as "written by a newer dira, run `dira update`". By then `Store::open`
had already changed the file: a writable open sets the journal mode, creates sidecars and can
checkpoint the WAL.

A daemon that is killed before its first checkpoint leaves one empty 4 KB page and everything
else in the WAL. That is common on cloud machines. A read-only open creates sidecars, and an
`immutable` one ignores the WAL and calls that file empty.

A daemon that exits is restarted by launchd or systemd every few seconds for as long as the
file is there.

## Rejected

- **Comparing `_sqlx_migrations`.** It needs SQLite to open the file, and until 1.0.0 ships
  the baseline's checksum changes with every edit.
- **Moving the old file aside automatically.** The file is the user's only copy of that history.
- **A new default path.** An old file set through `DIRA_DB_PATH` would still need refusing, and
  the user would not learn why the history is gone.
- **Exiting with a code the supervisor does not restart.** launchd's `KeepAlive` has none.

## Agent directives

- Never open the store path with SQLite before `Store::check_compatible` has passed.
- Never drop or change `APPLICATION_ID`.
- A missing main file beside a `-wal` or `-shm` is refused too (`Error::OrphanedStoreFiles`). SQLite
  would delete that WAL, and a store created in the middle of a move would lose its own.
