---
id: DIRASH-0103
title: Only a session that coordinates is an orchestrator, and a change to the lineage rules re-sends ended rollups once
status: active
supersedes: [DIRASH-0041, DIRASH-0042, DIRASH-0044, DIRASH-0045]
guards:
  - contract/src/lib.rs
  - cli/core/src/orchestration.rs
  - cli/core/src/runs.rs
  - cli/core/src/report.rs
  - cli/core/src/store.rs
  - cli/core/src/sync/batch.rs
  - cli/sources/src/claude_code.rs
  - cli/dirad/src/state.rs
  - cli/dirad/src/sync.rs
  - cli/dirad/src/writer.rs
  - cli/dira/src/session_titles.rs
checks:
  - tool arguments never survive normalization :: cargo test -p dira-sources tool_input_yields_evidence_but_never_survives_normalization
  - several repos in one command yield no evidence :: cargo test -p dira-core --lib orchestration::tests::several_distinct_repos_in_one_command_are_ambiguous
  - attribution, links and a spawner's repo end to end :: cargo test -p dirad --test orchestration
  - repo-less orchestrator time is its own report line :: cargo test -p dira-core --lib report::tests::orchestrator_repo_less_time_is_its_own_line_not_unresolved
  - a spawner keeps its repo :: cargo test -p dira-core --lib orchestration::tests::a_session_that_spawns_from_its_repo_keeps_the_repo
  - a spawner heads its run with its own repos :: cargo test -p dira-core --lib runs::tests::a_spawner_heads_its_run_with_its_own_repo_and_reach
  - a repo-less scratch session is ordinary :: cargo test -p dira-core --lib orchestration::tests::a_scratch_only_session_with_no_spawn_and_no_repo_is_ordinary
  - first repo evidence flips a scratch session on :: cargo test -p dira-core --lib orchestration::tests::a_scratch_session_that_later_resolves_a_repo_flips_to_orchestrator
  - a scratch session that spawns is an orchestrator :: cargo test -p dira-core --lib orchestration::tests::spawning_from_scratch_or_from_no_repo_marks_an_orchestrator
  - a repo-less scratch session has no orchestration report line :: cargo test -p dira-core --lib report::tests::a_repo_less_scratch_session_is_unresolved_not_orchestration
  - a repo-less scratch session ships no lineage :: cargo test -p dirad --lib state::tests::a_repo_less_scratch_session_ships_no_orchestration_lineage
  - the verdict flip still ships one partial :: cargo test -p dirad --lib state::tests::lineage_changes_ship_one_partial_each_whatever_the_age
  - the rebuilt rollup equals the normal ended rollup :: cargo test -p dira-core --lib sync::batch::tests::a_lineage_resend_rollup_equals_the_normal_ended_rollup_over_the_same_history
  - a session whose last event is not an end is not re-sent :: cargo test -p dira-core --lib sync::batch::tests::a_session_whose_last_event_is_not_an_end_is_not_resent
  - re-send batches carry only sessions :: cargo test -p dira-core --lib sync::batch::tests::lineage_resend_batches_carry_only_sessions
  - the store lists only definitely-ended sessions :: cargo test -p dira-core --lib store::tests::ended_sessions_since_lists_only_sessions_whose_last_event_is_an_end
  - a re-send after a normal sync double counts nothing and moves no cursor :: cargo test -p dirad --lib sync::tests::a_lineage_resend_after_a_normal_sync_double_counts_nothing_and_moves_no_cursor
  - the marker gates the pass :: cargo test -p dirad --lib sync::tests::the_lineage_resend_runs_when_the_marker_is_missing_or_older_and_not_when_current
  - a failed pass writes no marker :: cargo test -p dirad --lib sync::tests::a_failed_lineage_resend_leaves_the_marker_unwritten_and_resumes
  - an unlinked device is a silent no-op :: cargo test -p dirad --lib sync::tests::the_lineage_resend_is_a_silent_no_op_while_unlinked_or_unconfigured
origin: session
verified: false
---

## Decision

Combines DIRASH-0041, DIRASH-0042, DIRASH-0044 and DIRASH-0045.

**Who is an orchestrator.** A session that spawned a child, or that worked from a Claude Desktop scratch workspace and
resolved at least one repo. In both cases it never resolved a repo from a cwd outside every scratch workspace.

- A session that spawns from its own repo is a spawner. It keeps its sticky project and `repoCanonical`, has no `role`,
  and lists the repos it touched in `repos`. It heads a run because its children name it as their parent.
- A scratch session that spawned nothing and resolved no repo is ordinary. It ships no `role`, `workspaceRef` or
  `repos`, and its repo-less time is ordinary unresolved time.
- The verdict can flip later, on the first repo evidence for example. The live registry then ships a partial, as for any
  other lineage change.

**Which repo an event gets.** The cwd decides first, then the tool call's own input (`cd`, `git -C`, `gh -R`,
`gh api repos/…`, file paths), and only when every piece names the same repo.

**Repo-less orchestrator time** is reported as an orchestration bucket, never as unresolved and never moved onto a repo.

**Links.** A child links to its parent by host session id (`local_<uuid>`), matched against the id that the parent's
`start_session` call returned.

**On the wire.** `role`, `repos` and `workspaceRef` are authoritative on every rollup. An absent field means "not set",
so a newer rollup takes back an older verdict.

**A rule change re-sends ended rollups once.** `orchestration::LINEAGE_RULES_VERSION` (2 today) names the generation of
the lineage and branch rules. The `meta` key `lineage_rules_version` holds the generation last re-sent; missing reads
as 0. When the build is newer, the sync task rebuilds the final rollup of every session that ended in the last 30 days
and sends it once, after a healthy regular flush. It writes the marker only after every batch was acknowledged.

- Only sessions whose latest event is a `session_end`, and only `sessions`: no intervals, token rows or artifacts, and
  no cursor moves. Nothing goes out as a partial. A session with no agent time is skipped.
- `build_sessions` rebuilds the rollup from the stored history, so its times and prompts match the first send while that
  history is complete.
- The transport is the one flushes use: chain, signature, pacing between batches (D-0020) and `Backoff` (DIRASH-0031).
  A failure backs off on its own clock and never holds up normal sync. An unlinked device or a missing cloud URL is a
  silent no-op that writes no marker.

## Why

Orchestrators never `cd` in a way the hook's cwd shows. With the cwd alone they stayed unresolved or were pinned to the
first repo they touched. Tool input and output are content (D-0001), so the daemon reads them only to derive a repo ref
or a child id and drops them right away. Session titles can paraphrase a prompt, so they are content too.

Coordination time is real work that no single repo describes. Putting it on a repo would bill one client for another's
fan-out.

Treating every spawning session as an orchestrator took the repo from worktree sessions that only called
`start_session`, and the cloud could not group them. Treating every scratch session as one was wrong too: a single
hourly scheduled task that refreshed dashboards made up 39 of 57 "orchestrators" in production, with its time in a
bucket that stays unverified.

The wire says "not an orchestrator" by omission. If a receiver kept the last value it saw, a wrong verdict could never
be cleared.

An ended rollup ships once, so after a rule change the cloud would keep the old verdict. Only the device holds the
events needed to work it out again.

## Rejected

- **Splitting coordination time across the children's repos.** It invents an attribution policy the accounting core does
  not have.
- **Reading `pr-link` records from transcripts.** The hooks already carry the evidence, and dira does not tail logs.
- **Picking the first repo when a command names several.** That is how work lands on the wrong client.
- **A `SessionRole` value for a run head.** The parent link says it, and every ordinary rollup would carry the field.
- **Keeping spawners as orchestrators and fixing the grouping in the cloud.** The repo is lost on the device, and the
  cloud cannot recover it.
- **An explicit "none" role.** Omission already means none for every other optional field.
- **Only relabelling scratch sessions on screen.** The role drives cloud runs, billing and assurance.
- **Requiring a spawn.** A scratch session that clones and works `repos/x` coordinates even if it spawns no one.
- **Recomputing lineage in the cloud.** It has no events, cwds or spawn records.
- **A manual re-send command.** Every device stays wrong until its owner runs it, again after each rule change.
- **Re-sending ended sessions as partials.** A partial has no end, so the cloud can reopen the session.
- **Re-sending intervals.** They are the billable truth, and sending them twice risks counting time twice.

## Agent directives

- Never store or send a tool argument, tool output or session title. Store only the derived ref, digest or id.
- Never register a scratch workspace in `repo_dirs`. Register only the directory the repo resolved from.
- Never give an orchestrator a single `repo_canonical`. Use `repos`.
- Never derive `orchestrator` from scratch alone, and never for a session that resolved a repo from a cwd outside a
  scratch workspace, whatever it spawned.
- Keep `workspace_ref`, `role` and `repos_touched` gated on the verdict, so that a repo-less scratch session looks like
  an ordinary one on the wire. `observe` counts a flip of the verdict as a lineage change.
- Never treat an absent `role`, `repos` or `workspaceRef` as unknown.
- Keep runs a display lens. Never change per-session or per-repo totals to build one. Count a non-orchestrator member's
  `project` and `repos` together in a run's repos.
- Keep `cli/core/src/runs.rs` and the cloud's `planRuns` and `assembleRuns` on the same rules.
- Bump `LINEAGE_RULES_VERSION` when a change to `SessionLineage`, `SessionBranch` or the role, repo or workspace
  derivation can change a rollup for events already stored.
- Never send a partial, interval, token row or artifact from the re-send, and never advance a cursor in it. Write the
  marker last, and not on a skip.
- Keep the re-send off foreground CLI paths and out of the regular flush's failure handling. Keep its store reads on the
  probe-filtering path (DIRASH-0023) and bind times through `StoredAt` (DIRASH-0043).

## Verification

The checks above cover each rule. That titles never reach the wire is not checked mechanically: a reviewer must confirm
that only the renderer reads `session_titles`. The re-send was not verified against the live cloud.

## Open questions

- A session in a cwd that is neither a repo nor scratch, and that names a repo only through tool evidence (`gh -R`),
  counts as having resolved a repo outside scratch. If it also spawns, it becomes a spawner pinned to that repo.
- A scheduled task that runs `gh -R` against a repo from its scratch workspace counts as an orchestrator.
- A session with some events already compacted rebuilds from the rest. Its counts can come out lower and its role can be
  judged on less evidence. The cloud keeps the larger counts.
