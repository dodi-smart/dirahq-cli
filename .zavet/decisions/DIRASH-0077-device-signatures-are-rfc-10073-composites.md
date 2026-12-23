---
id: DIRASH-0077
title: Device signatures are RFC 10073 composites of ML-DSA-65 and Ed25519, one context per purpose
status: active
guards:
  - contract/src/signing.rs
  - cli/core/src/signing.rs
  - cli/core/src/bin/sign_vector.rs
checks:
  - the published RFC 10073 vectors pass :: cargo test -p dira-core --lib the_published_rfc_10073_vectors_pass
  - both halves must verify :: cargo test -p dira-core --lib both_halves_must_verify
  - a signature is valid for one purpose only :: cargo test -p dira-core --lib a_signature_is_valid_for_one_purpose_only
  - every vector reads as the file says :: cargo test -p dira-core --test signing_vector
origin: recorded
verified: false
---

## Decision

A device key is `id-MLDSA65-Ed25519-SHA512` of RFC 10073 (October 2026, OID 1.3.6.1.5.5.7.6.48)
from the first enrolment. Its name on the wire is `mldsa65-ed25519`.

- **Layout.** ML-DSA first, then Ed25519, by plain concatenation: 1984 bytes of public key, 3373
  of signature, 64 of secret (two seeds). The construction is the RFC's, unchanged.
- **Purpose.** The RFC's `ctx` carries what the signature is for: `dira/v1/batch`, `…/knowledge`,
  `…/presence`, `…/billing-summary`, `…/rotate-key`, `…/rotate-key-new`, `…/claim`,
  `…/login-finish`. The verifier takes it from the route.
- **Both halves verify, or the signature is bad.** So is any other length.
- **Hedged.** Production signatures use fresh randomness. Only the published vectors are
  deterministic.
- **Vectors.** `contract/testdata/signing-vector.json` has 7 good and 18 bad cases.
  `rfc10073-mldsa65-ed25519.json` is the working group's own vector, copied unchanged.

## Why

An Ed25519 signature stored today can be forged once a large quantum computer exists, and the
history a device signed is meant to stay evidence for years. Adding a second key later means
rotating every device. Requiring both keeps today's assurance if ML-DSA or its young implementation
turns out to be weak.

The composite became an RFC two months ago, so there is no draft to pin. Its `ctx` exists for
exactly this kind of separation, and other implementations already expose it.

Before, every payload was signed the same way. Only the shapes kept a heartbeat from passing as
something else.

## Rejected

- **Our own pairing of two signatures.** It would need its own analysis, and no other library
  would verify it.
- **aws-lc-rs for ML-DSA.** It is already linked, but its signing call takes no context.
- **Naming the algorithm in every envelope.** A verifier that reads it from the message can be
  talked into a weaker one. The registered key has it.

## Agent directives

- Never sign or verify outside `dira_core::signing`, and never with one component alone.
- Never change a context, the label or the order. A change is a new algorithm name.
- A new signed payload gets its own `SigningPurpose` and a vector.

## Verification

The checks above. On 2026-12-23 an independent TypeScript verifier (`@noble/post-quantum` with
`@noble/curves`) agreed on all 25 cases. That harness is not checked in. The `ml-dsa` crate has not
been independently audited.
