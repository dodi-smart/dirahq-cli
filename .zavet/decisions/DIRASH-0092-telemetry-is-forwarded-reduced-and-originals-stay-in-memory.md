---
id: DIRASH-0092
title: Telemetry is forwarded reduced; an original goes only where asked and never to disk
status: active
guards:
  - cli/dirad/src/otel/forward.rs
  - cli/core/src/otel/config.rs
  - cli/core/src/otel/encode.rs
checks:
  - a dead collector holds up nothing and no header shows :: cargo test -p dirad --test otel a_dead_collector
  - each target resumes where it stopped :: cargo test -p dirad --test otel a_target_resumes
  - an original is unchanged and never written down :: cargo test -p dirad --test otel an_original
origin: session
verified: false
---

## Decision

The user can name collectors of their own (`dira otel target add`). None exist by default. Each
signal to each target is a lane with its own task, backoff and progress.

- **Reduced is the default.** The export is built from the stored rows, so it cannot hold more than
  they do. It keeps Claude Code's names, so existing dashboards still find their data. The lane
  keeps a cursor in the store and resumes after an outage or a restart. A new target starts from now; one
  added again, with a corrected key say, goes on from where it was.
- **`--original` is per target.** It passes on the bytes that arrived, and only if every resource in
  them is from a known harness. They wait in memory only: 64 exports or 32 MB, oldest dropped first.
  Traces have no reduced form, so they need it.
- **Retries** use `dira_core::sync::Backoff` (DIRASH-0031), 5 seconds to 5 minutes, and honour
  `Retry-After`. A 400 or 422 is counted and skipped, a 413 is sent again in smaller parts, and
  everything else waits, a 401 included: the user can fix a key, and the rows are still there.
- **Header values are secrets.** They are in the keychain, or in dira's owner-only store where there
  is none. The config holds only their names. After a failure they are read again after five minutes
  or on a reload, because each read can raise a system dialog (DIRASH-0086). An endpoint with a password or a query is refused.
  Redirects are not followed, since that would hand the headers to another host.

Delivery is at least once. A crash between a send and its cursor write repeats that page.

## Why

A harness has one endpoint per signal. Without forwarding, turning dira on would take the data away
from the collector a team already watches.

Forwarding the original by default would pass on the email, and prompts if a flag is on, from a tool
whose promise is that it does not.

## Rejected

- **One queue per target.** A collector without a metrics path would then block its logs.
- **A payload column for the queue.** It could hold content (DIRASH-0085). The rows are the queue.
- **Spilling originals to disk.** It is the content dira promises not to write.
- **gRPC.** Every collector that speaks it also takes HTTP, and it would add a large dependency.

## Agent directives

- Never await a target on the request path or in the store writer.
- Never put a header value, a URL or a response body in a log line, status or error.
- Never write an original to disk, compressed, encrypted or otherwise.
