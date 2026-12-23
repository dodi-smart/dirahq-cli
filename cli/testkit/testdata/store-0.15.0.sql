-- A dira 0.15.0 store: schema and rows as its daemon wrote them, dumped from the
-- file after two prompts and two tool calls. Used to rebuild such a file in tests.
BEGIN TRANSACTION;
CREATE TABLE _sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    success BOOLEAN NOT NULL,
    checksum BLOB NOT NULL,
    execution_time BIGINT NOT NULL
);
INSERT INTO "_sqlx_migrations" VALUES(1,'init','2026-12-23 21:04:19',1,X'C91A1362BB63BECD39AF91C6F81395E53370497BC49E5439E5904B8BF0529ED954216B6B14512A1CB8C431939F76988C',1486657);
INSERT INTO "_sqlx_migrations" VALUES(2,'zavet','2026-12-23 21:04:19',1,X'395880C10E6C931342F0ECC510CE046C483B69B7C2BFB0EA62B20AA13CE294511372685E99B94F0D67DA859C0DDDF1AD',710076);
INSERT INTO "_sqlx_migrations" VALUES(3,'zavet specs','2026-12-23 21:04:19',1,X'7DA61E6A7A4890129F9A3B9CE19CDF440B4D1B77D828D301BC7A15A71BA933D685BE857020EF0116E5B59DFC805D4A14',785551);
INSERT INTO "_sqlx_migrations" VALUES(4,'zavet sync','2026-12-23 21:04:19',1,X'A44CA524ADFC1424E14C6C0840197C2E6DD7850D8D78A8F03E516C60EB85063524A9E01E59012296CCAD3E090367C747',1066526);
INSERT INTO "_sqlx_migrations" VALUES(5,'zavet checks','2026-12-23 21:04:19',1,X'ACAFFC427DCA62EABCE20C17F9C8FF9B94C2D823EE5E315BFF19BF8E810CDFEC20B8A9EBEEEF7878E2CE94A249DEBF93',904219);
INSERT INTO "_sqlx_migrations" VALUES(6,'spec sources','2026-12-23 21:04:19',1,X'175D630DCB5E4461CB66D29BAAC3A9F2DC02F204583E40F45412F0A1D8C2758C6722B4BFB4090EA8D49FBDF9D7F4FEE5',1823872);
INSERT INTO "_sqlx_migrations" VALUES(7,'orchestration','2026-12-23 21:04:19',1,X'64177B0C57E3D97F720A21EC492A7CEC3262897A01DFAB941609CFE00CDB3DFB83B2879085B2B31263C6AA65D85295A4',1318837);
INSERT INTO "_sqlx_migrations" VALUES(8,'zavet rule sources','2026-12-23 21:04:19',1,X'D170B8AEB764A3CC8EBAA806E5F4A34708B6819FCBE14DEB76312E192758B11431CEFC6BC6E8F819AD25487DAD04AD02',295663);
INSERT INTO "_sqlx_migrations" VALUES(9,'session trigger','2026-12-23 21:04:19',1,X'C2897AFF02805C2DABE4EADD39705334F1074951C74CC5BA58308E0629BF2683C612562BC398D63A4333056D10075A55',803118);
INSERT INTO "_sqlx_migrations" VALUES(10,'v2','2026-12-23 21:04:19',1,X'0BCFDF92BC5E6DC6DBA5E0E08A28A138A6616A2B42697094979F4382BAC58D789A9548DF211C79BFDD1AE0C9503F40B5',1041411);
INSERT INTO "_sqlx_migrations" VALUES(11,'meetings','2026-12-23 21:04:19',1,X'ADCD4949060A2276176061F0073BC6DA25EF34058E1D004539975D2000D21F59288E2E0D449AFC37BEB10121DBB14D7A',480724);
INSERT INTO "_sqlx_migrations" VALUES(12,'zavet links','2026-12-23 21:04:19',1,X'BFB140B3AF593FB7789E3FD87FAB21A8C0922EE86720E9E3DA64A9A5B9BF50B36EC03F100C0D9C60AB7CCF9539AFAA95',700565);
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
CREATE TABLE day_commits (
    sha  TEXT NOT NULL,
    repo TEXT NOT NULL,
    day  TEXT NOT NULL,
    PRIMARY KEY (sha, repo)
) WITHOUT ROWID;
CREATE TABLE day_intervals (
    id            TEXT PRIMARY KEY,
    day           TEXT NOT NULL,
    repo          TEXT NOT NULL,
    human_seconds INTEGER NOT NULL,
    session_id    TEXT NOT NULL,
    started_at    TEXT NOT NULL,
    ended_at      TEXT NOT NULL
);
CREATE TABLE day_rollup_state (
    day      TEXT NOT NULL,
    repo     TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    dirty    INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (day, repo)
) WITHOUT ROWID;
CREATE TABLE day_sessions (
    session_id         TEXT PRIMARY KEY,
    day                TEXT NOT NULL,
    repo               TEXT NOT NULL,
    agent_wall_seconds INTEGER NOT NULL,
    prompts            INTEGER NOT NULL
);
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
CREATE TABLE events (
    id             TEXT PRIMARY KEY,   -- ULID, monotonic
    at             TEXT NOT NULL,      -- RFC 3339 UTC
    session_id     TEXT NOT NULL,
    harness        TEXT NOT NULL,
    kind           TEXT NOT NULL,
    cwd            TEXT,
    project        TEXT,               -- canonical repo ref, e.g. github.com/org/repo
    identity_email TEXT,
    branch         TEXT,               -- session branch (git --abbrev-ref HEAD), if any
    tool           TEXT,
    label          TEXT,
    activity       TEXT,
    -- Free-text human description for a manual session (`dira log`/`invoice`/`start`
    -- `--note`, or the trailing comment). Surfaced on the session rollup and synced
    -- to the cloud.
    note           TEXT
, spec TEXT, host_session TEXT, workspace TEXT, spawned TEXT, parent_session TEXT, trigger TEXT, trigger_name TEXT);
INSERT INTO "events" VALUES('01MAJBG98FRZCA1RDQVT20ZCDC','2026-12-23T21:04:21.253868687Z','old-1','claude_code','user_prompt','/tmp',NULL,'dev@example.com',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO "events" VALUES('01MAJBG98K1760KF4EKKYH6XRZ','2026-12-23T21:04:21.259359559Z','old-1','claude_code','pre_tool','/tmp',NULL,'dev@example.com',NULL,'Bash',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO "events" VALUES('01MAJBG98QRP634QMDHC3Y0X42','2026-12-23T21:04:21.269381665Z','old-1','claude_code','user_prompt','/tmp',NULL,'dev@example.com',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO "events" VALUES('01MAJBG98XX4A5A2HCEV1Q6680','2026-12-23T21:04:21.274677374Z','old-1','claude_code','pre_tool','/tmp',NULL,'dev@example.com',NULL,'Bash',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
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
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
INSERT INTO "meta" VALUES('stored_at_canonical_v1','1');
INSERT INTO "meta" VALUES('rollup_tokens_backfill_v1','1');
CREATE TABLE repo_baseline (
    repo     TEXT PRIMARY KEY,
    head_sha TEXT NOT NULL
);
CREATE TABLE session_facts (
    session_id    TEXT PRIMARY KEY,
    lines_added   INTEGER NOT NULL DEFAULT 0,
    lines_removed INTEGER NOT NULL DEFAULT 0,
    compactions   INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE session_paths (
    session_id TEXT NOT NULL,
    path_hash  TEXT NOT NULL,
    PRIMARY KEY (session_id, path_hash)
) WITHOUT ROWID;
CREATE TABLE session_rollup_daily (
    day            TEXT NOT NULL,      -- YYYY-MM-DD (UTC)
    session_id     TEXT NOT NULL,
    project        TEXT,               -- canonical repo ref, if resolved
    human_seconds  INTEGER NOT NULL DEFAULT 0,
    active_seconds INTEGER NOT NULL DEFAULT 0,
    prompts        INTEGER NOT NULL DEFAULT 0,  -- human-signal count
    input_tokens   INTEGER NOT NULL DEFAULT 0,
    output_tokens  INTEGER NOT NULL DEFAULT 0,
    est_cost       REAL    NOT NULL DEFAULT 0.0,
    PRIMARY KEY (day, session_id)
);
CREATE TABLE token_usage (
    id           TEXT PRIMARY KEY,   -- transcript message uuid
    at           TEXT NOT NULL,      -- RFC 3339 UTC
    session_id   TEXT NOT NULL,
    project      TEXT,               -- canonical repo ref, if resolved
    model        TEXT NOT NULL,
    input        INTEGER NOT NULL,
    output       INTEGER NOT NULL,
    cache_read   INTEGER NOT NULL,
    cache_create INTEGER NOT NULL,
    est_cost     REAL                -- bundled-pricing estimate, USD (a label)
);
CREATE TABLE zavet_checks (
    repo         TEXT NOT NULL,     -- canonical repo ref, e.g. github.com/org/repo
    subject_kind TEXT NOT NULL,     -- 'decision' | 'spec'
    subject_key  TEXT NOT NULL,     -- canonical D-NNNN, or spec slug
    seq          INTEGER NOT NULL,  -- declaration order within the record
    label        TEXT NOT NULL,     -- human name; equals command when unlabeled
    command      TEXT NOT NULL,     -- opaque shell command; exit 0 is pass
    PRIMARY KEY (repo, subject_kind, subject_key, seq)
);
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
    verified       INTEGER, touched_seq INTEGER NOT NULL DEFAULT 0, corrected_by TEXT, links TEXT NOT NULL DEFAULT '[]',            -- 1/0/NULL; reverse-engineered starts 0
    PRIMARY KEY (repo, id)
);
CREATE TABLE zavet_guard_events (
    id          TEXT PRIMARY KEY,      -- ULID
    at          TEXT NOT NULL,         -- RFC 3339
    repo        TEXT,
    decision_id TEXT NOT NULL,
    kind        TEXT NOT NULL,         -- guard_shown | guard_blocked | guard_complied | ...
    file_path   TEXT,
    session_id  TEXT
);
CREATE TABLE zavet_guards (
    repo        TEXT NOT NULL,
    decision_id TEXT NOT NULL,
    glob        TEXT NOT NULL,
    PRIMARY KEY (repo, decision_id, glob)
);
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
CREATE TABLE zavet_spec_decisions (
    repo        TEXT NOT NULL,
    slug        TEXT NOT NULL,
    decision_id TEXT NOT NULL,          -- canonical D-NNNN
    PRIMARY KEY (repo, slug, decision_id)
);
CREATE TABLE zavet_spec_paths (
    repo TEXT NOT NULL,
    slug TEXT NOT NULL,
    glob TEXT NOT NULL,
    PRIMARY KEY (repo, slug, glob)
);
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
    source_session TEXT, touched_seq INTEGER NOT NULL DEFAULT 0, source_kind      TEXT, source_state     TEXT, state_changed_at TEXT, source_json      TEXT,               -- session attributed to first_commit
    PRIMARY KEY (repo, slug)
);
CREATE TABLE zavet_trailer_values (
    sha   TEXT NOT NULL,      -- commit sha
    repo  TEXT,
    key   TEXT NOT NULL,      -- normalized trailer key (lowercase)
    value TEXT NOT NULL,      -- one trimmed, non-empty list item
    PRIMARY KEY (sha, key, value)
);
CREATE TABLE zavet_trailers (
    sha         TEXT NOT NULL,         -- commit sha
    repo        TEXT,
    key         TEXT NOT NULL,         -- normalized trailer key (lowercase)
    value       TEXT NOT NULL,
    decision_id TEXT,                  -- first D-NNNN referenced in value, if any
    seq         INTEGER NOT NULL,      -- trailer order within the commit message
    PRIMARY KEY (sha, seq)
);
CREATE INDEX idx_events_session ON events (session_id);
CREATE INDEX idx_events_project ON events (project);
CREATE INDEX idx_token_usage_session ON token_usage (session_id);
CREATE INDEX idx_artifacts_repo ON artifacts (repo);
CREATE INDEX idx_rollup_day ON session_rollup_daily (day);
CREATE INDEX idx_rollup_project ON session_rollup_daily (project);
CREATE INDEX idx_zavet_trailers_decision ON zavet_trailers (repo, decision_id);
CREATE INDEX idx_zavet_guard_events_decision ON zavet_guard_events (repo, decision_id);
CREATE INDEX idx_zavet_guard_events_at ON zavet_guard_events (at);
CREATE INDEX idx_zavet_spec_decisions_decision ON zavet_spec_decisions (repo, decision_id);
CREATE INDEX idx_zavet_decisions_touched
    ON zavet_decisions (touched_seq);
CREATE INDEX idx_zavet_specs_touched
    ON zavet_specs (touched_seq);
CREATE INDEX idx_zavet_checks_subject
    ON zavet_checks (repo, subject_kind, subject_key);
CREATE INDEX idx_zavet_specs_source
    ON zavet_specs (repo, source_kind) WHERE source_kind IS NOT NULL;
CREATE INDEX idx_zavet_trailer_values_lookup
    ON zavet_trailer_values (repo, key, value);
CREATE INDEX events_spawned_idx ON events (spawned) WHERE spawned IS NOT NULL;
CREATE INDEX day_intervals_day ON day_intervals (day, repo);
CREATE INDEX day_intervals_session ON day_intervals (session_id);
CREATE INDEX day_sessions_day ON day_sessions (day, repo);
CREATE INDEX day_tokens_day ON day_tokens (day, repo);
CREATE INDEX day_commits_day ON day_commits (day, repo);
CREATE INDEX meetings_started_idx ON meetings (started_at);
CREATE INDEX meetings_seq_idx ON meetings (updated_seq);
CREATE INDEX day_intervals_started_idx ON day_intervals (started_at);
CREATE INDEX idx_events_at ON events (at);
CREATE INDEX idx_events_session_at ON events (session_id, at);
CREATE INDEX idx_token_usage_at ON token_usage (at);
COMMIT;
