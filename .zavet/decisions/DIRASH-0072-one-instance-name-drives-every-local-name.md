---
id: DIRASH-0072
title: One instance name drives every local name, and 1.x shares none with 0.x
status: active
amends: D-0008
guards:
  - cli/core/src/instance.rs
checks:
  - no two instances share a derived name, and none matches 0.x :: cargo test -p dira-core --lib instance
  - no two instances share a path or port :: cargo test -p dira-core --lib instances_share_no_path_or_port
  - a test identity never touches the keychain :: cargo test -p dira-core --lib an_env_identity_never_touches_the_keychain
  - daemons run side by side in one home :: cargo test -p dirad --test instances
origin: session
verified: false
---

## Decision

`DIRA_INSTANCE` names an instance. `cli/core/src/instance.rs` derives from it the config, data
and cache directories, the socket or pipe, the keychain service, the launchd label, the systemd
unit, the scheduled task and the hook ingress port. Unset is the ordinary install.

Every derived name carries the generation `v1`, which 0.x names lack. So the default 1.x
instance uses `dira-v1`, `sh.dirahq.dirad-v1`, port 8723 and so on, and an installed 0.x is
neither read nor replaced.

This changes two things D-0008 states:

- The runtime-dir socket is `$XDG_RUNTIME_DIR/dira-v1/dira.sock`, in a directory of its own,
  because the pidfile and the lock sit beside it.
- The legacy `$TMPDIR` probe is gone. A daemon found there is a 0.x one, and `daemon restart`
  would have killed it.

Release archives are named `dira-v<version>-<target>`. A 0.x updater asks for
`dira-<version>-<target>`, gets a 404 and changes nothing.

## Why

A dev copy needed six variables set together, and forgetting one reached the live daemon. The
one `mise.toml` set, `DIRA_SOCKET`, was read by nothing. The keychain service and the service
label had no override at all, so `rotate-key` in a test replaced the real device's key.

0.x background updates have no major limit. Without the archive rename, the first 1.0 release
would replace every 0.x install that has them on.

## Rejected

- **Set `DIRA_INSTANCE` in `mise.toml`'s `[env]`.** It would reach every program started in the
  checkout, and hooks from an agent working on dira would miss the installed daemon. The `just`
  dev recipes set it.
- **Pass the instance to a service as an environment variable.** A scheduled task cannot carry
  one. `dirad --instance <name>` works under all three service managers.
- **Fall back to the default instance on an invalid name.** A typo would open the real store.
- **Let a named instance wire harnesses.** A harness has one config, and hooks already follow
  `DIRA_INSTANCE` from the environment they run in.

## Agent directives

- Derive any new file, service, port or keychain name from `Instance`. Never spell one out.
- Never probe, stop or remove anything under a 0.x name.
- With `DIRA_DEVICE_SECRET` set, never write to or delete from the OS keychain.
- Keep the archive name's `v`.
