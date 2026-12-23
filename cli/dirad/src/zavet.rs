//! Zavet knowledge module — the optional layer that records what the tracked
//! time *produced*: guard events from the zavet plugin, plus decision records
//! and commit trailers captured during the ordinary git poll.
//!
//! Everything here is off the accounting hot path: activation is decided per
//! repo, and an inactive repo costs one `meta` lookup plus one directory stat
//! inside the already-budgeted capture walk.

use crate::control::lock_recover;
use crate::state::AppState;
use dira_core::config::ZavetMode;
use dira_core::protocol::{
    Response, ZavetCheckView, ZavetDecisionRef, ZavetDecisionView, ZavetDecisionsView,
    ZavetGuardStatView, ZavetPresence, ZavetSpecView, ZavetSpecWhyView, ZavetStatusView,
    ZavetSyncView, ZavetUncapturedView, ZavetWhyView,
};
use dira_core::store::{ZavetDecisionRow, ZavetKind, ZavetSpecRow};
use dira_core::zavet::Rank;
pub use dira_core::zavet::{
    canonical_decision_id, parse_config, parse_guard_event, GuardEventV1, ZavetConfig, CONFIG_PATH,
    ZAVET_DIR,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// Whether zavet is active for a repo.
///
/// Precedence: the per-repo override (`dira zavet enable|disable`, stored in
/// `meta`) beats the global `modules.zavet` knob; in `auto` the knob defers to
/// whether the repo carries a `.zavet/` directory at its toplevel.
pub fn effective_mode(knob: ZavetMode, override_: Option<bool>, zavet_dir_exists: bool) -> bool {
    match (override_, knob) {
        (Some(forced), _) => forced,
        (None, ZavetMode::On) => true,
        (None, ZavetMode::Off) => false,
        (None, ZavetMode::Auto) => zavet_dir_exists,
    }
}

/// The `auto` probe: does the repo toplevel carry `.zavet/`?
pub fn zavet_dir_exists(repo_root: &Path) -> bool {
    repo_root.join(ZAVET_DIR).is_dir()
}

/// The repo's decision-id conventions, or the pre-prefix defaults (`D`, width
/// 4) when there is no readable config — which is every repo scaffolded before
/// prefixes existed, and is why they need no migration.
pub fn read_config(repo_root: &Path) -> ZavetConfig {
    std::fs::read_to_string(repo_root.join(CONFIG_PATH))
        .map(|t| parse_config(&t))
        .unwrap_or_default()
}

/// What one git probe of the working tree tells us about a repo's records.
///
/// Produced by [`working_tree_probe`] — one `spawn_blocking`, one resolved
/// toplevel, so every field describes the SAME tree. Splitting these across
/// tasks let a checkout land between them and produce a view that mixed two
/// branches, which is precisely what DIRASH-0026 forbids.
#[derive(Default)]
pub struct TreeProbe {
    /// The checked-out branch; `None` on a detached HEAD or with no workdir.
    pub branch: Option<String>,
    /// Record paths present in `HEAD`'s tree. `None` means *unknown* — no
    /// workdir, no HEAD, or git failed — and callers must render nothing
    /// rather than guessing.
    pub in_head: Option<std::collections::HashSet<String>>,
    /// Records on disk the store has never captured.
    pub uncaptured: Vec<ZavetUncapturedView>,
}

/// Which record kinds a probe should look for on disk.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kinds {
    Decisions,
    Both,
}

/// The remedy-labeled reason a record on disk has no store row.
///
/// `in_head` is `Some` whenever `ls-tree` actually ran: membership decides
/// `awaiting sweep` (committed, daemon hasn't walked it yet) vs `uncommitted`
/// (never committed). `None` means it could not run, and `head_resolves` is
/// what tells apart WHY: an unborn branch (no HEAD at all) makes `uncommitted`
/// truthful — nothing genuinely is committed yet, the case a fresh `git init`
/// needs this feature for. But a live HEAD whose `ls-tree` still failed (a git
/// error unrelated to history) must not report `uncommitted` either — "commit
/// it" is not usable advice when git itself is what broke — so that case reads
/// `unknown` instead.
fn uncaptured_reason(
    in_head: Option<&std::collections::HashSet<String>>,
    head_resolves: bool,
    rel: &str,
) -> &'static str {
    match in_head {
        Some(set) if set.contains(rel) => "awaiting sweep",
        Some(_) => "uncommitted",
        None if head_resolves => "unknown",
        None => "uncommitted",
    }
}

/// Record files in the working tree that the store has no row for.
///
/// Files are matched against the store by id/slug, not by path, so a record
/// renamed since capture is not reported as a new one. A file whose path is
/// already known is skipped before it is read — in the steady state that is
/// every record, which keeps this to a directory listing rather than N parses.
///
/// Filenames are classified with the same [`dira_core::zavet::is_decision_path`]
/// / [`is_spec_path`] predicates the capture path uses, so "what counts as a
/// record" cannot drift between capture and this report. A file that matches
/// but does not parse still comes back, with `None` for the id — "there is a
/// file here dira cannot read" is exactly the state worth surfacing.
///
/// Read-only: DIRASH-0024 gates repo-scope *writes* on a cwd check.
fn scan_uncaptured(
    root: &Path,
    cfg: &ZavetConfig,
    kinds: Kinds,
    captured_keys: &std::collections::HashSet<String>,
    captured_paths: &std::collections::HashSet<String>,
    in_head: Option<&std::collections::HashSet<String>>,
    head_resolves: bool,
) -> Vec<ZavetUncapturedView> {
    let mut out: Vec<ZavetUncapturedView> = Vec::new();
    let dirs: &[&str] = match kinds {
        Kinds::Decisions => &[dira_core::zavet::DECISIONS_DIR],
        Kinds::Both => &[dira_core::zavet::DECISIONS_DIR, dira_core::zavet::SPECS_DIR],
    };
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let rel = format!("{dir}{}", entry.file_name().to_string_lossy());
            let is_spec = dira_core::zavet::is_spec_path(&rel);
            if !is_spec && !dira_core::zavet::is_decision_path(&rel) {
                continue;
            }
            // Already captured under this exact path: nothing to read.
            if captured_paths.contains(&rel) {
                continue;
            }
            let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let (id, title) = if is_spec {
                match dira_core::zavet::parse_spec(&text, &rel, cfg) {
                    Some(s) => (Some(s.slug), s.title),
                    None => (None, None),
                }
            } else {
                match dira_core::zavet::parse_decision(&text, &rel, cfg) {
                    Some(d) => (Some(d.id), d.title),
                    None => (None, None),
                }
            };
            if id.as_deref().is_some_and(|i| captured_keys.contains(i)) {
                continue;
            }
            out.push(ZavetUncapturedView {
                kind: if is_spec { "spec" } else { "decision" }.to_string(),
                reason: uncaptured_reason(in_head, head_resolves, &rel).to_string(),
                id,
                title,
                path: rel,
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Everything the list views need to know about the working tree, in one
/// blocking task: the branch, which record paths `HEAD` carries, and which
/// records on disk were never captured.
///
/// `root` arrives already resolved by [`repo_root`]: `toplevel()` shells out to
/// git, and the probes used to pay for it once each.
async fn working_tree_probe(
    root: Option<PathBuf>,
    cfg: ZavetConfig,
    kinds: Kinds,
    captured: Vec<(String, String)>,
) -> TreeProbe {
    let Some(root) = root else {
        return TreeProbe::default();
    };
    tokio::task::spawn_blocking(move || {
        let branch = dira_core::project::current_branch(&root);
        // `None` = no HEAD (an unborn branch), not a repo, or an unrelated git
        // failure. That makes *presence* unknown — never guessed — but it does
        // NOT make the on-disk scan unknown: the files are still right there.
        // Bailing out here would report zero uncaptured records in a
        // freshly-`git init`ed repo, which is the very case this feature
        // exists to catch (the first decision of a project is written before
        // the first commit).
        let in_head = dira_core::project::ls_tree_paths(
            &root,
            &[dira_core::zavet::DECISIONS_DIR, dira_core::zavet::SPECS_DIR],
        );
        // Distinguishes WHY `in_head` came back `None`: an unborn branch (no
        // HEAD to resolve) makes `uncommitted` truthful, since nothing is
        // committed. A live HEAD whose `ls-tree` still failed is a DIFFERENT
        // git error and must not read as the same thing — see
        // `uncaptured_reason`.
        let head_resolves = dira_core::project::head_sha(&root).is_some();
        let keys = captured.iter().map(|(_, k)| k.clone()).collect();
        let paths = captured.iter().map(|(p, _)| p.clone()).collect();
        let uncaptured = scan_uncaptured(
            &root,
            &cfg,
            kinds,
            &keys,
            &paths,
            in_head.as_ref(),
            head_resolves,
        );
        TreeProbe {
            branch,
            in_head,
            uncaptured,
        }
    })
    .await
    .unwrap_or_default()
}

/// Presence for one record path, or `None` when the probe could not look.
fn presence_of(
    in_head: Option<&std::collections::HashSet<String>>,
    path: &str,
) -> Option<ZavetPresence> {
    in_head.map(|h| {
        if h.contains(path) {
            ZavetPresence::OnBranch
        } else {
            ZavetPresence::OffBranch
        }
    })
}

/// Attach each decision's guard-event tallies from one batched query.
async fn attach_guard_stats(state: &AppState, repo: &str, decisions: &mut [ZavetDecisionView]) {
    let mut stats = state
        .store
        .zavet_guard_event_stats_by_decision(repo)
        .await
        .unwrap_or_default();
    for d in decisions {
        if let Some(s) = stats.remove(&d.id) {
            d.guard_stats = guard_stat_views(s);
        }
    }
}

/// What one cwd resolves to, off the async path — `project::resolve` shells
/// out to git.
#[derive(Default)]
struct ResolvedRepo {
    repo: Option<String>,
    /// The git toplevel, kept rather than discarded so `reindex` can walk the
    /// working tree without a second `git rev-parse --show-toplevel` for a path
    /// this already resolved.
    top: Option<PathBuf>,
    dir_exists: bool,
    cfg: ZavetConfig,
}

async fn resolve_repo(cwd: String) -> ResolvedRepo {
    tokio::task::spawn_blocking(move || {
        let dir = PathBuf::from(cwd);
        let top = dira_core::project::toplevel(&dir);
        ResolvedRepo {
            repo: dira_core::project::resolve(&dir).project,
            dir_exists: top.as_deref().map(zavet_dir_exists).unwrap_or(false),
            cfg: top.as_deref().map(read_config).unwrap_or_default(),
            top,
        }
    })
    .await
    .unwrap_or_default()
}

/// The directory a request is about: the caller's `cwd`, else the daemon's own.
fn caller_dir(cwd: Option<String>) -> String {
    cwd.unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".to_string())
    })
}

/// Whether zavet is active for `repo`, per the standard precedence.
pub async fn active_for(state: &AppState, repo: &str, dir_exists: bool) -> bool {
    let override_ = state.store.zavet_override_get(repo).await.unwrap_or(None);
    effective_mode(state.config.modules.zavet, override_, dir_exists)
}

/// `Request::IngestZavet` — store a guard event, attributed to the unique
/// active session for its repo (or NULL). Deliberately writes the store
/// directly: guard events are low-volume control traffic and must never touch
/// the writer channel / accounting hot path.
pub async fn ingest(state: &AppState, payload: serde_json::Value) -> Response {
    let Some(mut ev) = parse_guard_event(&payload) else {
        tracing::debug!("zavet: dropped malformed guard event");
        return Response::Ok; // the shim is fire-and-forget; nothing to say
    };
    let ResolvedRepo {
        repo,
        dir_exists,
        cfg,
        ..
    } = resolve_repo(ev.cwd.clone()).await;
    // The id arrives with its prefix normalized but its digits as written —
    // parse_guard_event runs before `cwd` is resolved, so this is the first
    // point that knows the repo's padding width. Without it a hand-authored
    // `id: D-7` would key differently from the `D-0007` its record captures as.
    if let Some(id) = canonical_decision_id(&ev.decision_id, cfg.id_width) {
        ev.decision_id = id;
    }
    let Some(repo) = repo else {
        tracing::debug!(cwd = %ev.cwd, "zavet: guard event outside a resolvable repo");
        return Response::Ok;
    };
    if !active_for(state, &repo, dir_exists).await {
        tracing::debug!(repo, "zavet: guard event for inactive repo dropped");
        return Response::Ok;
    }
    let session = lock_recover(&state.sessions).session_for_repo(&repo);
    let at = ev.ts.clone().unwrap_or_else(|| {
        OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_default()
    });
    match state
        .store
        .zavet_record_guard_event(
            &at,
            Some(&repo),
            &ev.decision_id,
            &ev.kind,
            ev.file_path.as_deref(),
            session.as_deref(),
        )
        .await
    {
        Ok(_) => {
            // Fresh telemetry for the knowledge channel — lossy nudge, the
            // backstop covers a miss.
            let _ = state.knowledge_sync.trigger.try_send(());
            Response::Ok
        }
        Err(e) => Response::Error {
            message: format!("zavet ingest failed: {e}"),
        },
    }
}

/// Repo resolution ladder for the query commands: explicit repo wins, else
/// resolve from `cwd` (or the daemon's own cwd). Also reports whether the
/// resolved toplevel carries `.zavet/` when a directory was available, and a
/// TRUSTED toplevel to run every git probe (presence, staleness) and every
/// write (`sync`) against.
///
/// The root is trusted, never assumed: every consumer used to fall back to the
/// caller's raw `cwd` whenever the daemon had no directory on file for a named
/// repo, which handed `sync` — and every read — the CALLER'S checkout under
/// whatever name `--project` happened to name. A `cwd` is only ever a valid
/// stand-in for `repo` when it demonstrably resolves to that same repo.
/// The error is boxed for the same reason `Response::Status` is: `Response`
/// carries a ~160-byte `DaemonInfo` arm, and an unboxed `Err` of it trips
/// `clippy::result_large_err`, which `-D warnings` turns into a build failure.
/// This is the only `Result<_, Response>` in the workspace, so boxing here is
/// the whole fix. Shrinking `DaemonInfo` itself would be the deeper one.
/// One allocation on an error path that returns straight to the client.
async fn query_repo(
    state: &AppState,
    repo: Option<String>,
    cwd: Option<String>,
) -> Result<(String, Option<bool>, ZavetConfig, Option<PathBuf>), Box<Response>> {
    // An explicit --project names a repo THIS PROCESS is not standing in — but
    // the daemon may well remember a directory for it, and that repo's id
    // conventions (`id-width`, the prefix set) still govern how a query id
    // canonicalizes. Falling straight back to the defaults silently re-pads
    // `CLOUD-42` to a width-4 `CLOUD-0042` for a repo that stores
    // `CLOUD-00042`, so the lookup misses a record that is right there.
    //
    // `dir_exists` stays `None`: it answers the `auto` probe for the tree this
    // process is standing in, and a named project is not that tree.
    if let Some(r) = repo {
        // The daemon may already remember a directory for `r` — trust it, and
        // reuse the resolved toplevel as the root rather than discarding it
        // once the config read is done.
        let (st, name) = (state.clone(), r.clone());
        let known = tokio::task::spawn_blocking(move || crate::control::repo_root(&st, &name))
            .await
            .ok()
            .flatten();
        if let Some(top) = known {
            let probe = top.clone();
            let cfg = tokio::task::spawn_blocking(move || read_config(&probe))
                .await
                .unwrap_or_default();
            return Ok((r, None, cfg, Some(top)));
        }
        // No directory on file for `r`. The caller's cwd is trusted ONLY IF it
        // demonstrably belongs to `r` — its own remote resolves to the exact
        // repo asked about — never assumed. Trusting an unrelated checkout is
        // the data-poisoning bug: `--project some-other-repo` must not hand
        // back whatever tree the caller happens to be standing in.
        let resolved = resolve_repo(caller_dir(cwd)).await;
        let (root, cfg) = if resolved.repo.as_deref() == Some(r.as_str()) {
            (resolved.top, resolved.cfg)
        } else {
            (None, ZavetConfig::default())
        };
        return Ok((r, None, cfg, root));
    }
    let r = resolve_repo(caller_dir(cwd)).await;
    match r.repo {
        Some(repo) => Ok((repo, Some(r.dir_exists), r.cfg, r.top)),
        None => Err(Box::new(Response::Error {
            message: "not inside a repo with a recognizable remote; pass --project".into(),
        })),
    }
}

fn spec_view(s: &ZavetSpecRow, stale_commits: Option<u64>) -> ZavetSpecView {
    ZavetSpecView {
        slug: s.slug.clone(),
        title: s.title.clone(),
        version: s.version,
        origin: s.origin.clone(),
        verified: s.verified,
        confidence: s.confidence.clone(),
        date: s.date.clone(),
        path: s.path.clone(),
        paths: s.paths.clone(),
        decisions: s.decisions.clone(),
        checks: s.checks.iter().map(check_view).collect(),
        first_commit: s.first_commit.clone(),
        last_commit: s.last_commit.clone(),
        created_at: s.created_at.clone(),
        source_session: s.source_session.clone(),
        stale_commits,
        presence: None,
        source: s
            .source
            .as_ref()
            .map(|src| dira_core::protocol::ZavetSpecSourceView {
                kind: src.kind.clone(),
                id: src.id.clone(),
                root: src.root.clone(),
                state: src.state.clone(),
                native_state: src.native_state.clone(),
                framework_version: src.framework_version.clone(),
                tasks_total: src.counts.tasks_total,
                tasks_done: src.counts.tasks_done,
                req_total: src.counts.req_total,
                req_open: src.counts.req_open,
            }),
    }
}

/// A spec's `(last_commit, paths)` — what [`spec_staleness`] needs to know.
fn staleness_input(s: &ZavetSpecRow) -> (Option<String>, Vec<String>) {
    (s.last_commit.clone(), s.paths.clone())
}

/// Compute `stale_commits` for each `(last_commit, paths)` input: commits
/// touching the paths after `last_commit`, via git in `workdir` — one
/// `spawn_blocking` for the whole batch. Specs without a `last_commit` or
/// paths stay `None`/`Some(0)` as appropriate; no workdir means every spec
/// reports `None` (unknown).
async fn spec_staleness(
    root: Option<PathBuf>,
    inputs: Vec<(Option<String>, Vec<String>)>,
) -> Vec<Option<u64>> {
    let n = inputs.len();
    let Some(root) = root else {
        return vec![None; n];
    };
    tokio::task::spawn_blocking(move || {
        inputs
            .iter()
            .map(|(last, paths)| {
                let last = last.as_deref()?;
                if paths.is_empty() {
                    return Some(0);
                }
                Some(dira_core::project::commits_touching_since(&root, last, paths).len() as u64)
            })
            .collect::<Vec<Option<u64>>>()
    })
    .await
    .unwrap_or_else(|_| vec![None; n])
}

fn check_view(c: &dira_core::store::ZavetCheck) -> ZavetCheckView {
    ZavetCheckView {
        label: c.label.clone(),
        command: c.command.clone(),
    }
}

fn decision_view(d: &ZavetDecisionRow) -> ZavetDecisionView {
    ZavetDecisionView {
        id: d.id.clone(),
        title: d.title.clone(),
        status: d.status.clone(),
        path: d.path.clone(),
        guards: d.guards.clone(),
        supersedes: d.supersedes.clone(),
        first_commit: d.first_commit.clone(),
        created_at: d.created_at.clone(),
        source_session: d.source_session.clone(),
        origin: d.origin.clone(),
        verified: d.verified,
        corrected_by: d.corrected_by.clone(),
        links: d.links.clone(),
        checks: d.checks.iter().map(check_view).collect(),
        // Both are batch-computed by the callers that have a repo to ask —
        // `why` reports them its own way and leaves these empty.
        presence: None,
        guard_stats: Vec::new(),
    }
}

/// Ranked results for a free-text query: decisions (their attached trailers
/// boost them), living specs (ranked with the same weights — their linked
/// decision ids and path globs are searchable), plus orphan commit trailers —
/// micro-decisions with no record, which can be the entire answer for a
/// question like "why is the timeout 10s".
struct ZavetSearchResults {
    decisions: Vec<(ZavetDecisionRow, Rank)>,
    specs: Vec<(ZavetSpecRow, Rank)>,
    trailers: Vec<dira_core::protocol::ZavetTrailerHit>,
}

impl ZavetSearchResults {
    fn is_empty(&self) -> bool {
        self.decisions.is_empty() && self.specs.is_empty() && self.trailers.is_empty()
    }
}

async fn search(state: &AppState, repo: &str, query: &str) -> ZavetSearchResults {
    let terms = dira_core::zavet::tokenize_query(query);
    if terms.is_empty() {
        return ZavetSearchResults {
            decisions: Vec::new(),
            specs: Vec::new(),
            trailers: Vec::new(),
        };
    }
    let decisions = state
        .store
        .zavet_decisions_list(repo)
        .await
        .unwrap_or_default();
    let specs = state.store.zavet_specs_list(repo).await.unwrap_or_default();
    let all_trailers = state
        .store
        .zavet_all_trailers(repo)
        .await
        .unwrap_or_default();
    // One corpus, one ranking: decisions, then specs, then orphan trailers (no
    // decision ref; a match on an attached trailer surfaces via its decision).
    // Ranked apart, their scores would not be comparable, and `why` compares
    // them to decide whether one answer stands out.
    let linked: Vec<String> = specs.iter().map(|s| s.decisions.join(" ")).collect();
    let (attached, orphans): (Vec<_>, Vec<_>) =
        all_trailers.iter().partition(|(_, _, _, id)| id.is_some());
    let docs: Vec<dira_core::zavet::SearchDoc> = decisions
        .iter()
        .map(|d| dira_core::zavet::SearchDoc {
            title: d.title.as_deref(),
            slug: d.slug.as_deref(),
            body: d.body_md.as_deref(),
            globs: &d.guards,
            refs: attached
                .iter()
                .filter(|(_, _, _, id)| id.as_deref() == Some(d.id.as_str()))
                .map(|(_, _, v, _)| v.as_str())
                .collect(),
            retired: d.status.as_deref() == Some("superseded"),
        })
        .chain(
            specs
                .iter()
                .zip(&linked)
                .map(|(s, linked)| dira_core::zavet::SearchDoc {
                    title: s.title.as_deref(),
                    slug: Some(&s.slug),
                    body: s.body_md.as_deref(),
                    globs: &s.paths,
                    refs: vec![linked.as_str()],
                    retired: false,
                }),
        )
        .chain(
            orphans
                .iter()
                .map(|(_, key, value, _)| dira_core::zavet::SearchDoc {
                    slug: Some(key),
                    body: Some(value),
                    ..Default::default()
                }),
        )
        .collect();
    let scores = dira_core::zavet::rank(&docs, &terms);
    drop(docs);
    let (decision_scores, rest) = scores.split_at(decisions.len());
    let (spec_scores, trailer_scores) = rest.split_at(specs.len());

    let mut trailers: Vec<dira_core::protocol::ZavetTrailerHit> = orphans
        .iter()
        .zip(trailer_scores)
        .filter(|(_, rank)| rank.score > 0)
        .map(
            |((sha, key, value, _), rank)| dira_core::protocol::ZavetTrailerHit {
                sha: sha.clone(),
                key: key.clone(),
                value: value.clone(),
                score: rank.score,
            },
        )
        .collect();
    // On a tie the newer record leads: ids are minted in order.
    let mut hits: Vec<(ZavetDecisionRow, Rank)> = decisions
        .into_iter()
        .zip(decision_scores.iter().copied())
        .filter(|(_, rank)| rank.score > 0)
        .collect();
    hits.sort_by(|a, b| b.1.score.cmp(&a.1.score).then_with(|| b.0.id.cmp(&a.0.id)));
    let mut spec_hits: Vec<(ZavetSpecRow, Rank)> = specs
        .into_iter()
        .zip(spec_scores.iter().copied())
        .filter(|(_, rank)| rank.score > 0)
        .collect();
    spec_hits.sort_by(|a, b| {
        b.1.score
            .cmp(&a.1.score)
            .then_with(|| a.0.slug.cmp(&b.0.slug))
    });
    trailers.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.sha.cmp(&b.sha)));
    trailers.truncate(5);

    ZavetSearchResults {
        decisions: hits,
        specs: spec_hits,
        trailers,
    }
}

fn search_hit(d: &ZavetDecisionRow, score: u32) -> dira_core::protocol::ZavetSearchHit {
    dira_core::protocol::ZavetSearchHit {
        id: d.id.clone(),
        title: d.title.clone(),
        status: d.status.clone(),
        verified: d.verified,
        excerpt: d.body_md.as_deref().and_then(dira_core::zavet::excerpt),
        score,
    }
}

fn spec_search_hit(s: &ZavetSpecRow, score: u32) -> dira_core::protocol::ZavetSpecHit {
    dira_core::protocol::ZavetSpecHit {
        slug: s.slug.clone(),
        title: s.title.clone(),
        origin: s.origin.clone(),
        confidence: s.confidence.clone(),
        verified: s.verified,
        excerpt: s.body_md.as_deref().and_then(dira_core::zavet::excerpt),
        score,
    }
}

fn guard_stat_views(stats: Vec<dira_core::store::ZavetGuardStat>) -> Vec<ZavetGuardStatView> {
    stats
        .into_iter()
        .map(|s| ZavetGuardStatView {
            kind: s.kind,
            total: s.total,
            unattributed: s.unattributed,
        })
        .collect()
}

/// `Request::ZavetStatus`.
pub async fn status(state: &AppState, cwd: Option<String>, repo: Option<String>) -> Response {
    let (repo, dir_exists, cfg, root) = match query_repo(state, repo, cwd).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let override_ = state.store.zavet_override_get(&repo).await.unwrap_or(None);
    let active = effective_mode(
        state.config.modules.zavet,
        override_,
        dir_exists.unwrap_or(false),
    );
    let counts = state.store.zavet_counts(&repo).await.unwrap_or_default();
    let stats = state
        .store
        .zavet_guard_event_stats(&repo, None)
        .await
        .unwrap_or_default();
    // Spec frameworks: what the tree carries (a `stat` probe, no reads) and what
    // `.zavet/config` declares, with the captured census per declaration.
    let frameworks_detected = match root {
        Some(root) => tokio::task::spawn_blocking(move || {
            dira_core::zavet_specs::detect_frameworks(&root)
                .into_iter()
                .map(|f| f.kind.to_string())
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default(),
        None => Vec::new(),
    };
    let census = state
        .store
        .zavet_source_counts(&repo)
        .await
        .unwrap_or_default();
    let mut spec_sources: Vec<dira_core::protocol::ZavetSpecSourceLine> = Vec::new();
    for decl in &cfg.spec_sources {
        if spec_sources
            .iter()
            .any(|l| l.kind == decl.kind && l.root == decl.root)
        {
            continue;
        }
        let mut line = dira_core::protocol::ZavetSpecSourceLine {
            kind: decl.kind.clone(),
            root: decl.root.clone(),
            ..Default::default()
        };
        for c in census
            .iter()
            .filter(|c| c.kind == decl.kind && c.root == decl.root && c.state != "removed")
        {
            line.units += c.units as u32;
            if c.state == "unresolved" {
                line.unresolved += c.units as u32;
            }
        }
        spec_sources.push(line);
    }
    // Framework rule sources still listed (removed rows stay in the store and
    // out of the status). Metadata as last resolved; nothing is read here.
    let rule_sources: Vec<dira_core::protocol::ZavetRuleSourceLine> = state
        .store
        .zavet_rule_sources_list(&repo)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.removed_at.is_none())
        .map(|r| dira_core::protocol::ZavetRuleSourceLine {
            kind: r.kind,
            path: r.path,
            state: r.state,
            version: r.version,
            last_amended: r.last_amended,
            rule_count: r.rule_count,
            reason: r.reason,
        })
        .collect();
    Response::ZavetStatus(Box::new(ZavetStatusView {
        frameworks_detected,
        spec_sources,
        rule_sources,
        repo,
        active,
        knob: state.config.modules.zavet.as_str().to_string(),
        override_mode: override_.map(|v| if v { "on" } else { "off" }.to_string()),
        zavet_dir: dir_exists,
        decisions_total: counts.decisions_total,
        decisions_active: counts.decisions_active,
        trailers: counts.trailers,
        guard_events: counts.guard_events,
        guard_stats: guard_stat_views(stats),
    }))
}

/// `Request::ZavetSpecs` — the repo's source-backed spec units (OpenSpec, Spec
/// Kit, BMAD, superpowers), read from the store. Native specs are `wiki`'s.
pub async fn specs(state: &AppState, cwd: Option<String>, repo: Option<String>) -> Response {
    let (repo, dir_exists, _cfg, _root) = match query_repo(state, repo, cwd).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let override_ = state.store.zavet_override_get(&repo).await.unwrap_or(None);
    let active = effective_mode(
        state.config.modules.zavet,
        override_,
        dir_exists.unwrap_or(false),
    );
    let rows = match state.store.zavet_specs_list(&repo).await {
        Ok(rows) => rows,
        Err(e) => {
            return Response::Error {
                message: format!("zavet specs failed: {e}"),
            }
        }
    };
    let specs = rows
        .iter()
        .filter(|r| r.source.is_some())
        .map(|r| spec_view(r, None))
        .collect();
    Response::ZavetSpecs(Box::new(dira_core::protocol::ZavetSpecsView {
        repo,
        active,
        specs,
    }))
}

/// `Request::ZavetDecisions`.
pub async fn decisions(state: &AppState, cwd: Option<String>, repo: Option<String>) -> Response {
    let (repo, _, cfg, root) = match query_repo(state, repo, cwd).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let rows = match state.store.zavet_decisions_list(&repo).await {
        Ok(rows) => rows,
        Err(e) => {
            return Response::Error {
                message: format!("zavet decisions failed: {e}"),
            }
        }
    };
    let mut decisions: Vec<ZavetDecisionView> = rows.iter().map(decision_view).collect();
    attach_guard_stats(state, &repo, &mut decisions).await;
    let probe = working_tree_probe(
        root,
        cfg,
        // A spec on disk is not a decision — this view reports only its kind,
        // and scanning `.zavet/specs/` here would parse every spec to discard it.
        Kinds::Decisions,
        decisions
            .iter()
            .map(|d| (d.path.clone(), d.id.clone()))
            .collect(),
    )
    .await;
    for d in &mut decisions {
        d.presence = presence_of(probe.in_head.as_ref(), &d.path);
    }
    Response::ZavetDecisions(Box::new(ZavetDecisionsView {
        repo,
        branch: probe.branch,
        decisions,
        uncaptured: probe.uncaptured,
    }))
}

/// `Request::ZavetSync` — sweep this repo's knowledge now instead of waiting
/// for the idle ticker, and make sure the ticker keeps sweeping it.
///
/// Two holes, one command. The ticker only visits repos in `state.repo_dirs`
/// (`lib.rs`'s `idle_ticker`), and that map is otherwise populated only by
/// session registration and agent events — so it is EMPTY on a freshly
/// restarted daemon, and a repo nobody has opened a session in is never swept
/// at all. Registering here is therefore the fix, not a side effect. The sweep
/// itself closes the ordinary 30 s / ~5 min latency.
///
/// Deliberately no `force`: this calls the same `capture_commits` the ticker
/// does, so an unchanged HEAD stays a complete no-op. Forcing a re-read could
/// only re-ingest blobs already stored, and could NOT pick up an uncommitted
/// record — capture reads git objects, not the worktree (DIRASH-0026). Those
/// stay reported through `uncaptured`.
pub async fn sync(state: &AppState, cwd: Option<String>, repo: Option<String>) -> Response {
    let (repo, dir_exists, cfg, root) = match query_repo(state, repo, cwd).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    // A sweep needs a real directory, not just a canonical name: `--project`
    // alone can only work if the daemon already remembers a dir for it, or the
    // caller's own cwd demonstrably belongs to the named repo (`query_repo`).
    // Never the caller's cwd unconditionally — that is what let an unknown
    // `--project` register and capture a foreign checkout under the wrong name.
    let Some(root) = root else {
        return Response::Error {
            message: format!(
                "no working directory known for {repo}; run `dira zavet sync` from inside a checkout"
            ),
        };
    };
    let dir = root.display().to_string();

    let registered = crate::control::register_repo_dir(state, &repo, &dir);

    let before = state.store.zavet_counts(&repo).await.unwrap_or_default();
    crate::capture::capture_commits(state, &dir, &repo).await;
    let after = state.store.zavet_counts(&repo).await.unwrap_or_default();

    let active = active_for(state, &repo, dir_exists.unwrap_or(false)).await;
    // Probed AFTER the sweep, so the two halves of the output agree: a record
    // this sweep just captured must not still read as uncaptured.
    let captured = state
        .store
        .zavet_decisions_list(&repo)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|d| (d.path, d.id))
        .collect();
    let probe = working_tree_probe(Some(root), cfg, Kinds::Decisions, captured).await;

    Response::ZavetSync(Box::new(ZavetSyncView {
        repo,
        active,
        decisions_captured: after.decisions_total.saturating_sub(before.decisions_total),
        trailers_captured: after.trailers.saturating_sub(before.trailers),
        decisions_total: after.decisions_total,
        registered,
        uncaptured: probe.uncaptured,
    }))
}

/// `Request::ZavetWiki` — the browsable knowledge base: an overview without a
/// topic, ranked matches with one.
pub async fn wiki(
    state: &AppState,
    topic: Option<String>,
    cwd: Option<String>,
    repo: Option<String>,
) -> Response {
    let (repo, _, cfg, root) = match query_repo(state, repo, cwd).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if let Some(topic) = topic.filter(|t| !t.trim().is_empty()) {
        let results = search(state, &repo, &topic).await;
        return Response::ZavetSearch {
            query: topic,
            hits: results
                .decisions
                .iter()
                .take(10)
                .map(|(d, s)| search_hit(d, s.score))
                .collect(),
            specs: results
                .specs
                .iter()
                .take(5)
                .map(|(sp, s)| spec_search_hit(sp, s.score))
                .collect(),
            trailers: results.trailers,
        };
    }
    let decisions = state
        .store
        .zavet_decisions_list(&repo)
        .await
        .unwrap_or_default();
    let spec_rows = state
        .store
        .zavet_specs_list(&repo)
        .await
        .unwrap_or_default();
    let counts = state.store.zavet_counts(&repo).await.unwrap_or_default();
    let recent = state
        .store
        .zavet_recent_trailers(&repo, 5)
        .await
        .unwrap_or_default();
    // One working directory for every git probe, so staleness, branch and
    // presence can never describe two different trees — the trusted root
    // `query_repo` resolved, never the caller's raw cwd.
    let staleness = spec_staleness(
        root.clone(),
        spec_rows.iter().map(staleness_input).collect(),
    )
    .await;
    let mut decisions: Vec<ZavetDecisionView> = decisions.iter().map(decision_view).collect();
    let mut specs: Vec<ZavetSpecView> = spec_rows
        .iter()
        .zip(staleness)
        .map(|(s, stale)| spec_view(s, stale))
        .collect();
    attach_guard_stats(state, &repo, &mut decisions).await;
    let probe = working_tree_probe(
        root,
        cfg,
        Kinds::Both,
        decisions
            .iter()
            .map(|d| (d.path.clone(), d.id.clone()))
            .chain(specs.iter().map(|s| (s.path.clone(), s.slug.clone())))
            .collect(),
    )
    .await;
    // Looked up by path, so neither list's order is part of the contract.
    for d in &mut decisions {
        d.presence = presence_of(probe.in_head.as_ref(), &d.path);
    }
    for s in &mut specs {
        s.presence = presence_of(probe.in_head.as_ref(), &s.path);
    }
    let (active, superseded): (Vec<_>, Vec<_>) = decisions
        .into_iter()
        .partition(|d| d.status.as_deref().unwrap_or("active") == "active");
    Response::ZavetWiki(Box::new(dira_core::protocol::ZavetWikiView {
        repo,
        branch: probe.branch,
        decisions_total: counts.decisions_total,
        trailers: counts.trailers,
        guard_events: counts.guard_events,
        specs_total: counts.specs_total,
        active,
        superseded,
        specs,
        recent,
        uncaptured: probe.uncaptured,
    }))
}

/// Default bound on the reindex trailer pass.
///
/// Unlike decisions and specs — whose walk is pathspec-scoped to `.zavet/` and
/// therefore cheap at full depth — trailers ride arbitrary feature commits, so
/// their walk is whole-history by nature. `--all-trailers` lifts this.
const REINDEX_TRAILER_LIMIT: usize = 1000;

/// The pathspec that makes a full-history decision/spec walk affordable: git
/// returns only commits that touched these, not the whole log.
const REINDEX_PATHS: [&str; 2] = [".zavet/decisions", ".zavet/specs"];

/// [`REINDEX_PATHS`] plus what source-backed specs add: `.zavet/config` (where
/// `spec-source:` lines live) and every declared source root, so the same
/// scoped, unbounded walk reaches the commits that introduced those units
/// (DIRASH-0028: explicit and path-scoped, never ambient).
fn reindex_pathspecs(cfg: &ZavetConfig) -> Vec<String> {
    let mut paths: Vec<String> = REINDEX_PATHS.iter().map(|p| p.to_string()).collect();
    if !cfg.spec_sources.is_empty() {
        paths.push(CONFIG_PATH.to_string());
        for d in &cfg.spec_sources {
            if !paths.contains(&d.root) {
                paths.push(d.root.clone());
            }
        }
    }
    paths
}

/// `Request::ZavetReindex` (`dira zavet reindex`) — rebuild the knowledge index
/// for the repo the caller is standing in, from full `.zavet/`-scoped history.
///
/// Exists because the ambient poll bounds a repo's first-sight walk to
/// `COMMIT_BACKFILL_LIMIT` commits and then sets the baseline, so history older
/// than that window is never revisited. A fresh clone therefore holds every
/// record on disk and almost none in the index, and every query path reads the
/// index. This is the only way back.
///
/// Deliberately NOT on the ambient path, and deliberately not touching
/// `repo_baseline`: commit/artifact capture keeps its own bound, and this
/// command is knowledge-only.
pub async fn reindex(state: &AppState, cwd: Option<String>, all_trailers: bool) -> Response {
    // Unlike the query commands there is no `--project` ladder: this walk needs
    // a working tree, and a repo we are not standing in has none.
    let r = resolve_repo(caller_dir(cwd)).await;
    let (Some(top), Some(repo)) = (r.top, r.repo) else {
        return Response::Error {
            message: "not inside a git repo with a recognizable remote — \
                      run `dira zavet reindex` from the repo you want indexed"
                .into(),
        };
    };

    if !active_for(state, &repo, r.dir_exists).await {
        // Report honestly rather than walking anyway: an inactive repo has
        // nothing to index, and a silent zero would read like an empty repo.
        return Response::ZavetReindex(Box::new(dira_core::protocol::ZavetReindexView {
            repo,
            active: false,
            ..Default::default()
        }));
    }

    // The whole blocking git portion, in one hop. No CAPTURE_TIMEOUT here: that
    // budget exists to keep the ambient poll from stalling the writer, and this
    // request is user-initiated, off the hot path, and allowed to take seconds.
    // The accept loop spawns per connection, so a slow walk blocks nobody.
    let trailer_limit = (!all_trailers).then_some(REINDEX_TRAILER_LIMIT);
    // `cfg` comes from the resolve above rather than being re-read: it is a file
    // read, and this tree's config was already loaded to get here.
    let cfg = r.cfg;
    let top_for_sources = top.clone();
    let cfg_for_sources = cfg.clone();
    let walk = tokio::task::spawn_blocking(move || {
        let pathspecs = reindex_pathspecs(&cfg);
        let pathspecs: Vec<&str> = pathspecs.iter().map(String::as_str).collect();
        let records = dira_core::project::log_commit_refs(&top, &pathspecs, None);
        let trailer_commits = dira_core::project::log_commit_refs(&top, &[], trailer_limit);
        // No stored rule paths: the reindex refreshes rule sources
        // unconditionally below, so the sweep's rule trigger is not consulted.
        let sweep = crate::capture::zavet_sweep(&top, &records, &[]);
        // Trailers only — the record parser costs a subprocess per commit and
        // this window is the wide one, so running it here would spawn one per
        // commit purely to discard the result.
        let trailers = crate::capture::zavet_trailers(&top, &trailer_commits, &cfg);
        (records.len(), trailer_commits.len(), sweep, trailers)
    })
    .await;
    let (commits_scanned, trailer_commits_scanned, sweep, trailers) = match walk {
        Ok(v) => v,
        Err(e) => {
            return Response::Error {
                message: format!("zavet reindex walk failed: {e}"),
            }
        }
    };

    // `sweep.trailers` is that same walk's OWN trailer stage (see
    // `zavet_sweep`) — computed over the `.zavet/`-scoped, UNBOUNDED `records`
    // window — and was previously discarded in favor of the separately-walked
    // `trailers` (the wide, by-default-BOUNDED `trailer_commits` window). The
    // two windows disagree on old history: a commit that touched `.zavet/` and
    // also carries an arbitrary `Decision:` trailer can sit past
    // `REINDEX_TRAILER_LIMIT` and only ever show up in `sweep.trailers`. Merge
    // both before recording rather than persisting only the bounded half.
    let trailer_rows = merge_trailer_windows(trailers, &sweep.trailers);
    let source_trigger = sweep.source_trigger;

    // Content-hash short-circuit. Every upsert bumps `touched_seq`, which is the
    // knowledge-sync cursor — without this, each reindex would re-stamp every
    // row and re-push the entire knowledge set. With it, a second run on an
    // unchanged repo writes nothing and pushes nothing.
    //
    // Keyed on `(content_hash, path)`, not the hash alone: `path` and a spec's
    // `slug` are derived from the FILENAME, so a pure `git mv` leaves the blob
    // — and its oid — identical while the stored path goes stale. Hash-only
    // would skip exactly that record and never correct it.
    let (known_decisions, known_specs) = state
        .store
        .zavet_record_identities(&repo)
        .await
        .unwrap_or_default();
    let by_key = |rows: Vec<dira_core::store::ZavetIdentity>| -> HashMap<String, Stored> {
        rows.into_iter().map(|r| (r.key.clone(), r)).collect()
    };
    let (known_decisions, known_specs) = (by_key(known_decisions), by_key(known_specs));

    // Before/after delta rather than counting offers (mirrors `sync`'s own
    // pattern): `zavet_record_trailers` is INSERT OR IGNORE, so a loop that
    // counts every call it MADE — the previous behavior — counts every commit
    // the walk still finds on a repeat run, even though every one of those
    // calls is a no-op. Snapshotting the actual row count before and after is
    // what makes a true no-op reindex report zero rather than "recorded" the
    // same set again.
    let before = state.store.zavet_counts(&repo).await.unwrap_or_default();

    let mut view = dira_core::protocol::ZavetReindexView {
        repo: repo.clone(),
        active: true,
        commits_scanned: commits_scanned as u64,
        trailer_commits_scanned: trailer_commits_scanned as u64,
        trailers_bounded: !all_trailers,
        ..Default::default()
    };

    // Ordinary writes carry no session attribution: a reindex replays other
    // people's history, and stamping it with whatever session happens to be open
    // here would invent provenance. The ambient path attributes because it
    // captures live work. The one exception is the provenance REPAIR below,
    // which reads attribution from the artifacts row for the introducing commit
    // — a recorded fact keyed by the commit, not the ambient session
    // (DIRASH-0032).
    for group in collapse(&sweep.decisions, |d| d.cap.id.as_str()) {
        let newest = group.newest;
        let stored = known_decisions.get(&newest.cap.id);
        view.provenance_repaired += u64::from(
            repair_provenance(
                state,
                &repo,
                ZavetKind::Decision,
                &newest.cap.id,
                stored,
                group.oldest,
            )
            .await,
        );
        if unchanged(stored, &newest.cap.content_hash, &newest.cap.path) {
            view.decisions_skipped += 1;
            continue;
        }
        let mut ok = true;
        for w in group.writes(stored.is_some()) {
            if let Err(e) = state
                .store
                .zavet_upsert_decision(&repo, &w.cap, &w.sha, w.authored_at.as_deref(), None)
                .await
            {
                tracing::warn!("zavet reindex decision {} failed: {e}", w.cap.id);
                ok = false;
                // Stop at the first failure: the writes are ordered oldest then
                // newest, so continuing past a failed one can leave the row
                // holding a historical revision. Better to leave it untouched
                // and let the next run redo it from the top.
                break;
            }
        }
        if ok {
            view.decisions_indexed += 1;
        }
    }
    for group in collapse(&sweep.specs, |s| s.cap.slug.as_str()) {
        let newest = group.newest;
        let stored = known_specs.get(&newest.cap.slug);
        view.provenance_repaired += u64::from(
            repair_provenance(
                state,
                &repo,
                ZavetKind::Spec,
                &newest.cap.slug,
                stored,
                group.oldest,
            )
            .await,
        );
        if unchanged(stored, &newest.cap.content_hash, &newest.cap.path) {
            view.specs_skipped += 1;
            continue;
        }
        let mut ok = true;
        for w in group.writes(stored.is_some()) {
            if let Err(e) = state
                .store
                .zavet_upsert_spec(&repo, &w.cap, &w.sha, w.authored_at.as_deref(), None)
                .await
            {
                tracing::warn!("zavet reindex spec {} failed: {e}", w.cap.slug);
                ok = false;
                break; // see the decision loop
            }
        }
        if ok {
            view.specs_indexed += 1;
        }
    }
    // Source-backed units: one resolve through the installed plugin, after the
    // native records. `persist_units` skips every unit whose stored row already
    // matches, so a repeat run writes — and re-pushes — nothing.
    // Framework rule sources: always re-resolved here — this is the explicit
    // "bring the index up to date" command, and the store skips every row whose
    // metadata already matches, so a repeat run writes nothing. Local metadata
    // only: it is not knowledge-sync input and does not nudge that channel.
    let (p, w) = crate::capture::refresh_sources(
        state,
        &repo,
        &top_for_sources,
        &cfg_for_sources,
        None,
        crate::capture::SourceRefresh {
            units: source_trigger,
            rules: true,
        },
    )
    .await;
    view.specs_indexed += (p.upserted + p.removed) as u64;
    view.rule_sources_indexed = (w.upserted + w.removed) as u64;
    // Trailers are keyed `(sha, seq)` and inserted OR IGNORE, so re-recording a
    // sha already present is already a no-op — no hash check needed. The merged
    // window (see above), not the bounded-by-default `trailers` walk alone.
    for (sha, ts) in &trailer_rows {
        if let Err(e) = state
            .store
            .zavet_record_trailers(Some(&repo), sha, ts)
            .await
        {
            tracing::warn!("zavet reindex trailers for {sha} failed: {e}");
        }
    }
    let after = state.store.zavet_counts(&repo).await.unwrap_or_default();
    view.trailer_commits_recorded = after.trailers.saturating_sub(before.trailers);

    if view.decisions_indexed > 0 || view.specs_indexed > 0 || view.trailer_commits_recorded > 0 {
        let _ = state.knowledge_sync.trigger.try_send(());
    }
    tracing::info!(
        repo = %repo,
        decisions = view.decisions_indexed,
        specs = view.specs_indexed,
        "zavet reindex complete"
    );
    Response::ZavetReindex(Box::new(view))
}

/// Merge the reindex's two trailer windows into one map, keyed by sha.
///
/// `wide` is the general trailer walk (`trailer_commits`), bounded by default
/// to `REINDEX_TRAILER_LIMIT`. `scoped` is `zavet_sweep`'s OWN trailer stage
/// over the `.zavet/`-pathspec `records` walk, which is unbounded. A commit
/// old enough to sit past the wide window's bound but that also touched
/// `.zavet/` (and so was walked by the scoped pass) shows up ONLY in `scoped`
/// — dropping it there, as the reindex used to, silently lost its trailers on
/// every run. Either side wins on a collision: the parse of a given sha is the
/// same regardless of which walk found it first.
fn merge_trailer_windows(
    wide: Vec<(String, Vec<dira_core::store::ZavetTrailer>)>,
    scoped: &[(String, Vec<dira_core::store::ZavetTrailer>)],
) -> HashMap<String, Vec<dira_core::store::ZavetTrailer>> {
    let mut merged: HashMap<String, Vec<dira_core::store::ZavetTrailer>> =
        wide.into_iter().collect();
    for (sha, ts) in scoped.iter().cloned() {
        merged.entry(sha).or_insert(ts);
    }
    merged
}

/// One record's oldest and newest appearance across the walked history.
struct Touches<'a, T> {
    oldest: &'a T,
    newest: &'a T,
}

impl<'a, T> Touches<'a, T> {
    /// The upserts that actually need to happen.
    ///
    /// Intermediate touches are dropped: the store preserves first-sight fields
    /// on conflict and overwrites the living ones, so replaying every edit of a
    /// record lands in exactly the same row as replaying just its first and
    /// last. Dropping them is also what makes a second reindex a no-op — a
    /// middle revision's content hash never matches the stored (latest) one, so
    /// replaying it would re-stamp `touched_seq` on every run and re-push the
    /// whole knowledge set.
    ///
    /// A record already in the store keeps its first sight from whenever it was
    /// first captured, so only the newest is written.
    fn writes(&self, known: bool) -> impl Iterator<Item = &'a T> {
        // Oldest first when it is a distinct, unseen record: it establishes
        // `first_commit`/`created_at`, which the newest then conflicts with and
        // preserves.
        let first = (!known && !std::ptr::eq(self.oldest, self.newest)).then_some(self.oldest);
        first.into_iter().chain(std::iter::once(self.newest))
    }
}

/// Group a sweep's per-commit records by identity, preserving first/last sight.
///
/// The sweep emits one entry per (commit, record) pair, so a decision edited
/// five times appears five times. Callers want one result per record — both to
/// report honest counts and to avoid the redundant writes described in
/// [`Touches::writes`].
fn collapse<'a, T>(items: &'a [T], key: impl Fn(&'a T) -> &'a str) -> Vec<Touches<'a, T>> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<Touches<'a, T>> = Vec::new();
    for item in items {
        match seen.get(key(item)) {
            // The sweep walks oldest-first, so a later sighting is the newest.
            Some(&i) => out[i].newest = item,
            None => {
                seen.insert(key(item), out.len());
                out.push(Touches {
                    oldest: item,
                    newest: item,
                });
            }
        }
    }
    out
}

/// A stored record's identity for the skip check.
type Stored = dira_core::store::ZavetIdentity;

/// Whether a record already in the store matches the one just parsed.
///
/// A missing stored row, or either hash being absent, counts as changed — an
/// unknown hash must never be read as "already current", or the record that
/// most needs indexing is the one silently skipped. The path must match too:
/// a renamed file keeps its blob oid, and `path`/`slug` come from the filename.
///
/// This answers "is the stored CONTENT current" and nothing else. Provenance is
/// a separate question with its own answer ([`provenance_repair`]): a record can
/// be content-current and still recorded against the wrong introducing commit,
/// and treating the two as one question is what let that state survive every
/// reindex forever.
fn unchanged(stored: Option<&Stored>, fresh: &Option<String>, fresh_path: &str) -> bool {
    match (stored, fresh) {
        (Some(s), Some(b)) => s.content_hash.as_deref() == Some(b.as_str()) && s.path == fresh_path,
        _ => false,
    }
}

/// Parse a git author date (`%aI`, strict ISO 8601 *with the author's local
/// offset*) into an instant.
///
/// Instants, never strings: two commits an hour apart can compare backwards
/// lexicographically when their authors sat in different timezones
/// (`2026-08-14T01:00+02:00` precedes `2026-08-14T00:30Z` in fact and follows
/// it in ASCII).
fn authored_instant(at: Option<&str>) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(at?, &time::format_description::well_known::Rfc3339).ok()
}

/// A record sighting's commit coordinates.
///
/// Exists so the repair step is written once rather than once per record kind:
/// `ZavetDecisionAt` and `ZavetSpecAt` carry the same `(sha, authored_at)` pair
/// and differ only in their `cap`, which the repair never reads.
trait RecordOrigin {
    fn sha(&self) -> &str;
    fn authored_at(&self) -> Option<&str>;
}

macro_rules! impl_record_origin {
    ($($t:ty),+) => {$(
        impl RecordOrigin for $t {
            fn sha(&self) -> &str {
                &self.sha
            }
            fn authored_at(&self) -> Option<&str> {
                self.authored_at.as_deref()
            }
        }
    )+};
}
impl_record_origin!(crate::capture::ZavetDecisionAt, crate::capture::ZavetSpecAt);

/// Apply [`provenance_repair_plan`] if it has anything to say. Returns whether
/// a row was actually repaired, so the reindex can report it.
///
/// A failure is logged and swallowed rather than aborting the run: a record
/// whose provenance could not be corrected is exactly as usable as it was a
/// moment ago, and the next reindex will try again — the repair is idempotent.
async fn repair_provenance<T: RecordOrigin>(
    state: &AppState,
    repo: &str,
    kind: ZavetKind,
    key: &str,
    stored: Option<&Stored>,
    oldest: &T,
) -> bool {
    let Some((sha, at)) = provenance_repair_plan(stored, oldest.sha(), oldest.authored_at()) else {
        return false;
    };
    match state
        .store
        .zavet_repair_provenance(repo, kind, key, sha, at)
        .await
    {
        Ok(repaired) => repaired,
        Err(e) => {
            tracing::warn!("zavet reindex could not repair provenance for {kind} {key}: {e}");
            false
        }
    }
}

/// The `(sha, authored_at)` a stored record's first-sight fields should be
/// repaired to, or `None` when they are already right.
///
/// Only ever moves a record's origin EARLIER. The reindex walk is unbounded over
/// the `.zavet/` pathspec, so its oldest sighting is normally the true
/// introducing commit — but a record whose file was moved into that pathspec
/// later has history the walk cannot see, and pushing its origin *forward* would
/// be worse than leaving it. "Earliest wins" also makes the repair monotone and
/// therefore idempotent, which is what keeps the second reindex a true no-op and
/// stops `touched_seq` re-pushing the whole knowledge set (DIRASH-0028).
///
/// Conservative in both unknowns. A stored row with no `created_at` is repaired
/// regardless — there is nothing to be earlier than, and an unrecorded date is
/// exactly what a reindex is for. A *walk* sighting with no parseable date is
/// never used to overwrite a stored one: that would trade a wrong date for no
/// date.
fn provenance_repair_plan<'a>(
    stored: Option<&Stored>,
    oldest_sha: &'a str,
    oldest_at: Option<&'a str>,
) -> Option<(&'a str, Option<&'a str>)> {
    let stored = stored?;
    if stored.first_commit.as_deref() == Some(oldest_sha) {
        return None;
    }
    let repair = Some((oldest_sha, oldest_at));
    // Nothing recorded to be earlier than — and no date to lose either.
    if stored.created_at.is_none() {
        return repair;
    }
    match (
        authored_instant(stored.created_at.as_deref()),
        authored_instant(oldest_at),
    ) {
        // `<=`, not `<`: git author dates have one-second resolution, so two
        // commits made in the same second tie. On a tie the walk wins — it
        // enumerates history in order and therefore knows which came first,
        // which is exactly what the timestamp has lost. Still monotone: the
        // early return above stops a second run repeating the write.
        (Some(have), Some(found)) if found <= have => repair,
        // Genuinely later, or either side unparseable: leave a dated record
        // alone rather than trading a wrong date for no date.
        _ => None,
    }
}

/// `Request::ZavetSetMode` (`dira zavet enable|disable`).
pub async fn set_mode(
    state: &AppState,
    cwd: Option<String>,
    repo: Option<String>,
    mode: String,
) -> Response {
    let (repo, _, _, _) = match query_repo(state, repo, cwd).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let value = match mode.as_str() {
        "on" => Some(true),
        "off" => Some(false),
        "clear" => None,
        other => {
            return Response::Error {
                message: format!("mode must be on, off, or clear (got `{other}`)"),
            }
        }
    };
    match state.store.zavet_override_set(&repo, value).await {
        Ok(()) => Response::ZavetModeSet { repo, mode },
        Err(e) => Response::Error {
            message: format!("zavet set mode failed: {e}"),
        },
    }
}

/// What a why query confidently resolved to.
/// `Request::ZavetWhy` — resolve a query to the entity that answers it, then
/// delegate to [`decision_why`]/[`spec_why`] for the detail + cost.
pub async fn why(
    state: &AppState,
    query: String,
    cwd: Option<String>,
    repo: Option<String>,
) -> Response {
    let (repo, _, cfg, root) = match query_repo(state, repo, cwd).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    // Direct addressing first: a decision id, or an exact spec slug (slugs
    // are the spec's identity, like ids — a whitespace-free query is checked
    // against them before searching).
    //
    // Two candidate spellings, because the width this repo pads to is not
    // always knowable here: `--project` names a repo we are not standing in,
    // so cfg is the default. Canonical-at-cfg-width first (which resolves the
    // shorthand a human actually types, `CLOUD-42`), then the query as
    // written (which resolves a full id pasted from a repo of another width).
    let mut candidates: Vec<String> = Vec::new();
    if let Some(id) = dira_core::zavet::canonical_decision_id(&query, cfg.id_width) {
        candidates.push(id);
    }
    if let Some(id) = dira_core::zavet::normalize_decision_id(&query) {
        if !candidates.contains(&id) {
            candidates.push(id);
        }
    }
    if let Some(first) = candidates.first().cloned() {
        for id in &candidates {
            match state.store.zavet_decision_get(&repo, id).await {
                Ok(Some(d)) => return decision_why(state, &repo, d, None).await,
                Ok(None) => continue,
                Err(e) => {
                    return Response::Error {
                        message: format!("zavet why failed: {e}"),
                    }
                }
            }
        }
        return Response::Error {
            message: format!("no captured decision `{first}` for {repo} (is it committed, and is the daemon watching this repo?)"),
        };
    }
    let slug = query.trim();
    if !slug.is_empty() && !slug.contains(char::is_whitespace) {
        if let Some(spec) = state
            .store
            .zavet_spec_get(&repo, slug)
            .await
            .unwrap_or(None)
        {
            return spec_why(state, &repo, spec, None, root.clone()).await;
        }
    }
    // Free text ranks decisions AND specs with ONE confidence rule: the top
    // entity answers in full iff its score at least doubles the runner-up —
    // its own kind's second, the other kind's best, or the best orphan
    // trailer, whichever is stronger, and it holds most of the question's
    // words. Ties
    // prefer decisions (records outrank documents). Anything less confident
    // returns the ranked matches rather than guessing; when only trailers
    // matched, the trailers ARE the answer. Zero is a clean pointer to the wiki.
    let mut results = search(state, &repo, &query).await;
    if results.is_empty() {
        return Response::Error {
            message: format!(
                "nothing recorded matches `{query}` for {repo} — browse with `dira zavet wiki`, or record it via /zavet:decide"
            ),
        };
    }
    let decision_at = |i: usize| results.decisions.get(i).map(|h| h.1).unwrap_or_default();
    let spec_at = |i: usize| results.specs.get(i).map(|h| h.1).unwrap_or_default();
    let best_trailer = results.trailers.first().map(|t| t.score).unwrap_or(0);
    let spec_wins = spec_at(0).score > decision_at(0).score;
    let (top, own_second, other_top) = if spec_wins {
        (spec_at(0), spec_at(1), decision_at(0))
    } else {
        (decision_at(0), decision_at(1), spec_at(0))
    };
    let runner_up = own_second.score.max(other_top.score).max(best_trailer);
    // `top.score > 0` guarantees the winning list is non-empty.
    if top.score > 0 && top.covers && top.score >= runner_up * 2 {
        return if spec_wins {
            let (spec, _) = results.specs.remove(0);
            spec_why(state, &repo, spec, Some(query), root).await
        } else {
            let (decision, _) = results.decisions.remove(0);
            decision_why(state, &repo, decision, Some(query)).await
        };
    }
    Response::ZavetSearch {
        query,
        hits: results
            .decisions
            .iter()
            .take(5)
            .map(|(d, s)| search_hit(d, s.score))
            .collect(),
        specs: results
            .specs
            .iter()
            .take(5)
            .map(|(sp, s)| spec_search_hit(sp, s.score))
            .collect(),
        trailers: results.trailers,
    }
}

/// Summed cost over priced session lines: `(human, agent, input, output)`.
fn cost_totals(sessions: &[dira_core::protocol::ZavetSessionCostView]) -> (i64, i64, u64, u64) {
    sessions.iter().fold((0, 0, 0, 0), |(h, a, i, o), s| {
        (
            h + s.human_seconds,
            a + s.agent_seconds,
            i + s.input_tokens,
            o + s.output_tokens,
        )
    })
}

/// The decision detail `zavet why` answers with: the record, its evidence
/// (commits, guard history, covering specs), and the cost panel.
async fn decision_why(
    state: &AppState,
    repo: &str,
    decision: ZavetDecisionRow,
    matched_query: Option<String>,
) -> Response {
    let decision_id = decision.id.clone();
    let nodes = state
        .store
        .zavet_lineage_nodes(repo)
        .await
        .unwrap_or_default();
    let lineage = dira_core::zavet::lineage(&nodes, &decision_id);
    let named = |ids: Vec<String>| -> Vec<ZavetDecisionRef> {
        ids.into_iter()
            .map(|id| ZavetDecisionRef {
                title: nodes
                    .iter()
                    .find(|n| n.id == id)
                    .and_then(|n| n.title.clone()),
                id,
            })
            .collect()
    };
    let current = if lineage.current == [decision_id.as_str()] {
        Vec::new()
    } else {
        named(lineage.current)
    };
    let read_with = named(lineage.read_with);
    // A pointer at a record this daemon never captured still names one. A known
    // one is settled above: an active record is read with it, not replaced.
    let superseded_by = lineage.superseded_by.or_else(|| {
        decision
            .links
            .iter()
            .find(|l| l.kind == "superseded-by" && nodes.iter().all(|n| n.id != l.to))
            .map(|l| l.to.clone())
    });
    let corrects = lineage.corrects;
    let commits = state
        .store
        .zavet_commits_for_decision(repo, &decision_id)
        .await
        .unwrap_or_default();
    let stats = state
        .store
        .zavet_guard_event_stats(repo, Some(&decision_id))
        .await
        .unwrap_or_default();
    let sessions = state
        .store
        .zavet_sessions_for_decision(repo, &decision_id)
        .await
        .unwrap_or_default();
    let specs = state
        .store
        .zavet_specs_for_decision(repo, &decision_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(slug, title)| dira_core::protocol::ZavetSpecRef { slug, title })
        .collect();

    let unattributed_commits = commits
        .iter()
        .filter(|c| c.source_session.is_none())
        .count() as u64;
    let unattributed_guard_events = stats.iter().map(|s| s.unattributed).sum();

    let priced = price_sessions(state, &sessions).await;
    let (total_human_seconds, total_agent_seconds, total_input_tokens, total_output_tokens) =
        cost_totals(&priced);
    let view = ZavetWhyView {
        repo: repo.to_string(),
        matched_query,
        body_md: decision.body_md.clone(),
        decision: decision_view(&decision),
        superseded_by,
        corrects,
        current,
        read_with,
        commits: commit_views(commits),
        guard_stats: guard_stat_views(stats),
        total_human_seconds,
        total_agent_seconds,
        total_input_tokens,
        total_output_tokens,
        sessions: priced,
        unattributed_commits,
        unattributed_guard_events,
        specs,
    };
    Response::ZavetWhy(Box::new(view))
}

/// The spec detail `zavet why` answers with when the winner is a living spec:
/// the document, its badges and links, staleness, `Spec:`-trailer commits,
/// and the same honestly-lower-bound cost panel decisions get.
async fn spec_why(
    state: &AppState,
    repo: &str,
    spec: ZavetSpecRow,
    matched_query: Option<String>,
    root: Option<PathBuf>,
) -> Response {
    let commits = state
        .store
        .zavet_commits_for_spec(repo, &spec.slug)
        .await
        .unwrap_or_default();
    let sessions = state
        .store
        .zavet_sessions_for_spec(repo, &spec.slug)
        .await
        .unwrap_or_default();
    // `root` is the trusted toplevel `query_repo` resolved — passing the raw
    // cwd here used to feed a cwd-relative `:(glob)` pathspec from whatever
    // subdirectory the caller happened to be in, reading staleness as `Some(0)`
    // instead of the real count (the same class of bug `compute_repo_stats`
    // fixes in `knowledge_sync.rs` by resolving to the toplevel before probing).
    let stale = spec_staleness(root, vec![staleness_input(&spec)])
        .await
        .pop()
        .flatten();
    let unattributed_commits = commits
        .iter()
        .filter(|c| c.source_session.is_none())
        .count() as u64;
    let priced = price_sessions(state, &sessions).await;
    let (total_human_seconds, total_agent_seconds, total_input_tokens, total_output_tokens) =
        cost_totals(&priced);
    let view = ZavetSpecWhyView {
        repo: repo.to_string(),
        matched_query,
        body_md: spec.body_md.clone(),
        spec: spec_view(&spec, stale),
        commits: commit_views(commits),
        total_human_seconds,
        total_agent_seconds,
        total_input_tokens,
        total_output_tokens,
        sessions: priced,
        unattributed_commits,
    };
    Response::ZavetSpec(Box::new(view))
}

fn commit_views(
    commits: Vec<dira_core::store::ZavetCommitRef>,
) -> Vec<dira_core::protocol::ZavetCommitView> {
    commits
        .into_iter()
        .map(|c| dira_core::protocol::ZavetCommitView {
            sha: c.sha,
            message: c.message,
            authored_at: c.authored_at,
            session_id: c.source_session,
        })
        .collect()
}

/// Price an evidencing session set: for each session, de-duplicated human
/// seconds (global opening-signal attribution over the raw event log — the
/// same math `dira report` uses), idle-trimmed agent seconds, and token sums,
/// all over the live log plus what compaction kept. Shared by decision and spec
/// why views.
async fn price_sessions(
    state: &AppState,
    session_ids: &[String],
) -> Vec<dira_core::protocol::ZavetSessionCostView> {
    if session_ids.is_empty() {
        return Vec::new();
    }
    let policy = state.config.agent_policy();
    let (events, compacted) = state.store.timeline().await.unwrap_or_default();
    let human_signals: Vec<(OffsetDateTime, String)> = compacted
        .signals
        .into_iter()
        .map(|s| (s.at, s.session_id))
        .chain(
            events
                .iter()
                .filter(|e| e.kind.is_human_signal())
                .map(|e| (e.at, e.session_id.clone())),
        )
        .collect();
    let human_by_session =
        dira_core::accounting::per_key_seconds(&human_signals, state.config.idle());

    let mut lines = Vec::with_capacity(session_ids.len());
    for sid in session_ids {
        let history = compacted.sessions.iter().find(|h| h.session_id == *sid);
        let live: Vec<_> = events.iter().filter(|e| e.session_id == *sid).collect();
        let agent_seconds = dira_core::store::agent_seconds(history, &live, policy).unwrap_or(0);
        let tokens = state
            .store
            .token_totals_for_session(sid)
            .await
            .unwrap_or_default();
        lines.push(dira_core::protocol::ZavetSessionCostView {
            session_id: sid.clone(),
            human_seconds: human_by_session.get(sid).copied().unwrap_or(0),
            agent_seconds,
            input_tokens: tokens.input,
            output_tokens: tokens.output,
        });
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_table_is_exact() {
        use ZavetMode::*;
        // (knob, override, dir_exists) -> active
        let cases = [
            (Auto, None, false, false),
            (Auto, None, true, true),
            (Auto, Some(true), false, true),
            (Auto, Some(false), true, false),
            (On, None, false, true),
            (On, None, true, true),
            (On, Some(false), true, false),
            (Off, None, true, false),
            (Off, None, false, false),
            (Off, Some(true), false, true),
        ];
        for (knob, ov, dir, want) in cases {
            assert_eq!(
                effective_mode(knob, ov, dir),
                want,
                "knob={knob:?} override={ov:?} dir={dir}",
            );
        }
    }

    #[test]
    fn dir_probe_checks_the_toplevel_only() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!zavet_dir_exists(tmp.path()));
        std::fs::create_dir(tmp.path().join(ZAVET_DIR)).unwrap();
        assert!(zavet_dir_exists(tmp.path()));
    }

    /// The four-way split `uncaptured_reason` decides, pinned without a real
    /// git repo: `ls-tree` succeeding beats everything, and the two ways to
    /// come back `None` diverge on whether HEAD itself resolved.
    #[test]
    fn uncaptured_reason_distinguishes_an_unborn_head_from_a_live_one() {
        let mut in_tree = std::collections::HashSet::new();
        in_tree.insert(".zavet/decisions/D-0001-x.md".to_string());
        const PATH: &str = ".zavet/decisions/D-0001-x.md";
        const OTHER: &str = ".zavet/decisions/D-0002-y.md";

        assert_eq!(
            uncaptured_reason(Some(&in_tree), true, PATH),
            "awaiting sweep",
            "committed, daemon hasn't walked it yet"
        );
        assert_eq!(
            uncaptured_reason(Some(&in_tree), true, OTHER),
            "uncommitted",
            "ls-tree ran and the path is simply not in HEAD's tree"
        );
        assert_eq!(
            uncaptured_reason(None, false, PATH),
            "uncommitted",
            "an unborn branch: nothing is committed, so this is the truth"
        );
        assert_eq!(
            uncaptured_reason(None, true, PATH),
            "unknown",
            "a live HEAD whose ls-tree still failed must not read as 'commit it'"
        );
    }

    /// `(id, content_hash)` standing in for a swept record.
    fn rec(id: &str, hash: &str) -> (String, String) {
        (id.to_string(), hash.to_string())
    }

    #[test]
    fn collapse_groups_by_identity_keeping_first_and_last_sight() {
        // Sweep order is oldest-first, interleaved across records.
        let items = [
            rec("D-0001", "h1"),
            rec("D-0002", "h2"),
            rec("D-0001", "h1b"),
            rec("D-0001", "h1c"),
        ];
        let groups = collapse(&items, |(id, _)| id.as_str());
        assert_eq!(groups.len(), 2, "one group per distinct record");
        // Encounter order is preserved, so counts and logs stay stable.
        assert_eq!(groups[0].oldest.1, "h1");
        assert_eq!(groups[0].newest.1, "h1c");
        assert_eq!(groups[1].oldest.1, "h2");
        assert_eq!(groups[1].newest.1, "h2");
    }

    /// Intermediate revisions must never be replayed: the store preserves
    /// first-sight fields and overwrites the living ones, so writing the middle
    /// of a record's history changes nothing except `touched_seq` — which is the
    /// knowledge-sync cursor, and would re-push everything on every reindex.
    #[test]
    fn writes_skip_intermediate_revisions() {
        let items = [
            rec("D-0001", "h1"),
            rec("D-0001", "h2"),
            rec("D-0001", "h3"),
        ];
        let groups = collapse(&items, |(id, _)| id.as_str());
        let writes: Vec<_> = groups[0].writes(false).collect();
        assert_eq!(writes.len(), 2, "oldest for provenance, newest for content");
        assert_eq!(writes[0].1, "h1");
        assert_eq!(writes[1].1, "h3");
    }

    /// A record already in the store keeps the provenance it was first captured
    /// with, so re-establishing first sight is both pointless and a lie.
    #[test]
    fn a_known_record_only_writes_its_newest() {
        let items = [rec("D-0001", "h1"), rec("D-0001", "h2")];
        let groups = collapse(&items, |(id, _)| id.as_str());
        let writes: Vec<_> = groups[0].writes(true).collect();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1, "h2");
    }

    #[test]
    fn a_single_sighting_writes_once() {
        let items = [rec("D-0001", "h1")];
        let groups = collapse(&items, |(id, _)| id.as_str());
        assert_eq!(groups[0].writes(false).count(), 1);
    }

    /// A stored row as the skip/repair checks see it.
    fn identity(
        content_hash: Option<&str>,
        path: &str,
        first_commit: Option<&str>,
        created_at: Option<&str>,
    ) -> Stored {
        Stored {
            key: "D-0001".to_string(),
            content_hash: content_hash.map(String::from),
            path: path.to_string(),
            first_commit: first_commit.map(String::from),
            created_at: created_at.map(String::from),
        }
    }

    // --- provenance repair (#120 / DIRASH-0032) --------------------------

    const P0: &str = ".zavet/decisions/D-0001-x.md";

    /// The bug: the ambient poll first met the record on an EDIT commit, so
    /// that edit's date became its recorded "decided at" permanently. Because
    /// `zavet_sessions_for_decision` joins `artifacts` on `first_commit`, that
    /// also bills `dira zavet why` to whoever made the edit.
    #[test]
    fn an_origin_earlier_than_the_stored_one_is_repaired() {
        let stored = identity(
            Some("abc"),
            P0,
            Some("edit-sha"),
            Some("2026-08-10T12:00:00+00:00"),
        );
        assert_eq!(
            provenance_repair_plan(
                Some(&stored),
                "intro-sha",
                Some("2026-08-01T09:00:00+00:00")
            ),
            Some(("intro-sha", Some("2026-08-01T09:00:00+00:00")))
        );
    }

    /// Idempotence, which is what keeps a repeat reindex a true no-op and stops
    /// `touched_seq` re-pushing the whole knowledge set (DIRASH-0028).
    #[test]
    fn a_record_already_at_its_earliest_sighting_is_not_repaired() {
        let stored = identity(
            Some("abc"),
            P0,
            Some("intro-sha"),
            Some("2026-08-01T09:00:00+00:00"),
        );
        assert_eq!(
            provenance_repair_plan(
                Some(&stored),
                "intro-sha",
                Some("2026-08-01T09:00:00+00:00")
            ),
            None
        );
    }

    /// Monotone: a walk that cannot see a record's earlier history must never
    /// push its origin forward.
    #[test]
    fn a_later_sighting_never_moves_the_origin_forward() {
        let stored = identity(
            Some("abc"),
            P0,
            Some("intro-sha"),
            Some("2026-08-01T09:00:00+00:00"),
        );
        assert_eq!(
            provenance_repair_plan(
                Some(&stored),
                "later-sha",
                Some("2026-08-20T09:00:00+00:00")
            ),
            None,
            "a later commit is not a better origin"
        );
    }

    /// `%aI` carries the author's local offset, so a string compare gets this
    /// pair backwards: `T01:00+02:00` is 23:00 the previous day in UTC, and so
    /// genuinely earlier than `T00:30Z` despite sorting after it.
    #[test]
    fn dates_are_compared_as_instants_not_as_strings() {
        let stored = identity(Some("abc"), P0, Some("edit"), Some("2026-08-14T00:30:00Z"));
        assert_eq!(
            provenance_repair_plan(Some(&stored), "intro", Some("2026-08-14T01:00:00+02:00")),
            Some(("intro", Some("2026-08-14T01:00:00+02:00"))),
            "an offset-aware comparison must see this as earlier"
        );
    }

    /// Git author dates resolve to the second, so a record introduced and
    /// edited in the same second ties. The walk enumerates history in order and
    /// so knows which came first; the timestamp does not.
    #[test]
    fn a_tie_on_the_second_defers_to_walk_order() {
        let same = "2026-08-14T12:00:00Z";
        let stored = identity(Some("abc"), P0, Some("edit"), Some(same));
        assert_eq!(
            provenance_repair_plan(Some(&stored), "intro", Some(same)),
            Some(("intro", Some(same)))
        );
        // And still idempotent once applied.
        let repaired = identity(Some("abc"), P0, Some("intro"), Some(same));
        assert_eq!(
            provenance_repair_plan(Some(&repaired), "intro", Some(same)),
            None
        );
    }

    #[test]
    fn a_record_with_no_recorded_date_is_always_repairable() {
        let stored = identity(Some("abc"), P0, Some("edit"), None);
        assert_eq!(
            provenance_repair_plan(Some(&stored), "intro", Some("2026-08-01T09:00:00+00:00")),
            Some(("intro", Some("2026-08-01T09:00:00+00:00"))),
            "there is nothing to be earlier than"
        );
    }

    /// Never trade a wrong date for no date: a sighting we cannot place in time
    /// is not evidence that it came first.
    #[test]
    fn an_undatable_sighting_leaves_a_dated_record_alone() {
        let stored = identity(Some("abc"), P0, Some("edit"), Some("2026-08-10T12:00:00Z"));
        assert_eq!(provenance_repair_plan(Some(&stored), "intro", None), None);
        assert_eq!(
            provenance_repair_plan(Some(&stored), "intro", Some("not-a-date")),
            None
        );
    }

    /// A record the store has never seen is inserted by the ordinary write
    /// path, which sets first-sight fields itself. Nothing to repair.
    #[test]
    fn an_unknown_record_is_not_a_repair() {
        assert_eq!(
            provenance_repair_plan(None, "intro", Some("2026-08-01T09:00:00+00:00")),
            None
        );
    }

    /// The skip check gates every write, so "unknown" must never read as
    /// "current" — otherwise the record most in need of indexing is the one
    /// silently passed over.
    #[test]
    fn only_two_present_and_equal_hashes_count_as_unchanged() {
        const P: &str = ".zavet/decisions/D-0001-x.md";
        let stored = |h: Option<&str>| identity(h, P, None, None);
        let h = Some("abc".to_string());

        assert!(unchanged(Some(&stored(Some("abc"))), &h, P));
        assert!(!unchanged(
            Some(&stored(Some("abc"))),
            &Some("def".into()),
            P
        ));
        assert!(!unchanged(None, &h, P), "absent from the store");
        assert!(
            !unchanged(Some(&stored(None)), &h, P),
            "stored row has no hash"
        );
        assert!(
            !unchanged(Some(&stored(Some("abc"))), &None, P),
            "fresh parse has no hash"
        );
        assert!(
            !unchanged(Some(&stored(None)), &None, P),
            "neither side has one"
        );
    }

    /// A `git mv` with no content edit keeps the blob oid, so a hash-only check
    /// would skip the one record whose stored `path`/`slug` just went stale.
    #[test]
    fn a_renamed_record_is_not_unchanged() {
        let stored = identity(
            Some("abc"),
            ".zavet/decisions/D-0001-old-slug.md",
            None,
            None,
        );
        assert!(!unchanged(
            Some(&stored),
            &Some("abc".into()),
            ".zavet/decisions/D-0001-new-slug.md"
        ));
    }

    fn trailer(key: &str, value: &str) -> dira_core::store::ZavetTrailer {
        dira_core::store::ZavetTrailer {
            key: key.to_string(),
            value: value.to_string(),
            decision_id: None,
        }
    }

    /// Pins the merge half of the reindex trailer fix: a sha the wide
    /// (by-default-bounded) walk never saw, but that the unbounded
    /// `.zavet/`-scoped walk did, must survive into the merged map — the
    /// exact shape of an old commit sitting past `REINDEX_TRAILER_LIMIT` that
    /// also touched `.zavet/`.
    #[test]
    fn merge_trailer_windows_keeps_a_scoped_only_sha() {
        let wide = vec![("wide-only".to_string(), vec![trailer("why", "recent")])];
        let scoped = vec![(
            "scoped-only".to_string(),
            vec![trailer("decision", "D-0001")],
        )];

        let merged = merge_trailer_windows(wide, &scoped);

        assert_eq!(merged.len(), 2);
        assert_eq!(
            merged.get("scoped-only").map(|ts| ts.len()),
            Some(1),
            "an old .zavet/-touching commit past the trailer bound must not be dropped"
        );
        assert_eq!(merged.get("wide-only").map(|ts| ts.len()), Some(1));
    }

    /// Either side wins on a collision — the parse of a given sha is identical
    /// regardless of which walk found it, so the wide value surviving is fine.
    #[test]
    fn merge_trailer_windows_a_collision_keeps_either_side() {
        let wide = vec![("both".to_string(), vec![trailer("why", "from-wide")])];
        let scoped = vec![("both".to_string(), vec![trailer("why", "from-scoped")])];

        let merged = merge_trailer_windows(wide, &scoped);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged.get("both").map(|ts| ts.len()), Some(1));
    }
}

/// `dira zavet reindex` end-to-end: a real temp git repo + `AppState`, driving
/// the actual `reindex` handler rather than its pure helpers. Separate `mod`
/// so `tempfile`/`Store`/`AppState` imports don't leak into the pure-logic
/// tests above.
#[cfg(test)]
mod reindex_tests {
    use super::*;
    use dira_core::{Config, Store};
    use std::process::Command;

    async fn test_state() -> (AppState, tokio::sync::mpsc::Receiver<()>) {
        let store = Store::open_in_memory().await.expect("in-memory store");
        let (state, _rx, _sync_rx, knowledge_rx) = crate::build_state(store, Config::default())
            .await
            .expect("build_state");
        (state, knowledge_rx)
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn init_repo(root: &Path) {
        git(root, &["init", "-q", "-b", "main"]);
        git(
            root,
            &["remote", "add", "origin", "git@github.com:acme/api.git"],
        );
        git(root, &["config", "user.email", "t@t.dev"]);
        git(root, &["config", "user.name", "T"]);
    }

    fn write_decision(root: &Path, id: &str, title: &str) {
        let dir = root.join(".zavet/decisions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{id}-{}.md", title.replace(' ', "-"))),
            format!(
                "---\nid: {id}\ntitle: {title}\nstatus: active\nguards:\n  - src/**\n---\n\n## Decision\n{title}.\n"
            ),
        )
        .unwrap();
    }

    async fn run_reindex(state: &AppState, cwd: &str) -> dira_core::protocol::ZavetReindexView {
        match reindex(state, Some(cwd.to_string()), false).await {
            Response::ZavetReindex(v) => *v,
            other => panic!("expected ZavetReindex, got {other:?}"),
        }
    }

    /// The write-counted trigger, both halves: a real reindex writes something
    /// and nudges the knowledge channel; an immediate repeat is a true no-op —
    /// zero recorded trailers, zero re-indexed records — and does not nudge it
    /// again. Before the fix, `trailer_commits_recorded` counted OFFERS, so the
    /// repeat run reported the same non-zero count and re-triggered every time.
    #[tokio::test]
    async fn a_second_reindex_reports_no_trailer_writes_and_does_not_retrigger() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_repo(root);
        write_decision(root, "D-0001", "reindex twice");
        git(root, &["add", "-A"]);
        git(
            root,
            &["commit", "-qm", "docs: record D-0001\n\nRefs: D-0001"],
        );

        let (state, mut knowledge_rx) = test_state().await;
        let cwd = root.display().to_string();

        let first = run_reindex(&state, &cwd).await;
        assert!(first.decisions_indexed >= 1, "first run indexes D-0001");
        assert!(
            first.trailer_commits_recorded > 0,
            "the commit's own Refs: trailer is recorded"
        );
        assert!(
            knowledge_rx.try_recv().is_ok(),
            "a run that wrote something must nudge the knowledge channel"
        );

        let second = run_reindex(&state, &cwd).await;
        assert_eq!(
            second.trailer_commits_recorded, 0,
            "repeat run writes no NEW trailer rows, not the same offer count again"
        );
        assert_eq!(second.decisions_indexed, 0, "content hash unchanged");
        assert_eq!(second.specs_indexed, 0);
        assert!(
            knowledge_rx.try_recv().is_err(),
            "a true no-op repeat must not re-trigger the knowledge sync"
        );
    }

    /// What `init_repo`'s origin remote canonicalizes to.
    const CANONICAL_TEST_REPO: &str = "github.com/acme/api";

    /// Commit at a fixed author date. Without this two commits made in the same
    /// second carry identical `%aI` values, and the test would silently exercise
    /// the tie rule instead of the ordinary earlier-than case.
    fn git_at(dir: &Path, date: &str, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn head_sha(root: &Path) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("git rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// #120 end to end. A record introduced long ago but first *seen* by the
    /// ambient poll on a later edit keeps that edit as its recorded origin, and
    /// no upsert can lower it — `ON CONFLICT` preserves first-sight fields by
    /// design. Because `zavet_sessions_for_decision` joins `artifacts` on
    /// `first_commit`, that also bills `dira zavet why` to whoever made the
    /// edit. An explicit reindex must repair the whole triple, and attribution
    /// must come from the introducing commit's own artifact row — never from
    /// the session running the reindex (DIRASH-0032).
    #[tokio::test]
    async fn reindex_repairs_an_origin_the_ambient_poll_recorded_from_an_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_repo(root);

        const INTRO_AT: &str = "2026-01-01T00:00:00+00:00";

        write_decision(root, "D-0001", "poll git");
        git(root, &["add", "-A"]);
        git_at(root, INTRO_AT, &["commit", "-qm", "docs: record D-0001"]);
        let intro = head_sha(root);

        write_decision(root, "D-0001", "poll git harder");
        git(root, &["add", "-A"]);
        git_at(
            root,
            "2026-06-01T00:00:00+00:00",
            &["commit", "-qm", "docs: revise D-0001"],
        );
        let edit = head_sha(root);
        assert_ne!(intro, edit);

        let (state, mut knowledge_rx) = test_state().await;
        let cwd = root.display().to_string();

        // The ambient poll's window opened AFTER the introducing commit, so it
        // only ever saw the edit — and attributed it to the session that was
        // open at the time.
        state
            .store
            .repo_baseline_set(CANONICAL_TEST_REPO, &intro)
            .await
            .unwrap();
        crate::capture::capture_commits(&state, &cwd, CANONICAL_TEST_REPO).await;

        // The introducing commit IS captured — by an earlier session, on some
        // earlier run — it simply was not the one the record got bound to.
        let intro_commit = dira_core::project::CapturedCommit {
            sha: intro.clone(),
            authored_at: Some(INTRO_AT.to_string()),
            author_email: Some("t@t.dev".to_string()),
            author_name: Some("T".to_string()),
            message: "docs: record D-0001".to_string(),
            additions: 1,
            deletions: 0,
            patch_id: None,
        };
        state
            .store
            .record_commit(
                &intro_commit,
                Some(CANONICAL_TEST_REPO),
                None,
                Some("session-that-decided-it"),
                None,
            )
            .await
            .unwrap();

        let before = state
            .store
            .zavet_decision_get(CANONICAL_TEST_REPO, "D-0001")
            .await
            .unwrap()
            .expect("captured");
        assert_eq!(
            before.first_commit.as_deref(),
            Some(edit.as_str()),
            "the fixture must actually reproduce the bug: origin bound to the edit"
        );

        while knowledge_rx.try_recv().is_ok() {}

        let v = run_reindex(&state, &cwd).await;
        assert_eq!(v.provenance_repaired, 1, "the record's origin was wrong");

        let after = state
            .store
            .zavet_decision_get(CANONICAL_TEST_REPO, "D-0001")
            .await
            .unwrap()
            .expect("still captured");
        assert_eq!(
            after.first_commit.as_deref(),
            Some(intro.as_str()),
            "origin moves back to the commit that introduced the record"
        );
        // Compared as an instant, not a string: git renders a `+00:00` offset
        // as `Z`, and the point is the moment, not its spelling.
        assert_eq!(
            authored_instant(after.created_at.as_deref()),
            authored_instant(Some(INTRO_AT)),
            "and takes that commit's author date with it, got {:?}",
            after.created_at
        );
        assert_eq!(
            after.source_session.as_deref(),
            Some("session-that-decided-it"),
            "attribution follows first_commit, read from its artifact row — \
             leaving it pointing at the edit's session would be a row that \
             contradicts itself, and that row ships to the cloud"
        );

        // Idempotent: the repair is monotone, so a second run finds nothing and
        // must not re-stamp `touched_seq` and re-push the knowledge set.
        while knowledge_rx.try_recv().is_ok() {}
        let second = run_reindex(&state, &cwd).await;
        assert_eq!(second.provenance_repaired, 0, "already at its earliest");
        assert_eq!(second.decisions_indexed, 0);
        assert!(
            knowledge_rx.try_recv().is_err(),
            "a true no-op repeat must not re-trigger the knowledge sync"
        );
    }

    /// Pins the merge half end-to-end: a commit that touches `.zavet/` sits
    /// inside the unbounded record walk regardless of how far back it is, so
    /// its own `Refs:` trailer is recovered even with the wide trailer walk
    /// bounded down to a single commit — the shape of a commit older than
    /// `REINDEX_TRAILER_LIMIT` that the wide-only walk would have missed.
    #[tokio::test]
    async fn an_old_zavet_touching_commits_trailer_survives_a_bounded_wide_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_repo(root);
        write_decision(root, "D-0001", "old decision with a trailer");
        git(root, &["add", "-A"]);
        git(
            root,
            &["commit", "-qm", "docs: record D-0001\n\nRefs: D-0001"],
        );
        // A newer, non-`.zavet/` commit so the wide trailer walk (newest-first)
        // has something to prefer over the old one once bounded to 1.
        std::fs::write(root.join("code.rs"), "fn main() {}\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "feat: unrelated change"]);

        let cwd = root.display().to_string();

        // Force the wide window down to the single newest commit — which
        // carries no trailer — so only the merge can recover D-0001's.
        let r = resolve_repo(cwd.clone()).await;
        let top = r.top.expect("resolved toplevel");
        let cfg = r.cfg.clone();
        let records = dira_core::project::log_commit_refs(&top, &REINDEX_PATHS, None);
        let trailer_commits = dira_core::project::log_commit_refs(&top, &[], Some(1));
        assert_eq!(
            trailer_commits.len(),
            1,
            "bounded to the newest commit only"
        );
        let sweep = crate::capture::zavet_sweep(&top, &records, &[]);
        let trailers = crate::capture::zavet_trailers(&top, &trailer_commits, &cfg);
        assert!(
            trailers.is_empty(),
            "the newest commit alone carries no trailer"
        );

        let merged = merge_trailer_windows(trailers, &sweep.trailers);
        assert_eq!(
            merged.len(),
            1,
            "D-0001's introducing commit is recovered from the scoped window"
        );
    }
}
