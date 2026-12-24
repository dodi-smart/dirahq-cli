# Getting started

Two commands.

```sh
curl -fsSL https://dirahq.sh/install | sh
dira onboard
```

The installer puts `dira` + `dirad` on your PATH and offers to register the daemon as a
login service. `dira onboard` does everything else.

Windows uses `irm https://dirahq.sh/install.ps1 | iex`; see [install.md](install.md).

---

## What `dira onboard` does

It looks at the machine, shows one plan, asks once and applies it. Running it again
changes only what is not right yet. There is no state file: every step reads its own
status from the machine.

| Step | What it does |
|---|---|
| **harness** | Wires every coding agent it finds, for all your projects |
| **skill** | Teaches those agents to use dira |
| **daemon** | Registers `dirad` as a per-user service (launchd / systemd --user / a logon task); no admin needed |
| **login** | Links this device: you approve it in your browser |
| **zavet** | Installs the knowledge plugin, scaffolds this repo's `.zavet/` |
| **repo** | Lets cloud agents (Claude Code on the web, Cursor cloud) capture this repo too, like `dira repo add` |
| **otel** | Receives Claude Code's telemetry on this machine, only with `--otel` |
| **knowledge** | Changes the knowledge sync tier, only with `--knowledge` |

A step that fails does not stop or undo the others. The summary says what is left and which
command goes on with it.

### Harness detection

Each harness is looked for two ways: its CLI on `PATH`, and its config directory under
your home. **Either signal is enough** — a harness can be installed but never run (no
config dir yet), or run via an installer that never put a CLI on `PATH`. Cursor is the
obvious case: the GUI app writes `~/.cursor` and ships no `cursor-agent` unless you ask
for it.

Already-wired harnesses are left alone. To wire only some, name them with `--harness`.

Onboarding writes **user scope** (`~/.claude/settings.json` and friends), unlike a bare
`dira init`, which defaults to the current project. You are setting up a machine, not one
checkout — project scope would silently wire only whichever directory you happened to be
standing in.

### The daemon

`dira onboard` installs `dirad` as a login service so it survives reboots. If a
bare-started daemon is already running, it is stopped first — the control socket is the
single-instance guard, so the service copy cannot bind while the ad-hoc one holds it.
This ordering is the whole reason the step exists; running `dira daemon install` by hand
after `dira daemon start` fails for exactly this reason.

If the service manager refuses (a container with no systemd session, a locked-down
launchd), it starts `dirad` without one and says so: capture works now, but will not
survive a reboot. `--no-service` leaves the daemon out.

### Linking this device

Your browser opens the cloud's approval page. Check that it shows the same code as the
terminal, and approve. Without a browser on this machine, open the printed page on any
other one. dira opens only a page on the cloud it is set to.

Local capture works without this; only sync and billables need it. Leave it out with
`--no-login` and run `dira login` later. With a one-time code from the dashboard, use
`dira device link --code`.

### The skill

`dira skill install` writes a `SKILL.md` for Claude Code (`~/.claude/skills/dira`) and one for
the other agents (`~/.agents/skills/dira`). It tells them which `dira` command answers what, and
what to ask you before running. A copy you change is never overwritten or removed.
`dira skill remove` removes it, and so does uninstalling. `--no-skill` leaves it out.

### zavet and the knowledge tier

Three things happen here.

**The plugin.** `dira zavet install` shells out to the `claude` CLI. Without `claude` on
PATH the step hands back the manual recipe (`/plugin marketplace add
dodi-smart/dirahq-zavet` from inside Claude Code) rather than half-installing.

**The scaffold.** If cwd is a git repository without `.zavet/`, the wizard runs the
plugin's own `zavet init` and `zavet adapters` against that repo root. It does **not**
run `zavet hooks install` and never writes `core.hooksPath` — that setting is exclusive
and shared with Husky, lefthook, and pre-commit. The git hooks are written to
`.zavet/githooks/`; point git at them yourself if you want them:

```sh
git config core.hooksPath .zavet/githooks
```

The scaffold is structurally complete but **semantically empty**: `RULES.md` ships with a
placeholder. Restart Claude Code and run `/zavet:init` to write your repo's actual
standing rules. Scaffolding needs a POSIX shell, so on Windows this step is skipped in
favour of `/zavet:init`.

### Cloud-agent wiring

On by default: `dira onboard` commits five files a cloud runtime (Claude Code on the
web, Cursor cloud agents) can actually use, since none of those sessions run inside your
machine's own config — `.dira/hook.sh`, `.dira/bootstrap.sh` (pinned to the running
`dira` version), `.dira/.gitattributes`, and portable hook entries in
`.claude/settings.json` and `.cursor/hooks.json`. Skip it with `--no-cloud`, or when cwd
is not inside a git repository (there is nowhere to commit into).

Re-runs only apply the delta: a repo already wired at the current version reports
`AlreadyDone` and writes nothing, and a stale one (an older pin, a hand-edited hook
script) is offered exactly the lines that changed, not a blind rewrite. The pin only
ever moves forward — a repo pinned to a version newer than the `dira` running onboarding
is left alone, never lowered.

Commit the wiring afterwards; it does nothing until it is in the repo cloud agents
actually check out. See `dira cloud init --print` for the snippets and
[cloud-runtimes.md](cloud-runtimes.md) for the per-environment setup (`DIRA_RUNNER_TOKEN`
and host allowlisting), which is separate from this step and done once per cloud
environment, not per repo.

**The knowledge tier.** Knowledge sync is a channel of its own, with its own consent —
separate from time tracking, and never implied by linking a device or by billing consent.
Onboarding leaves it as it is unless you name a tier with `--knowledge`:

| Tier | What leaves the machine |
|---|---|
| `off` | Nothing. The default. |
| `metadata` | Decision and spec ids, titles, status, guard globs, record hashes |
| `full` | All of the above, **plus record bodies**, commit trailer values, and guard check commands — the text of your decisions and specs |

The cloud's knowledge pages need `full`. The plan names what a tier sends before you agree.

Two things to know:

- Nothing syncs at all until the device is linked — an unlinked machine records the
  setting but the daemon's flush never runs.
- The tier is **half the gate**. Your cloud workspace has its own, and bodies are stored
  only when both ends say `full` (dashboard → ZAVET · KNOWLEDGE SYNC). A
  `content_not_allowed` response in the daemon log means the workspace side is still on
  metadata — that is the double gate working, not a bug.

The tier is ordinary config, changeable anytime:

```sh
dira config set sync.knowledge metadata
dira daemon restart
```

---

## Flags

| Flag | What it does |
|---|---|
| `--print` (`--plan`) | Shows the plan and changes nothing, not even the local database |
| `--yes` | Applies the plan without asking. Without a terminal it leaves the login to you |
| `--json` | One JSON object on stdout: the plan, and with `--yes` what each step did. Never asks |
| `--ci` | For a runner, see below |
| `--no-service`, `--no-login`, `--no-skill`, `--no-zavet`, `--no-cloud` | Leave a step out |
| `--otel` | Also receive Claude Code's telemetry (see [opentelemetry.md](opentelemetry.md)) |
| `--harness <id>` | Wire exactly these, repeatable: `claude`, `codex`, `gemini`, `cursor`, `opencode`, `grok` |
| `--knowledge <tier>` | Set the knowledge tier: `off`, `metadata` or `full` |

Without a terminal and without `--yes` it shows the plan and exits 0.

Exit codes: 0 when every step is done, skipped or was right already, 1 when one failed, 2 for a
wrong flag.

### On a runner

`dira onboard --ci` sets up a machine nobody sits at: it wires the agents, starts `dirad` for this
job, and links with `DIRA_RUNNER_TOKEN` when that is set. It never prompts, opens a browser,
asks the keychain, installs a service or changes the repo. The device key stays in dira's own store,
so throw the machine away afterwards.

---

## Verifying

```sh
dira doctor           # every check, with a remedy per failure
dira doctor --probe   # + an end-to-end capture proof
```

Exit codes are a contract: `0` all clear, `1` at least one warning, `2` at least one
failure. `dira doctor` diagnoses and never repairs — there is no `--fix`.

```sh
dira status           # today: engaged, agent, compute, unbilled
dira zavet status     # is the knowledge layer active for this repo?
```

---

## Doing it by hand

`dira onboard` is a guided path through commands that all still exist:

```sh
dira init [harness] [--global]   # wire one harness
dira daemon install              # register the login service
dira skill install               # teach your agents to use dira
dira login                       # link this device
dira repo add                    # let cloud agents capture this repo
dira zavet install               # install the knowledge plugin
dira config set sync.knowledge full
```

See [install.md](install.md) for installer flags and [zavet.md](zavet.md) for the
knowledge module in detail.
