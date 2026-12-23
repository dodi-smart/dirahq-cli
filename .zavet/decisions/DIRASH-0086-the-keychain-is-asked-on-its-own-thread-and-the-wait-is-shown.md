---
id: DIRASH-0086
title: The keychain is asked on its own thread with no lock held, and waiting for it is shown
status: active
guards:
  - cli/core/src/identity.rs
checks:
  - a blocked keychain never delays capture and is reported :: cargo test -p dirad --test cloud_gate a_blocked_keychain
  - a blocked keychain holds no lock :: cargo test -p dirad --lib a_blocked_keychain_holds_no_lock
  - a refused keychain never replaces a linked device's key :: cargo test -p dirad --lib a_refused_keychain_never_replaces
  - status and doctor say so :: cargo test -p dira --bin dira keychain
origin: recorded
verified: false
---

## Decision

- Every keychain call runs on a thread of its own (`identity::in_keychain`), and the caller awaits it.
- `AppState::device_key` starts one load, waits a second at most and otherwise answers `None`. Its
  lock is held for a field read or a swap only. When the load succeeds it wakes the senders.
- `identity::keychain_waiting_since` says since when a call has been running. After three seconds
  the daemon reports it as `deviceKeyWaitingSince` in `DaemonInfo` and in the sync health.
  `dira status`, `dira daemon status` and doctor's `daemon.device_key` show it, with what to click.
- Doctor's `sync.health` also warns when rows wait and the last attempt is 15 minutes old.
- A linked device whose key cannot be read gets no new one. It asks again after five minutes.

## Why

macOS asks again after an update, and the call returns only once someone clicks (#270). The load
held the lock every sender needed and blocked a runtime thread. No sync attempt was recorded, so the
last good one stayed and doctor said "sync healthy".

A refused dialog read as "no key yet", and the daemon made a new one. The cloud does not know that
key, so the device could never sync again.

## Rejected

- **`spawn_blocking`.** The runtime waits for such a call when it shuts down, so `dira daemon stop`
  would hang until someone clicked.
- **A timeout on the call.** It cannot be cancelled, and a second one raises a second dialog.
- **Letting doctor try the keychain.** It could raise the dialog it reports (DIRASH-0022).

## Agent directives

- Never hold a lock across a call that reaches the keychain.
- Never call `keyring` outside `identity.rs`.

## Open questions

A stable signing identity for the macOS binary would likely stop the repeated dialog. Not decided.
