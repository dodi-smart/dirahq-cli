---
name: dira
description: Use dira, the time and AI-usage tracker on this machine. Use it when the user asks how long something took, what they or their agents worked on, what AI work cost, whether their work is being tracked, to start, stop or log time by hand, or why a decision in a repo with a .zavet/ directory was made.
metadata:
  dira-checksum: "{{CHECKSUM}}"
---

# dira

dira records working time, agent time and AI usage from coding agents. A daemon, `dirad`, does the
recording by itself. You read it with `dira`. Prefer `--json` where it exists.

## Answer questions

| The user wants | Run |
|---|---|
| today at a glance | `dira status --json` |
| time and cost for a period or project | `dira report --week --json`, `--all`, `--project github.com/org/repo` |
| what was worked on | `dira sessions --json --limit 20` |
| whether tracking works | `dira doctor --json` |
| whether work reaches the cloud | `dira device status --json` |
| why something was decided | `dira zavet why <question or id>` |

`engaged` is human time without overlaps and is what gets billed. `agent` is how long agents ran.
`compute` is tokens and an estimated cost. Never add `agent` to `engaged`. When dira has no figure,
say so; do not write 0.

## Record time

Only when the user asks:

```sh
dira start --activity meeting --note "sprint planning"
dira stop
dira log 1h30m --activity "code review"
```

A note is synced to the user's workspace. Write what they said, never code, prompts or secrets.

## Fix tracking

Run `dira doctor` first. It names the command for each problem. Common ones:

- the daemon is down: `dira daemon restart`
- the machine was never set up: `dira onboard --print` shows a plan, `dira onboard --yes` applies it
- the device is not linked: ask the user to run `dira login`. They approve it in their browser

## Ask before

`dira nuke` deletes all local history. `dira device unlink`, `dira device rotate-key`,
`dira config set`, `dira daemon uninstall` and `dira update` change the user's setup. Run them only
when the user asked for exactly that.
