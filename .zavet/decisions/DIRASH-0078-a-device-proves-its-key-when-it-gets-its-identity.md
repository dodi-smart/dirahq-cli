---
id: DIRASH-0078
title: A device proves it holds its key when it claims, logs in or rotates; browser login follows RFC 8628
status: active
guards:
  - contract/src/device.rs
checks:
  - a poll answers with one of five states :: cargo test -p dira-contract a_poll_answers_with_one_of_five_states
  - a rotation carries both signatures :: cargo test -p dira-contract a_rotation_carries_both_signatures
origin: recorded
verified: false
---

## Decision

- **Claim.** `ClaimEnvelope` is signed by the key it registers, and carries a link code or a runner
  token. The answer, `DeviceBinding`, has the `deviceId` and the cloud's `generation`.
- **Browser login.** Start, poll and finish, after RFC 8628. The key is fixed at the start. An
  approved poll returns a single-use challenge, and the finish signs it with that key.
- **Rotation.** The current key authorizes it and the new key signs the same payload under its own
  context. The answer names the fingerprint of the key now registered. A request signed by a key
  already replaced is `stale_rotation`, and the last rotation repeated gets the same answer.
  `rotatedAt` is not compared with anything.
- **The fingerprint people compare** is the first 16 hex digits, in two groups of 8. The terminal
  prints it after a link and a rotation, as the approval page shows it.

The poll answers `pending`, `slow_down`, `denied`, `expired` or `approved` in a `status` field of a 200.

## Why

A claim used to send a bare public key. Anyone with the code could register a key they do not hold,
such as another device's.

Fixing the key at the start means a stolen device code cannot finish the login with another key,
and the approval page can show the fingerprint of the key it is approving.

## Rejected

- **RFC 8628 word for word**, with form bodies, a grant type and errors as 400s. No OAuth client is
  involved, and a pending login is not an error.
- **An access token as the result.** The device signs everything it sends, so there is nothing for
  a token to do.
- **Signing the start.** It grants nothing, and the finish proves the same key.

## Agent directives

- Never show, log or put in a URL a `deviceCode`.
- Never persist a `deviceId` the cloud did not return.
