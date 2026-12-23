---
id: DIRASH-0073
title: A release is offered only with its signed manifest, and never across a major in the background
status: active
amends: DIRASH-0050
guards:
  - cli/release/**
  - cli/dira/src/update/resolve.rs
checks:
  - tampered, unsigned, replayed and half-uploaded releases are refused :: cargo test -p dira-release
  - the updater refuses them too, and never crosses a major unasked :: cargo test -p dira --test update_e2e
origin: session
verified: false
---

## Decision

The release workflow uploads `release-manifest.json` last. It lists the version and the sha256
of every archive. `release-manifest.sig` carries, per signing key, an Ed25519 and an
SLH-DSA-SHA2-128s signature over the manifest. `dira` installs or announces a release only when:

- both files are there, and so is the archive for this platform;
- both signatures verify under the two halves of one key pinned in
  `cli/release/keys/trusted.json`;
- the manifest names the version that was asked for.

`--auto` looks only at releases of the installed major version. A hand-run `dira update` says
that a release is a new major and asks. Without a terminal it refuses, and `--allow-major` says
yes in advance.

This replaces the minisign follow-up in DIRASH-0050. The rest of that record holds.

## Why

A release was public for minutes before its binaries (#271), and the sha256 came from the same
place as the archive, so it proved nothing about who made it. One file uploaded last answers
both questions.

Two algorithms with unrelated foundations mean a break in one does not make updates forgeable.
SLH-DSA rests only on its hash function. Its signature is about 8 KB, which does not matter for
a file fetched once per check.

## Rejected

- **minisign over `checksums.txt`.** Ed25519 only, and one more format to parse.
- **A draft release until the binaries are up.** It changes how semantic-release and the build
  workflow hand over, and still signs nothing.
- **Accepting either signature.** An attacker would pick the weaker one.
- **An environment variable for extra trusted keys.** It would let whoever sets the environment
  choose the signer. Debug builds have one for the tests; release builds do not compile it.
- **Verifying signatures in the installers.** Neither `sh` nor PowerShell 5.1 has a tool for it
  that can be relied on. They require the manifest and take the digest from it. Their trust is
  the HTTPS connection they came over.

## Agent directives

- Never upload anything to a release after the manifest. Withdraw the manifest before replacing
  an archive.
- Sign only the archives that the build jobs of the same run made, never the release's copies.
- Never add a path that reads a manifest without `dira_release::verify`.
- Never commit, print or generate a production signing key. docs/release-signing.md is the
  owner's procedure.
- Never remove a key from `trusted.json` while a supported release pins only that key.

- The release workflow builds and signs only a commit that is on `develop` or `main`. Keep that
  check in `resolve`, and use the commit it returns.

## Follow-ups

- `slh-dsa` has not been independently audited. Requiring both signatures bounds what a flaw in
  it can do. Revisit when aws-lc-rs offers SLH-DSA.
- There is no expiry, so a mirror that withholds new releases goes unnoticed.
