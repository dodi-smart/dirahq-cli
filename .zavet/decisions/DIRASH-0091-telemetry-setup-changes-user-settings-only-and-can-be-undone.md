---
id: DIRASH-0091
title: Telemetry setup changes Claude Code's user settings only, and off puts them back
status: active
guards:
  - cli/dira/src/otel_cmd/**
checks:
  - off gives back the same bytes :: cargo test -p dira --test otel_e2e
  - an endpoint in use is kept, never overwritten :: cargo test -p dira --bin dira otel_cmd::settings
origin: session
verified: false
---

## Decision

`dira otel on` writes Claude Code's **user** settings, honouring `CLAUDE_CONFIG_DIR`. It sets the
logs and metrics endpoints, their protocol and exporters, the enable flag, and
`otelHeadersHelper` = `dira otel headers`, which prints the local bearer. So the bearer is not in
the file.

- **The general `OTEL_EXPORTER_OTLP_ENDPOINT` is never written.** The per-signal variables win over
  it, so whatever else the user exports goes on as before.
- **An endpoint in use becomes a forward target** (DIRASH-0092), from the settings or the shell, with
  its headers moved to the keychain. One that is configured but not in use gets nothing.
- **`dira otel off` undoes exactly what `on` did**, from a record beside `config.toml`. A value the
  user changed since is theirs and stays. The untouched text of the file is not reformatted.

It refuses, and changes nothing, when it could not keep something working: another
`otelHeadersHelper`, a gRPC collector (unless `--no-forward`), traces over HTTP, telemetry in managed
settings, a named instance, or a settings file that is not valid JSON.

## Why

Claude Code ignores exporter variables in a repo's settings, by design.

It runs one headers helper for every HTTP exporter, and the helper wins over static headers. A
trace collector would therefore get dira's bearer in place of its own key. That the helper wins, and
that the per-signal endpoints win over a general one, was seen with 2.1.357.

## Rejected

- **`OTEL_EXPORTER_OTLP_HEADERS` in the settings.** It puts the bearer in a file people commit to
  dotfile repos.
- **Replacing the general endpoint.** It would take traces too, which have no reduced form.
- **Keeping a copy of the whole settings file to restore.** It would copy the user's secrets, and
  undo what they changed since.

## Agent directives

- Never write telemetry settings into a repo.
- Write the settings last: until then nothing points at dira.
- Any new key `on` writes goes through the record, or `off` cannot undo it.
