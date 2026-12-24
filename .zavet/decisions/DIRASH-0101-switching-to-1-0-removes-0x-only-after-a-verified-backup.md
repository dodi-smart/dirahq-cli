---
id: DIRASH-0101
title: The switch to 1.0 removes 0.x only after every check passed and the backup was verified
status: active
guards:
  - scripts/switch-to-v1.sh
checks:
  - as this system :: scripts/switch-to-v1.test.sh
  - as macOS :: scripts/switch-to-v1.test.sh Darwin
origin: recorded
verified: false
---

## Decision

`scripts/switch-to-v1.sh` moves one machine from 0.15 to 1.0. It only shows what it would do unless
it gets `--apply`. In order:

1. The data directory is a real directory in its usual place inside `HOME`, the store is 0.15's, sync
   is finished and nothing was recorded in the last two minutes.
2. Every hook, the service and the plugin are recognized, and every edit is made and checked on a
   copy.
3. The daemon stops, and sync is checked again.
4. SQLite's own backup, then an integrity check, and a checksum over every row of both stores.
5. Hooks, service, keychain entries and last the data directory are removed, each printed first.

The first check that fails ends it. Before step 5 it starts the service again and nothing is gone.
After an interruption the next run goes on, and needs a complete backup to do so.

A hook belongs to 0.x when it has the form `dira init` writes and that `dira` says its version is 0.
A hook of 1.0 or another tool stays. A changed one, or one whose `dira` does not answer, stops the
script.

It never deletes a backup, a binary, a 1.0 name, or a hook inside a repo.

## Why

0.15's store cannot be read by 1.0 (DIRASH-0080), so this backup is the only way back.

The same path can hold a 0.x or a 1.0 `dira`, so the path in a hook says nothing about its version.

`sqlite3` does the JSON as well, because macOS has no other tool for it that is always there.

## Rejected

- **Editing hooks with a 1.0 `dira`.** The script runs before 1.0 is installed.
- **Finding daemons by name.** It could stop another user's or a 1.0 one. Only a process that holds
  the old store open and is named in its pidfile is stopped.
- **Going on without the cloud by default.** `--unsynced-ok` says it out loud.

## Agent directives

- Plain bash 3.2 and the tools macOS ships. Run the tests as both systems.
- Nothing is removed before `make_backup`, and `verify_backup` runs right before the data goes.
- Never run it against a real home in a test.
