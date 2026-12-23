---
id: DIRASH-0075
title: TLS uses aws-lc-rs and prefers X25519MLKEM768; the bundled roots stay
status: active
amends: D-0011
guards:
  - cli/core/src/httpclient.rs
checks:
  - the client negotiates X25519MLKEM768 and still reaches a classical server :: cargo test -p dira-core --lib httpclient
origin: session
verified: false
---

## Decision

`dira_core::httpclient` builds the whole `rustls::ClientConfig`: the aws-lc-rs provider, the
key exchange groups X25519MLKEM768, X25519, P-256 and P-384 in that order, and the bundled
Mozilla roots plus whatever `DIRA_EXTRA_CA_CERTS` adds (DIRASH-0033). `reqwest` 0.12 is compiled
with no provider and no roots of its own.

D-0011's decision stands: trust anchors ship in the binary. What changes is its `ring` provider
and its reason to avoid aws-lc-rs.

## Why

Traffic recorded today can be decrypted later if key exchange is ever broken. The hybrid group
needs both of its halves broken. ring has no ML-KEM, so the provider has to change.

D-0011 avoided aws-lc-rs because it is a C and assembly build. It ships pregenerated bindings
and needs no CMake for a non-FIPS build. Windows x64 uses its prebuilt NASM objects, and Windows
arm64 needs `clang-cl`. The `release-targets` job in `ci.yml` builds every target.

## Rejected

- **`reqwest` 0.13.** It validates against the host trust store, which D-0011 rejects.
- **Rely on the provider's default group order.** It is the right one today, and a rustls
  upgrade could change it without a diff here.
- **Offer only the hybrid group.** A server or proxy without it would stop sync.

## Agent directives

- Build every HTTP client through `httpclient::builder()`. Any other `reqwest` client panics for
  want of a provider, by design.
- Keep `ring` out of the `rustls` and `reqwest` features.
