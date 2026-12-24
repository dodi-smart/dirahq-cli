---
id: DIRASH-0100
title: The dira skill carries its own checksum, so dira replaces and removes only what it wrote
status: active
guards:
  - cli/dira/src/skill.rs
  - cli/dira/templates/dira-skill.md
checks:
  - written, updated and removed, and never a changed or linked copy :: cargo test -p dira --bin dira skill::tests
origin: recorded
verified: false
---

## Decision

`dira onboard` and `dira skill install` write a `SKILL.md` that teaches agents to use dira. There are
two copies: `~/.claude/skills/dira` (or under `CLAUDE_CONFIG_DIR`) for Claude Code, and
`~/.agents/skills/dira`, which Codex, Gemini CLI, Cursor, OpenCode and Grok Build read.

The file holds a checksum of itself. When it still fits, some dira wrote the file and nobody changed
it, so it may be updated or removed. Otherwise it is left alone, like one behind a link.

`dira update` refreshes copies that exist. The uninstallers run `dira skill remove`.

## Why

Without a mark, an update would overwrite what a person added, or never update at all. A state file
could disagree with the disk.

## Rejected

- **One copy per harness.** Several of them read more than one place and would list it twice.
- **A plugin for each harness.** Six formats for one text.

## Agent directives

- The skill says what to ask the user before doing. Keep destructive commands in that list.
- Never write project-scope skills: a repo's files are the team's.
