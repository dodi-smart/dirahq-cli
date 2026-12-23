//! Version + asset resolution against the GitHub Releases API.
//!
//! Mirrors `install.sh`'s `_resolve_unauthenticated` / `_resolve_authenticated`
//! functions (see the repo root `install.sh` and `docs/install.md`) closely
//! enough that the two stay easy to cross-check by eye: same env vars, same
//! two-path split (public asset URLs vs. bearer-authenticated asset ids for
//! the private-repo window). Asset names come from [`dira_release`].
//!
//! A release without its signed manifest does not exist as far as this module is
//! concerned (DIRASH-0073): the manifest is uploaded last, so its absence means
//! the binaries are still being built, or never were.
//!
//! No CLI flag carries the repo/API base URL/download URL/token — those are
//! maintainer/CI/air-gapped knobs, not something an end user tunes per
//! invocation — so they're read straight from the environment here, exactly
//! like `install.sh`: `DIRA_REPO`, `DIRA_API_URL`, `DIRA_DOWNLOAD_URL`,
//! `GH_TOKEN`/`GITHUB_TOKEN` (`GH_TOKEN` wins if both are set, matching `gh`'s
//! own precedence). This also happens to be exactly what a test needs to
//! redirect resolution at a local mock server without touching the network.

use super::retry;
use super::Channel;
use anyhow::{Context, Result};
use serde::Deserialize;

const DEFAULT_API_URL: &str = "https://api.github.com";
const DEFAULT_REPO: &str = "dodi-smart/dirahq-cli";

/// One asset attached to a GitHub release.
#[derive(Debug, Clone, Deserialize)]
pub struct RawAsset {
    pub id: u64,
    pub name: String,
    #[allow(dead_code)]
    // carried for parity with the API shape; unused on the unauthenticated path
    pub browser_download_url: String,
    /// `uploaded` once GitHub has the whole file; anything else is in flight.
    #[serde(default = "uploaded")]
    pub state: String,
}

fn uploaded() -> String {
    "uploaded".to_string()
}

/// One GitHub release, as returned by `/releases`, `/releases/latest`, or
/// `/releases/tags/<tag>`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawRelease {
    pub tag_name: String,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<RawAsset>,
}

impl RawRelease {
    fn asset(&self, name: &str) -> Option<&RawAsset> {
        self.assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name) && a.state == "uploaded")
    }

    /// Whether the release workflow finished. Not a trust decision: `dira`
    /// verifies the files afterwards.
    fn is_complete(&self) -> bool {
        self.asset(dira_release::MANIFEST_NAME).is_some()
            && self.asset(dira_release::SIGNATURES_NAME).is_some()
    }
}

/// Parse a GitHub `/releases?per_page=…` array response (used for the
/// prerelease channel's tag listing).
pub fn parse_releases(json: &str) -> Result<Vec<RawRelease>> {
    serde_json::from_str(json).context("parse GitHub releases list JSON")
}

/// Parse a single-release GitHub response (`/releases/latest`,
/// `/releases/tags/<tag>`).
pub fn parse_release(json: &str) -> Result<RawRelease> {
    serde_json::from_str(json).context("parse GitHub release JSON")
}

/// The default channel when `--channel` is not given.
pub fn default_channel() -> Channel {
    Channel::Stable
}

/// A tag's bare SemVer, or `None` if it doesn't parse (a release we can't
/// order is a release we skip, not a crash).
fn tag_semver(tag: &str) -> Option<semver::Version> {
    semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

/// How `candidate` orders against `current` under SemVer 2.0 §11 — `Greater`
/// means `candidate` is genuinely newer. `None` when either side doesn't parse,
/// which callers must read as "make no claim", never as "different, therefore
/// newer".
///
/// This exists because that exact conflation was a bug: [`pick_latest`] above
/// has always ordered *releases against each other* correctly, but the two
/// places that compared a resolved release against the **running** version
/// (`update --check` and the passive notice) used `==` and treated any
/// inequality as an upgrade. A `0.1.1-develop.1` build therefore announced
/// stable `0.1.0` as "available" — a downgrade — because the strings differ.
/// One comparator, three callers, so they cannot drift again.
///
/// Both arguments accept a bare version or a `v`-prefixed tag.
pub fn compare_versions(candidate: &str, current: &str) -> Option<std::cmp::Ordering> {
    Some(tag_semver(candidate)?.cmp(&tag_semver(current)?))
}

/// Pick the newest complete, non-draft release for `channel`, within `major` when
/// one is given.
///
/// Stable only considers non-prerelease releases (mirrors GitHub's own
/// `/releases/latest`, which never returns a prerelease). Prerelease
/// considers every non-draft release — stable and prerelease alike — and
/// lets SemVer 2.0.0 ordering pick the winner, so a stable release still
/// outranks a same-core-version prerelease (`0.2.0` > `0.2.0-develop.10`) and
/// prerelease identifiers compare numerically, not lexically:
/// `0.2.0-develop.9 < 0.2.0-develop.10 < 0.2.0`.
pub fn pick_latest(
    releases: &[RawRelease],
    channel: Channel,
    major: Option<u64>,
) -> Option<&RawRelease> {
    releases
        .iter()
        .filter(|r| !r.draft && r.is_complete())
        .filter(|r| channel == Channel::Prerelease || !r.prerelease)
        .filter_map(|r| tag_semver(&r.tag_name).map(|v| (v, r)))
        .filter(|(v, _)| major.is_none_or(|m| v.major == m))
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, r)| r)
}

/// The major version of a bare version or tag.
pub fn major_of(version: &str) -> Option<u64> {
    tag_semver(version).map(|v| v.major)
}

/// GitHub API context, read from the environment (see the module docs for
/// why these aren't `UpdateArgs` fields).
#[derive(Debug, Clone)]
pub struct GhContext {
    pub api_url: String,
    pub repo: String,
    pub download_base: Option<String>,
    pub token: Option<String>,
}

impl GhContext {
    pub fn from_env() -> Self {
        let non_empty = |v: Result<String, std::env::VarError>| v.ok().filter(|s| !s.is_empty());
        Self {
            api_url: non_empty(std::env::var("DIRA_API_URL"))
                .unwrap_or_else(|| DEFAULT_API_URL.to_string()),
            repo: non_empty(std::env::var("DIRA_REPO")).unwrap_or_else(|| DEFAULT_REPO.to_string()),
            download_base: non_empty(std::env::var("DIRA_DOWNLOAD_URL")),
            token: non_empty(std::env::var("GH_TOKEN"))
                .or_else(|| non_empty(std::env::var("GITHUB_TOKEN"))),
        }
    }
}

/// `User-Agent` header value. api.github.com rejects requests with none.
fn user_agent() -> String {
    format!("dira/{}", env!("CARGO_PKG_VERSION"))
}

/// GitHub answered 401 — the credential we sent was rejected.
///
/// A marker type rather than a formatted string so [`resolve`] can recognise
/// this one failure and recover from it without pattern-matching an error
/// message. Carried through `anyhow`'s context chain; use [`is_unauthorized`]
/// to test for it.
#[derive(Debug)]
pub struct Unauthorized;

impl std::fmt::Display for Unauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GitHub rejected the token (401 Unauthorized)")
    }
}

impl std::error::Error for Unauthorized {}

/// True if `err` (or anything it wraps) is an [`Unauthorized`]. Walks the whole
/// chain, so a `.context(...)` added on the way up doesn't hide it.
pub fn is_unauthorized(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<Unauthorized>())
}

/// `GET` a GitHub Releases API path and return its body, retrying transport
/// failures, 5xx and 429 on the bounded ladder in [`retry::Policy::api`].
///
/// This hop used to be bounded by a timeout but never retried, so a single
/// transient abort here failed the whole update — the same stranded state the
/// download's retry was added to fix, one step earlier. It is also the hop
/// most exposed to a 429: anonymous API calls are capped at 60/hr per IP, and
/// on shared corporate egress that budget can be spent by other people.
///
/// A 4xx is never retried ([`retry::classify_status`]), so the
/// authenticated→anonymous fallback in [`resolve`] is unaffected: a 401 is
/// `Fatal`, surfaces immediately, and is caught there exactly as before.
async fn gh_get(
    http: &reqwest::Client,
    ctx: &GhContext,
    path: &str,
    policy: retry::Policy,
) -> Result<String> {
    let url = format!("{}{path}", ctx.api_url.trim_end_matches('/'));
    retry::with_retry(policy, "release lookup", &url, || {
        gh_get_once(http, ctx, &url, policy.timeout)
    })
    .await
}

/// One attempt: request, status check, body read. Every failure is classified
/// here so [`gh_get`] only has to decide whether to wait.
async fn gh_get_once(
    http: &reqwest::Client,
    ctx: &GhContext,
    url: &str,
    timeout: std::time::Duration,
) -> std::result::Result<String, retry::Attempt> {
    // Per-request budget rather than a client-wide one: this is a JSON
    // response, unlike the artifact download sharing the same client. `--check`
    // also runs speculatively from a detached background refresh, where hanging
    // is worse than missing a check. Rebuilt per attempt — a `RequestBuilder`
    // is consumed by `send`.
    let mut req = http
        .get(url)
        .timeout(timeout)
        .header(reqwest::header::USER_AGENT, user_agent())
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(token) = &ctx.token {
        req = req.bearer_auth(token);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| retry::Attempt::from_transport(e, format!("GET {url}")))?;

    let status = resp.status();
    if !status.is_success() {
        let retry_after = retry::parse_retry_after(resp.headers());
        // Best-effort: the body is only wanted for the message here, so a
        // failed read costs a less specific error, not a retry.
        let text = resp.text().await.unwrap_or_default();
        let err = if status == reqwest::StatusCode::UNAUTHORIZED && ctx.token.is_some() {
            // Typed, so `resolve` can drop the token and retry anonymously.
            // Only meaningful when we actually sent one: a 401 with no
            // credential is a genuine server-side problem, so that stays a
            // plain error.
            anyhow::Error::new(Unauthorized)
                .context(format!("GitHub API request failed (401) for {url}"))
        } else {
            anyhow::anyhow!(
                "GitHub API request failed ({status}) for {url}: {}",
                text.chars().take(300).collect::<String>()
            )
        };
        return Err(retry::Attempt::new(
            retry::classify_status(status),
            err,
            retry_after,
        ));
    }

    // The body read is inside the retried unit on purpose. #113's reported
    // failure — `connection closed before message completed` — surfaces here,
    // after `send()` has already returned `Ok`. This used to be
    // `unwrap_or_default()`, which turned a truncated response into an empty
    // body and then into a confusing downstream JSON parse error; a truncated
    // success is exactly what deserves another attempt.
    resp.text()
        .await
        .map_err(|e| retry::Attempt::from_transport(e, format!("read response body for {url}")))
}

/// Where to `GET` an asset from, and which headers that `GET` needs.
#[derive(Debug, Clone)]
pub enum AssetRef {
    /// A public, unauthenticated URL — `browser_download_url`-shaped, or
    /// `DIRA_DOWNLOAD_URL`-overridden.
    Url(String),
    /// `{api_url}/repos/{repo}/releases/assets/{id}`, which requires
    /// `Accept: application/octet-stream` and a bearer token — the path
    /// that works for a private repo (`browser_download_url` does not).
    ApiAsset { url: String },
}

impl AssetRef {
    pub fn url(&self) -> &str {
        match self {
            AssetRef::Url(u) => u,
            AssetRef::ApiAsset { url } => url,
        }
    }

    pub fn is_authenticated(&self) -> bool {
        matches!(self, AssetRef::ApiAsset { .. })
    }
}

/// A release that exists, and how to fetch its files. Nothing in it is trusted
/// yet: see [`super::offer`].
#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    pub tag: String,
    source: Source,
    /// The release's uploaded files, when the API told us.
    listed: Option<RawRelease>,
}

#[derive(Debug, Clone)]
enum Source {
    /// Files at `<base>/<name>`.
    Base(String),
    /// Files at `<prefix>/<asset id>`, with a bearer token.
    Api(String),
}

impl Release {
    fn at(ctx: &GhContext, tag: String, listed: Option<RawRelease>) -> Self {
        let source = if ctx.token.is_some() {
            Source::Api(format!(
                "{}/repos/{}/releases/assets",
                ctx.api_url.trim_end_matches('/'),
                ctx.repo
            ))
        } else {
            let base = ctx.download_base.clone().unwrap_or_else(|| {
                format!("https://github.com/{}/releases/download/{tag}", ctx.repo)
            });
            Source::Base(base.trim_end_matches('/').to_string())
        };
        Self {
            version: tag.strip_prefix('v').unwrap_or(&tag).to_string(),
            tag,
            source,
            listed,
        }
    }

    fn from_raw(ctx: &GhContext, raw: &RawRelease) -> Self {
        Self::at(ctx, raw.tag_name.clone(), Some(raw.clone()))
    }

    /// Where to fetch `name`, or an error when the release is known not to have
    /// it. A manifest can only promise a file; this is what says it is there.
    pub fn asset(&self, name: &str) -> Result<AssetRef> {
        let listed = self.listed.as_ref().map(|release| release.asset(name));
        if let Some(None) = listed {
            anyhow::bail!("release {} is incomplete: it has no {name}", self.tag);
        }
        Ok(match (&self.source, listed.flatten()) {
            (Source::Base(base), _) => AssetRef::Url(format!("{base}/{name}")),
            (Source::Api(prefix), Some(a)) => AssetRef::ApiAsset {
                url: format!("{prefix}/{}", a.id),
            },
            (Source::Api(_), None) => {
                anyhow::bail!("release {} was resolved without its file list", self.tag)
            }
        })
    }
}

/// An exact version, checked before it becomes part of a URL.
fn pinned_tag(pin: &str) -> Result<String> {
    let version = pin.strip_prefix('v').unwrap_or(pin);
    semver::Version::parse(version).with_context(|| format!("`{pin}` is not a version"))?;
    Ok(format!("v{version}"))
}

/// A pinned release, by constructed URL and with no API call. For a caller that
/// already knows the version (`dira cloud init` pins its own).
pub(crate) fn pinned_release(ctx: &GhContext, version: &str) -> Result<Release> {
    let anonymous = GhContext {
        token: None,
        ..ctx.clone()
    };
    Ok(Release::at(&anonymous, pinned_tag(version)?, None))
}

/// Find the release to install: an exact `version_pin`, or the newest complete one
/// on `channel`, within `major` when one is given. `None` when the channel has no
/// complete release yet.
pub async fn resolve(
    http: &reqwest::Client,
    version_pin: Option<&str>,
    channel: Channel,
    major: Option<u64>,
) -> Result<Option<Release>> {
    let ctx = GhContext::from_env();
    match resolve_with(http, &ctx, version_pin, channel, major).await {
        Err(e) if ctx.token.is_some() && is_unauthorized(&e) => {
            // A token is an optimization on a public repo, never a requirement:
            // it only lifts GitHub's 60 req/hr anonymous per-IP limit. So a
            // token GitHub rejects must not be terminal — drop it and resolve
            // anonymously, the path every normal user takes.
            //
            // This mirrors install.sh / install.ps1, which hit the same wall:
            // an expired or wrong-account GITHUB_TOKEN/GH_TOKEN exported in the
            // user's shell (common, and nothing to do with dira) turned a
            // routine `dira update` into a hard 401 against a repo that needs
            // no credentials.
            //
            // Anonymous resolution also yields plain public asset URLs rather
            // than `AssetRef::ApiAsset`, so the download that follows stops
            // carrying the rejected bearer too.
            eprintln!(
                "warning: GITHUB_TOKEN/GH_TOKEN was rejected by GitHub (401) -- ignoring it \
                 and continuing anonymously. Unset or replace that token to silence this."
            );
            let anonymous = GhContext {
                token: None,
                ..ctx.clone()
            };
            resolve_with(http, &anonymous, version_pin, channel, major).await
        }
        other => other,
    }
}

/// The newest releases, where the prerelease channel nearly always finds its own.
const NEWEST: usize = 30;
/// How far back to look for a complete release: `develop` publishes a prerelease per
/// merge, so the newest stable one can be a long way down. GitHub's largest page,
/// because anonymous callers share 60 calls an hour, by address.
const PAGE: usize = 100;
const MAX_PAGES: usize = 3;

async fn list_releases(
    http: &reqwest::Client,
    ctx: &GhContext,
    per_page: usize,
    page: usize,
) -> Result<Vec<RawRelease>> {
    let path = format!(
        "/repos/{}/releases?per_page={per_page}&page={page}",
        ctx.repo
    );
    let body = gh_get(http, ctx, &path, retry::Policy::release_list())
        .await
        .with_context(|| {
            format!(
                "failed to list releases for {} (network error, or the repo is private \
                 — set GITHUB_TOKEN/GH_TOKEN)",
                ctx.repo
            )
        })?;
    parse_releases(&body)
}

async fn resolve_with(
    http: &reqwest::Client,
    ctx: &GhContext,
    version_pin: Option<&str>,
    channel: Channel,
    major: Option<u64>,
) -> Result<Option<Release>> {
    if let Some(pin) = version_pin {
        let tag = pinned_tag(pin)?;
        // Anonymous: no API call at all, the manifest URL answers for itself.
        if ctx.token.is_none() {
            return Ok(Some(Release::at(ctx, tag, None)));
        }
        let body = gh_get(
            http,
            ctx,
            &format!("/repos/{}/releases/tags/{tag}", ctx.repo),
            retry::Policy::api(),
        )
        .await
        .with_context(|| {
            format!(
                "failed to resolve release {tag} for {} (authenticated) — does that tag \
                     have a published release?",
                ctx.repo
            )
        })?;
        return Ok(Some(Release::from_raw(ctx, &parse_release(&body)?)));
    }

    // One call is enough almost every time.
    let newest = match channel {
        Channel::Stable => {
            let path = format!("/repos/{}/releases/latest", ctx.repo);
            let body = gh_get(http, ctx, &path, retry::Policy::api())
                .await
                .with_context(|| {
                    format!(
                        "failed to resolve the latest stable release for {} (no stable release \
                         yet? try --channel prerelease, or the repo is private — set \
                         GITHUB_TOKEN/GH_TOKEN)",
                        ctx.repo
                    )
                })?;
            vec![parse_release(&body)?]
        }
        Channel::Prerelease => list_releases(http, ctx, NEWEST, 1).await?,
    };
    if let Some(raw) = pick_latest(&newest, channel, major) {
        return Ok(Some(Release::from_raw(ctx, raw)));
    }

    // Still being built, or another major. Pages go by date, and a backport can be
    // newer by date than a higher version, so look at all of them.
    let mut seen = Vec::new();
    for page in 1..=MAX_PAGES {
        let releases = list_releases(http, ctx, PAGE, page).await?;
        let last = releases.len() < PAGE;
        seen.extend(releases);
        if last {
            break;
        }
    }
    Ok(pick_latest(&seen, channel, major).map(|raw| Release::from_raw(ctx, raw)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, prerelease: bool, draft: bool) -> RawRelease {
        RawRelease {
            tag_name: tag.to_string(),
            prerelease,
            draft,
            assets: [dira_release::SIGNATURES_NAME, dira_release::MANIFEST_NAME]
                .iter()
                .enumerate()
                .map(|(id, name)| asset(id as u64, name))
                .collect(),
        }
    }

    fn asset(id: u64, name: &str) -> RawAsset {
        RawAsset {
            id,
            name: name.to_string(),
            browser_download_url: String::new(),
            state: uploaded(),
        }
    }

    // --- parse_releases / parse_release --------------------------------

    fn fixture() -> String {
        std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/release.json"
        ))
        .expect("read tests/fixtures/release.json")
    }

    #[test]
    fn parse_releases_reads_the_captured_fixture() {
        let releases = parse_releases(&fixture()).expect("parse fixture");
        assert!(!releases.is_empty());
        assert!(releases.iter().any(|r| r.tag_name == "v0.1.0-develop.10"));
        assert!(releases.iter().any(|r| r.tag_name == "v0.1.0-develop.9"));
        let stable = releases
            .iter()
            .find(|r| r.tag_name == "v0.1.0")
            .expect("fixture has a stable v0.1.0 release");
        assert!(!stable.prerelease);
        assert!(stable.assets.iter().any(|a| a.name.contains("tar.gz")));
    }

    #[test]
    fn parse_release_reads_a_single_object() {
        // `parse_release` is the `/releases/latest` / `/releases/tags/<tag>`
        // shape: a single JSON object, not the array `parse_releases` reads.
        // Exercise it against the first element of the real fixture (not a
        // hand-rolled literal) by re-serializing just that element.
        let arr: serde_json::Value = serde_json::from_str(&fixture()).unwrap();
        let first = serde_json::to_string(&arr[0]).unwrap();
        let parsed = parse_release(&first).expect("parse single release");
        assert_eq!(parsed.tag_name, "v0.1.0-develop.10");
        assert!(!parsed.assets.is_empty());
    }

    // --- pick_latest ordering -------------------------------------------

    #[test]
    fn pick_latest_orders_develop_prereleases_numerically_not_lexically() {
        let releases = vec![
            release("v0.2.0-develop.2", true, false),
            release("v0.2.0-develop.10", true, false),
            release("v0.2.0-develop.9", true, false),
        ];
        let picked = pick_latest(&releases, Channel::Prerelease, None).unwrap();
        assert_eq!(
            picked.tag_name, "v0.2.0-develop.10",
            "0.2.0-develop.9 < 0.2.0-develop.10 must hold under numeric SemVer prerelease \
             comparison, not string comparison (which would put .9 last)"
        );
    }

    #[test]
    fn pick_latest_prefers_a_stable_release_over_a_same_core_prerelease() {
        let releases = vec![
            release("v0.2.0-develop.10", true, false),
            release("v0.2.0", false, false),
        ];
        let picked = pick_latest(&releases, Channel::Prerelease, None).unwrap();
        assert_eq!(picked.tag_name, "v0.2.0");
    }

    #[test]
    fn pick_latest_stable_channel_ignores_prereleases_entirely() {
        let releases = vec![
            release("v0.2.0-develop.99", true, false),
            release("v0.1.0", false, false),
        ];
        let picked = pick_latest(&releases, Channel::Stable, None).unwrap();
        assert_eq!(picked.tag_name, "v0.1.0");
    }

    #[test]
    fn pick_latest_skips_drafts() {
        let releases = vec![
            release("v0.3.0", false, true),
            release("v0.2.0", false, false),
        ];
        let picked = pick_latest(&releases, Channel::Stable, None).unwrap();
        assert_eq!(picked.tag_name, "v0.2.0");
    }

    #[test]
    fn pick_latest_empty_input_is_none() {
        assert!(pick_latest(&[], Channel::Stable, None).is_none());
    }

    #[test]
    fn pick_latest_skips_unparseable_tags_rather_than_panicking() {
        let releases = vec![
            release("not-a-version", false, false),
            release("v0.1.0", false, false),
        ];
        let picked = pick_latest(&releases, Channel::Stable, None).unwrap();
        assert_eq!(picked.tag_name, "v0.1.0");
    }

    // --- compare_versions (#63) --------------------------------------------

    #[test]
    fn compare_versions_orders_a_prerelease_below_its_own_release() {
        use std::cmp::Ordering;
        // SemVer §11, and the exact case that produced the bug: stable 0.1.0 is
        // *older* than the 0.1.1-develop.1 prerelease, even though the strings
        // merely differ.
        assert_eq!(
            compare_versions("0.1.0", "0.1.1-develop.1"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("0.1.1-develop.1", "0.1.0"),
            Some(Ordering::Greater)
        );
        // A finished release outranks its own prerelease, and prerelease
        // identifiers compare numerically rather than lexically.
        assert_eq!(
            compare_versions("0.2.0", "0.2.0-develop.10"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("0.2.0-develop.10", "0.2.0-develop.9"),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn compare_versions_is_equal_for_the_same_version() {
        assert_eq!(
            compare_versions("1.2.3", "1.2.3"),
            Some(std::cmp::Ordering::Equal)
        );
    }

    #[test]
    fn compare_versions_accepts_a_v_prefixed_tag_on_either_side() {
        assert_eq!(
            compare_versions("v1.2.3", "1.2.3"),
            Some(std::cmp::Ordering::Equal)
        );
        assert_eq!(
            compare_versions("1.2.3", "v1.2.3"),
            Some(std::cmp::Ordering::Equal)
        );
    }

    #[test]
    fn compare_versions_makes_no_claim_when_either_side_is_unparseable() {
        // `None` must mean "no claim". Callers treating it as "different,
        // therefore newer" is the bug this comparator replaced.
        assert!(compare_versions("not-a-version", "1.2.3").is_none());
        assert!(compare_versions("1.2.3", "not-a-version").is_none());
    }

    // --- completeness and the major limit (DIRASH-0073) -------------------

    /// #271: a release is public minutes before its binaries. Until the manifest
    /// is there, the previous release stays the newest.
    #[test]
    fn a_release_still_being_built_is_not_offered() {
        let mut building = release("v1.1.0", false, false);
        building.assets.pop();
        let mut uploading = release("v1.2.0", false, false);
        uploading.assets[1].state = "open".into();
        let releases = vec![uploading, building, release("v1.0.0", false, false)];
        let picked = pick_latest(&releases, Channel::Stable, None).unwrap();
        assert_eq!(picked.tag_name, "v1.0.0");
    }

    #[test]
    fn a_major_limit_picks_the_newest_release_inside_it() {
        let releases = vec![
            release("v2.0.0", false, false),
            release("v1.9.0", false, false),
            release("v1.10.0", false, false),
        ];
        let pick = |major| {
            pick_latest(&releases, Channel::Stable, major)
                .unwrap()
                .tag_name
                .clone()
        };
        assert_eq!(pick(Some(1)), "v1.10.0");
        assert_eq!(pick(None), "v2.0.0");
    }

    fn ctx(token: Option<&str>) -> GhContext {
        GhContext {
            api_url: "https://api".into(),
            repo: "o/r".into(),
            download_base: None,
            token: token.map(str::to_string),
        }
    }

    #[test]
    fn a_file_the_release_does_not_have_is_an_error_not_a_404() {
        let raw = release("v1.0.0", false, false);
        for token in [None, Some("t")] {
            let r = Release::from_raw(&ctx(token), &raw);
            assert!(r.asset(dira_release::MANIFEST_NAME).is_ok());
            let e = r.asset("dira-v1.0.0-x.tar.gz").unwrap_err().to_string();
            assert!(e.contains("incomplete"), "{e}");
        }
        let url = Release::from_raw(&ctx(Some("t")), &raw)
            .asset(dira_release::MANIFEST_NAME)
            .unwrap();
        assert_eq!(url.url(), "https://api/repos/o/r/releases/assets/1");
    }

    /// A page of the release list, each release with `files`.
    fn page(tags: &[String], files: &[&str]) -> Reply {
        let assets: Vec<_> = files
            .iter()
            .map(|n| serde_json::json!({"id": 1, "name": n, "browser_download_url": ""}))
            .collect();
        let list: Vec<_> = tags
            .iter()
            .map(|t| serde_json::json!({"tag_name": t, "assets": assets}))
            .collect();
        Reply::Body(serde_json::Value::from(list).to_string().leak())
    }

    const COMPLETE: &[&str] = &[dira_release::SIGNATURES_NAME, dira_release::MANIFEST_NAME];

    /// Anonymous callers share 60 calls an hour, by address. With nothing to offer in
    /// 300 releases, each check has to walk them all.
    #[tokio::test]
    async fn a_check_that_finds_nothing_makes_at_most_four_calls() {
        let tags: Vec<String> = (0..100).map(|n| format!("v2.0.{n}")).collect();
        let latest = Reply::Body(r#"{"tag_name":"v2.0.0","assets":[]}"#);
        for (channel, first) in [
            (Channel::Stable, latest),
            (Channel::Prerelease, page(&tags[..30], &[])),
        ] {
            let mut script = vec![first];
            script.extend((0..11).map(|_| page(&tags, &[])));
            let (base, hits) = scripted_server(script).await;
            let ctx = GhContext {
                api_url: base,
                ..ctx(None)
            };
            let http = dira_core::httpclient::builder().build().unwrap();
            let got = resolve_with(&http, &ctx, None, channel, None)
                .await
                .unwrap();
            assert!(got.is_none());
            assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 4);
        }
    }

    /// A later backport must not hide a higher version on an older page.
    #[tokio::test]
    async fn the_highest_version_wins_across_pages() {
        let latest = r#"{"tag_name":"v2.0.0","assets":[]}"#;
        let mut first: Vec<String> = (1..PAGE).map(|n| format!("v2.0.{n}")).collect();
        first.push("v1.9.1".into());
        let (base, _) = scripted_server(vec![
            Reply::Body(latest),
            page(&first, COMPLETE),
            page(&["v1.10.0".into()], COMPLETE),
        ])
        .await;
        let ctx = GhContext {
            api_url: base,
            ..ctx(None)
        };
        let http = dira_core::httpclient::builder().build().unwrap();
        let got = resolve_with(&http, &ctx, None, Channel::Stable, Some(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.version, "1.10.0");
    }

    #[test]
    fn a_pin_must_be_a_version() {
        assert_eq!(pinned_tag("v1.2.3").unwrap(), "v1.2.3");
        assert!(pinned_tag("../../evil").is_err());
    }

    // --- default_channel --------------------------------------------------

    #[test]
    fn default_channel_is_stable() {
        assert_eq!(default_channel(), Channel::Stable);
    }

    // --- GhContext::from_env -----------------------------------------------

    #[test]
    fn gh_context_defaults_match_install_sh() {
        // Run in isolation from other env-mutating tests in this binary.
        let _guard = super::super::test_env_lock();
        for var in [
            "DIRA_API_URL",
            "DIRA_REPO",
            "DIRA_DOWNLOAD_URL",
            "GH_TOKEN",
            "GITHUB_TOKEN",
        ] {
            std::env::remove_var(var);
        }
        let ctx = GhContext::from_env();
        assert_eq!(ctx.api_url, DEFAULT_API_URL);
        assert_eq!(ctx.repo, DEFAULT_REPO);
        assert_eq!(ctx.download_base, None);
        assert_eq!(ctx.token, None);
    }

    #[test]
    fn gh_context_gh_token_wins_over_github_token() {
        let _guard = super::super::test_env_lock();
        std::env::set_var("GH_TOKEN", "gh-wins");
        std::env::set_var("GITHUB_TOKEN", "should-not-win");
        let ctx = GhContext::from_env();
        assert_eq!(ctx.token.as_deref(), Some("gh-wins"));
        std::env::remove_var("GH_TOKEN");
        std::env::remove_var("GITHUB_TOKEN");
    }

    // --- gh_get retry (#115) -------------------------------------------
    //
    // The API hop was bounded by a timeout but never retried, so one transient
    // abort here failed the whole update — the stranded state the download's
    // retry was added to fix, one step earlier. These drive the real `gh_get`
    // against the same raw-TCP server the download tests use, because axum
    // cannot express a half-written body.

    use crate::test_support::{scripted_server, Reply};
    use std::sync::atomic::Ordering;

    /// A minimal well-formed releases array, enough for `gh_get` to return it
    /// verbatim (parsing is asserted separately, against the real fixture).
    const ONE_RELEASE: &str =
        r#"[{"tag_name":"v1.2.3","prerelease":false,"draft":false,"assets":[]}]"#;

    async fn get_against(script: Vec<Reply>, token: Option<&str>) -> (Result<String>, usize) {
        let (base, hits) = scripted_server(script).await;
        let ctx = GhContext {
            api_url: base,
            repo: DEFAULT_REPO.to_string(),
            download_base: None,
            token: token.map(str::to_string),
        };
        let http = dira_core::httpclient::builder().build().unwrap();
        let out = gh_get(&http, &ctx, "/releases", retry::Policy::api()).await;
        (out, hits.load(Ordering::SeqCst))
    }

    /// The #113 mechanism, at the hop #115 is about: the stream dies part-way
    /// through a body that had already started arriving, *after* `send()`
    /// returned `Ok`. A driver wrapped around `send()` alone would not catch
    /// this, which is why the body read is inside the retried unit.
    #[tokio::test]
    async fn a_truncated_api_body_is_retried_and_the_next_attempt_succeeds() {
        let (out, hits) = get_against(vec![Reply::Truncated, Reply::Body(ONE_RELEASE)], None).await;
        assert_eq!(
            out.expect("a transient abort on the API hop should be retried"),
            ONE_RELEASE
        );
        assert_eq!(hits, 2, "should have taken exactly one retry");
    }

    /// The failure this hop is most exposed to: anonymous API calls are capped
    /// at 60/hr per IP, so on shared egress the budget can be spent by other
    /// people entirely.
    #[tokio::test]
    async fn a_429_is_retried() {
        let (out, hits) = get_against(
            vec![
                Reply::Status(429, "Retry-After: 0\r\n"),
                Reply::Body(ONE_RELEASE),
            ],
            None,
        )
        .await;
        assert_eq!(out.expect("429 should be retried"), ONE_RELEASE);
        assert_eq!(hits, 2);
    }

    #[tokio::test]
    async fn a_5xx_is_retried_until_the_budget_is_spent() {
        let (out, hits) = get_against(vec![Reply::Status(503, "")], None).await;
        let err = out.expect_err("an unrelenting 503 must eventually fail");
        assert!(
            format!("{err:#}").contains("release lookup failed after 3 attempts"),
            "error should name the exhausted budget, got: {err:#}"
        );
        assert_eq!(hits, retry::Policy::api().attempts as usize);
    }

    /// A 4xx is deterministic. Retrying it only delays a clear message — and
    /// for a 401 it would also delay the anonymous fallback below.
    #[tokio::test]
    async fn client_errors_fail_on_the_first_attempt() {
        for status in [404, 403, 400] {
            let (out, hits) = get_against(vec![Reply::Status(status, "")], None).await;
            out.expect_err("a 4xx must fail");
            assert_eq!(hits, 1, "{status} must not be retried");
        }
    }

    /// The token fallback is unaffected by the new ladder: a 401 classifies as
    /// `Fatal`, so it surfaces immediately and still carries the typed
    /// `Unauthorized` marker `resolve` downcasts to drop the token.
    #[tokio::test]
    async fn a_rejected_token_is_fatal_and_still_typed_for_the_fallback() {
        let (out, hits) = get_against(vec![Reply::Status(401, "")], Some("bad-token")).await;
        let err = out.expect_err("401 must fail");
        assert!(
            is_unauthorized(&err),
            "the typed marker must survive so resolve can retry anonymously: {err:#}"
        );
        assert_eq!(hits, 1, "a retried 401 would only delay the fallback");
    }

    /// Without a token, a 401 is a genuine server-side problem rather than a
    /// credential to drop — it must not masquerade as the fallback signal.
    #[tokio::test]
    async fn an_anonymous_401_is_not_the_typed_fallback_marker() {
        let (out, _) = get_against(vec![Reply::Status(401, "")], None).await;
        let err = out.expect_err("401 must fail");
        assert!(!is_unauthorized(&err), "got: {err:#}");
    }
}
