# Dira — CLI & contract (open source)

<!-- dodi-badges:start -->
[![standards v1](https://img.shields.io/badge/standards-v1-0969da)](https://github.com/dodi-smart/.github#the-badge-that-brought-you-here) [![CRA gap](https://img.shields.io/badge/CRA-gap-cf222e)](https://github.com/dodi-smart/.github#the-badge-that-brought-you-here) [![autonomy L2](https://img.shields.io/badge/autonomy-L2-8250df)](https://github.com/dodi-smart/.github#the-badge-that-brought-you-here)
<!-- dodi-badges:end -->

**AI-first time tracker — *"if you can clone it, you can bill it."***

This repository is the open-source surface of **Dira**: the command-line client, the
capture daemon, and the wire contract. It is published under the
[Apache License 2.0](LICENSE).

Dira captures how you actually spend time supervising AI coding agents — human-engaged
minutes, agent wall-clock, token usage, and the git artifacts behind the work — as
**policy-free, metadata-only proofs**. Billing is resolved later, in the cloud, against
effective-dated policy.

- **Capture is policy-free & metadata-only.** Durations, counts, SHAs, session ids, tool
  names — never prompt text, file contents, or diffs. Open so you can audit exactly that.
- **Human time is de-duplicated** across concurrent sessions: one person supervising three
  agents is still one human-minute per minute. Agent wall-clock sums freely.
- **Offline-first.** Everything works with no network and no account; the cloud is an
  optional sync target.

## What's here

```
/contract     Rust source-of-truth wire schema (serde + schemars) → attestation.schema.json
/cli
  /core       capture engine: event model, accounting FSM, store, project resolver, report
  /dirad     resident daemon (tokio): ingress (loopback HTTP + UDS), accounting, store
  /dira      thin CLI client over the daemon's Unix domain socket
  /sources    per-harness hook normalization (claude_code, …)
/docs         docs/install.md (installer reference), docs/zavet.md (knowledge module)
install.sh    curl | sh installer for dira + dirad (see docs/install.md)
mise.toml     toolchain pins (rust, just)
justfile      task runner
```

## What's NOT here

The **Dira cloud** — the hosted verify/billing/policy/dashboard service — is a proprietary
service in a separate repository and is not part of this project.

The **[zavet plugin](https://github.com/dodi-smart/dirahq-zavet)** — the repo-local
knowledge layer (decision records, guard hooks, commit-trailer conventions) — is its own
product in its own repository. dira ships the optional integration only: repos that carry
`.zavet/` get their decisions, trailers, and guard events captured and correlated with
session time (`dira zavet why D-0042` = the decision *and* what it cost). See
[docs/zavet.md](docs/zavet.md).

## Install

```sh
curl -fsSL https://dirahq.sh/install | sh
```

Installs `dira` + `dirad` into `~/.local/bin` (override with `DIRA_BIN_DIR`). Targets:
macOS (universal — Apple Silicon and Intel, one download) and Linux x86_64/arm64 (static
musl — works on Alpine and old glibc alike); Windows via WSL2.

Then set the machine up:

```sh
dira onboard
```

One command: it looks at the machine, shows one plan, asks once and applies it. It wires
every coding agent it finds and teaches them to use dira, registers `dirad` as a login
service, links this device in your browser, wires the current repo for cloud agents (see
below), and installs the zavet knowledge layer. `--no-...` options leave parts out.
Running it again changes only what is not right yet. `--print` shows the plan and changes
nothing, `--yes` applies it without asking, and `--ci` is for runners. See [docs/getting-started.md](docs/getting-started.md).

```sh
dira status           # today's summary — engaged, agent, compute, unbilled
dira doctor           # is capture actually working? (add --probe to prove it end to end)
```

Describe your delivery loop as a recipe in `.dira/loop.yml` and check it offline with
`dira loop lint`: schema, references, and the loop review checks the recipe alone can
decide. [`examples/loops/dodi-factory.yml`](examples/loops/dodi-factory.yml) is a full
example; the format is in [`.zavet/specs/loop-recipe.md`](.zavet/specs/loop-recipe.md).

Prefer to do it yourself? Every step `onboard` runs is its own command — `dira init`,
`dira daemon install`, `dira login`, `dira repo add`, `dira skill install`,
`dira zavet install`.

Stay current with `dira update` — signature-verified, atomic, restarts the daemon for you,
and refreshes the current repo's cloud wiring to the new version afterward (`--no-cloud`
to opt out). See [docs/install.md](docs/install.md) for every flag/env var, air-gapped
installs, and troubleshooting.

## Build from source

The **contributor path** — build dira yourself instead of downloading a release.

```sh
mise install                 # rust + just
just test                    # unit + property tests for the accounting invariants
just install                 # build release binaries, symlink onto PATH, restart daemon
```

`just install` symlinks `target/release/{dira,dirad}` onto `$DIRA_BIN_DIR` (default
`~/.local/bin`) for a fast dogfood loop — it is **not** a real install. `dira update`
deliberately refuses to touch a `just install` dev symlink (see
[docs/install.md](docs/install.md)); re-run `just install` instead to pick up a new build.

`just dev-daemon` and `just dev-cli -- <args>` run an instance called `dev`, with its own data,
socket, port and device key, so you can work on dira beside the copy that tracks your time. See
[Side by side](docs/install.md#side-by-side-with-another-version).

```sh
dira start --label meeting  # a manual session (several may run at once)
dira stop --all
dira log 45 --note "review" # retroactive entry (bare number = minutes)
dira report --week
```

## Wiring other harnesses

`dira init` writes Claude Code **command hooks** into `.claude/settings.json`; each event
runs `dira hook claude`, which forwards the payload to the daemon over the socket. The hot
path only does a non-blocking enqueue, so the agent loop never waits on us.

Other harnesses are wired the same way — `dira init <harness>`:

| Harness | `dira init …` | How it's wired |
|---|---|---|
| Claude Code | `dira init` (default) | command hooks → `.claude/settings.json` |
| Codex | `dira init codex` | merges `[[hooks.…]]` tables into `~/.codex/config.toml` (`--print` to just print them) |
| Gemini CLI | `dira init gemini` | command hooks → `~/.gemini/settings.json` |
| Cursor | `dira init cursor` | command hooks → `~/.cursor/hooks.json` |
| OpenCode | `dira init opencode` | forwarder plugin → `~/.config/opencode/plugin/dira.js` (HTTP) |
| Grok Build | `dira init grok` | command hooks → `~/.grok/hooks/dira.json` |

The command-hook harnesses (Claude, Codex, Gemini, Cursor, Grok Build) all forward over the same
stdin→socket shim (`dira hook <harness>`); OpenCode has no command hooks, so it POSTs to the
daemon's loopback `/hooks/opencode` route instead. Each harness's own hook vocabulary is
normalized into Dira's shared event set in `cli/sources`.

### Cloud agent runtimes

Agents that run in the cloud — Claude Code on the web, Cursor cloud agents — get captured
too: `dira onboard` and `dira repo add` wire the current repo for this, or run
`dira cloud init` directly (the standalone/CI-scriptable form) to generate the same
portable, repo-committed wiring (`.dira/hook.sh`, `.dira/bootstrap.sh`, project hook
configs) that installs dira inside each session VM, captures its hook events, and syncs
attestations from there. The generated bootstrap ships with a sha256 digest pinned at
commit time (`--no-pin` to opt out), so a session VM verifies its own download without a
second network round trip. Commit the generated files. `dira cloud refresh` brings an
existing wiring up to the running dira's version (the pin only ever moves forward);
`dira update` runs it automatically for the current repo after a successful update.
`--no-cloud` opts either `dira onboard` or `dira update` out. See
[docs/cloud-runtimes.md](docs/cloud-runtimes.md).

## Cloud sync (optional)

The CLI/daemon point at the hosted cloud (`https://app.dirahq.sh`) out of the box, but
**nothing dira tracks is sent until you link the device**.

```sh
dira login                   # approve this device in your browser
dira device link --code CODE # or with a one-time code from the dashboard's Connections screen
```

Apart from that, dira counts which of its commands are used. That is anonymous, it tells you
before it starts, and `dira config set analytics.enabled off` or `DO_NOT_TRACK=1` turns it off.
[docs/TELEMETRY.md](docs/TELEMETRY.md) lists every field.

The URL is ordinary layered config (defaults → `config.toml` → `DIRA_*` env, env wins),
so pointing a checkout at a local or self-hosted cloud is one line:

```sh
DIRA_CLOUD_URL=http://localhost:3000 dira login                          # per-invocation
dira config set cloud_url http://localhost:3000                          # persistent
```

## Claude Code telemetry (optional)

`dira otel on` receives Claude Code's OpenTelemetry on your machine: real token counts and cost, compared
with the transcripts, and forwarded to your own collector if you have one. It is off by default, drops
prompts and account data before anything is stored, and never goes to the Dira cloud. See
[docs/opentelemetry.md](docs/opentelemetry.md).

## Contract

The wire schema is authored once in Rust (`/contract`) because the daemon is the producer.
`just contract` emits `contract/attestation.schema.json` and the deterministic signing
fixture `contract/testdata/signing-vector.json`. Both are drift-gated in CI; never hand-edit
them. The cloud consumes them by vendoring.

## Contributing

Contributions are accepted under the DCO (`git commit -s`) and licensed Apache-2.0. See
[CONTRIBUTING.md](CONTRIBUTING.md). "Dira" and the Dira logo are trademarks of Dodi Smart
OOD; the Apache-2.0 license does not grant trademark rights.

## Notes

- Output honours `NO_COLOR` (no SGR escapes) and `DIRA_ASCII=1` (no non-ASCII glyphs —
  `*` `+` `~` for the metric marks, `#`/`.` for bars). They are independent: a console that
  cannot draw `█` is not the same thing as a pipe. On Windows the ASCII set also turns on
  automatically when the console code page is not UTF-8, and the CLI asks the console to
  interpret ANSI escapes at startup so legacy `conhost` does not print them literally.
- Rust is managed by `mise`; run cargo via `mise exec -- cargo …` if `mise` isn't shell-activated.
- The accounting invariants (no double-count, idle-trim) are property-tested against random
  interleaved multi-session event streams — see `cli/core/src/accounting.rs`.
