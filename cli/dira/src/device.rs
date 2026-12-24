//! `dira device link` / `dira device status` — bind this device to the cloud.
//!
//! Linking is a one-time pairing: the web app mints a short-lived code, the user
//! runs `dira device link --code <code>`, and this command claims it. We:
//!
//! 1. resolve the cloud base URL (config / `DIRA_CLOUD_URL`);
//! 2. read which cloud answers there (`GET /api/device/v1/meta`), so nothing is
//!    ever claimed from one that does not speak this contract;
//! 3. load-or-create the device keypair via [`dira_core::identity`] (the secret
//!    lives in the OS keychain; only the public key + a client nonce leave the
//!    machine — never a client-chosen device id);
//! 4. `POST /api/device/v1/claim` a [`ClaimEnvelope`] signed by that key, and
//!    persist **only** the `deviceId` and `generation` the cloud returns.
//!
//! Headless runtimes use `dira device link --runner-token` (or the
//! `DIRA_RUNNER_TOKEN` env) instead of a one-time code: same endpoint, same
//! invariants, but authorized by a revocable environment-scoped token, so a
//! cloud agent VM can claim an ephemeral device with nobody at a keyboard.
//!
//! ## Cloud invariant: the server assigns the device id
//!
//! The device id is **server-assigned**. The client never chooses or pre-persists
//! its own id, because a client-chosen id is spoofable (a caller could claim a
//! code under any id it likes, or collide with another device's id). We send a
//! `clientNonce` purely as an *idempotency* hint — it lets the cloud collapse a
//! retried claim onto the same device row instead of minting a second one — but
//! the nonce is **not** an identity: the cloud is the sole authority on the
//! `deviceId`, and we persist exactly what it returns.
//!
//! Retry-safety without a pre-chosen id: the device simply stays *unlinked* until
//! a claim succeeds (it has a key + pubkey but no `device_id`, so sync no-ops). A
//! lost response just means the next `dira device link` re-claims with the same
//! `clientNonce`, and the cloud — keyed on `(code, nonce)` — returns the id it
//! already bound rather than a fresh one. So nothing is persisted until we hold an
//! authoritative id, and a retry is idempotent.
//!
//! The CLI opens the same `dira.db` the daemon uses (WAL allows the concurrent
//! access). The daemon re-reads `device_id` from `meta` every sync run, so the
//! link takes effect without restarting the daemon.

use crate::client;
use anyhow::{anyhow, Context, Result};
use dira_contract::device::{ClaimCredential, ClaimEnvelope, ClaimRequest, DeviceBinding};
use dira_contract::{
    error_codes, routes, BillingSummaryEnvelope, BillingSummaryRequest, ErrorResponse,
    RotateKeyAck, RotateKeyEnvelope, RotateKeyRequest, ServerMeta, SCHEMA_VERSION,
};
use dira_core::protocol::{Request, Response};
use dira_core::signing::{DeviceKey, SigningPurpose};
use dira_core::sync::meta::{read_meta, too_old_for};
use dira_core::sync::{
    META_CLOUD_WATERMARK, META_SYNC_CURSOR, META_SYNC_HEALTH, META_TOKEN_CURSOR,
};
use dira_core::{identity, Config, Store};
use std::io::Write;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use ulid::Ulid;

/// Build the one-shot HTTP client these commands use. Goes through
/// [`dira_core::httpclient`] so the `DIRA_EXTRA_CA_CERTS` opt-in (cloud
/// runtimes behind a TLS-intercepting proxy) applies to claim/rotate too, not
/// just the daemon's pooled client.
///
/// Bounded so a claim/rotate/probe can never hang the CLI indefinitely: a
/// slow TCP handshake fails fast at `connect_timeout`, and a connected-but-
/// silent cloud is capped by the overall `timeout` — both well past any real
/// round trip, but short enough that an operator staring at a stuck `dira
/// device link` gets an answer instead of a hang.
pub(crate) fn http_client() -> Result<reqwest::Client> {
    dira_core::httpclient::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .context("build HTTP client")
}

/// The environment fallback for `--runner-token` — clap's `env =` in
/// `main.rs` and doctor's headless-provisioning check both name it from here.
pub const ENV_RUNNER_TOKEN: &str = "DIRA_RUNNER_TOKEN";

/// `meta` key holding the in-flight claim's `clientNonce`. Set BEFORE the
/// claim POST while the device is still unlinked, and cleared only once a
/// claim succeeds — same shape as `identity::META_PENDING_ROTATED_AT`, just
/// scoped to `link` rather than `rotate_key`. Absent (or empty) ⇒ no claim
/// attempt is in flight, so the next `link` mints a fresh nonce.
const META_PENDING_CLAIM_NONCE: &str = "device_pending_claim_nonce";

/// The `clientNonce` for this claim attempt: reuse whatever is pending from an
/// interrupted previous attempt, or mint and persist a fresh one. Persisting
/// BEFORE the caller's POST is what makes a crash or a lost response safe to
/// retry — the next `link` call loads this SAME value rather than generating
/// a new one, so the cloud's `(code, nonce)` idempotency key collapses the
/// retry onto the same device row instead of minting a second one.
async fn pending_claim_nonce(store: &Store) -> Result<String> {
    if let Some(existing) = store
        .meta_get(META_PENDING_CLAIM_NONCE)
        .await?
        .filter(|s| !s.is_empty())
    {
        return Ok(existing);
    }
    let fresh = Ulid::generate().to_string();
    store.meta_set(META_PENDING_CLAIM_NONCE, &fresh).await?;
    Ok(fresh)
}

/// Best-effort clear-and-log for the pending claim nonce, called only AFTER
/// `identity::bind_device` has already returned `Ok` — the device is
/// durably linked the instant that call succeeds, so a failure clearing the
/// nonce afterward must NEVER be mistaken for the link itself failing: a
/// headless caller would see a false "link failed" for an already-successful
/// link, and a retry would just print "device already linked" and exit
/// before ever reaching this write again (see `link`'s doc comment). A stale
/// pending nonce left behind is harmless dead data — nothing reads it once
/// the device is linked.
///
/// Takes the `meta_set` `Result` (rather than the `Store` + key) so the "log,
/// don't propagate" policy is unit-testable in isolation, without a `Store`
/// that can be made to fail `meta_set` on demand — `Store` (see
/// `cli/core/src/store.rs`) has no such fault-injection seam.
// Returns `()`, not a `Result` — that signature IS the guarantee that a
// failed clear can never propagate back out of `link` as an error; there is
// nothing left to assert with a unit test that the type checker doesn't
// already prove.
fn handle_nonce_clear_result(result: std::result::Result<(), dira_core::Error>) {
    if let Err(e) = result {
        eprintln!("warning: linked, but failed to clear the pending claim nonce: {e}");
    }
}

/// Resolve the cloud base URL, without a trailing slash, or fail with an
/// actionable message.
pub(crate) fn cloud_url(config: &Config) -> Result<String> {
    let url = config.cloud_url.as_deref().ok_or_else(|| {
        anyhow!(
            "no cloud URL configured — run `dira config set cloud_url https://app.dirahq.sh` \
             (or set DIRA_CLOUD_URL)"
        )
    })?;
    Ok(url.trim_end_matches('/').to_string())
}

/// Read which cloud answers at `base`, and refuse one this dira cannot use.
pub(crate) async fn usable_cloud(client: &reqwest::Client, base: &str) -> Result<ServerMeta> {
    let meta = read_meta(client, base).await?;
    if too_old_for(&meta) {
        return Err(anyhow!(
            "{base} no longer accepts this version of dira. Run `dira update` and try again"
        ));
    }
    Ok(meta)
}

/// Why an already linked device may link again: its cloud was replaced, or no
/// longer knows it. Read from the daemon's last sync, so an ordinary repeated
/// `link` (every headless session start runs one) stays offline.
async fn link_is_dead(store: &Store) -> Result<bool> {
    let health = store
        .meta_get(META_SYNC_HEALTH)
        .await?
        .as_deref()
        .and_then(dira_core::sync::parse_sync_health);
    Ok(matches!(
        health.and_then(|h| h.last_error_kind).as_deref(),
        Some("wrong_generation" | error_codes::UNKNOWN_DEVICE | error_codes::RUNNER_REVOKED)
    ))
}

/// Whether this device may be linked now.
pub(crate) enum Rebind {
    /// It is linked, and the link works.
    Linked(String),
    /// It is not, or the cloud no longer accepts the link it has.
    Open { dead: Option<String> },
}

pub(crate) async fn rebind(store: &Store) -> Result<Rebind> {
    Ok(match identity::device_id(store).await? {
        Some(id) if !link_is_dead(store).await? => Rebind::Linked(id),
        dead => Rebind::Open { dead },
    })
}

/// Give this device a key of its own.
///
/// The keychain outlives the store: after a reinstall this key can still belong
/// to the device it once was, and the cloud answers `key_in_use`. Not for a key
/// from the environment, which is the operator's.
pub(crate) async fn replace_key(store: &Store) -> Result<DeviceKey> {
    let key = DeviceKey::generate();
    identity::install_rotated_key(store, &key)
        .await
        .context("store the new device key")?;
    Ok(key)
}

/// Store the identity the cloud gave. The cloud is the sole authority on the
/// device id, so exactly what it returned.
pub(crate) async fn save_binding(store: &Store, binding: &DeviceBinding) -> Result<()> {
    identity::bind_device(store, &binding.device_id, &binding.generation).await?;
    // The claim resolved: clear the pending nonce so a FUTURE re-link starts a
    // fresh attempt with a fresh one. Best-effort, see
    // `handle_nonce_clear_result`'s doc comment for why a failed clear must never
    // surface as "link failed".
    handle_nonce_clear_result(store.meta_set(META_PENDING_CLAIM_NONCE, "").await);
    // What went wrong with the old link is not this one's.
    let _ = store.meta_set(META_SYNC_HEALTH, "").await;
    Ok(())
}

/// `dira device link`: claim a link code (or a runner token) and bind this
/// device.
///
/// The runner-token path is the non-interactive variant for headless runtimes
/// (cloud agent VMs, CI): instead of a one-time code a human reads off the
/// Connections page, it presents a revocable, environment-scoped token minted
/// there, and the cloud mints an ephemeral device for it. Every other
/// invariant is identical — the cloud still assigns the device id, nothing is
/// persisted until it does, and a retry with the same `clientNonce` is
/// idempotent. No TTY is touched anywhere on that path.
pub async fn link(
    config: &Config,
    code: Option<String>,
    label: Option<String>,
    runner_token: Option<String>,
) -> Result<()> {
    let base = cloud_url(config)?;
    let store = Store::open(&config.db_path)
        .await
        .with_context(|| format!("open store at {}", config.db_path.display()))?;

    // Already linked? Tell the user rather than minting a second device.
    match rebind(&store).await? {
        Rebind::Linked(existing) => {
            println!("device already linked as {existing}");
            println!("(to link again, run `dira device unlink` first)");
            return Ok(());
        }
        Rebind::Open { dead: Some(id) } => {
            println!("the cloud no longer accepts this device as {id}; linking it again");
        }
        Rebind::Open { dead: None } => {}
    }

    let mut key = identity::load_or_create_unlinked(&store)
        .await
        .context("load or create device key")?;

    // A client nonce for idempotency ONLY — not an identity. The cloud uses it
    // to collapse a retried claim onto the same device row; it never becomes
    // the device id (the cloud assigns that). Persisted in `meta` BEFORE the
    // POST — same crash-safety pattern as rotation's
    // `identity::META_PENDING_ROTATED_AT`: a crash or a failed/lost-response
    // claim leaves it on disk, so the NEXT `dira device link` reuses this SAME
    // nonce instead of minting a fresh one, which is what lets the cloud
    // collapse the retry onto the same row rather than a second device.
    // Cleared only once a claim actually succeeds.
    let client_nonce = pending_claim_nonce(&store).await?;

    let auth = match runner_token {
        Some(token) => {
            // Both can reach here at once (main.rs no longer refuses the
            // combination — see the doc comment on the precedence test
            // below); the runner token wins silently in the return value,
            // but a caller who passed a `--code` that then did nothing
            // deserves to know why.
            if code.is_some() {
                eprintln!("ignoring --code: {ENV_RUNNER_TOKEN} is set");
            }
            ClaimAuth::RunnerToken(token)
        }
        None => ClaimAuth::Code(match code {
            Some(c) => c,
            None => prompt("Enter link code: ")?,
        }),
    }
    .validated()?;
    let label = label.or_else(|| auth.default_label());

    let client = http_client()?;
    let meta = usable_cloud(&client, &base).await?;
    let url = format!("{base}{}", routes::CLAIM);
    let mut replaced = false;
    let binding = loop {
        let claim = claim_envelope(&key, &auth, label.as_deref(), &client_nonce)?;
        let resp = client
            .post(&url)
            .json(&claim)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            break serde_json::from_str::<DeviceBinding>(&text)
                .ok()
                .filter(|b| !b.device_id.is_empty())
                .ok_or_else(|| anyhow!("link succeeded but the cloud returned no device"))?;
        }
        if is_error_code(&text, error_codes::KEY_IN_USE) && !replaced && !identity::env_identity() {
            println!("the key on this machine belongs to another device; making a new one");
            key = replace_key(&store).await?;
            replaced = true;
            continue;
        }
        // The device id itself stays unpersisted, so a failed claim leaves us
        // cleanly unlinked — but the nonce we just sent stays in `meta` so the
        // next `dira device link` retries with the SAME `clientNonce`, which is
        // what makes that retry idempotent on the cloud side.
        if is_error_code(&text, error_codes::INVALID_CODE) {
            return Err(anyhow!(match auth {
                ClaimAuth::Code(_) =>
                    "this link code is not valid. It may be mistyped or expired: get a new one \
                     from the dashboard's Connections page",
                ClaimAuth::RunnerToken(_) =>
                    "this runner token is not valid. It may be mistyped, expired or revoked: \
                     create a new one on the dashboard's Connections page",
            }));
        }
        return Err(anyhow!("link failed ({status}): {}", message_of(&text)));
    };
    if binding.generation != meta.generation {
        return Err(anyhow!(
            "{base} changed while linking. Nothing was saved; run `dira device link` again"
        ));
    }

    save_binding(&store, &binding).await?;

    println!("linked as {}", binding.device_id);
    println!("key:       {}", key.short_fingerprint());
    println!("sync will start on the next event or backstop (no daemon restart needed)");
    Ok(())
}

/// How a claim authorizes itself — the ONE thing the two `dira device link`
/// paths differ in. A one-time human-read `code`, or a revocable,
/// environment-scoped `runnerToken` so a headless VM can claim with nobody at
/// a keyboard. The endpoint contract lives in `.zavet/specs/cloud-runtime.md`;
/// the cloud repo implements it.
#[derive(Clone)]
enum ClaimAuth {
    Code(String),
    RunnerToken(String),
}

impl ClaimAuth {
    /// Trim the credential; an empty one fails with the variant's actionable
    /// message before any network or prompt is touched.
    fn validated(self) -> Result<Self> {
        match self {
            ClaimAuth::Code(c) => match c.trim() {
                "" => Err(anyhow!("a link code is required")),
                c => Ok(ClaimAuth::Code(c.to_string())),
            },
            ClaimAuth::RunnerToken(t) => match t.trim() {
                "" => Err(anyhow!(
                    "a runner token is required (pass --runner-token or set {ENV_RUNNER_TOKEN})"
                )),
                t => Ok(ClaimAuth::RunnerToken(t.to_string())),
            },
        }
    }

    fn credential(&self) -> ClaimCredential {
        match self.clone() {
            ClaimAuth::Code(value) => ClaimCredential::LinkCode { value },
            ClaimAuth::RunnerToken(value) => ClaimCredential::RunnerToken { value },
        }
    }

    /// The fallback label when the user passed none: runner claims name the
    /// ambient cloud runtime (ephemeral VMs must stay tellable-apart), code
    /// claims get the plain hostname a laptop wants.
    fn default_label(&self) -> Option<String> {
        match self {
            ClaimAuth::Code(_) => default_label(),
            ClaimAuth::RunnerToken(_) => default_runner_label(),
        }
    }
}

/// The signed claim. It carries the credential, the key it registers and a nonce
/// for idempotency — but **never** a client-chosen `deviceId`: the cloud assigns
/// the identity (see the module docs).
fn claim_envelope(
    key: &DeviceKey,
    auth: &ClaimAuth,
    label: Option<&str>,
    client_nonce: &str,
) -> Result<ClaimEnvelope> {
    let payload = ClaimRequest {
        credential: auth.credential(),
        public_key: key.public_key(),
        client_nonce: client_nonce.to_string(),
        sent_at: OffsetDateTime::now_utc().format(&Rfc3339)?,
        label: label.map(str::to_string),
        client: Some(dira_core::sync::client_info()),
    };
    let sig = key
        .sign_payload(SigningPurpose::Claim, &payload)
        .map_err(|e| anyhow!("sign the claim: {e}"))?;
    Ok(ClaimEnvelope {
        schema_version: SCHEMA_VERSION.to_string(),
        payload,
        sig,
    })
}

/// Default label for a runner-claimed device, from the ambient runtime.
fn default_runner_label() -> Option<String> {
    runner_label(dira_core::runtime::detect(), default_label())
}

/// Pure core of [`default_runner_label`]: `cloud:<runtime>:<session-or-host>`
/// when a cloud runtime is detected (so a dashboard full of ephemeral VM
/// devices stays tellable-apart), else the plain hostname a laptop gets.
fn runner_label(
    rt: Option<dira_core::runtime::CloudRuntime>,
    hostname: Option<String>,
) -> Option<String> {
    match rt {
        Some(rt) => {
            let suffix = rt
                .session_ref
                .or(hostname)
                .unwrap_or_else(|| "unknown".to_string());
            Some(format!("cloud:{}:{}", rt.id, suffix))
        }
        None => hostname,
    }
}

/// Build a [`RotateKeyEnvelope`] for `device_id` rotating to `new_key`: signed by
/// `old_key`, which authorizes the swap, and by `new_key`, which proves this
/// device holds it. Same payload for the same inputs.
fn build_rotate_envelope(
    generation: &str,
    device_id: &str,
    old_key: &DeviceKey,
    new_key: &DeviceKey,
    rotated_at: &str,
) -> Result<RotateKeyEnvelope> {
    let payload = RotateKeyRequest {
        device_id: device_id.to_string(),
        new_public_key: new_key.public_key(),
        rotated_at: rotated_at.to_string(),
    };
    let sign = |key: &DeviceKey, purpose| {
        key.sign_payload(purpose, &payload)
            .map_err(|e| anyhow!("sign rotation request: {e}"))
    };
    Ok(RotateKeyEnvelope {
        schema_version: SCHEMA_VERSION.to_string(),
        generation: generation.to_string(),
        device_id: device_id.to_string(),
        sig: sign(old_key, SigningPurpose::RotateKey)?,
        new_key_sig: sign(new_key, SigningPurpose::RotateKeyNew)?,
        payload,
    })
}

/// `dira device rotate-key`: rotate this device's signing key.
///
/// **Two-phase, crash-safe (WP-B1b).** The cloud's rotation is a single atomic
/// compare-and-set (install the new key where the old one is registered) — at every
/// instant either the OLD key or the NEW key is the one the cloud accepts, and
/// there's no window where both or neither work. Our job is to make the LOCAL
/// bookkeeping survive a crash at any point without ever leaving the device
/// unable to figure out which key is actually live:
///
/// 1. Generate the new keypair and [`identity::persist_pending_key`] it —
///    **before** any network call. A crash here just means: nothing was sent
///    yet, so the OLD key is still the cloud's active key; the next run loads
///    this SAME pending key (never generates a fresh one over it) and picks up
///    where we left off.
/// 2. **Probe first.** Sign a cheap, side-effect-free authenticated request
///    (a billing-summary POST — the cheapest signed device route) with the
///    PENDING key. If the cloud accepts it, the CAS has ALREADY committed
///    (either our own earlier POST landed but its response was lost, or the
///    swap otherwise already happened) — promote immediately, no need to
///    touch the rotation endpoint again.
/// 3. Otherwise **(re-)POST the rotation envelope**, signed by the OLD key,
///    with the SAME pending pubkey + `rotatedAt` every time (determinism is
///    what makes a retry idempotent against the cloud's strictly-increasing
///    replay guard):
///    - **2xx naming the new key's fingerprint** — the CAS just committed — promote.
///    - **409 `stale_rotation`** or **401 `bad_signature`** — the OLD key no
///      longer verifies / our `rotatedAt` is no longer newer than the floor.
///      Re-probe once more (closes the tiny window between step 2 and this
///      POST) and inspect what it PROVES, via [`ProbeOutcome`]:
///      - **`Live`** — a concurrent rotation (or our own earlier, lost-response
///        POST) already committed this SAME pending key — promote.
///      - **`NotRegistered`** — a definitive, typed `bad_signature` 401 from
///        the probe itself: the pending key is PROVABLY not the cloud's
///        registered key. That combination (rotate-key rejected it AND the
///        probe definitively rejects it) only arises from a genuinely
///        different, concurrent rotation (two `rotate-key` runs racing) — not
///        from any single-process crash-and-retry sequence. Clear it and
///        report the conflict; a fresh `rotate-key` starts over with a new
///        keypair.
///      - **`Ambiguous`** — anything else the probe returned (untyped 4xx,
///        404 without this route, 429 from the shared
///        billing-poller budget, 400 `stale_request` under clock skew — the
///        probe enforces a tighter freshness window than rotate-key does —
///        5xx, or a transport error). None of these PROVE the pending key
///        isn't live, so we must NOT clear it: treat this exactly like a
///        transient failure below and keep the pending key for the next
///        retry, logging why the evidence was inconclusive.
///    - **401 `unknown_device`** — the device isn't linked cloud-side.
///    - anything else (network error, 5xx, ...) — transient; the pending key
///      is left exactly as-is (same keypair, same `rotatedAt`) for the next
///      retry to reuse.
///
/// **Invariant:** at every crash point, exactly one of (old key, pending key)
/// authenticates against the cloud, and re-running `rotate-key` converges to
/// promoting the pending key, clearing it (only on a DEFINITIVE, typed
/// rejection proving a concurrent rotation won), or retrying (every other
/// non-2xx outcome, which is at most ambiguous, never proof of death) — see
/// the module tests for the crash-point matrix this claims to satisfy.
/// Promote-or-clear is really promote-or-clear-or-retry: clearing requires
/// definitive evidence, not just "this attempt didn't succeed."
pub async fn rotate_key(config: &Config) -> Result<()> {
    let base = cloud_url(config)?;

    // Issue #22: `identity::load_key` gives the env seed absolute precedence,
    // but rotation installs the NEW key into this instance's store only (never
    // the keychain, which holds another identity's key) — with the env var still set, every later load returns the OLD key and each
    // signature is rejected, with the pending key already promoted away. The
    // rotation is only safe when the operator updates the var themselves, so
    // warn up front and print the new secret at the end (see below).
    let env_seeded = identity::env_identity();
    if env_seeded && !identity::env_identity_is_valid() {
        // Signing would fall back to the keychain's key, but the new key could not
        // be saved there, so the device would keep a key the cloud no longer takes.
        anyhow::bail!(
            "{env} is set but is not a valid key. Fix or unset it, then rotate again",
            env = identity::ENV_DEVICE_SECRET,
        );
    }
    if env_seeded {
        eprintln!(
            "WARNING: {env} is set and takes precedence over the stored device key.\n\
             The rotated key is saved in this instance's database only — the daemon keeps\n\
             signing with the OLD key from {env} until you update the variable.\n\
             The new secret is printed after the rotation completes; update {env}\n\
             and restart dirad immediately, or Ctrl-C now to abort.",
            env = identity::ENV_DEVICE_SECRET,
        );
    }

    let store = Store::open(&config.db_path)
        .await
        .with_context(|| format!("open store at {}", config.db_path.display()))?;

    let device_id = identity::device_id(&store)
        .await?
        .ok_or_else(|| anyhow!("device is not linked — run `dira device link` first"))?;
    let client = http_client()?;
    let meta = usable_cloud(&client, &base).await?;
    if identity::generation(&store).await?.as_deref() != Some(&meta.generation) {
        return Err(anyhow!(
            "{base} is not the cloud this device is linked to, so its key was not changed. \
             Run `dira device link` to link to this one"
        ));
    }
    let cloud = Cloud {
        client,
        base,
        generation: meta.generation,
    };

    // Load the CURRENT (old) key; we sign with it and keep it until the cloud
    // confirms the swap.
    let old_key = identity::load_key(&store)
        .await?
        .ok_or_else(|| anyhow!("no device key found — run `dira device link` first"))?;

    // Resume an interrupted rotation if one is pending (SAME keypair + SAME
    // `rotatedAt` — never a fresh generation over an unresolved attempt), else
    // start a brand-new one: generate, persist as pending BEFORE any network
    // call, then proceed identically.
    let (pending_key, rotated_at) = match identity::load_pending_key(&store).await? {
        Some(existing) => existing,
        None => {
            let new_key = DeviceKey::generate();
            let rotated_at = OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .unwrap_or_default();
            identity::persist_pending_key(&store, &new_key, &rotated_at)
                .await
                .context("persist pending rotation key")?;
            (new_key, rotated_at)
        }
    };

    resume_rotation(
        &cloud,
        &store,
        &device_id,
        &old_key,
        &pending_key,
        &rotated_at,
    )
    .await?;

    println!("rotated device key for {device_id}");
    println!("new key: {}", pending_key.short_fingerprint());
    if env_seeded {
        // The only copy the operator can put into the env var — without this
        // the device is bricked (env seed wins every load, cloud already
        // swapped to the new pubkey). Deliberately printed only in the
        // env-seeded flow; keychain-managed devices never see their secret.
        println!(
            "IMPORTANT: {env} still holds the OLD key — update it to the new secret\n\
             below and restart dirad, or every request will be rejected:\n{secret}",
            env = identity::ENV_DEVICE_SECRET,
            secret = pending_key.secret_base64(),
        );
    }
    Ok(())
}

/// The linked cloud, checked.
struct Cloud {
    client: reqwest::Client,
    base: String,
    generation: String,
}

/// Drive (or resume) a two-phase key rotation to completion. See
/// [`rotate_key`]'s doc comment for the full ladder + the crash-safety
/// argument; this is its implementation.
async fn resume_rotation(
    cloud: &Cloud,
    store: &Store,
    device_id: &str,
    old_key: &DeviceKey,
    pending_key: &DeviceKey,
    rotated_at: &str,
) -> Result<()> {
    // Step 1: probe. If the pending key already authenticates, the CAS
    // already committed — nothing left to POST. A non-`Live` outcome here
    // (whether `NotRegistered` or merely `Ambiguous`) just means "not
    // confirmed live yet" — either way we fall through to the POST path,
    // which produces its own, more informative outcome.
    if matches!(
        probe_key(cloud, device_id, pending_key).await,
        ProbeOutcome::Live
    ) {
        return identity::promote_pending_key(store)
            .await
            .context("promote pending key");
    }

    // Step 2: (re-)send the rotation envelope, signed by the OLD key, over the
    // SAME pending pubkey + rotatedAt (determinism ⇒ idempotent retry).
    let envelope = build_rotate_envelope(
        &cloud.generation,
        device_id,
        old_key,
        pending_key,
        rotated_at,
    )?;
    let url = format!("{}{}", cloud.base, routes::ROTATE_KEY);
    let resp = cloud
        .client
        .post(&url)
        .json(&envelope)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();

    if status.is_success() {
        // Promoting retires the old key, so a success that does not name the new
        // one (a proxy page, say) is not enough.
        let installed = serde_json::from_str::<RotateKeyAck>(&text)
            .is_ok_and(|ack| ack.fingerprint == pending_key.fingerprint());
        if !installed {
            return Err(anyhow!(
                "the cloud did not confirm the new key. Both keys were kept; run `dira device \
                 rotate-key` again to finish"
            ));
        }
        return identity::promote_pending_key(store)
            .await
            .context("promote pending key");
    }

    if status.as_u16() == 409 || is_error_code(&text, error_codes::BAD_SIGNATURE) {
        // The OLD key no longer verifies (or the cloud says our rotatedAt is
        // stale). Re-probe once more to close the tiny window between step 1
        // and this POST (e.g. a concurrent `rotate-key` run sharing this SAME
        // pending key just committed it in between) — and inspect what the
        // re-probe actually PROVES before deciding anything irreversible.
        match probe_key(cloud, device_id, pending_key).await {
            ProbeOutcome::Live => {
                return identity::promote_pending_key(store)
                    .await
                    .context("promote pending key");
            }
            ProbeOutcome::NotRegistered => {
                // Provably dead: the probe's own typed `bad_signature` proves
                // this pending key is not (and per the CAS, never can become)
                // the cloud's registered key — some OTHER rotation won. Clear
                // it — a fresh `rotate-key` will start over with a new
                // keypair, which is safe because nothing here was left
                // half-applied.
                identity::clear_pending_key(store).await.ok();
                return Err(anyhow!(
                    "key rotation conflict ({status}): {} — a different rotation already \
                     changed this device's key (only possible from a concurrent `rotate-key` \
                     run); the pending attempt was discarded. Run `dira device rotate-key` \
                     again to start a fresh rotation, or `dira device link` if that also fails.",
                    message_of(&text)
                ));
            }
            ProbeOutcome::Ambiguous(reason) => {
                // The probe did NOT prove the pending key is dead — it could
                // still be the cloud's live key (e.g. the rotate-key POST's
                // CAS committed but its response was lost, and the re-probe
                // itself hit clock skew, a rate limit, or a cloud
                // without this route). Clearing here could brick a device
                // that's holding the actually-live key. Keep it and let the
                // caller retry — identical to the plain-transient path below.
                eprintln!(
                    "warning: key rotation: re-probe after {status} was ambiguous ({reason}) — \
                     keeping the pending key rather than risk clearing a live one; \
                     re-run `dira device rotate-key` to retry"
                );
                return Err(anyhow!(
                    "key rotation failed ({status}): {} — the re-probe was inconclusive \
                     ({reason}), so the pending key was kept rather than risk discarding a \
                     live one; this attempt is safely resumable — just re-run `dira device \
                     rotate-key`",
                    message_of(&text)
                ));
            }
        }
    }

    if is_error_code(&text, error_codes::UNKNOWN_DEVICE) {
        return Err(anyhow!(
            "key rotation failed ({status}): device is not linked cloud-side — run \
             `dira device link`"
        ));
    }

    // Transient / unexpected (network error, 5xx, ...): the pending key is
    // left exactly as-is — the SAME keypair and `rotatedAt` are reused on the
    // next `rotate-key`, which is what keeps the retry idempotent.
    Err(anyhow!(
        "key rotation failed ({status}): {} — the old key is still installed locally and \
         this attempt is safely resumable; just re-run `dira device rotate-key`",
        message_of(&text)
    ))
}

/// What a [`probe_key`] call proved about whether `key` is currently the
/// cloud's registered key for a device. Deliberately TRI-STATE rather than a
/// bool: the probe endpoint (`POST /api/device/v1/billing/summary`) can return a
/// non-2xx against a key that IS actually live for reasons that have nothing
/// to do with the key itself — a tighter `sentAt` freshness window than
/// rotate-key's under clock skew (`400 stale_request`), a missing route
/// (`404`), the 6/min budget shared with the daemon's
/// billing poller (`429`), a plain `5xx`, or a transport error. Only a
/// definitive, typed `bad_signature` 401 proves the key is NOT registered —
/// everything else is [`Ambiguous`](ProbeOutcome::Ambiguous) and must never
/// be treated as proof of death (see `resume_rotation`).
#[derive(Debug, PartialEq, Eq)]
enum ProbeOutcome {
    /// A summary came back — the key currently authenticates.
    Live,
    /// A definitive, typed `bad_signature` 401 — the key is provably not the
    /// cloud's registered key.
    NotRegistered,
    /// Every other outcome (untyped 4xx, 404, 429, `400 stale_request`, 5xx,
    /// transport error, or a local signing failure) — inconclusive; carries a
    /// short human-readable reason for logging.
    Ambiguous(String),
}

/// Cheap, side-effect-free probe: does `key` currently authenticate against
/// the cloud for `device_id`? Uses the billing-summary endpoint (the cheapest
/// signed device route — a read-only query, no state it mutates) rather than
/// re-POSTing the rotation itself, so asking "is this key already live" never
/// risks a second CAS attempt. See [`ProbeOutcome`] for why the result is
/// tri-state rather than a bool — collapsing every non-2xx to "not live"
/// would let a false negative (clock skew, a rate limit, ...) look identical
/// to a definitive rejection, and callers must NOT treat them the same way.
async fn probe_key(cloud: &Cloud, device_id: &str, key: &DeviceKey) -> ProbeOutcome {
    let request = BillingSummaryRequest {
        device_id: device_id.to_string(),
        sent_at: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_default(),
        period: "week".to_string(),
    };
    let Ok(sig) = key.sign_payload(SigningPurpose::BillingSummary, &request) else {
        return ProbeOutcome::Ambiguous("failed to sign the probe request locally".to_string());
    };
    let envelope = BillingSummaryEnvelope {
        schema_version: SCHEMA_VERSION.to_string(),
        generation: cloud.generation.clone(),
        device_id: device_id.to_string(),
        payload: request,
        sig,
    };
    let url = format!("{}{}", cloud.base, routes::BILLING_SUMMARY);
    let resp = match cloud.client.post(&url).json(&envelope).send().await {
        Ok(resp) => resp,
        Err(e) => return ProbeOutcome::Ambiguous(format!("probe request failed: {e}")),
    };
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if status.is_success() {
        // Promoting on this retires the old key, so any 200 is not enough.
        return match dira_core::sync::parse_billing_summary_response(&text) {
            Some(_) => ProbeOutcome::Live,
            None => ProbeOutcome::Ambiguous("the probe's answer was not a summary".into()),
        };
    }
    if status.as_u16() == 401 && is_error_code(&text, error_codes::BAD_SIGNATURE) {
        return ProbeOutcome::NotRegistered;
    }
    ProbeOutcome::Ambiguous(format!("probe returned {status}: {}", message_of(&text)))
}

/// Whether a JSON error body's `error` field equals `code`. Unparseable ⇒
/// `false` (never misread a proxy's plain-text error as a typed signal).
fn is_error_code(body: &str, code: &str) -> bool {
    serde_json::from_str::<ErrorResponse>(body).is_ok_and(|e| e.error == code)
}

/// Everything `dira device status` reports, gathered without printing.
///
/// Read straight from the store so it keeps working when the daemon is down —
/// which is exactly when it is asked. `dira doctor` passes in the `Store` it
/// already opened rather than opening `dira.db` a second time.
#[derive(Debug, Clone)]
pub(crate) struct DeviceProbe {
    pub device_id: Option<String>,
    pub cursor: Option<String>,
    pub pending: u64,
    /// The token-usage rowid cursor (`META_TOKEN_CURSOR`, D-0018). `None`
    /// before the first token chunk is acked.
    pub token_cursor: Option<i64>,
    /// `token_usage` rows past [`DeviceProbe::token_cursor`] — the compute
    /// backlog. Its own cursor, so it can be non-zero while `pending` is 0;
    /// counted exactly the way the daemon's `Status` counts `tokens_pending`.
    pub tokens_pending: u64,
    pub cloud_watermark: Option<String>,
    pub local_head: Option<String>,
    pub sync_health: Option<dira_core::sync::SyncHealth>,
    /// `META_PENDING_ROTATED_AT`, read directly rather than via
    /// `load_pending_key`: that returns `None` when the secret can't be
    /// resolved, which is one of the states most worth reporting, and it
    /// touches the keychain — which can raise a GUI prompt on macOS just for
    /// printing status.
    pub pending_rotation_at: Option<String>,
}

pub(crate) async fn probe(store: &Store) -> Result<DeviceProbe> {
    let cursor = store
        .meta_get(META_SYNC_CURSOR)
        .await?
        .filter(|s| !s.is_empty());
    let pending = store.count_events_after(cursor.as_deref()).await?;
    // Same read as the daemon's `Status`: an unparseable or empty cursor counts
    // every row, which is what an install that never acked a token chunk sees.
    let token_cursor = store
        .meta_get(META_TOKEN_CURSOR)
        .await?
        .and_then(|s| s.parse::<i64>().ok());
    let tokens_pending = store.count_token_usage_after(token_cursor).await?;
    Ok(DeviceProbe {
        device_id: identity::device_id(store).await?,
        cursor,
        pending,
        token_cursor,
        tokens_pending,
        cloud_watermark: store
            .meta_get(META_CLOUD_WATERMARK)
            .await?
            .filter(|s| !s.is_empty()),
        local_head: store.max_event_id().await?,
        sync_health: store
            .meta_get(dira_core::sync::META_SYNC_HEALTH)
            .await?
            .as_deref()
            .and_then(dira_core::sync::parse_sync_health),
        pending_rotation_at: store
            .meta_get(identity::META_PENDING_ROTATED_AT)
            .await?
            .filter(|s| !s.is_empty()),
    })
}

/// `dira device status`: print linkage, cloud URL, and the un-synced backlog.
///
/// `json` prints [`status_json`] as one object on stdout instead — the same
/// facts, nothing else on stdout.
pub async fn status(config: &Config, json: bool) -> Result<()> {
    let store = Store::open(&config.db_path)
        .await
        .with_context(|| format!("open store at {}", config.db_path.display()))?;
    let p = probe(&store).await?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status_json(&p, config.cloud_url.as_deref()))?
        );
        return Ok(());
    }

    match &p.device_id {
        Some(id) => println!("device:    linked ({id})"),
        None => println!("device:    not linked — run `dira login` to link this device"),
    }
    match &config.cloud_url {
        Some(url) => println!("cloud:     {url}"),
        None => println!(
            "cloud:     (unset — `dira config set cloud_url <url>` or set DIRA_CLOUD_URL to enable sync)"
        ),
    }

    match &p.cursor {
        Some(c) => println!("cursor:    {c}"),
        None => println!("cursor:    (none — nothing synced yet)"),
    }
    println!("{}", pending_line(p.pending, p.tokens_pending));

    // Cloud coverage, from the watermark the daemon cached on its last flush.
    println!(
        "{}",
        cloud_status_line(
            p.cloud_watermark.as_deref(),
            p.local_head.as_deref(),
            p.pending
        )
    );

    // The daemon's own verdict on whether sync is working. Without it, a sync
    // paused on `signature_rejected` shows here as nothing more than an
    // unexplained "N event(s) queued" — the backlog is the symptom, and the
    // reason was only ever visible in `dira status` (issue #24).
    if let Some(h) = &p.sync_health {
        if let Some(line) = crate::render::health_line(
            h.consecutive_failures,
            h.last_error_kind.as_deref(),
            h.backoff_secs,
        ) {
            println!("{line}");
        }
    }

    // An unresolved two-phase key rotation: the other half of the same blind
    // spot. A rotation interrupted mid-flight is precisely what produces
    // `signature_rejected`, and the operator has no way to see one is stuck.
    if let Some(rotated_at) = &p.pending_rotation_at {
        println!("{}", pending_rotation_line(rotated_at));
    }

    Ok(())
}

/// The un-synced backlog as a phrase: "N event(s)", plus "and M token row(s)"
/// only when there are some. Token rows ride their own cursor (D-0018), so they
/// can be queued behind a fully synced event stream; an event-only phrase stays
/// as it always was. Shared by `device status` and doctor's `device.link`.
pub(crate) fn backlog_phrase(events: u64, tokens: u64) -> String {
    if tokens == 0 {
        format!("{events} event(s)")
    } else {
        format!("{events} event(s) and {tokens} token row(s)")
    }
}

/// The `pending:` line of `dira device status`.
fn pending_line(events: u64, tokens: u64) -> String {
    format!(
        "pending:   {} awaiting sync",
        backlog_phrase(events, tokens)
    )
}

/// `dira device status --json`: one object, snake_case keys, the same facts
/// the text form prints. Pure so the shape is pinned by a test.
///
/// Additive-only by convention, like `dira doctor --json`: a new key is free,
/// renaming or removing one breaks scripts.
pub(crate) fn status_json(p: &DeviceProbe, cloud_url: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "linked": p.device_id.is_some(),
        "device_id": p.device_id,
        "cloud_url": cloud_url,
        "cursor": p.cursor,
        "pending_events": p.pending,
        "token_cursor": p.token_cursor,
        "pending_tokens": p.tokens_pending,
        "cloud_watermark": p.cloud_watermark,
        "local_head": p.local_head,
        "cloud_coverage": cloud_coverage(
            p.cloud_watermark.as_deref(),
            p.local_head.as_deref(),
            p.pending,
        )
        .as_str(),
        "sync_health": p.sync_health.as_ref().map(|h| serde_json::json!({
            "consecutive_failures": h.consecutive_failures,
            "last_error_kind": h.last_error_kind,
            "backoff_secs": h.backoff_secs,
            "last_attempt_at": h.last_attempt_at,
            "last_success_at": h.last_success_at,
        })),
        "pending_rotation_at": p.pending_rotation_at,
    })
}

/// The `rotation:` line for an unresolved two-phase rotation. Pure, so the
/// wording is unit-testable.
fn pending_rotation_line(rotated_at: &str) -> String {
    format!(
        "rotation:  pending since {rotated_at} — unresolved; re-run `dira device rotate-key` to finish it"
    )
}

/// `dira device resync`: ask the daemon (over the control socket, so the live flush
/// task acts) to rewind the sync cursor and re-send. The cloud dedups, so this can
/// never double-count.
pub async fn resync(config: &Config, from: Option<String>) -> Result<()> {
    match client::send(&config.socket_path, &Request::ResyncCursor { from }).await? {
        Response::ResyncQueued {
            pending,
            pending_tokens,
            from,
        } => {
            for line in resync_lines(pending, pending_tokens, from.as_deref()) {
                println!("{line}");
            }
            Ok(())
        }
        Response::Error { message } => Err(anyhow!("resync failed: {message}")),
        other => Err(anyhow!("unexpected daemon response: {other:?}")),
    }
}

/// The lines `dira device resync` prints for a completed rewind. Pure, so the
/// disclosure wording is unit-testable — see `cloud_status_line` above for the
/// same pattern.
///
/// A `--from` rewind (`from = Some(id)`) only ever moves `META_SYNC_CURSOR`; the
/// artifacts and token-usage cursors ride their own rowid cursors and stay put
/// by design (D-0018/D-0020 — there is no sound event-id→rowid mapping, and
/// rewinding them here would re-ship the whole backlog). That must be said
/// explicitly, not left for the operator to infer from `pending_tokens` reading
/// 0 next to a nonzero event count.
fn resync_lines(pending: u64, pending_tokens: u64, from: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    match from {
        Some(id) => {
            lines.push(format!("resync:    cursor rewound to {id}"));
            lines.push(
                "resync:    only the event cursor moved — artifacts and token usage \
                 are untouched. Run `dira device resync` (no --from) to re-send those too."
                    .to_string(),
            );
        }
        None => lines.push("resync:    cursor rewound to the beginning (full re-send)".to_string()),
    }
    lines.push(format!(
        "pending:   {pending} event(s) will re-sync now — safe; the cloud dedups (no double counting)"
    ));
    if pending_tokens > 0 {
        lines.push(format!(
            "pending:   {pending_tokens} token usage row(s) will re-sync too"
        ));
    }
    lines
}

/// Honest one-line cloud-coverage summary for `device status`. Compares the cloud's
/// cached watermark (a batch ULID, timestamp-stamped with the latest event it
/// covers) against the local event head to judge drift. Pure, so it's unit-testable.
fn cloud_status_line(cloud_wm: Option<&str>, local_head: Option<&str>, pending: u64) -> String {
    match cloud_coverage(cloud_wm, local_head, pending) {
        Coverage::Behind => {
            "cloud:     behind — cloud is missing data; run `dira device resync`".into()
        }
        Coverage::InSync(wm) => format!("cloud:     in sync (watermark {wm})"),
        Coverage::Queued => format!("cloud:     {pending} event(s) queued for the next sync"),
        Coverage::NoHandshake => "cloud:     (no handshake yet — sync at least once)".into(),
    }
}

/// [`cloud_status_line`]'s verdict as a value, so `--json` carries the same
/// judgement as the text without re-deriving it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coverage<'a> {
    NoHandshake,
    /// The cloud persisted noticeably less than the local head while nothing
    /// is queued ⇒ a silent gap the reconciler/epoch didn't cover; resync
    /// forces it.
    Behind,
    /// Nothing queued and the cloud's watermark (carried, so the text can
    /// name it) covers the local head.
    InSync(&'a str),
    Queued,
}

impl Coverage<'_> {
    fn as_str(self) -> &'static str {
        match self {
            Coverage::NoHandshake => "no_handshake",
            Coverage::Behind => "behind",
            Coverage::InSync(_) => "in_sync",
            Coverage::Queued => "queued",
        }
    }
}

fn cloud_coverage<'a>(
    cloud_wm: Option<&'a str>,
    local_head: Option<&str>,
    pending: u64,
) -> Coverage<'a> {
    let Some(wm) = cloud_wm else {
        return Coverage::NoHandshake;
    };
    let behind = matches!(
        (Ulid::from_string(wm), local_head.and_then(|h| Ulid::from_string(h).ok())),
        (Ok(w), Some(h)) if w.timestamp_ms() + 1000 < h.timestamp_ms()
    ) && pending == 0;
    if behind {
        Coverage::Behind
    } else if pending == 0 {
        Coverage::InSync(wm)
    } else {
        Coverage::Queued
    }
}

/// `dira device unlink`: locally unlink this device. Clears the cloud-assigned
/// id so the daemon stops syncing on its next tick, while KEEPING the signing
/// key so a later `link` reclaims the same identity. No cloud call — there is no
/// revoke endpoint, so this is a local break. Warns and asks to confirm when
/// events are still awaiting sync, unless `--yes` is given.
pub async fn unlink(config: &Config, yes: bool) -> Result<()> {
    let store = Store::open(&config.db_path)
        .await
        .with_context(|| format!("open store at {}", config.db_path.display()))?;

    if identity::device_id(&store).await?.is_none() {
        println!("device:    not linked — nothing to unlink");
        return Ok(());
    }

    let cursor = store
        .meta_get(META_SYNC_CURSOR)
        .await?
        .filter(|s| !s.is_empty());
    let pending = store.count_events_after(cursor.as_deref()).await?;

    if needs_confirmation(pending, yes) {
        println!(
            "warning:   {pending} event(s) are still awaiting sync and won't be sent once unlinked."
        );
        let ans = prompt("Unlink anyway? [y/N]: ")?;
        if !matches!(ans.trim(), "y" | "Y" | "yes" | "Yes") {
            println!("aborted — device left linked.");
            return Ok(());
        }
    }

    identity::clear_device_id(&store).await?;
    println!("device:    unlinked — the daemon stops syncing on its next tick.");
    println!("key:       kept — run `dira login` to link this device again.");
    Ok(())
}

/// Whether `unlink` must ask the user to confirm: only when an unsynced backlog
/// exists and `--yes` was not passed. Pure, so the gate is unit-testable.
fn needs_confirmation(pending: u64, yes: bool) -> bool {
    pending > 0 && !yes
}

/// A reasonable default device label: the machine hostname.
///
/// `COMPUTERNAME` is checked first — it's the Windows convention (set by the
/// OS for every process, no subprocess needed) and reading it before falling
/// through to the `HOSTNAME` env / `hostname` command chain is purely an
/// optimization: `hostname.exe` exists on Windows too, so that chain would
/// still resolve correctly there, this just avoids spawning it.
pub(crate) fn default_label() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(hostname_via_uname)
        .filter(|s| !s.is_empty())
}

fn hostname_via_uname() -> Option<String> {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Prompt on stdout and read a line from stdin.
fn prompt(msg: &str) -> Result<String> {
    print!("{msg}");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("read link code from stdin")?;
    Ok(line)
}

/// Extract a human message from a JSON error body, falling back to the raw text.
fn message_of(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("message")
                .or_else(|| v.get("error"))
                .and_then(|m| m.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dira_core::signing::verify_payload;

    #[test]
    fn a_claim_is_signed_by_the_key_it_registers_and_picks_no_device_id() {
        let key = DeviceKey::generate();
        for (auth, kind, value) in [
            (ClaimAuth::Code("CODE-123".into()), "link_code", "CODE-123"),
            (
                ClaimAuth::RunnerToken("tok_ENV1".into()),
                "runner_token",
                "tok_ENV1",
            ),
        ] {
            let env = claim_envelope(&key, &auth, Some("laptop"), "01NONCE").unwrap();
            assert!(verify_payload(
                SigningPurpose::Claim,
                &env.payload.public_key.key,
                &env.sig,
                &env.payload
            )
            .unwrap());
            let body = serde_json::to_value(&env).unwrap();
            assert_eq!(body["schemaVersion"], "1.0.0");
            let p = &body["payload"];
            assert_eq!(p["credential"]["kind"], kind);
            assert_eq!(p["credential"]["value"], value);
            assert_eq!(p["publicKey"]["alg"], "mldsa65-ed25519");
            assert_eq!(p["publicKey"]["key"], key.public_base64());
            assert_eq!(p["label"], "laptop");
            assert_eq!(p["clientNonce"], "01NONCE");
            assert!(p.get("deviceId").is_none() && body.get("deviceId").is_none());
        }
    }

    #[test]
    fn runner_label_names_the_runtime_and_falls_back_sanely() {
        use dira_core::runtime::CloudRuntime;
        let rt = |id: &str, sref: Option<&str>| CloudRuntime {
            id: id.into(),
            session_ref: sref.map(Into::into),
        };
        // Session ref beats hostname: it's what tells ephemeral VMs apart.
        assert_eq!(
            runner_label(Some(rt("claude-web", Some("cse_01A"))), Some("vm".into())).as_deref(),
            Some("cloud:claude-web:cse_01A")
        );
        // No session ref: the hostname still scopes the label.
        assert_eq!(
            runner_label(Some(rt("cursor-cloud", None)), Some("vm-7".into())).as_deref(),
            Some("cloud:cursor-cloud:vm-7")
        );
        // No runtime detected (a laptop provisioning a runner key): plain host.
        assert_eq!(
            runner_label(None, Some("laptop".into())).as_deref(),
            Some("laptop")
        );
    }

    #[test]
    fn a_rotation_is_authorized_by_the_old_key_and_proven_by_the_new_one() {
        use SigningPurpose::{RotateKey, RotateKeyNew};
        let old = DeviceKey::generate();
        let new = DeviceKey::generate();
        let env = build_rotate_envelope("g1", "01DEVICEULID", &old, &new, "2026-06-29T10:00:00Z")
            .unwrap();
        let env: RotateKeyEnvelope =
            serde_json::from_str(&serde_json::to_string(&env).unwrap()).unwrap();
        assert_eq!(env.payload.new_public_key, new.public_key());
        assert_eq!(env.payload.device_id, "01DEVICEULID");
        assert_eq!(
            (env.device_id.as_str(), env.generation.as_str()),
            ("01DEVICEULID", "g1")
        );

        let ok = |purpose, key: &DeviceKey, sig: &str| {
            verify_payload(purpose, &key.public_base64(), sig, &env.payload).unwrap()
        };
        assert!(ok(RotateKey, &old, &env.sig));
        assert!(ok(RotateKeyNew, &new, &env.new_key_sig));
        // Neither can stand in for the other.
        assert!(!ok(RotateKey, &new, &env.sig));
        assert!(!ok(RotateKey, &new, &env.new_key_sig));
        assert!(!ok(RotateKeyNew, &old, &env.sig));
    }

    #[test]
    fn unlink_confirms_only_on_backlog_without_yes() {
        // A clean (fully-synced) device unlinks without prompting.
        assert!(!needs_confirmation(0, false));
        // A backlog requires confirmation...
        assert!(needs_confirmation(3, false));
        // ...unless `--yes` is given.
        assert!(!needs_confirmation(3, true));
        assert!(!needs_confirmation(0, true));
    }

    /// Issue #94, defect 1: a targeted `--from` rewind only ever moves
    /// `META_SYNC_CURSOR` — artifacts and token usage stay put by design
    /// (D-0018/D-0020) — but the old output said nothing, so it read as if
    /// everything had been rewound. The rendering must say so explicitly.
    #[test]
    fn targeted_resync_discloses_it_rewound_only_events() {
        let lines = resync_lines(3, 0, Some("01EVENTID"));
        let joined = lines.join("\n");
        assert!(
            joined.contains("01EVENTID"),
            "must name the id it rewound to: {joined}"
        );
        assert!(
            joined.to_lowercase().contains("only the event cursor"),
            "must disclose that only the event cursor moved: {joined}"
        );
        assert!(
            joined.contains("dira device resync"),
            "must name the bare command that re-sends artifacts and token usage too: {joined}"
        );
    }

    /// A full (`from = None`) rewind blanks the token cursor too, so its own
    /// backlog is real and must be surfaced — not silently folded into
    /// `pending`, and not omitted just because it's a separate stream.
    #[test]
    fn full_resync_reports_the_token_backlog_line() {
        let lines = resync_lines(0, 12_345, None);
        let joined = lines.join("\n");
        assert!(
            joined.contains("12345") || joined.contains("12,345"),
            "must surface the token backlog as its own number: {joined}"
        );
        assert!(
            !joined.to_lowercase().contains("only the event cursor"),
            "a full rewind is not a targeted rewind — no disclosure caveat: {joined}"
        );
    }

    /// A rewind with no pending tokens (the common case for `--from`) must not
    /// print a spurious "0 token usage row(s)" line.
    #[test]
    fn resync_lines_omits_the_token_line_when_nothing_is_pending() {
        let lines = resync_lines(3, 0, Some("01EVENTID"));
        assert!(
            !lines.iter().any(|l| l.contains("token usage row")),
            "no token backlog means no token line: {lines:?}"
        );
    }

    // --- WP-B1b: two-phase key rotation ------------------------------------

    use dira_testkit::{keychain_lock, use_mock_keychain, MockCloud, MockResp, GENERATION};

    const ROTATE_PATH: &str = routes::ROTATE_KEY;
    const PROBE_PATH: &str = routes::BILLING_SUMMARY;
    const DEVICE_ID: &str = "01TESTDEVICE";
    /// What a live key gets from the probe.
    const SUMMARY: &str = r#"{"status":"ok","summary":{}}"#;

    /// The answer to an accepted claim.
    fn binding(device_id: &str) -> MockResp {
        MockResp::ok(format!(
            r#"{{"deviceId":"{device_id}","generation":"{GENERATION}"}}"#
        ))
    }

    fn rotated(key: &DeviceKey) -> MockResp {
        MockResp::ok(format!(r#"{{"fingerprint":"{}"}}"#, key.fingerprint()))
    }

    fn at(cloud: &MockCloud) -> Cloud {
        Cloud {
            client: http_client().unwrap(),
            base: cloud.base_url().to_string(),
            generation: GENERATION.into(),
        }
    }
    const ROTATED_AT: &str = "2026-07-09T10:00:00Z";

    /// Issue #24: the operator had no way to see a rotation stuck mid-flight,
    /// even though an unresolved rotation is exactly what produces the
    /// `signature_rejected` pause that shows up as an unexplained backlog.
    #[test]
    fn pending_rotation_line_names_the_command_that_resolves_it() {
        let line = pending_rotation_line(ROTATED_AT);
        assert!(line.starts_with("rotation:"), "label column: {line}");
        assert!(line.contains(ROTATED_AT), "says how long it's been stuck");
        assert!(
            line.contains("dira device rotate-key"),
            "an operator-facing line must say what to run: {line}"
        );
    }

    /// `cloud_status_line` is documented "Pure, so it's unit-testable" and had no
    /// test. Each branch answers a different operator question, so each is pinned.
    #[test]
    fn cloud_status_line_distinguishes_every_coverage_state() {
        let old = ulid::Ulid::from_parts(1_000_000, 0).to_string();
        let new = ulid::Ulid::from_parts(9_000_000, 0).to_string();

        assert!(
            cloud_status_line(None, Some(&new), 0).contains("no handshake yet"),
            "never synced is not the same as in sync"
        );
        assert!(
            cloud_status_line(Some(&old), Some(&new), 0).contains("dira device resync"),
            "a cloud behind the local head with nothing queued is a silent gap"
        );
        assert!(
            cloud_status_line(Some(&new), Some(&new), 0).contains("in sync"),
            "caught up"
        );
        // A backlog explains the gap, so it is queued work, not a silent gap.
        let queued = cloud_status_line(Some(&old), Some(&new), 5);
        assert!(queued.contains("5 event(s) queued"), "{queued}");
        assert!(!queued.contains("resync"), "{queued}");
    }

    /// `--json` carries every fact the text form prints, under stable
    /// snake_case keys, including the token backlog the text names.
    #[test]
    fn status_json_has_the_documented_shape() {
        let head = ulid::Ulid::from_parts(9_000_000, 0).to_string();
        let p = DeviceProbe {
            device_id: Some("dev_1".into()),
            cursor: Some(head.clone()),
            pending: 0,
            token_cursor: Some(41),
            tokens_pending: 7,
            cloud_watermark: Some(head.clone()),
            local_head: Some(head.clone()),
            sync_health: Some(dira_core::sync::SyncHealth {
                consecutive_failures: 2,
                last_error_kind: Some("transient".into()),
                backoff_secs: 30,
                ..Default::default()
            }),
            pending_rotation_at: None,
        };
        let v = status_json(&p, Some("https://api.dira.sh"));
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        for k in [
            "linked",
            "device_id",
            "cloud_url",
            "cursor",
            "pending_events",
            "token_cursor",
            "pending_tokens",
            "cloud_watermark",
            "local_head",
            "cloud_coverage",
            "sync_health",
            "pending_rotation_at",
        ] {
            assert!(keys.contains(&k), "missing {k}: {v}");
        }
        assert_eq!(v["linked"], true);
        assert_eq!(v["pending_events"], 0);
        assert_eq!(v["pending_tokens"], 7);
        assert_eq!(v["token_cursor"], 41);
        assert_eq!(v["cloud_coverage"], "in_sync");
        assert_eq!(v["sync_health"]["consecutive_failures"], 2);
        assert_eq!(v["sync_health"]["last_error_kind"], "transient");

        let unlinked = DeviceProbe {
            device_id: None,
            sync_health: None,
            cloud_watermark: None,
            ..p
        };
        let v = status_json(&unlinked, None);
        assert_eq!(v["linked"], false);
        assert!(v["cloud_url"].is_null());
        assert!(v["sync_health"].is_null());
        assert_eq!(v["cloud_coverage"], "no_handshake");
    }

    /// Token rows are named only when there are some; the event-only line is
    /// unchanged.
    #[test]
    fn the_pending_line_names_token_rows_only_when_present() {
        assert_eq!(pending_line(3, 0), "pending:   3 event(s) awaiting sync");
        let both = pending_line(0, 12);
        assert!(both.contains("0 event(s)"), "{both}");
        assert!(both.contains("12 token row(s)"), "{both}");
    }

    /// The full runner-token link path, end to end against a mock cloud: no
    /// TTY is touched, the claim body carries the token (never a code), and
    /// the server-assigned device id — and nothing else — is persisted.
    #[tokio::test]
    async fn runner_token_link_claims_without_a_tty() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();

        let cloud = MockCloud::start(&[routes::CLAIM]).await;
        cloud.push(routes::CLAIM, binding("01RUNNERDEV"));

        let dir = tempfile::tempdir().unwrap();
        let config = dira_core::Config {
            db_path: dir.path().join("dira.db"),
            cloud_url: Some(cloud.base_url().to_string()),
            ..dira_core::Config::default()
        };

        link(&config, None, None, Some("tok_123".into()))
            .await
            .expect("runner claim must succeed non-interactively");

        let reqs = cloud.requests(routes::CLAIM);
        assert_eq!(reqs.len(), 1);
        let body: serde_json::Value = serde_json::from_str(&reqs[0]).unwrap();
        assert_eq!(
            body["payload"]["credential"],
            serde_json::json!({"kind": "runner_token", "value": "tok_123"})
        );

        let store = Store::open(&config.db_path).await.unwrap();
        assert_eq!(
            identity::device_id(&store).await.unwrap().as_deref(),
            Some("01RUNNERDEV")
        );
        assert_eq!(
            identity::generation(&store).await.unwrap().as_deref(),
            Some(GENERATION)
        );
    }

    /// A blank runner token errors out before any network or prompt — the
    /// headless path must never fall back to interactivity.
    #[tokio::test]
    async fn blank_runner_token_errors_instead_of_prompting() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let dir = tempfile::tempdir().unwrap();
        let config = dira_core::Config {
            db_path: dir.path().join("dira.db"),
            cloud_url: Some("http://127.0.0.1:9".to_string()),
            ..dira_core::Config::default()
        };
        let err = link(&config, None, None, Some("   ".into()))
            .await
            .expect_err("blank token must fail fast");
        assert!(err.to_string().contains("runner token"), "{err}");
    }

    /// WP-D item 2: the claim nonce is persisted in `meta` BEFORE the POST
    /// while the device is unlinked — same crash-safety shape as rotation's
    /// `META_PENDING_ROTATED_AT`. A failed claim must not mint a fresh nonce
    /// on the next attempt: the retry has to send the SAME `clientNonce`, or
    /// the cloud's `(code, nonce)` idempotency key can't collapse it onto the
    /// same device row. Cleared only once a claim actually succeeds.
    #[tokio::test]
    async fn a_retried_claim_reuses_the_same_client_nonce_and_clears_it_on_success() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();

        let cloud = MockCloud::start(&[routes::CLAIM]).await;
        cloud.push(routes::CLAIM, MockResp::status(500, "upstream timeout"));
        cloud.push(routes::CLAIM, binding("01RETRYDEV"));

        let dir = tempfile::tempdir().unwrap();
        let config = dira_core::Config {
            db_path: dir.path().join("dira.db"),
            cloud_url: Some(cloud.base_url().to_string()),
            ..dira_core::Config::default()
        };

        link(&config, Some("CODE-1".into()), None, None)
            .await
            .expect_err("first attempt must fail on the mock's 500");
        link(&config, Some("CODE-1".into()), None, None)
            .await
            .expect("second attempt must succeed and reuse the pending nonce");

        let reqs = cloud.requests(routes::CLAIM);
        assert_eq!(reqs.len(), 2, "both attempts must have reached the cloud");
        let first: serde_json::Value = serde_json::from_str(&reqs[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&reqs[1]).unwrap();
        assert_eq!(
            first["payload"]["clientNonce"], second["payload"]["clientNonce"],
            "a retried claim must send the SAME clientNonce as the failed attempt"
        );

        let store = Store::open(&config.db_path).await.unwrap();
        assert_eq!(
            identity::device_id(&store).await.unwrap().as_deref(),
            Some("01RETRYDEV")
        );
        assert_eq!(
            store
                .meta_get(META_PENDING_CLAIM_NONCE)
                .await
                .unwrap()
                .unwrap_or_default(),
            "",
            "the pending nonce must be cleared once the claim succeeds"
        );
    }

    /// Item 4 (WP-D; the CLI-layer half of this, dropping `main.rs`'s
    /// `conflicts_with = "runner_token"` on `--code`, is WP-B's edit): once
    /// both flags can reach `link` at once, it must still resolve
    /// unambiguously rather than error — the runner token wins and the code
    /// is silently ignored, mirroring the `match runner_token { Some(_) =>
    /// .., None => .. }` precedence already in `link`.
    #[tokio::test]
    async fn link_prefers_the_runner_token_over_a_code_when_both_are_given() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();

        let cloud = MockCloud::start(&[routes::CLAIM]).await;
        cloud.push(routes::CLAIM, binding("01BOTHDEV"));

        let dir = tempfile::tempdir().unwrap();
        let config = dira_core::Config {
            db_path: dir.path().join("dira.db"),
            cloud_url: Some(cloud.base_url().to_string()),
            ..dira_core::Config::default()
        };

        link(
            &config,
            Some("CODE-IGNORED".into()),
            None,
            Some("tok_wins".into()),
        )
        .await
        .expect("a code and a runner token together must not error — the token wins");

        let reqs = cloud.requests(routes::CLAIM);
        assert_eq!(reqs.len(), 1);
        let body: serde_json::Value = serde_json::from_str(&reqs[0]).unwrap();
        assert_eq!(body["payload"]["credential"]["value"], "tok_wins");
        assert!(!reqs[0].contains("CODE-IGNORED"));
    }

    fn config_for(cloud: &MockCloud, dir: &tempfile::TempDir) -> dira_core::Config {
        dira_core::Config {
            db_path: dir.path().join("dira.db"),
            cloud_url: Some(cloud.base_url().to_string()),
            ..dira_core::Config::default()
        }
    }

    /// A 0.x cloud never sees the code: it is still good for the right one.
    #[tokio::test]
    async fn nothing_is_claimed_from_a_cloud_that_is_not_1x() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let cloud = MockCloud::start(&["/api/v1/devices/claim", routes::CLAIM]).await;
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(&cloud, &dir);
        for (meta, says) in [
            (MockResp::status(404, "Not Found"), "dira 1.x cloud"),
            (MockResp::ok("<html></html>"), "dira 1.x cloud"),
            (
                MockResp::ok(
                    r#"{"generation":"g","schemaVersion":"2.1.0","minSchemaVersion":"2.0.0"}"#,
                ),
                "dira update",
            ),
        ] {
            cloud.set_meta(meta);
            let err = link(&config, Some("CODE-1".into()), None, None)
                .await
                .expect_err(says);
            assert!(format!("{err:#}").contains(says), "{err:#}");
        }
        assert!(cloud.requests("/api/v1/devices/claim").is_empty());
        assert!(cloud.requests(routes::CLAIM).is_empty());
        let store = Store::open(&config.db_path).await.unwrap();
        assert_eq!(identity::device_id(&store).await.unwrap(), None);
    }

    /// `dira device link` does nothing on a linked device, until its cloud was
    /// replaced: then it links to the new one, and everything is owed again.
    #[tokio::test]
    async fn a_replaced_cloud_can_be_linked_to_without_unlinking() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let cloud = MockCloud::start(&[routes::CLAIM]).await;
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(&cloud, &dir);
        cloud.push(routes::CLAIM, binding("01FIRSTDEV"));
        let again = || link(&config, Some("CODE-1".into()), None, None);
        again().await.unwrap();
        let reads = cloud.meta_reads();
        again().await.unwrap();
        assert_eq!(cloud.requests(routes::CLAIM).len(), 1);
        assert_eq!(cloud.meta_reads(), reads, "and stays offline");

        let store = Store::open(&config.db_path).await.unwrap();
        store.meta_set(META_SYNC_CURSOR, "01EVENT").await.unwrap();
        store
            .meta_set(META_SYNC_HEALTH, r#"{"lastErrorKind":"wrong_generation"}"#)
            .await
            .unwrap();
        cloud.set_meta(dira_testkit::meta("g2"));
        cloud.push(
            routes::CLAIM,
            MockResp::ok(r#"{"deviceId":"01SECONDDEV","generation":"g2"}"#),
        );
        again().await.unwrap();
        assert_eq!(
            identity::device_id(&store).await.unwrap().as_deref(),
            Some("01SECONDDEV")
        );
        assert_eq!(
            store.meta_get(META_SYNC_CURSOR).await.unwrap().as_deref(),
            Some("")
        );
        again().await.unwrap();
        assert_eq!(cloud.requests(routes::CLAIM).len(), 2, "linked for good");
    }

    #[tokio::test]
    async fn an_invalid_credential_says_what_to_do() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let cloud = MockCloud::start(&[routes::CLAIM]).await;
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(&cloud, &dir);
        let refuse = || {
            cloud.push(
                routes::CLAIM,
                MockResp::status(400, r#"{"error":"invalid_code"}"#),
            )
        };
        refuse();
        let err = link(&config, Some("X".into()), None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("link code is not valid"), "{err}");
        refuse();
        let err = link(&config, None, None, Some("t".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("expired or revoked"), "{err}");
    }

    /// The keychain kept the key of a device whose store is gone.
    #[tokio::test]
    async fn a_key_that_belongs_to_another_device_is_replaced_once() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let cloud = MockCloud::start(&[routes::CLAIM]).await;
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(&cloud, &dir);
        let taken = || MockResp::status(409, r#"{"error":"key_in_use"}"#);
        cloud.push(routes::CLAIM, taken());
        cloud.push(routes::CLAIM, binding("01FRESHDEV"));
        link(&config, Some("CODE-1".into()), None, None)
            .await
            .unwrap();
        let sent: Vec<serde_json::Value> = cloud
            .requests(routes::CLAIM)
            .iter()
            .map(|b| serde_json::from_str(b).unwrap())
            .collect();
        assert_eq!(sent.len(), 2);
        let key = |i: usize| sent[i]["payload"]["publicKey"]["key"].clone();
        assert_ne!(key(0), key(1));
        let store = Store::open(&config.db_path).await.unwrap();
        let kept = identity::load_key(&store).await.unwrap().unwrap();
        assert_eq!(key(1), kept.public_base64(), "the one the cloud knows");
    }

    /// A 200 that does not name the new key must not retire the old one.
    #[tokio::test]
    async fn a_rotation_without_its_confirmation_keeps_both_keys() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        for body in ["{}", "<html></html>", r#"{"fingerprint":"another"}"#] {
            let (store, old_key, pending_key) = rotation_fixture().await;
            identity::persist_pending_key(&store, &pending_key, ROTATED_AT)
                .await
                .unwrap();
            let cloud = MockCloud::start(&[PROBE_PATH, ROTATE_PATH]).await;
            // A 200 without a summary proves nothing about the pending key.
            cloud.push(PROBE_PATH, MockResp::ok(body));
            cloud.push(ROTATE_PATH, MockResp::ok(body));
            resume_rotation(
                &at(&cloud),
                &store,
                DEVICE_ID,
                &old_key,
                &pending_key,
                ROTATED_AT,
            )
            .await
            .expect_err(body);
            assert!(identity::load_pending_key(&store).await.unwrap().is_some());
        }
    }

    /// A fresh old/pending keypair + an in-memory store with nothing pending
    /// yet — the common setup every rotation test starts from.
    async fn rotation_fixture() -> (Store, DeviceKey, DeviceKey) {
        let store = Store::open_in_memory().await.unwrap();
        let old_key = DeviceKey::generate();
        let pending_key = DeviceKey::generate();
        (store, old_key, pending_key)
    }

    /// Assert the rotation fully converged: the pending key is now ACTIVE and
    /// no pending markers remain — the "promote" half of "promote-or-clear".
    async fn assert_promoted(store: &Store, pending_key: &DeviceKey) {
        assert!(
            identity::load_pending_key(store).await.unwrap().is_none(),
            "pending markers must be cleared after a promote"
        );
        assert_eq!(
            store
                .meta_get(identity::META_PUBKEY)
                .await
                .unwrap()
                .as_deref(),
            Some(pending_key.public_base64().as_str()),
            "the ACTIVE pubkey must now be the pending key's"
        );
    }

    /// WP-B1b crash point: the pending key was persisted but NOTHING was ever
    /// POSTed (a crash between `persist_pending_key` and the network call).
    /// At this point only the OLD key authenticates. A retry's probe
    /// correctly reports "not live" and falls through to POST, which the
    /// cloud accepts — converging to promoted.
    #[tokio::test]
    async fn crash_before_any_post_converges_via_the_post_path() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let (store, old_key, pending_key) = rotation_fixture().await;
        identity::persist_pending_key(&store, &pending_key, ROTATED_AT)
            .await
            .unwrap();

        let cloud = MockCloud::start(&[PROBE_PATH, ROTATE_PATH]).await;
        // Only the OLD key authenticates right now — the probe (pending) fails.
        cloud.push(
            PROBE_PATH,
            MockResp::status(401, r#"{"error":"bad_signature"}"#),
        );
        cloud.push(ROTATE_PATH, rotated(&pending_key));

        resume_rotation(
            &at(&cloud),
            &store,
            DEVICE_ID,
            &old_key,
            &pending_key,
            ROTATED_AT,
        )
        .await
        .expect("must converge");

        assert_promoted(&store, &pending_key).await;
        assert_eq!(cloud.requests(ROTATE_PATH).len(), 1);
    }

    /// WP-B1b crash point: the rotation envelope was POSTed and the cloud's
    /// atomic CAS committed it, but the RESPONSE never reached the CLI (a lost
    /// connection / proxy timeout AFTER the commit — modeled here as an
    /// unhelpful 500 the caller can't distinguish from "nothing happened").
    /// At this point only the PENDING key authenticates, even though the
    /// caller doesn't know it yet. The first `resume_rotation` call correctly
    /// reports failure (it has no way to know better) and leaves the pending
    /// key untouched; a RETRY's probe now sees the committed swap and
    /// converges immediately, without ever re-hitting the rotate-key endpoint.
    #[tokio::test]
    async fn crash_after_commit_response_lost_then_retry_converges_via_probe() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let (store, old_key, pending_key) = rotation_fixture().await;
        identity::persist_pending_key(&store, &pending_key, ROTATED_AT)
            .await
            .unwrap();

        let cloud = MockCloud::start(&[PROBE_PATH, ROTATE_PATH]).await;

        // Attempt 1: probe says not-live-yet (correct, at the time it runs);
        // the POST reaches the cloud and its CAS commits, but the CLI only
        // ever sees a bare 500 for it — response lost after commit.
        cloud.push(
            PROBE_PATH,
            MockResp::status(401, r#"{"error":"bad_signature"}"#),
        );
        cloud.push(ROTATE_PATH, MockResp::status(500, "upstream timeout"));

        let err = resume_rotation(
            &at(&cloud),
            &store,
            DEVICE_ID,
            &old_key,
            &pending_key,
            ROTATED_AT,
        )
        .await;
        assert!(
            err.is_err(),
            "the first attempt has no way to know it actually succeeded"
        );

        // Nothing was destroyed: the SAME pending key/timestamp is still there
        // for a retry to reuse.
        let (still_pending, still_at) = identity::load_pending_key(&store).await.unwrap().unwrap();
        assert_eq!(still_pending.public_base64(), pending_key.public_base64());
        assert_eq!(still_at, ROTATED_AT);

        // Attempt 2 (a retry): the cloud's CAS already committed (from attempt
        // 1), so the probe now succeeds — promotes without ever re-POSTing
        // the rotation itself.
        cloud.push(PROBE_PATH, MockResp::ok(SUMMARY));
        resume_rotation(
            &at(&cloud),
            &store,
            DEVICE_ID,
            &old_key,
            &pending_key,
            ROTATED_AT,
        )
        .await
        .expect("the retry must converge");

        assert_promoted(&store, &pending_key).await;
        // rotate-key was hit exactly once — by attempt 1. The retry resolved
        // entirely through the probe.
        assert_eq!(cloud.requests(ROTATE_PATH).len(), 1);
    }

    /// WP-B1b crash point: `resume_rotation` got a 2xx and started promoting,
    /// but crashed BETWEEN installing the new key as ACTIVE and clearing the
    /// pending markers (`identity::promote_pending_key`'s two sub-steps). At
    /// this point the pending key is ALREADY the active one — a retry's probe
    /// sees that immediately and finishes the (idempotent) promote/clear.
    #[tokio::test]
    async fn crash_mid_promote_converges_idempotently() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let (store, old_key, pending_key) = rotation_fixture().await;
        identity::persist_pending_key(&store, &pending_key, ROTATED_AT)
            .await
            .unwrap();
        // Simulate the interrupted first half of `promote_pending_key`: the
        // new key is already installed active, but the pending markers were
        // never cleared.
        identity::install_rotated_key(&store, &pending_key)
            .await
            .unwrap();
        assert!(identity::load_pending_key(&store).await.unwrap().is_some());

        let cloud = MockCloud::start(&[PROBE_PATH, ROTATE_PATH]).await;
        cloud.push(PROBE_PATH, MockResp::ok(SUMMARY)); // pending IS active already

        resume_rotation(
            &at(&cloud),
            &store,
            DEVICE_ID,
            &old_key,
            &pending_key,
            ROTATED_AT,
        )
        .await
        .expect("must converge");

        assert_promoted(&store, &pending_key).await;
        // The rotation endpoint was never touched — the probe alone resolved it.
        assert!(cloud.requests(ROTATE_PATH).is_empty());
    }

    /// Not a crash point — a genuinely different, CONCURRENT `rotate-key` run
    /// wins the race (only possible from two overlapping invocations, not
    /// from any single-process interruption). Both the probe and the retried
    /// POST prove the pending key never went live; `resume_rotation` must
    /// clear it (not leave it stuck) and report a clear, actionable conflict —
    /// the "or-clear" half of "promote-or-clear". The OLD key is left
    /// untouched either way.
    #[tokio::test]
    async fn genuine_conflict_clears_pending_and_reports_it() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let (store, old_key, pending_key) = rotation_fixture().await;
        identity::persist_pending_key(&store, &pending_key, ROTATED_AT)
            .await
            .unwrap();

        let cloud = MockCloud::start(&[PROBE_PATH, ROTATE_PATH]).await;
        // Probe (before POST): pending not live.
        cloud.push(
            PROBE_PATH,
            MockResp::status(401, r#"{"error":"bad_signature"}"#),
        );
        // POST: the cloud reports a conflict (some other rotation won).
        cloud.push(
            ROTATE_PATH,
            MockResp::status(409, r#"{"error":"stale_rotation"}"#),
        );
        // Re-probe (after the 409, before giving up): still not live.
        cloud.push(
            PROBE_PATH,
            MockResp::status(401, r#"{"error":"bad_signature"}"#),
        );

        let err = resume_rotation(
            &at(&cloud),
            &store,
            DEVICE_ID,
            &old_key,
            &pending_key,
            ROTATED_AT,
        )
        .await
        .expect_err("a genuine conflict must be reported, not silently swallowed");
        assert!(
            format!("{err:#}").contains("conflict"),
            "the error must name the situation: {err:#}"
        );

        // Pending is cleared — NOT left stuck forever.
        assert!(identity::load_pending_key(&store).await.unwrap().is_none());
        // The store never had an active key installed by this path at all —
        // this test never calls `identity::load_or_create_unlinked`/
        // `install_rotated_key`, so there's nothing to assert "untouched"
        // against beyond the pending markers already checked above.
    }

    /// Regression for the HIGH finding: an AMBIGUOUS re-probe (429/404/400 —
    /// none of which prove the key is dead) must NEVER clear a pending key
    /// that is actually still live, unlike the definitive `bad_signature` 401
    /// in [`genuine_conflict_clears_pending_and_reports_it`]. Exercises the
    /// three concrete non-typed statuses the finding calls out: a 429 from
    /// the probe's shared rate budget, a 404 from a cloud without the
    /// route, and a 400 `stale_request` from clock skew (the probe enforces a
    /// tighter freshness window than rotate-key does). In every case: attempt
    /// 1 fails without clearing, and a RETRY's first-step probe (now seeing
    /// the key actually IS live — e.g. attempt 1's own POST committed but hit
    /// this same ambiguity on its confirming re-probe) converges to promote
    /// without ever re-hitting the rotation endpoint.
    #[tokio::test]
    async fn ambiguous_reprobe_keeps_pending_key_then_retry_converges_via_probe() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        for (status, body) in [
            (429u16, "rate limited"),
            (404u16, "not found"),
            (400u16, r#"{"error":"stale_request"}"#),
        ] {
            let (store, old_key, pending_key) = rotation_fixture().await;
            identity::persist_pending_key(&store, &pending_key, ROTATED_AT)
                .await
                .unwrap();

            let cloud = MockCloud::start(&[PROBE_PATH, ROTATE_PATH]).await;
            // Attempt 1, step 1: pending not yet known live.
            cloud.push(
                PROBE_PATH,
                MockResp::status(401, r#"{"error":"bad_signature"}"#),
            );
            // Attempt 1, POST: cloud reports a conflict-shaped response...
            cloud.push(
                ROTATE_PATH,
                MockResp::status(409, r#"{"error":"stale_rotation"}"#),
            );
            // ...but the re-probe meant to confirm that is ONLY ambiguous —
            // it does NOT prove the pending key is dead.
            cloud.push(PROBE_PATH, MockResp::status(status, body));

            let err = resume_rotation(
                &at(&cloud),
                &store,
                DEVICE_ID,
                &old_key,
                &pending_key,
                ROTATED_AT,
            )
            .await
            .expect_err("an ambiguous re-probe must not be treated as success");
            let msg = format!("{err:#}");
            assert!(
                !msg.contains("conflict"),
                "an ambiguous re-probe must not be reported as a definitive conflict: {msg}"
            );

            // KEPT — not cleared — because ambiguous evidence never proves death.
            let (still_pending, still_at) =
                identity::load_pending_key(&store).await.unwrap().unwrap();
            assert_eq!(
                still_pending.public_base64(),
                pending_key.public_base64(),
                "status {status}: pending key must survive an ambiguous re-probe"
            );
            assert_eq!(still_at, ROTATED_AT);

            // Attempt 2 (a retry): the pending key is now confirmed live —
            // the first-step probe alone resolves it, no second rotate-key
            // POST needed.
            cloud.push(PROBE_PATH, MockResp::ok(SUMMARY));
            resume_rotation(
                &at(&cloud),
                &store,
                DEVICE_ID,
                &old_key,
                &pending_key,
                ROTATED_AT,
            )
            .await
            .unwrap_or_else(|e| panic!("status {status}: the retry must converge: {e:#}"));

            assert_promoted(&store, &pending_key).await;
            // rotate-key was hit exactly once — by attempt 1. The retry
            // resolved entirely through the probe.
            assert_eq!(cloud.requests(ROTATE_PATH).len(), 1, "status {status}");
        }
    }

    /// A transient failure (a plain 5xx, not `stale_rotation`/`bad_signature`)
    /// must NOT clear the pending key — it might still be the one the cloud
    /// eventually applies, so the caller must be able to retry with the
    /// SAME keypair/timestamp.
    #[tokio::test]
    async fn transient_failure_keeps_pending_key_for_a_later_retry() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let (store, old_key, pending_key) = rotation_fixture().await;
        identity::persist_pending_key(&store, &pending_key, ROTATED_AT)
            .await
            .unwrap();

        let cloud = MockCloud::start(&[PROBE_PATH, ROTATE_PATH]).await;
        cloud.push(
            PROBE_PATH,
            MockResp::status(401, r#"{"error":"bad_signature"}"#),
        );
        cloud.push(ROTATE_PATH, MockResp::status(503, "service unavailable"));

        let err = resume_rotation(
            &at(&cloud),
            &store,
            DEVICE_ID,
            &old_key,
            &pending_key,
            ROTATED_AT,
        )
        .await;
        assert!(err.is_err());

        let (still_pending, still_at) = identity::load_pending_key(&store).await.unwrap().unwrap();
        assert_eq!(still_pending.public_base64(), pending_key.public_base64());
        assert_eq!(still_at, ROTATED_AT);
    }

    /// A retry must repeat the pending key and `rotatedAt`: the cloud's replay
    /// guard then treats it as the same rotation, not a new and stale one.
    #[tokio::test]
    async fn a_retried_rotation_repeats_its_payload() {
        let _keychain_lock = keychain_lock().await;
        use_mock_keychain();
        let (store, old_key, pending_key) = rotation_fixture().await;
        identity::persist_pending_key(&store, &pending_key, ROTATED_AT)
            .await
            .unwrap();

        let cloud = MockCloud::start(&[PROBE_PATH, ROTATE_PATH]).await;
        cloud.push(
            PROBE_PATH,
            MockResp::status(401, r#"{"error":"bad_signature"}"#),
        );
        cloud.push(ROTATE_PATH, MockResp::status(500, "boom"));
        cloud.push(
            PROBE_PATH,
            MockResp::status(401, r#"{"error":"bad_signature"}"#),
        );
        cloud.push(ROTATE_PATH, MockResp::status(500, "boom again"));

        let target = at(&cloud);
        for _ in 0..2 {
            let _ = resume_rotation(
                &target,
                &store,
                DEVICE_ID,
                &old_key,
                &pending_key,
                ROTATED_AT,
            )
            .await;
        }

        let bodies = cloud.requests(ROTATE_PATH);
        assert_eq!(bodies.len(), 2);
        // The signatures differ, because ML-DSA signing is randomized.
        let payload =
            |b: &str| serde_json::from_str::<serde_json::Value>(b).unwrap()["payload"].clone();
        assert_eq!(payload(&bodies[0]), payload(&bodies[1]));
    }
}
