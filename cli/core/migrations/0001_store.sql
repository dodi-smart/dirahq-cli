-- The dira 1.0 local store.
--
-- One baseline: 0.x databases are never upgraded into it. A 0.x file is refused
-- before anything opens it for writing (`store/compat.rs`, DIRASH-0080), so
-- nothing here has to repair older rows. Until 1.0.0 ships, edit this file in
-- place; after that, add a new migration.
--
-- Content never lands here (D-0001): ids, times, counts, closed words, paths
-- and hashes only. The exceptions are the user's own `note` on a manual session,
-- commit subjects and zavet record bodies, none of which are captured from a
-- harness.
--
-- TEXT time columns that are compared or ordered hold one fixed-width UTC form,
-- bound only through `StoredAt` or `RawAt` (DIRASH-0081).

-- ---------------------------------------------------------------- capture ----
-- Append-only event log. Derived state (sessions, intervals, attestations) is
-- rebuilt by replaying it. Old, synced rows are compacted away by
-- `Store::compact` into `human_signals` and `session_history`.
CREATE TABLE events (
    id             TEXT PRIMARY KEY,   -- ULID, monotonic
    at             TEXT NOT NULL,      -- StoredAt
    session_id     TEXT NOT NULL,
    harness        TEXT NOT NULL,
    kind           TEXT NOT NULL,
    cwd            TEXT,
    project        TEXT,               -- canonical repo ref, e.g. github.com/org/repo
    identity_email TEXT,
    branch         TEXT,               -- session branch, if any
    tool           TEXT,               -- tool name, never its arguments
    label          TEXT,
    activity       TEXT,
    note           TEXT,               -- the user's own `--note` on a manual session
    spec           TEXT,               -- spec slug the session works under
    -- Orchestration lineage (DIRASH-0041): ids and an opaque workspace digest.
    -- They roll up first-non-null per session, except `spawned` (one child per
    -- `start_session` call).
    host_session   TEXT,
    workspace      TEXT,
    spawned        TEXT,
    parent_session TEXT,
    -- What started the session when it was not a person (DIRASH-0046).
    -- `trigger_name` is the slug of an existing scheduled-tasks directory.
    trigger        TEXT,
    trigger_name   TEXT
);

CREATE INDEX idx_events_at ON events (at);
CREATE INDEX idx_events_project ON events (project);
-- Serves per-session scans in time order, and plain session lookups.
CREATE INDEX idx_events_session_at ON events (session_id, at);
-- A child resolves its parent through the event that spawned its host id.
CREATE INDEX idx_events_spawned ON events (spawned) WHERE spawned IS NOT NULL;

-- What compaction keeps of the events it deletes (DIRASH-0082).
--
-- Human time is de-duplicated across every session at once, so no per-session
-- or per-day sum of it can be added back up. The signals themselves are kept
-- instead: when and for which session and project, nothing else. A report
-- computes human time over these plus the live events, exactly as it did before
-- compaction.
CREATE TABLE human_signals (
    at         TEXT NOT NULL,          -- StoredAt
    session_id TEXT NOT NULL,
    project    TEXT
);

-- Agent time never overlaps between sessions, so a per-session sum is enough.
-- `last_at` and `last_opens_span` are the last compacted event: the gap from it
-- to the session's next event is still open and is counted by the reader (or
-- the next compaction), so a session cut by compaction loses no time.
CREATE TABLE session_history (
    session_id           TEXT PRIMARY KEY,
    project              TEXT,         -- first repo the session resolved
    agent_seconds        INTEGER NOT NULL,
    had_activity         INTEGER NOT NULL,
    last_at              TEXT NOT NULL, -- StoredAt
    last_opens_span      INTEGER NOT NULL,
    -- The evidence behind the orchestrator verdict (DIRASH-0044), not the
    -- verdict: later events can still change it.
    spawned              INTEGER NOT NULL,
    scratch              INTEGER NOT NULL,
    repo_outside_scratch INTEGER NOT NULL
) WITHOUT ROWID;

-- Session facts the event log does not carry, counted from the hook's tool
-- input, which is then dropped (DIRASH-0052). Claude Code announces one
-- compaction twice, as `PostCompact` and as `SessionStart(source=compact)`, and
-- an older wiring sends only the second. The two are counted apart and read as
-- the larger one, so each compaction counts once (DIRASH-0083).
CREATE TABLE session_facts (
    session_id         TEXT PRIMARY KEY,
    lines_added        INTEGER NOT NULL DEFAULT 0,
    lines_removed      INTEGER NOT NULL DEFAULT 0,
    compactions_ended  INTEGER NOT NULL DEFAULT 0,  -- PostCompact
    compactions_resumed INTEGER NOT NULL DEFAULT 0  -- SessionStart(compact)
);

-- Files a session's tools touched, as path hashes, to count them distinct.
CREATE TABLE session_paths (
    session_id TEXT NOT NULL,
    path_hash  TEXT NOT NULL,
    PRIMARY KEY (session_id, path_hash)
) WITHOUT ROWID;

-- Token usage from harness transcripts, one row per API request (DIRASH-0084).
-- A sibling metric to time, never a billing base. `id` is the uuid of the first
-- transcript line of the request and is the wire id. `request_id` is the
-- provider's request id (the message id where a transcript has none); it is
-- what makes a request count once however many lines repeat its usage, and what
-- joins this table to `otel_api_requests`. Shipped by rowid (D-0018).
CREATE TABLE token_usage (
    id           TEXT PRIMARY KEY,
    request_id   TEXT,
    at           TEXT NOT NULL,        -- RawAt
    session_id   TEXT NOT NULL,
    project      TEXT,
    model        TEXT NOT NULL,
    input        INTEGER NOT NULL,
    output       INTEGER NOT NULL,
    cache_read   INTEGER NOT NULL,
    cache_create INTEGER NOT NULL,
    cache_create_1h INTEGER NOT NULL DEFAULT 0,  -- the part of cache_create kept for one hour
    est_cost     REAL                  -- bundled-pricing estimate, USD (a label)
);

CREATE UNIQUE INDEX idx_token_usage_request ON token_usage (request_id)
    WHERE request_id IS NOT NULL;
CREATE INDEX idx_token_usage_session ON token_usage (session_id);
CREATE INDEX idx_token_usage_at ON token_usage (at);

-- --------------------------------------------- reduced OpenTelemetry data ----
--
-- Filled by the OpenTelemetry receiver (DIRASH-0085, DIRASH-0090). It reduces each
-- record to these columns and drops the rest, so there is no attributes or body
-- column to leak through: no prompt, tool argument, output, error text, path or
-- account id. `id` is the receiver's idempotency key, since exporters retry.
-- `prompt_id` groups what one prompt caused. `seq` is what a forward cursor
-- counts (DIRASH-0092). AUTOINCREMENT, so an emptied table never reuses one.
-- Pruned with the raw events.

-- One `api_request` or `api_error` event. A request can log several, so rows are
-- summed and never collapsed by `request_id`. Joined to `token_usage` on it.
CREATE TABLE otel_api_requests (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    id              TEXT NOT NULL UNIQUE,
    at              TEXT NOT NULL,     -- StoredAt
    session_id      TEXT NOT NULL,
    harness         TEXT NOT NULL,
    prompt_id       TEXT,
    request_id      TEXT,              -- absent when the request never got one
    model           TEXT,
    -- Who asked: the conversation, a subagent, a key or quota check, or
    -- another background request of the harness.
    source          TEXT CHECK (source IN ('main', 'subagent', 'check', 'other')),
    outcome         TEXT NOT NULL CHECK (outcome IN ('ok', 'error')),
    status_code     INTEGER,           -- HTTP status of a failed attempt
    attempt         INTEGER,
    duration_ms     INTEGER,
    input           INTEGER,
    output          INTEGER,
    cache_read      INTEGER,
    cache_create    INTEGER,
    cache_create_1h INTEGER,           -- the part of cache_create billed at the 1-hour rate
    fast            INTEGER NOT NULL DEFAULT 0 CHECK (fast IN (0, 1)),
    cost_usd        REAL               -- as the harness reported it
);

CREATE INDEX idx_otel_api_requests_session ON otel_api_requests (session_id, at);
CREATE INDEX idx_otel_api_requests_at ON otel_api_requests (at);
CREATE INDEX idx_otel_api_requests_request ON otel_api_requests (request_id)
    WHERE request_id IS NOT NULL;

-- One finished tool call: how long it ran, whether it worked and who allowed it.
CREATE TABLE otel_tool_calls (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    id              TEXT NOT NULL UNIQUE,
    at              TEXT NOT NULL,     -- StoredAt
    session_id      TEXT NOT NULL,
    harness         TEXT NOT NULL,
    prompt_id       TEXT,
    tool            TEXT NOT NULL,     -- tool name, never its arguments
    outcome         TEXT NOT NULL CHECK (outcome IN ('ok', 'error', 'rejected')),
    decision_source TEXT CHECK (decision_source IN ('config', 'hook', 'user')),
    duration_ms     INTEGER
);

CREATE INDEX idx_otel_tool_calls_session ON otel_tool_calls (session_id, at);
CREATE INDEX idx_otel_tool_calls_at ON otel_tool_calls (at);

-- One delta data point of a harness counter. `cost` and `tokens` repeat what
-- `otel_api_requests` holds per request: kept so a forward target gets its
-- metrics, never added to the events.
CREATE TABLE otel_metric_points (
    seq        INTEGER PRIMARY KEY AUTOINCREMENT,
    id         TEXT NOT NULL UNIQUE,
    at         TEXT NOT NULL,          -- StoredAt, end of the interval
    started_at TEXT,                   -- StoredAt, start of the interval
    session_id TEXT NOT NULL,
    harness    TEXT NOT NULL,
    metric     TEXT NOT NULL CHECK (metric IN ('sessions', 'lines', 'pull_requests', 'commits',
                                               'cost', 'tokens', 'edit_decisions', 'active_time')),
    kind       TEXT CHECK (kind IN ('input', 'output', 'cacheRead', 'cacheCreation', 'user', 'cli',
                                    'added', 'removed', 'accept', 'reject')),
    model      TEXT,
    value      REAL NOT NULL
);

CREATE INDEX idx_otel_metric_points_session ON otel_metric_points (session_id, at);
CREATE INDEX idx_otel_metric_points_at ON otel_metric_points (at);

-- ----------------------------------------------- anonymous product analytics --
--
-- Outbox for opt-in usage counts (a later change; DIRASH-0085). It is read
-- oldest first and deleted up to the last id sent, so AUTOINCREMENT matters: a
-- reused id could be deleted unsent. Anonymous by shape: a day, not a time, and
-- no session, repo, device or user column. `props` holds closed words and
-- numbers from the sender's own vocabulary.
CREATE TABLE analytics_queue (
    id    INTEGER PRIMARY KEY AUTOINCREMENT,
    day   TEXT NOT NULL CHECK (length(day) = 10),
    name  TEXT NOT NULL,
    props TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(props))
);

-- The queue stays small on a machine that never sends.
CREATE TRIGGER analytics_queue_cap AFTER INSERT ON analytics_queue
BEGIN
    DELETE FROM analytics_queue WHERE id <= NEW.id - 500;
END;

-- ------------------------------------------------------------------- state ----

-- Key/value store for device identity, bearer token, sync cursors, etc.
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Git artifacts (commits) captured locally for cloud-side anchoring. Capture is
-- idempotent: `sha` is the primary key, so re-walking `git log` never duplicates
-- a commit. The wire `ArtifactRef.id` is the sha too, keeping cloud ingest
-- idempotent on the same key.
--
-- Rows are shipped in order of their implicit `rowid`; the sync cursor (meta key
-- `artifacts_sync_cursor`) holds the last `rowid` confirmed-accepted by the cloud.
--
-- `patch_id` is `git patch-id --stable`: it survives rebase/amend/cherry-pick (the
-- sha does not), so the cloud can re-anchor a commit whose sha was rewritten out of
-- the remote. Nullable: commits with no diff (merges) carry NULL.
--
-- `session_change_id`, `touched_paths`, and `blobs` are squash-resilient anchoring
-- signals computed over the session's *cumulative* diff (merge-base(upstream,
-- HEAD)..HEAD), not per individual commit. A squash merge collapses N commits into
-- one whose combined diff matches no per-commit patch-id — but it equals the
-- cumulative diff and its tree keeps the same post-image blob SHAs, so persisting
-- these lets the cloud re-anchor a squashed/rewritten commit. Metadata only (hashes
-- and paths) — never a diff or file content. `touched_paths` is a JSON array of
-- strings; `blobs` a JSON array of {"path","blob"} objects, so one column holds the
-- set without a side table. Nullable: merges, detached HEAD, or a
-- missing upstream base carry NULL.
CREATE TABLE artifacts (
    sha               TEXT PRIMARY KEY,   -- commit SHA; doubles as the wire ArtifactRef.id
    repo              TEXT,               -- canonical repo ref, e.g. github.com/org/repo
    git_ref           TEXT,               -- branch at capture time
    kind              TEXT NOT NULL,      -- 'commit' (PRs are future)
    authored_at       TEXT,               -- RFC 3339, commit author date
    author_email      TEXT,               -- commit author email (shipped, for anchoring)
    author_name       TEXT,               -- commit author name (local-only; never shipped)
    source_session    TEXT,               -- session the daemon observed for this repo at capture
    message           TEXT,               -- commit subject (first line)
    additions         INTEGER,
    deletions         INTEGER,
    patch_id          TEXT,               -- `git patch-id --stable`; rebase/amend-stable change id
    session_change_id TEXT,               -- cumulative-diff change id (squash-resilient)
    touched_paths     TEXT,               -- JSON array of paths in the cumulative diff
    blobs             TEXT                -- JSON array of {"path","blob"} post-image blob SHAs
);

CREATE INDEX idx_artifacts_repo ON artifacts (repo);

-- Per-repo HEAD watermark. The daemon walks `<head_sha>..HEAD` on each poll and
-- advances this to the new HEAD, so only commits made while watching are captured
-- (after a bounded one-time backfill on first sight).
CREATE TABLE repo_baseline (
    repo     TEXT PRIMARY KEY,
    head_sha TEXT NOT NULL
);

-- Day rollups: what this device has had acknowledged, per UTC day and repo
-- (`repo` '' = none), so each day can be re-sent as a `DayRollup` the cloud
-- reconciles against. Keyed by the wire ids, so a re-sent interval, rollup or
-- token row replaces itself instead of counting twice.
-- An interval also keeps its session and span: a late hook replayed from the
-- spool can split an interval that was already sent into two new ones, and the
-- stale wider row must then be replaced, not summed with them.
CREATE TABLE day_intervals (
    id            TEXT PRIMARY KEY,
    day           TEXT NOT NULL,
    repo          TEXT NOT NULL,
    human_seconds INTEGER NOT NULL,
    session_id    TEXT NOT NULL,
    started_at    TEXT NOT NULL,
    ended_at      TEXT NOT NULL
);
CREATE INDEX day_intervals_day ON day_intervals (day, repo);
CREATE INDEX day_intervals_session ON day_intervals (session_id);

CREATE TABLE day_sessions (
    session_id         TEXT PRIMARY KEY,
    day                TEXT NOT NULL,
    repo               TEXT NOT NULL,
    agent_wall_seconds INTEGER NOT NULL,
    prompts            INTEGER NOT NULL
);
CREATE INDEX day_sessions_day ON day_sessions (day, repo);

CREATE TABLE day_tokens (
    id           TEXT PRIMARY KEY,
    day          TEXT NOT NULL,
    repo         TEXT NOT NULL,
    model        TEXT NOT NULL,
    input        INTEGER NOT NULL,
    output       INTEGER NOT NULL,
    cache_read   INTEGER NOT NULL,
    cache_create INTEGER NOT NULL,
    est_cost_usd REAL
);
CREATE INDEX day_tokens_day ON day_tokens (day, repo);

CREATE TABLE day_commits (
    sha  TEXT NOT NULL,
    repo TEXT NOT NULL,
    day  TEXT NOT NULL,
    PRIMARY KEY (sha, repo)
) WITHOUT ROWID;
CREATE INDEX day_commits_day ON day_commits (day, repo);

-- Which days changed since they were last sent, and the revision the next send
-- carries.
CREATE TABLE day_rollup_state (
    day      TEXT NOT NULL,
    repo     TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    dirty    INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (day, repo)
) WITHOUT ROWID;
-- A restatement batch (one that declares `windows`) drops this device's
-- day_intervals rows overlapping each window.
CREATE INDEX day_intervals_started ON day_intervals (started_at);

-- Bot-less meeting detection (DIRASH-0060..0066).
--
-- A meeting is a SPAN, not events: a person listening in a call emits nothing.
-- Detected high-confidence meetings are `recorded`; low-confidence runs (and,
-- in `suggest` mode, every run) are `suggested` until the person confirms or
-- dismisses them. Accounting overlays `recorded` and `confirmed` spans on the
-- counted gaps (DIRASH-0063).
--
-- Content-free like the wire (D-0001): a closed provider class, never an app
-- name, window title, calendar title or attendee. Times use the canonical
-- fixed-width UTC form (DIRASH-0043). `version` is monotonic per meeting and
-- `updated_seq` is the store-wide change cursor sync reads, so a confirmation
-- or retraction (an update, which no rowid cursor sees) is re-sent. Its
-- high-water mark lives in `meta` (`meeting_seq`) and never goes backwards, so
-- an expired suggestion or a `nuke` can never make a new change reuse a number
-- sync has already passed.
CREATE TABLE meetings (
    id                              TEXT PRIMARY KEY,
    version                         INTEGER NOT NULL DEFAULT 1,
    updated_seq                     INTEGER NOT NULL,
    started_at                      TEXT NOT NULL,
    ended_at                        TEXT NOT NULL,
    state                           TEXT NOT NULL
        CHECK (state IN ('suggested', 'recorded', 'confirmed', 'dismissed', 'retracted')),
    source                          TEXT NOT NULL
        CHECK (source IN ('device', 'calendar', 'presence', 'user')),
    confidence                      TEXT NOT NULL CHECK (confidence IN ('high', 'low')),
    provider_class                  TEXT NOT NULL,
    evidence                        INTEGER NOT NULL DEFAULT 0,
    project                         TEXT,
    created_at                      TEXT NOT NULL
);

CREATE INDEX meetings_started_idx ON meetings (started_at);
CREATE INDEX meetings_seq_idx ON meetings (updated_seq);

-- --------------------------------------------------------- zavet knowledge ----
--
-- Zavet knowledge module: decision records, guard globs, commit trailers, and
-- guard events, captured per repo. Everything here is LOCAL-ONLY in M1; the
-- future cloud channel (KnowledgeEnvelope, M2) ships metadata by default and
-- `content_hash` exists from day one so that sync can be idempotent. `body_md`
-- follows the `artifacts.message`/`author_name` precedent: stored locally,
-- never on the attestation wire (which is content-free by invariant).

-- One row per decision record file (.zavet/decisions/D-NNNN-slug.md), upserted
-- by (repo, id) as commits touch it. First-sight fields (first_commit,
-- created_at, source_session) are preserved on conflict — provenance points at
-- the commit that INTRODUCED the decision, not the last one to touch it.
CREATE TABLE zavet_decisions (
    repo           TEXT NOT NULL,      -- canonical repo ref, e.g. github.com/org/repo
    id             TEXT NOT NULL,      -- decision id, e.g. D-0042
    slug           TEXT,               -- filename slug after the id
    title          TEXT,
    status         TEXT,               -- active | superseded | ...
    path           TEXT NOT NULL,      -- repo-relative file path
    supersedes     TEXT,               -- decision id this one replaces, if any
    body_md        TEXT,               -- full record body (LOCAL-ONLY, never on wire)
    first_commit   TEXT,               -- sha that introduced the file
    last_commit    TEXT,               -- sha that last touched it
    created_at     TEXT,               -- author date of first_commit (RFC 3339)
    updated_at     TEXT,               -- author date of last_commit (RFC 3339)
    source_session TEXT,               -- session attributed to first_commit
    content_hash   TEXT,               -- git blob sha at last_commit (M2 idempotency)
    origin         TEXT,               -- recorded | reverse-engineered
    verified       INTEGER,            -- 1/0/NULL; reverse-engineered starts 0
    corrected_by   TEXT,               -- the decision that corrects one claim in this one
    -- Every lineage pointer the record declares, as JSON: [{"kind","to"}]
    -- (DIRASH-0076). This is what syncs; `supersedes` and `corrected_by` hold
    -- one id each, for local display.
    links          TEXT NOT NULL DEFAULT '[]',
    -- Knowledge-sync watermark: bumped on every write, because upserted rows
    -- keep their rowid and git author dates are not monotonic.
    touched_seq    INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (repo, id)
);

CREATE INDEX idx_zavet_decisions_touched ON zavet_decisions (touched_seq);

-- Guard globs declared in a decision's frontmatter; replaced wholesale on each
-- upsert so narrowing a guard actually narrows it.
CREATE TABLE zavet_guards (
    repo        TEXT NOT NULL,
    decision_id TEXT NOT NULL,
    glob        TEXT NOT NULL,
    PRIMARY KEY (repo, decision_id, glob)
);

-- Lore-protocol trailers parsed from commit messages (Why/Rejected/Constraint/
-- Refs/Supersedes/Spec). Keyed by (sha, seq) so re-walking a range is a no-op;
-- joins `artifacts.sha` for the commit's source_session. Values are the
-- author's own one-line trailer text — local-only, like the commit subject.
CREATE TABLE zavet_trailers (
    sha         TEXT NOT NULL,         -- commit sha
    repo        TEXT,
    key         TEXT NOT NULL,         -- normalized trailer key (lowercase)
    value       TEXT NOT NULL,
    decision_id TEXT,                  -- first D-NNNN referenced in value, if any
    seq         INTEGER NOT NULL,      -- trailer order within the commit message
    PRIMARY KEY (sha, seq)
);

CREATE INDEX idx_zavet_trailers_decision ON zavet_trailers (repo, decision_id);

-- Guard events emitted by the zavet plugin's hooks (schema v1 over
-- `dira zavet emit`): the regression-prevention telemetry. `kind` is stored
-- verbatim so unknown future kinds survive a daemon older than the plugin.
-- `session_id` is attributed at ingest (unique-active-or-NULL, never guessed).
CREATE TABLE zavet_guard_events (
    id          TEXT PRIMARY KEY,      -- ULID
    at          TEXT NOT NULL,         -- RFC 3339
    repo        TEXT,
    decision_id TEXT NOT NULL,
    kind        TEXT NOT NULL,         -- guard_shown | guard_blocked | guard_complied | ...
    file_path   TEXT,
    session_id  TEXT
);

CREATE INDEX idx_zavet_guard_events_decision ON zavet_guard_events (repo, decision_id);
CREATE INDEX idx_zavet_guard_events_at ON zavet_guard_events (at);

-- Zavet living specs: sectioned feature documents captured from
-- .zavet/specs/<slug>.md, per repo. Same LOCAL-ONLY posture as decisions —
-- `body_md` never rides the attestation wire (content-free by invariant,
-- D-0001), `content_hash` exists from day one for M2 sync idempotency.
-- Staleness (commits touching a spec's paths after its last capture) is NOT
-- materialized: no table stores per-commit paths, so it is computed at query
-- time from git.

-- One row per spec file, upserted by (repo, slug) as commits touch it.
-- First-sight fields (first_commit, created_at, source_session) are preserved
-- on conflict — provenance points at the commit that INTRODUCED the spec.
CREATE TABLE zavet_specs (
    repo           TEXT NOT NULL,      -- canonical repo ref, e.g. github.com/org/repo
    slug           TEXT NOT NULL,      -- filename stem — the spec's identity
    title          TEXT,
    version        INTEGER NOT NULL DEFAULT 1,  -- frontmatter version (bumped on regeneration)
    origin         TEXT,               -- designed | session | reverse-engineered
    verified       INTEGER,            -- 1/0/NULL; true only after human review
    confidence     TEXT,               -- low | med | high
    date           TEXT,               -- frontmatter date (spec's own claim), verbatim
    path           TEXT NOT NULL,      -- repo-relative file path
    body_md        TEXT,               -- full spec body (LOCAL-ONLY, never on wire)
    content_hash   TEXT,               -- git blob sha at last_commit (M2 idempotency)
    first_commit   TEXT,               -- sha that introduced the file
    last_commit    TEXT,               -- sha that last touched it
    created_at     TEXT,               -- author date of first_commit (RFC 3339)
    updated_at     TEXT,               -- author date of last_commit (RFC 3339)
    source_session TEXT,               -- session attributed to first_commit
    touched_seq    INTEGER NOT NULL DEFAULT 0,  -- see zavet_decisions
    -- Source-backed specs (OpenSpec, Spec Kit, BMAD, superpowers): slug
    -- `<kind>:<id>`, origin `external`. NULL for native specs. `source_json` is
    -- the contract `SpecSource` minus its text fields; the text is re-read from
    -- the repo at full-tier sync time (D-0001, DIRASH-0030).
    source_kind      TEXT,             -- openspec | speckit | bmad | superpowers
    source_state     TEXT,             -- normalised lifecycle state
    state_changed_at TEXT,             -- RFC 3339, stamped when source_state changes
    source_json      TEXT,
    PRIMARY KEY (repo, slug)
);

CREATE INDEX idx_zavet_specs_touched ON zavet_specs (touched_seq);
CREATE INDEX idx_zavet_specs_source
    ON zavet_specs (repo, source_kind) WHERE source_kind IS NOT NULL;

-- Path globs a spec covers (frontmatter `paths:`) — the staleness domain.
-- Replaced wholesale on each upsert, mirroring zavet_guards.
CREATE TABLE zavet_spec_paths (
    repo TEXT NOT NULL,
    slug TEXT NOT NULL,
    glob TEXT NOT NULL,
    PRIMARY KEY (repo, slug, glob)
);

-- Decision links, spec side only (specs are living documents, decisions are
-- append-only — the living doc carries the pointers). Derived at capture from
-- the frontmatter `decisions:` list ∪ body D-refs, so replaced wholesale on
-- upsert. No FK to zavet_decisions: a spec may reference a decision captured
-- later (or never); dangling links render as plain ids.
CREATE TABLE zavet_spec_decisions (
    repo        TEXT NOT NULL,
    slug        TEXT NOT NULL,
    decision_id TEXT NOT NULL,          -- canonical D-NNNN
    PRIMARY KEY (repo, slug, decision_id)
);

CREATE INDEX idx_zavet_spec_decisions_decision ON zavet_spec_decisions (repo, decision_id);

-- One row per comma-separated value of a trailer, so "which commits cite this
-- spec" is an exact, indexable match instead of `TRIM(value) = slug`, which
-- silently missed `Spec: a, b`. Only `spec` trailers are split (the sole
-- list-valued key). Populated at trailer insert time by
-- Store::zavet_record_trailers using zavet::spec_trailer_slugs — the same
-- split, so it cannot disagree with the capture-time binding.
CREATE TABLE zavet_trailer_values (
    sha   TEXT NOT NULL,      -- commit sha
    repo  TEXT,
    key   TEXT NOT NULL,      -- normalized trailer key (lowercase)
    value TEXT NOT NULL,      -- one trimmed, non-empty list item
    PRIMARY KEY (sha, key, value)
);
CREATE INDEX idx_zavet_trailer_values_lookup
    ON zavet_trailer_values (repo, key, value);

-- A check binds a record to the command that proves it. The command is opaque:
-- dira never runs it.
-- One row per check, ordered by `seq` (declaration order in the frontmatter —
-- the only order the author expressed). Replaced wholesale on each upsert,
-- mirroring zavet_guards and zavet_spec_paths.
--
-- `subject_kind` + `subject_key` key a check to either a decision id or a spec
-- slug rather than splitting the table in two: the two subjects carry
-- identical columns and every consumer reads them the same way. No FK — a
-- check is captured with its record, so the parent always exists, but a repo
-- rewrite must not fail on ordering.
CREATE TABLE zavet_checks (
    repo         TEXT NOT NULL,     -- canonical repo ref, e.g. github.com/org/repo
    subject_kind TEXT NOT NULL,     -- 'decision' | 'spec'
    subject_key  TEXT NOT NULL,     -- canonical D-NNNN, or spec slug
    seq          INTEGER NOT NULL,  -- declaration order within the record
    label        TEXT NOT NULL,     -- human name; equals command when unlabeled
    command      TEXT NOT NULL,     -- opaque shell command; exit 0 is pass
    PRIMARY KEY (repo, subject_kind, subject_key, seq)
);

-- Framework rule sources: the standing-rule files a linked spec framework
-- carries (the Spec Kit constitution, OpenSpec `config.yaml` context/rules
-- and the legacy `project.md`, BMAD's `AGENTS.md` block and the legacy
-- `project-context.md`), as the installed zavet plugin reports them through
-- `zavet spec-sources --json` (DIRASH-0040, under DIRASH-0039).
--
-- TEXT NEVER LANDS HERE. Every column is metadata: which file, its working-tree
-- blob oid, the version/dates/rule count the framework declares, and the
-- plugin's state word. The rules themselves reach an agent through the
-- plugin's own session context; dira reads none of them. Nothing in this
-- table rides any wire (no `touched_seq`: the knowledge sync never sees it)
-- until a contract version carries rule-source metadata.
--
-- Removed, never deleted: a source a fresh, successful resolve on the default
-- branch no longer lists gets `removed_at`; it is cleared again if the file
-- comes back. `kind` and `state` hold the closed vocabularies of
-- `zavet_specs::RuleSourceKind` / `RuleSourceState` (unknown words: `other`);
-- a source `.zavet/config` turned off is `state = 'off'`, with no flag of its own.
CREATE TABLE zavet_rule_sources (
    repo          TEXT    NOT NULL,  -- canonical repo
    kind          TEXT    NOT NULL,  -- speckit-constitution | openspec-config | … | other
    path          TEXT    NOT NULL,  -- repo-relative, `/`-separated
    oid           TEXT,              -- working-tree blob oid; NULL when absent
    version       TEXT,              -- framework-declared version, capped
    ratified      TEXT,              -- framework-declared date, verbatim, capped
    last_amended  TEXT,              -- framework-declared date, verbatim, capped
    rule_count    INTEGER,           -- NULL when the kind has no countable rules
    state         TEXT    NOT NULL,  -- ok | unratified | legacy | unresolved | file-missing | off | other
    reason        TEXT,              -- the plugin's one-line why, capped
    overridden    INTEGER NOT NULL DEFAULT 0,  -- path set by a `rule-source:` override
    first_seen_at TEXT    NOT NULL,  -- RFC 3339
    updated_at    TEXT    NOT NULL,  -- RFC 3339, last metadata change
    removed_at    TEXT,              -- RFC 3339; NULL while listed
    PRIMARY KEY (repo, kind, path)
);
