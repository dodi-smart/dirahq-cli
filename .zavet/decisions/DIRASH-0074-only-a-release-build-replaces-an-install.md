---
id: DIRASH-0074
title: Only a binary the release workflow built may replace an install
status: active
amends: D-0004
guards:
  - cli/dira/src/update/replace.rs
  - cli/core/src/lib.rs
checks:
  - a development build never replaces an install :: cargo test -p dira --test update_e2e a_development_build_never_replaces_an_install
origin: session
verified: false
---

## Decision

`build-release.yml` compiles with `DIRA_RELEASE_BUILD` set, which becomes
`dira_core::RELEASE_BUILD`. `dira update`, `--auto` and `--rollback` refuse in any binary without
it, `--force` included. `dirad` without it schedules no updates.

The path rule of D-0004 stays, for a released binary whose install path is a symlink into a
build tree. It now also recognises cargo's own marker files, so a custom `CARGO_TARGET_DIR` or
`target/<triple>/release` counts as a build tree.

## Why

D-0004 recognises a development build by a `target/release` or `target/debug` directory in its
path. A custom target directory has neither, and a build copied elsewhere has no path to go by.
Both could replace the live binaries.

## Rejected

- **Only extend the path rule.** It cannot see a copied binary.
- **Treat `cfg!(debug_assertions)` as the test.** A local `--release` build is still not a
  released one.

## Agent directives

- Set `DIRA_RELEASE_BUILD` in the release workflow's build job and nowhere else.
- Someone who packages dira from source gets no self-update. That is intended.
