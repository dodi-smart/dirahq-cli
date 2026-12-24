---
id: DIRASH-0099
title: Onboarding shows one plan and asks once, and content is only sent when it was named
status: active
amends:
  - DIRASH-0029
  - DIRASH-0030
  - DIRASH-0086
guards:
  - cli/dira/src/onboard/**
  - cli/dira/src/repo_cmd.rs
checks:
  - a plan changes nothing and `--yes` applies it :: cargo test -p dira --test onboard_e2e json_is_the_plan
  - a failed step hides nothing and exits 1 :: cargo test -p dira --test onboard_e2e a_failed_step_hides_nothing
  - "`--yes` never turns on content or telemetry" :: cargo test -p dira --bin dira yes_never_turns_on
  - a runner links by token and leaves nothing behind :: cargo test -p dira --test onboard_e2e ci_links_by_token
  - a runner's install never asks the keychain :: cargo test -p dira-core --lib never_asks_the_keychain
origin: recorded
verified: false
---

## Decision

`dira onboard` reads the machine, prints everything it would do, asks one question and then runs the
steps. The rules of DIRASH-0029 stay: no step ends the run, a second run changes only what is not
right, and detection never writes. What changes:

- **One question instead of one per step.** `--no-...` options leave parts out.
- **Knowledge content needs `--knowledge`.** Without it the tier stays as it is, with `--yes` too.
  With it, the plan shows `KNOWLEDGE_DISCLOSURE`. This replaces the prompt of DIRASH-0030, whose
  default answer was `full`.
- **Claude Code's telemetry needs `--otel`.**
- **New steps:** the browser login instead of a typed code, the dira skill (DIRASH-0100), and
  telemetry. The repo step is also a command, `dira repo add`: the cloud wiring, plus telling the
  daemon about the repo.
- **`--json`** prints one object and never asks. Without `--yes` it is only the plan.
- **`--ci`** is for a runner: hooks, a daemon for this job, and a link by `DIRA_RUNNER_TOKEN`. No
  prompt, browser, login service, plugin, skill or change to the repo. Its device key stays in the
  store. The keychain is never asked, by `dira` or `dirad`, from then on (`secrets_in_store`).
- **Exit codes:** 0, or 1 when a step failed.
- **Linux without a systemd user session** gets a plain daemon, and the summary says a reboot stops
  it. `dira daemon install` refuses there: it used to report success with no daemon running.

## Why

Nine prompts in a row are answered without reading. One list can be read, and what it does not say
does not happen.

With a single question, a content tier that defaults to `full` would be consent by implication,
which DIRASH-0030 rejects. So it left the default plan. Sending less is the side to err on.

A runner's keychain can open a dialog nobody will answer (DIRASH-0086).

## Rejected

- **Keeping a second prompt for knowledge.** It breaks "asks once", and `--yes` would still have to
  pick an answer.
- **Using `DIRA_RUNNER_TOKEN` without `--ci`.** A token left in a shell would link a person's laptop
  as a runner.

## Agent directives

- A step that sends more than metadata, or changes what another tool sends, is never part of the
  default plan.
- The plan and the step decide from the same function (`login_plan`, `cloud_plan`).
- With `--json`, print nothing to stdout but the report. The steps' own output goes to stderr.
