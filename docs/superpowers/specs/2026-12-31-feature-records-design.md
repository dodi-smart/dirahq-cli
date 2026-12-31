# Capture and sync zavet feature records

Status: proposed, 2026-12-31. Nothing here is built. It is the starting point for a design session.

Base: the `v1` line, read at `9db1617`. Every file, table and contract named here is the one on `v1`, and the work
lands on `v1`. The 0.x code on `develop` is out of scope, with one exception under Fixtures.

zavet plans a third kind of record next to decisions and specs: `.zavet/features/<slug>.md`, one per thing a
person can do in the app. The format belongs to `dirahq-zavet`
(`docs/superpowers/specs/2026-12-31-feature-records-design.md`). This spec covers what dira does with it:
capture, store, show and send. The cloud side has its own spec in its repository.

## Why dira needs to know

Without this, features stay inside one repository. With it, dira can say how much work went into a feature,
which sessions touched it, and which features have no recent work at all. The cloud can show features across
repositories.

A second gap shows up at the same time. dira never notices that a spec file was deleted. A team that clears out
old specs keeps seeing them, and the cloud keeps them for good. Features would inherit that.

## Goals

- A committed feature record is captured the way a native spec is, with or without the zavet plugin installed.
- Feature titles and links sync at the `metadata` tier. Their prose syncs only at `full`.
- `dira zavet features` lists them, with staleness and branch presence.
- A spec or a feature that is gone from the default branch is marked as removed, here and in the cloud.

## Not goals

- Running the app, storing test results, or reading `.zavet/APP.md`. dira does not capture that file.
- Working out which decisions hold for a feature. It follows from guards and paths, and the reader derives it.
- Changing what happens to decisions. They are append-only and never marked as removed.

## How it works today

| Fact | Where |
|---|---|
| Native decisions and specs are parsed in Rust from committed blobs. The plugin is not involved | `zavet_sweep` in `cli/dirad/src/capture.rs`, `parse_spec` in `cli/core/src/zavet.rs` |
| `zavet specs --json` is used only for specs that a framework owns | DIRASH-0039, `cli/dirad/src/zavet_sources.rs` |
| Deleted files never reach capture | `changed_of` in `cli/core/src/project.rs` keeps only added, modified, renamed and copied |
| No native row is ever marked as removed, on purpose | DIRASH-0026 |
| Framework units are marked as removed, only on the default branch | `persist_units`, `removed_capture` |
| A batch's id is built from a fixed list of item kinds | `knowledge_batch_id` in `cli/core/src/sync/knowledge.rs` |
| `emit` drops an event that has no valid decision id | `parse_guard_event` in `cli/core/src/zavet.rs` |

## Approaches

| Approach | For | Against |
|---|---|---|
| **A. A Rust parser, like native specs (chosen)** | Works without the plugin. Reads committed blobs, so first sight and session are right. Reindex works | A second implementation of the format, held together by the shared fixtures |
| B. Ask the plugin through `zavet features --json` | One parser | No features on a machine without the plugin. It answers for one checkout now, not for a commit in the past |
| C. Store features as specs with a new `source_kind` | No new table | Every reader of specs must learn to leave them out, and a feature and a spec may share a slug |

A follows the reason native specs are parsed here. B stays right for framework units, whose formats live only in
zavet.

## Changes

### Parse

- `parse_feature` in `core/src/zavet.rs`, sharing the list, comment and quote rules with `parse_spec`.
- `is_feature_path`: flat, `.md`, not a dot-file, under `.zavet/features/`.
- Keys: `title`, `verified`, `date`, `paths`, `who`, `apps`, `spec`, `checks`. Unknown keys are ignored.
- The rule for paths with brackets, which zavet changes in its slice 0: a pattern equal to the path matches it.
- `parse_decision` gains `seen:`, the commits or pull requests where a mistake happened (slice 3).

### Fixtures

`cli/core/testdata/zavet-dialect/` gains `features/` and three goldens: `features-meta.tsv`,
`feature-paths.tsv` and `feature-checks.tsv`. This directory is the original, and zavet's CI compares its copy
with the one on **`develop`** here, not on `v1`. There are two ways out while `v1` is open:

- zavet's CI compares with `v1` until `v1` is merged, the way the cloud's contract check already does (the default);
- the fixtures land on `develop` too, which means the 0.x parser must pass them.

### Store

| Table | Columns |
|---|---|
| `zavet_features`, key (repo, slug) | title, verified, date, spec, who, apps, path, body_md, content_hash, first and last commit, created and updated, source_session, removed_at, removed_commit, touched_seq |
| `zavet_feature_paths` | repo, slug, glob |
| `zavet_checks` | existing, with a new `subject_kind` of `feature` |
| `zavet_specs` | gains `removed_at` and `removed_commit` for native specs |

DIRASH-0081 decides the migration: an edit to `0001_store.sql` if this lands before 1.0.0 is on `main`, a new
file after that. `REINDEX_PATHS` gains `.zavet/features`.

### Removed records

This changes DIRASH-0026 for living records only, so it needs a decision of its own that amends it.

DIRASH-0026 rejects deleting rows, because a `git rm` on one branch would erase knowledge for every branch and
break id allocation. Both reasons still hold for decisions. Specs and features have no allocated ids, and a mark
is not a deletion:

**What proves that a record is gone.** Not its absence. The store also holds records that were captured on a branch
and never merged, and a local `main` may be old. The proof is a commit: the history of the default branch
(`origin/HEAD`, else a local `main` or `master`) holds a commit that deleted the file, and the file is not in that
branch's tree now.

- `removed_at` is the time of that commit, and `removed_commit` its id. Every device finds the same values.
- The search is over the branch's full history, not over the commits capture walks. `diff-tree` lists nothing for a
  merge commit, so a deletion that arrives with a merge would be missed.
- No default branch, a shallow clone or a failed git call means unknown, and changes nothing.
- A record that is in the tree again clears the mark.
- The row stays and is listed under "removed", never hidden without a count.
- A rename is a removal of the old slug and a first sight of the new one. Capture does not ask git for renames, and
  the new row does not inherit the old one's first commit or session (DIRASH-0032).
- It runs in the capture sweep only when the sweep sees a change under `.zavet/`, and once in
  `dira zavet reindex`, which finds what was deleted long ago.

### Contract

`KnowledgeBatch` gains `features: Vec<KnowledgeFeature>`, with `serde(default)` and skipped when empty. Every
field after the first three is optional:

| Field | Tier |
|---|---|
| `repoCanonical`, `slug`, `path` | metadata |
| `title`, `verified`, `date`, `spec`, `who`, `apps`, `paths` | metadata |
| `recordSha`, `firstCommit`, `lastCommit`, `createdAt`, `updatedAt`, `sourceSession`, `removedAt`, `removedCommit` | metadata |
| `checks[].label` | metadata |
| `checks[].command`, `bodyMd` | full |

`KnowledgeSpec` gains `removedAt` and `removedCommit`. `KnowledgeDecision` gains `seen` in slice 3. The change is additive, so
`SCHEMA_VERSION` stays 1.0.0 (DIRASH-0102).

Places that are easy to miss:

- **`knowledge_batch_id` must include features.** Without it, two batches that differ only in features share an id,
  and the cloud skips the second as a repeat.
- **For specs and features the id must hold `recordSha`, `lastCommit` and `removedCommit`.** A mark does not change
  `recordSha`. And a file that is deleted and then restored with the same text would give the first id again, so the
  cloud would never hear of the restore. Restoring takes a commit, so `lastCommit` tells the two apart.
- `strip_content` must clear `bodyMd` and `checks[].command`.
- `KNOWLEDGE_DISCLOSURE` in onboarding must name feature text in the same commit. That does not reach people who
  said yes to `full` earlier. DIRASH-0030 wants a question of its own, so for them feature text stays at home, and
  `dira doctor` says how to turn it on, until they say yes once. Metadata is sent as for specs.
- `sign_vector` and the test that no content field crosses must be filled with a feature.
- A new `knowledge_cursor_features`, reset together with the others.

`who` holds role names such as `owner`, never people. The zavet template says so.

### Show

- `dira zavet features`: slug, title, spec, staleness, branch presence. `--removed` lists the rest.
- `dira zavet wiki` gains a Features part.
- `dira zavet why <slug>` accepts a feature.
- `dira doctor` reports a feature that names a spec the store has never seen.

## Order with the cloud

The present cloud answers a batch with an unknown section as if all was filed, then drops that section. dira
moves its cursor, and the records never arrive. A batch that holds **only** features is answered with 403
`knowledge_disabled`, because the cloud reads the repository from sections it knows. dira then backs off as if
the workspace had opted out.

So the order is fixed, for features and for `removedAt` on specs alike. A cloud that does not know the field files the
spec and drops the mark:

1. The contract types land here, with nothing filling them.
2. The cloud vendors the contract, files the new parts, and is deployed.
3. A dira release starts to send.

A new cursor starts at zero, but it only sends what the store holds, and capture reads only commits after its last
one. Features committed before the upgrade are not in the store. As DIRASH-0028 rules out a silent reindex,
`dira zavet features` and `dira doctor` say when the checkout has records the store has never seen, and name
`dira zavet reindex`.

## Order of work

| Slice | Contains |
|---|---|
| 0 | The bracket rule. `removed_at` for native specs, locally, with the amending decision. The two fields on `KnowledgeSpec`, filled only once the cloud stores them |
| 1 | Parser, fixtures, tables, capture, reindex, `dira zavet features`. Local only |
| 2 | Contract, batch id, cursor, tiers, consent question. Sends only after the cloud is deployed |
| 3 | `seen:` on decisions |

Slice 0 is useful with no feature record in sight. Slice 1 starts only after the format was tried by hand on two
real apps, which the zavet spec requires. The contract types of slice 2 wait for that too, because a published field
is hard to take back.

## How we know it works

- The fixture goldens match in both repositories.
- A spec deleted in a merge commit is marked. One that was captured on a branch and never merged is not. Neither is
  one missing from a stale local `main`.
- Live, removed, then restored with the same text gives three different batch ids.
- Two batches that differ only in one feature have different ids.
- A person at `full` from before the upgrade sends no feature text until they agree.
- At `metadata`, a serialized batch holds no `bodyMd` and no `command`.
- A batch without features is byte for byte what it was before, so old signatures still verify.
- An unchanged feature is not sent twice.

Living specs to update when this is built: `capture-pipeline` and `knowledge-sync`.

## Open questions

1. Does this ship in 1.0.0 or in a release after it? Before 1.0.0 is on `main`, the tables go into the baseline
   and the contract changes with no installed client to think of. After it, 1.0.0 stays small. The default is to
   put slice 0 into 1.0.0 and all of the feature work after it.
2. Is `who` metadata? It names roles, but it says how an app is organised. The default is metadata.
3. Should sessions be linked to features through the files they touched, here or only in the cloud? The default
   is the cloud, on view.
4. Is a removed spec worth showing in the wiki at all? The default is one line with a count.
