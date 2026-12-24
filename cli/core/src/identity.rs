//! Device identity over the local store's `meta` table + the OS keychain.
//!
//! A device holds one composite keypair ([`crate::signing::DeviceKey`]). The
//! secret seed lives in the OS keychain (never synced, never logged); the public
//! key and — once the device is linked to the cloud — its `device_id` live in
//! `meta`.
//!
//! Linking is two-phase: a device first exists *unlinked* (it has a key and a
//! pubkey but no cloud `device_id`), then `dira device link` claims a code and
//! [`bind_device`] binds it. The daemon re-reads [`device_id`] each sync run,
//! so linking takes effect without a daemon restart.
//!
//! ### Keychain fallback
//! When the OS keychain is unavailable (headless CI, locked login keychain), the
//! secret is persisted to `meta` under [`META_SECRET_FALLBACK`] instead. This is
//! a documented, lower-assurance fallback: the seed then sits **at rest in
//! `dira.db` as plaintext base64** rather than in the keychain. It keeps sync
//! working on machines without a usable keychain; on a normal desktop the
//! keychain path is always taken. On unix the db file is chmod'd to `0600`
//! (owner-only) by [`crate::store::Store::open`] so the at-rest seed is at least
//! not world-readable, but anyone who can read the file as your user can read the
//! seed — treat a keychain-fallback machine accordingly.
//!
//! ### Env-provided seed (`DIRA_DEVICE_SECRET`)
//! For headless / ephemeral environments (CI, containers) where neither the OS
//! keychain nor an at-rest db secret is desirable, the secret seed may be supplied
//! out-of-band via the `DIRA_DEVICE_SECRET` env var (standard base64 of the
//! 64 secret bytes, ML-DSA seed then Ed25519 seed). When set and well-formed it takes precedence over both
//! the keychain and the meta fallback, and is **never written to disk** — the
//! operator owns its lifecycle (e.g. injected from a secrets manager). A
//! malformed value is ignored (we fall through to the keychain/meta) so a typo
//! can't brick a device. This is read-only: `load_or_create_unlinked` does not
//! mint or persist anything when the env seed is present.

use crate::instance::Instance;
use crate::signing::DeviceKey;
use crate::store::Store;
use crate::Error;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use time::OffsetDateTime;

// The keychain service name comes from [`Instance::keychain_service`], so each
// instance has its own entries. `dira` and `dirad` of one instance read and write
// the same service+account pairs, which is what lets the daemon's
// `try_pending_key_flush` self-heal path resolve a pending key the CLI persisted
// (or vice versa).
/// Keychain account (entry) name for the ACTIVE device secret seed.
const KEYCHAIN_ACCOUNT: &str = "device-secret";
/// Keychain account (entry) name for the PENDING rotation key's secret seed —
/// a distinct account from [`KEYCHAIN_ACCOUNT`] so an in-flight rotation's
/// pending key and the currently-active key never collide in the OS
/// keychain (both can be present at once mid-rotation).
const KEYCHAIN_ACCOUNT_PENDING: &str = "device-pending-secret";
/// Env var supplying the device secret seed out-of-band (standard base64 of the
/// 64 secret bytes). Takes precedence over the keychain/meta and is never persisted.
pub const ENV_DEVICE_SECRET: &str = "DIRA_DEVICE_SECRET";

/// `meta` key holding the device's base64 public key.
pub const META_PUBKEY: &str = "device_pubkey_b64";
/// `meta` key holding the cloud-assigned device id (ULID). Absent ⇒ unlinked.
pub const META_DEVICE_ID: &str = "device_id";
/// `meta` key holding the generation of the cloud this device is linked to
/// ([`dira_contract::ServerMeta::generation`]). Kept through an unlink, so the
/// next link knows whether it is the same cloud.
pub const META_GENERATION: &str = "cloud_generation";
/// `meta` key holding the secret seed, used only when the keychain is unavailable.
pub const META_SECRET_FALLBACK: &str = "device_secret_b64";

/// Load the device key, generating + persisting a fresh one on first use.
///
/// This never sets a `device_id` — a freshly generated device is *unlinked*
/// until [`bind_device`] runs. Idempotent: repeated calls return the same key.
pub async fn load_or_create_unlinked(store: &Store) -> Result<DeviceKey, Error> {
    if let Some(key) = load_key(store).await? {
        return Ok(key);
    }
    // A linked device whose key cannot be read has one: the person refused the
    // keychain dialog, or the keychain is locked. A new key would replace the one
    // the cloud knows, and nothing this device signs would be accepted again.
    if is_linked(store).await?
        && store
            .meta_get(META_PUBKEY)
            .await?
            .is_some_and(|k| !k.is_empty())
    {
        return Err(Error::Crypto(
            "the device key could not be read from the keychain".into(),
        ));
    }
    let key = DeviceKey::generate();
    persist_secret(store, &key).await?;
    store.meta_set(META_PUBKEY, &key.public_base64()).await?;
    Ok(key)
}

/// Read a well-formed seed from [`ENV_DEVICE_SECRET`], if set. A blank or
/// malformed value yields `None` (we fall through to keychain/meta) so a typo
/// can't brick a device.
fn env_key() -> Option<DeviceKey> {
    let secret = std::env::var(ENV_DEVICE_SECRET).ok()?;
    if secret.trim().is_empty() {
        return None;
    }
    match DeviceKey::from_secret_base64(&secret) {
        Ok(key) => Some(key),
        Err(e) => {
            tracing::warn!("{ENV_DEVICE_SECRET} is set but not a valid base64 seed; ignoring: {e}");
            None
        }
    }
}

/// Whether [`ENV_DEVICE_SECRET`] supplies this process's identity, well-formed
/// or not. Such a process never writes to or deletes from the OS keychain: the
/// entry there belongs to the machine's real device, and a rotation run under a
/// test identity used to overwrite it. What it must persist goes to its own
/// store instead.
pub fn env_identity() -> bool {
    crate::env::non_blank(ENV_DEVICE_SECRET).is_some()
}

/// Whether [`ENV_DEVICE_SECRET`] holds a usable seed. A rotation must not run while
/// it is set but unusable: reads fall back to the keychain, writes do not.
pub fn env_identity_is_valid() -> bool {
    env_key().is_some()
}

/// `meta` key: set when this install must never ask the keychain.
const META_SECRETS_IN_STORE: &str = "secrets_in_store";

/// Keep every secret of this install in its store and never touch the OS
/// keychain again, in `dira` or in `dirad`. For a runner: its keychain can ask a
/// person who is not there (`dira onboard --ci`).
///
/// Refused once there is a key, which could then not be read any more.
pub async fn keep_secrets_in_store(store: &Store) -> Result<(), Error> {
    let set = |v: Option<String>| v.is_some_and(|v| !v.is_empty());
    if set(store.meta_get(META_PUBKEY).await?)
        && !set(store.meta_get(META_SECRET_FALLBACK).await?)
        && !no_keychain(store).await?
    {
        return Err(Error::Crypto(
            "this install already keeps its key in the keychain".into(),
        ));
    }
    store.meta_set(META_SECRETS_IN_STORE, "1").await
}

/// Whether the keychain is off limits here, for reading and writing.
async fn no_keychain(store: &Store) -> Result<bool, Error> {
    Ok(env_identity() || store.meta_get(META_SECRETS_IN_STORE).await?.is_some())
}

/// Load the existing device key, or `None` if this device has never generated one.
///
/// Resolution order: the [`ENV_DEVICE_SECRET`] env seed (never persisted), then
/// the OS keychain, then the meta-stored fallback seed.
pub async fn load_key(store: &Store) -> Result<Option<DeviceKey>, Error> {
    if let Some(key) = env_key() {
        return Ok(Some(key));
    }
    // A malformed environment key still falls through to the keychain, so only the
    // store's own choice counts here.
    let in_keychain = if store.meta_get(META_SECRETS_IN_STORE).await?.is_some() {
        None
    } else {
        keychain_get(KEYCHAIN_ACCOUNT).await
    };
    if let Some(secret) = in_keychain {
        return Ok(Some(DeviceKey::from_secret_base64(&secret)?));
    }
    if let Some(secret) = store
        .meta_get(META_SECRET_FALLBACK)
        .await?
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(DeviceKey::from_secret_base64(&secret)?));
    }
    Ok(None)
}

/// Persist the device secret: keychain first, `meta` fallback if that fails or
/// the identity came from the environment (see [`env_identity`]).
async fn persist_secret(store: &Store, key: &DeviceKey) -> Result<(), Error> {
    let secret = key.secret_base64();
    if no_keychain(store).await? {
        return store.meta_set(META_SECRET_FALLBACK, &secret).await;
    }
    if keychain_set(KEYCHAIN_ACCOUNT, &secret).await.is_ok() {
        // Clear any stale fallback so the keychain is the single source.
        let _ = store.meta_set(META_SECRET_FALLBACK, "").await;
        return Ok(());
    }
    // Loud + clear: the private key now sits at rest in the on-disk db as plaintext
    // base64, NOT in the OS keychain. The db is chmod'd 0600 on unix, but this is a
    // materially lower-assurance posture — surface it plainly. Operators can avoid
    // it entirely by supplying the seed via DIRA_DEVICE_SECRET (never persisted).
    tracing::warn!(
        "OS keychain unavailable: storing the device SECRET KEY at rest in {db} \
         (plaintext base64, db file is chmod 0600 on unix). This is a lower-assurance \
         fallback — anyone who can read the db as your user can read the key. Set \
         {env} to supply the seed out-of-band instead.",
        db = META_SECRET_FALLBACK,
        env = ENV_DEVICE_SECRET,
    );
    store.meta_set(META_SECRET_FALLBACK, &secret).await
}

/// Install a freshly-rotated device key: persist its secret (keychain first,
/// `meta` fallback) and update the stored pubkey. Call this **only after** the
/// cloud has accepted the rotation (2xx) so the old key stays usable until the
/// swap is confirmed. Idempotent: re-installing the same key is a no-op.
pub async fn install_rotated_key(store: &Store, key: &DeviceKey) -> Result<(), Error> {
    persist_secret(store, key).await?;
    store.meta_set(META_PUBKEY, &key.public_base64()).await
}

/// `meta` key holding the base64 public key of a rotation IN FLIGHT — set
/// **before** the rotation is POSTed to the cloud, promoted to [`META_PUBKEY`]
/// (or discarded) once the swap resolves (WP-B1b two-phase rotation). Absent
/// (empty) ⇒ no rotation in flight.
pub const META_PENDING_PUBKEY: &str = "device_pending_pubkey_b64";
/// `meta` key holding the pending key's secret seed — used only as the
/// fallback when the OS keychain is unavailable.
///
/// Mirrors [`META_SECRET_FALLBACK`] exactly: the pending key follows the
/// SAME keychain-first, meta-fallback ladder as the active key (just under
/// the distinct [`KEYCHAIN_ACCOUNT_PENDING`] account, so the two never
/// collide), rather than skipping the keychain entirely. A pending seed sat
/// here in plaintext even when a working keychain was available; treating it
/// as lower-assurance than the active key was never justified by anything
/// about the rotation protocol, and it left the seed at rest exactly when a
/// crash mid-rotation is most likely to be inspected.
const META_PENDING_SECRET: &str = "device_pending_secret_b64";
/// `meta` key holding the pending rotation's RFC 3339 `rotatedAt`, persisted
/// alongside the pending keypair so a retried `rotate-key` rebuilds the
/// *identical* envelope (same key, same timestamp) — the determinism that
/// makes a re-POST idempotent against the cloud's replay guard (strictly
/// increasing `rotatedAt`; see `dira/src/device.rs`).
pub const META_PENDING_ROTATED_AT: &str = "device_pending_rotated_at";

/// Persist a freshly-generated PENDING rotation key + its `rotated_at`,
/// **before** the rotation is POSTed to the cloud (WP-B1b). A crash any time
/// after this call leaves enough on disk for a retry to resume deterministically
/// (see [`load_pending_key`]). Call this only when starting a FRESH rotation
/// attempt — a retry of an interrupted one loads the existing pending key
/// instead, so the same keypair/timestamp is reused across retries.
pub async fn persist_pending_key(
    store: &Store,
    key: &DeviceKey,
    rotated_at: &str,
) -> Result<(), Error> {
    persist_pending_secret(store, key).await?;
    store
        .meta_set(META_PENDING_PUBKEY, &key.public_base64())
        .await?;
    store.meta_set(META_PENDING_ROTATED_AT, rotated_at).await
}

/// Persist the PENDING key's secret: keychain first (under the distinct
/// [`KEYCHAIN_ACCOUNT_PENDING`] account), `meta` fallback if that fails —
/// mirrors [`persist_secret`]'s ladder exactly, for the same reasons.
async fn persist_pending_secret(store: &Store, key: &DeviceKey) -> Result<(), Error> {
    let secret = key.secret_base64();
    if no_keychain(store).await? {
        return store.meta_set(META_PENDING_SECRET, &secret).await;
    }
    if keychain_set(KEYCHAIN_ACCOUNT_PENDING, &secret)
        .await
        .is_ok()
    {
        // Clear any stale fallback so the keychain is the single source.
        let _ = store.meta_set(META_PENDING_SECRET, "").await;
        return Ok(());
    }
    tracing::warn!(
        "OS keychain unavailable: storing the PENDING device key at rest in {db} \
         (plaintext base64, db file is chmod 0600 on unix). Same lower-assurance \
         fallback the active key uses when the keychain is unavailable — see \
         {fallback}'s doc comment.",
        db = META_PENDING_SECRET,
        fallback = "META_SECRET_FALLBACK",
    );
    store.meta_set(META_PENDING_SECRET, &secret).await
}

/// Load the in-flight pending rotation key + its `rotated_at`, if a rotation
/// is currently in flight. `None` in the common case (no rotation pending).
///
/// [`META_PENDING_ROTATED_AT`] (always meta-stored — never gated behind the
/// keychain) is the source of truth for "is a rotation pending at all", since
/// the secret itself may now live only in the keychain. Secret resolution then
/// mirrors [`load_key`]'s ladder: keychain first, `meta` fallback.
pub async fn load_pending_key(store: &Store) -> Result<Option<(DeviceKey, String)>, Error> {
    let Some(rotated_at) = store
        .meta_get(META_PENDING_ROTATED_AT)
        .await?
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let in_keychain = if no_keychain(store).await? {
        None // it would be another device's pending key
    } else {
        keychain_get(KEYCHAIN_ACCOUNT_PENDING).await
    };
    let secret = match in_keychain {
        Some(secret) => Some(secret),
        None => store
            .meta_get(META_PENDING_SECRET)
            .await?
            .filter(|s| !s.is_empty()),
    };
    let Some(secret) = secret else {
        return Ok(None);
    };
    Ok(Some((DeviceKey::from_secret_base64(&secret)?, rotated_at)))
}

/// Promote the pending rotation key to ACTIVE — install it exactly like
/// [`install_rotated_key`] — and clear the pending markers. Call this only
/// once the cloud is CONFIRMED to have the pending key installed (a 2xx on the
/// rotation POST, or a successful probe/flush signed with it): see
/// `dira/src/device.rs::resume_rotation` (CLI-driven retry) and
/// `dirad/src/sync.rs::try_pending_key_flush` (daemon self-heal on
/// `SignatureRejected`) for the two call sites. A no-op (not an error) when
/// nothing is pending, so it's safe to call defensively.
pub async fn promote_pending_key(store: &Store) -> Result<(), Error> {
    let Some((key, _rotated_at)) = load_pending_key(store).await? else {
        return Ok(());
    };
    install_rotated_key(store, &key).await?;
    clear_pending_key(store).await
}

/// Discard the pending rotation key WITHOUT promoting it.
///
/// Only call this once a retry has PROVEN the pending key will never become
/// the cloud's active key (a different, concurrent rotation attempt won a
/// race — see `resume_rotation`'s doc comment for exactly when this fires).
/// Safe: the ACTIVE key ([`META_PUBKEY`]/the keychain) is completely
/// untouched, so the device keeps working on whatever key IS currently live;
/// a fresh `rotate-key` starts a brand-new attempt (new keypair) next time.
///
/// Clears BOTH locations the pending secret might be sitting in — the
/// keychain entry (under [`KEYCHAIN_ACCOUNT_PENDING`]) and the `meta`
/// fallback — since [`persist_pending_secret`] may have used either one, and
/// leaving a stale keychain entry behind would let a later `load_pending_key`
/// resurrect a discarded key. Deleting a keychain entry that was never
/// written (the common case — most runs never fall back to meta) is a
/// harmless no-op, same as clearing an already-empty meta key.
pub async fn clear_pending_key(store: &Store) -> Result<(), Error> {
    if !no_keychain(store).await? {
        let _ = keychain_delete(KEYCHAIN_ACCOUNT_PENDING).await;
    }
    store.meta_set(META_PENDING_SECRET, "").await?;
    store.meta_set(META_PENDING_PUBKEY, "").await?;
    store.meta_set(META_PENDING_ROTATED_AT, "").await
}

/// The cloud-assigned device id, or `None` if the device is not yet linked.
pub async fn device_id(store: &Store) -> Result<Option<String>, Error> {
    Ok(store
        .meta_get(META_DEVICE_ID)
        .await?
        .filter(|s| !s.is_empty()))
}

/// The generation of the cloud this device is linked to, or was last.
pub async fn generation(store: &Store) -> Result<Option<String>, Error> {
    Ok(store
        .meta_get(META_GENERATION)
        .await?
        .filter(|s| !s.is_empty()))
}

/// Link this device: record the id and the generation the cloud returned
/// (called after a successful claim or login).
///
/// On another generation than the last one, everything the device holds is owed
/// again (DIRASH-0079), so what the old cloud acknowledged is forgotten first. A
/// crash in between leaves the old link, which only re-sends. A new id also
/// starts a new batch chain.
pub async fn bind_device(store: &Store, id: &str, generation: &str) -> Result<(), Error> {
    use crate::sync::{META_BATCH_PREV_HASH, META_BATCH_SEQ, META_CHAIN_EPOCH};
    if self::generation(store)
        .await?
        .is_some_and(|old| old != generation)
    {
        crate::sync::forget_acknowledgements(store).await?;
    }
    let chained = store
        .meta_get(META_BATCH_SEQ)
        .await?
        .is_some_and(|s| !s.is_empty());
    let epoch: u32 = store
        .meta_get(META_CHAIN_EPOCH)
        .await?
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    store
        .meta_set_many(&[
            (META_DEVICE_ID, id),
            (META_GENERATION, generation),
            (META_CHAIN_EPOCH, &(epoch + u32::from(chained)).to_string()),
            (META_BATCH_SEQ, ""),
            (META_BATCH_PREV_HASH, ""),
        ])
        .await
}

/// Whether the device has been linked (has a non-empty `device_id`).
pub async fn is_linked(store: &Store) -> Result<bool, Error> {
    Ok(device_id(store).await?.is_some())
}

/// Locally unlink the device: clear the cloud-assigned id so the daemon stops
/// syncing, while deliberately KEEPING the signing key + pubkey so a later
/// `link` reclaims the same device identity. The daemon re-reads linkage on its
/// next sync tick, so no restart is needed.
pub async fn clear_device_id(store: &Store) -> Result<(), Error> {
    store.meta_set(META_DEVICE_ID, "").await
}

/// Build a keychain entry under this instance's keychain service + the given `account` —
/// [`KEYCHAIN_ACCOUNT`] for the active key, [`KEYCHAIN_ACCOUNT_PENDING`] for
/// an in-flight rotation's pending key. Both `dira` and `dirad` resolve the
/// same service+account pairs, so either process can read what the other
/// wrote.
///
/// The entry is built against whatever store `keyring-core` currently has
/// registered, after nudging keyring's `v1` wrapper to run its one-time
/// platform-store install ([`keyring::Entry::store_status`] — idempotent, and
/// its error is deliberately ignored). Going through `keyring_core::Entry`
/// rather than `keyring::Entry` matters on hosts where that install *fails*
/// (headless CI, a container with no secret-service): since keyring 4.1.6 the
/// failure is memoized and every `keyring::Entry::new` returns `NoDefaultStore`
/// forever, which would make an explicitly-registered store — the tests' mock —
/// permanently unreachable. In production the two are equivalent: the platform
/// store is installed by the same call, and a genuinely absent store still
/// surfaces as `NoDefaultStore` from `keyring_core`.
fn keychain_entry(account: &str) -> Result<keyring_core::Entry, keyring::Error> {
    let _ = keyring::Entry::store_status();
    keyring_core::Entry::new(&Instance::current().keychain_service(), account)
}

/// The keychain calls running right now, and when each began.
static IN_KEYCHAIN: Mutex<BTreeMap<u64, OffsetDateTime>> = Mutex::new(BTreeMap::new());

/// Since when this process has been waiting for the OS keychain, or `None`.
///
/// Normally a call takes milliseconds. One that lasts means the system is
/// asking the person, often in a dialog behind other windows (issue #270).
pub fn keychain_waiting_since() -> Option<OffsetDateTime> {
    lock_calls().values().min().copied()
}

fn lock_calls() -> std::sync::MutexGuard<'static, BTreeMap<u64, OffsetDateTime>> {
    // A panic cannot leave the map half-written, so a poisoned lock is usable.
    IN_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run one keychain call on its own thread and wait for it without blocking the
/// runtime.
///
/// The call can last until a person answers a dialog. On a runtime thread it
/// would stall whatever else that thread serves. `spawn_blocking` would keep the
/// process from exiting until the dialog is answered; a plain thread does not.
/// Dropping the returned future leaves the call running.
async fn in_keychain<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, keyring::Error> + Send + 'static,
) -> Result<T, keyring::Error> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    /// Ends the record even if the call panics.
    struct Done(u64);
    impl Drop for Done {
        fn drop(&mut self) {
            lock_calls().remove(&self.0);
        }
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    lock_calls().insert(id, OffsetDateTime::now_utc());
    let done = Done(id);
    let spawned = std::thread::Builder::new()
        .name("keychain".into())
        .spawn(move || {
            let result = call();
            drop(done);
            let _ = tx.send(result);
        });
    let failed = |e: &str| keyring::Error::PlatformFailure(e.to_string().into());
    match spawned {
        Ok(_) => rx
            .await
            .unwrap_or_else(|_| Err(failed("the keychain call panicked"))),
        Err(e) => Err(failed(&e.to_string())),
    }
}

/// Read a secret seed from the OS keychain under `account`; `None` on any
/// keychain error or missing entry (callers fall back to the meta-stored
/// seed).
async fn keychain_get(account: &'static str) -> Option<String> {
    in_keychain(move || keychain_entry(account)?.get_password())
        .await
        .ok()
}

/// Store a secret seed in the OS keychain under `account`.
async fn keychain_set(account: &'static str, secret: &str) -> Result<(), keyring::Error> {
    let secret = secret.to_string();
    in_keychain(move || keychain_entry(account)?.set_password(&secret)).await
}

/// Delete a keychain entry under `account`, if one exists. Errors (including
/// "no such entry") are the caller's to ignore — clearing a secret that was
/// never written to the keychain (e.g. it only ever lived in the `meta`
/// fallback) is expected, not a failure.
async fn keychain_delete(account: &'static str) -> Result<(), keyring::Error> {
    in_keychain(move || keychain_entry(account)?.delete_credential()).await
}

/// Store a secret other than the device key (a forward target's headers) under
/// `account`: the keychain first, this device's store when that is not possible,
/// by the same rules as [`persist_secret`]. `Ok(true)` = it is in the keychain.
pub async fn named_secret_set(store: &Store, account: &str, secret: &str) -> Result<bool, Error> {
    let fallback = named_secret_meta(account);
    let (name, value) = (account.to_string(), secret.to_string());
    if !no_keychain(store).await?
        && in_keychain(move || keychain_entry(&name)?.set_password(&value))
            .await
            .is_ok()
    {
        store.meta_delete_prefix(&fallback).await?;
        return Ok(true);
    }
    store.meta_set(&fallback, secret).await?;
    Ok(false)
}

/// Read what [`named_secret_set`] stored.
pub async fn named_secret_get(store: &Store, account: &str) -> Result<Option<String>, Error> {
    // The store first: it only holds one when the keychain could not.
    if let Some(s) = store.meta_get(&named_secret_meta(account)).await? {
        return Ok(Some(s));
    }
    if no_keychain(store).await? {
        return Ok(None);
    }
    let name = account.to_string();
    Ok(in_keychain(move || keychain_entry(&name)?.get_password())
        .await
        .ok())
}

/// Remove it from both places.
pub async fn named_secret_delete(store: &Store, account: &str) -> Result<(), Error> {
    if !no_keychain(store).await? {
        let name = account.to_string();
        let _ = in_keychain(move || keychain_entry(&name)?.delete_credential()).await;
    }
    store
        .meta_delete_prefix(&named_secret_meta(account))
        .await
        .map(|_| ())
}

/// The trailing `;` keeps one account from being a prefix of another.
fn named_secret_meta(account: &str) -> String {
    format!("secret:{account};")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Once;

    /// Serializes every test that reads or mutates `DIRA_DEVICE_SECRET` *or* the shared
    /// mock keychain. Both are process-global and `cargo test` runs this module's tests
    /// in parallel in one binary, so without this lock the env-override test could leak
    /// the seed into a concurrent `load_or_create_unlinked`, or one test's keychain reset
    /// could clobber another's mid-op — either of which skips the expected pubkey persist.
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Acquire [`ENV_LOCK`]. A tokio mutex is used (not `std`) so the guard can be
    /// held across the tests' `.await` points without tripping `await_holding_lock`,
    /// and it never poisons on a failed assert in another test.
    async fn env_lock() -> tokio::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().await
    }

    /// Removes `DIRA_DEVICE_SECRET` on drop, so a panicking test never leaks it
    /// to the next lock holder.
    struct ClearEnvSecret;
    impl Drop for ClearEnvSecret {
        fn drop(&mut self) {
            std::env::remove_var(ENV_DEVICE_SECRET);
        }
    }

    /// Install a *fresh, empty* keyring-core mock store as the process-global default,
    /// so tests never touch (or block on) the real OS keychain — call it at the start of
    /// every keychain-touching test.
    ///
    /// Unlike keyring 3's mock (a fresh credential per `Entry`), keyring-core's mock is a
    /// single persistent store, so a secret written by one test would otherwise be read
    /// back by the next and skip its mint-and-persist path. Resetting to an empty store
    /// per test restores that isolation; callers serialize via [`env_lock`] so the reset
    /// can't race a concurrent keychain op.
    ///
    /// keyring 4's `v1` wrapper lazily installs the platform-native store on first use,
    /// which would clobber our mock. We force that one-time init now (result ignored — it
    /// errors when no platform store exists, e.g. headless CI, and never touches the
    /// keychain) so it can no longer fire *after* we register the mock below.
    fn use_mock_keychain() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let _ = keyring::Entry::store_status();
        });
        keyring_core::set_default_store(keyring_core::mock::Store::new().unwrap());
    }

    #[tokio::test]
    async fn unlinked_device_has_key_but_no_id() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        let key = load_or_create_unlinked(&store).await.unwrap();
        assert!(!key.public_base64().is_empty());
        assert_eq!(device_id(&store).await.unwrap(), None);
        assert!(!is_linked(&store).await.unwrap());
        // Pubkey is persisted to meta.
        assert_eq!(
            store.meta_get(META_PUBKEY).await.unwrap().as_deref(),
            Some(key.public_base64().as_str())
        );
    }

    /// A runner's install never touches the keychain: not when it makes a key,
    /// rotates it, stores another secret or reads any of them back.
    #[tokio::test]
    async fn an_install_that_keeps_secrets_in_its_store_never_asks_the_keychain() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        keep_secrets_in_store(&store).await.unwrap();
        let in_keychain = |account: &'static str| async move { keychain_get(account).await };
        let key = load_or_create_unlinked(&store).await.unwrap();
        persist_pending_key(&store, &DeviceKey::generate(), "t")
            .await
            .unwrap();
        assert!(!named_secret_set(&store, "otel", "h").await.unwrap());
        for account in [KEYCHAIN_ACCOUNT, KEYCHAIN_ACCOUNT_PENDING, "otel"] {
            assert_eq!(in_keychain(account).await, None, "{account}");
        }
        // Another install's key in the same keychain is not read either.
        keychain_set(KEYCHAIN_ACCOUNT, &DeviceKey::generate().secret_base64())
            .await
            .unwrap();
        let again = load_key(&store).await.unwrap().unwrap();
        assert_eq!(again.public_base64(), key.public_base64());
        assert!(load_pending_key(&store).await.unwrap().is_some());

        // Too late once a key is in the keychain; a second time changes nothing.
        keep_secrets_in_store(&store).await.unwrap();
        let other = Store::open_in_memory().await.unwrap();
        install_rotated_key(&other, &key).await.unwrap();
        assert!(keep_secrets_in_store(&other).await.is_err());
    }

    #[tokio::test]
    async fn bind_device_links_the_device() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        load_or_create_unlinked(&store).await.unwrap();
        bind_device(&store, "01DEVICEULID", "g1").await.unwrap();
        assert!(is_linked(&store).await.unwrap());
        assert_eq!(
            device_id(&store).await.unwrap().as_deref(),
            Some("01DEVICEULID")
        );
    }

    #[tokio::test]
    async fn install_rotated_key_swaps_pubkey() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();

        // Installing a fresh key updates the per-store meta pubkey to the new one.
        // We assert on `META_PUBKEY` (per-store, deterministic) rather than reading
        // the secret back through the process-global mock keychain, which is shared
        // across tests in this binary and would race.
        let new = DeviceKey::generate();
        let new_pub = new.public_base64();
        install_rotated_key(&store, &new).await.unwrap();
        assert_eq!(
            store.meta_get(META_PUBKEY).await.unwrap().as_deref(),
            Some(new_pub.as_str())
        );

        // A second rotation swaps it again — idempotent install, last write wins.
        let newer = DeviceKey::generate();
        let newer_pub = newer.public_base64();
        assert_ne!(new_pub, newer_pub);
        install_rotated_key(&store, &newer).await.unwrap();
        assert_eq!(
            store.meta_get(META_PUBKEY).await.unwrap().as_deref(),
            Some(newer_pub.as_str())
        );
    }

    #[tokio::test]
    async fn env_seed_overrides_and_is_never_persisted() {
        let _lock = env_lock().await;
        let _clear = ClearEnvSecret; // drops before _lock → var gone before release
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();

        // A specific seed supplied via the env var must be the loaded key, taking
        // precedence over keychain/meta, and nothing is written to disk.
        let injected = DeviceKey::generate();
        let injected_pub = injected.public_base64();
        std::env::set_var(ENV_DEVICE_SECRET, injected.secret_base64());

        let key = load_or_create_unlinked(&store).await.unwrap();
        assert_eq!(key.public_base64(), injected_pub, "env seed must win");
        // No at-rest meta secret was written — the env owns the seed lifecycle.
        assert_eq!(
            store
                .meta_get(META_SECRET_FALLBACK)
                .await
                .unwrap()
                .as_deref(),
            None
        );

        // A malformed env value is ignored (falls through to generate/persist).
        std::env::set_var(ENV_DEVICE_SECRET, "not-base64!!!");
        let store2 = Store::open_in_memory().await.unwrap();
        let key2 = load_or_create_unlinked(&store2).await.unwrap();
        assert_ne!(key2.public_base64(), injected_pub);
        // `_clear` removes DIRA_DEVICE_SECRET on drop (even on panic).
    }

    /// Two instances on one machine hold two device keys in one keychain.
    #[tokio::test]
    async fn each_instance_has_its_own_keychain_entries() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let secret = |instance: &str| {
            let service = Instance::parse(instance).unwrap().keychain_service();
            keyring_core::Entry::new(&service, KEYCHAIN_ACCOUNT)
                .unwrap()
                .get_password()
                .ok()
        };
        keychain_set(KEYCHAIN_ACCOUNT, "default").await.unwrap();
        assert_eq!(secret("").as_deref(), Some("default"));
        assert_eq!(secret("dev"), None);
    }

    /// `rotate-key` under a test identity used to replace the real device's key
    /// in the OS keychain.
    #[tokio::test]
    async fn an_env_identity_never_touches_the_keychain() {
        let _lock = env_lock().await;
        let _clear = ClearEnvSecret;
        use_mock_keychain();
        // The machine's real device, mid-rotation.
        keychain_set(KEYCHAIN_ACCOUNT, "live").await.unwrap();
        keychain_set(KEYCHAIN_ACCOUNT_PENDING, "live-pending")
            .await
            .unwrap();

        std::env::set_var(ENV_DEVICE_SECRET, DeviceKey::generate().secret_base64());
        let store = Store::open_in_memory().await.unwrap();
        let new = DeviceKey::generate();
        persist_pending_key(&store, &new, "2026-01-01T00:00:00Z")
            .await
            .unwrap();
        let (pending, _) = load_pending_key(&store).await.unwrap().unwrap();
        assert_eq!(pending.public_base64(), new.public_base64());
        promote_pending_key(&store).await.unwrap();
        assert!(load_pending_key(&store).await.unwrap().is_none());

        // A malformed value still marks the process as not the real device.
        std::env::set_var(ENV_DEVICE_SECRET, "typo");
        assert!(env_identity() && !env_identity_is_valid());
        install_rotated_key(&store, &DeviceKey::generate())
            .await
            .unwrap();

        assert_eq!(
            keychain_get(KEYCHAIN_ACCOUNT).await.as_deref(),
            Some("live")
        );
        assert_eq!(
            keychain_get(KEYCHAIN_ACCOUNT_PENDING).await.as_deref(),
            Some("live-pending")
        );
    }

    #[tokio::test]
    async fn empty_device_id_reads_as_unlinked() {
        let store = Store::open_in_memory().await.unwrap();
        store.meta_set(META_DEVICE_ID, "").await.unwrap();
        assert_eq!(device_id(&store).await.unwrap(), None);
        assert!(!is_linked(&store).await.unwrap());
    }

    #[tokio::test]
    async fn clear_device_id_unlinks_but_keeps_the_key() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();

        // Establish an identity (key + pubkey) and a cloud-assigned id.
        let key = load_or_create_unlinked(&store).await.unwrap();
        let pubkey = key.public_base64();
        bind_device(&store, "01CLOUDDEVICEID", "g1").await.unwrap();
        assert!(is_linked(&store).await.unwrap());

        // Unlink: the id is cleared, but the signing key at rest (pubkey + secret)
        // is deliberately untouched, so a later link reclaims the same identity.
        clear_device_id(&store).await.unwrap();
        assert!(!is_linked(&store).await.unwrap());
        assert_eq!(device_id(&store).await.unwrap(), None);
        assert_eq!(
            store.meta_get(META_PUBKEY).await.unwrap().as_deref(),
            Some(pubkey.as_str()),
            "clear_device_id must not disturb the device pubkey"
        );

        // Re-link binds an id again against the same retained key material.
        bind_device(&store, "01CLOUDDEVICEID", "g1").await.unwrap();
        assert!(is_linked(&store).await.unwrap());
        assert_eq!(
            store.meta_get(META_PUBKEY).await.unwrap().as_deref(),
            Some(pubkey.as_str())
        );
    }

    /// Linking to another cloud owes it everything; linking again to the same
    /// one does not. Either way the new device id starts its own chain.
    #[tokio::test]
    async fn a_new_generation_forgets_what_the_old_cloud_acknowledged() {
        use crate::sync::{META_BATCH_SEQ, META_CHAIN_EPOCH, META_SYNC_CURSOR, META_TOKEN_CURSOR};
        let store = Store::open_in_memory().await.unwrap();
        let get = |k: &'static str| {
            let store = store.clone();
            async move { store.meta_get(k).await.unwrap().unwrap_or_default() }
        };
        bind_device(&store, "d1", "g1").await.unwrap();
        assert_eq!(get(META_CHAIN_EPOCH).await, "0");
        store
            .meta_set_many(&[
                (META_SYNC_CURSOR, "ev"),
                (META_TOKEN_CURSOR, "7"),
                (META_BATCH_SEQ, "3"),
            ])
            .await
            .unwrap();

        clear_device_id(&store).await.unwrap();
        bind_device(&store, "d2", "g1").await.unwrap();
        assert_eq!(get(META_SYNC_CURSOR).await, "ev", "the same cloud has it");
        assert_eq!(
            (get(META_BATCH_SEQ).await, get(META_CHAIN_EPOCH).await),
            ("".into(), "1".into())
        );

        bind_device(&store, "d3", "g2").await.unwrap();
        assert_eq!(get(META_SYNC_CURSOR).await, "");
        assert_eq!(get(META_TOKEN_CURSOR).await, "");
        assert_eq!(generation(&store).await.unwrap().as_deref(), Some("g2"));
    }

    #[tokio::test]
    async fn clear_device_id_is_a_noop_when_already_unlinked() {
        let store = Store::open_in_memory().await.unwrap();
        assert!(!is_linked(&store).await.unwrap());
        clear_device_id(&store).await.unwrap();
        assert!(!is_linked(&store).await.unwrap());
    }

    #[tokio::test]
    async fn no_pending_key_is_none() {
        let store = Store::open_in_memory().await.unwrap();
        assert!(load_pending_key(&store).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn persist_and_load_pending_key_roundtrips() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        let key = DeviceKey::generate();
        let pub_b64 = key.public_base64();
        persist_pending_key(&store, &key, "2026-07-09T10:00:00Z")
            .await
            .unwrap();

        let (loaded, rotated_at) = load_pending_key(&store).await.unwrap().unwrap();
        assert_eq!(loaded.public_base64(), pub_b64);
        assert_eq!(rotated_at, "2026-07-09T10:00:00Z");
    }

    #[tokio::test]
    async fn promote_pending_key_installs_it_active_and_clears_pending() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();

        let pending = DeviceKey::generate();
        let pending_pub = pending.public_base64();
        persist_pending_key(&store, &pending, "2026-07-09T10:00:00Z")
            .await
            .unwrap();

        promote_pending_key(&store).await.unwrap();

        // Now the ACTIVE pubkey (survives a keychain-mocked install).
        assert_eq!(
            store.meta_get(META_PUBKEY).await.unwrap().as_deref(),
            Some(pending_pub.as_str())
        );
        // Pending markers are cleared.
        assert!(load_pending_key(&store).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn promote_pending_key_with_nothing_pending_is_a_harmless_noop() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        // No pending key was ever persisted.
        promote_pending_key(&store).await.unwrap();
        assert!(load_pending_key(&store).await.unwrap().is_none());
        assert_eq!(store.meta_get(META_PUBKEY).await.unwrap(), None);
    }

    #[tokio::test]
    async fn clear_pending_key_discards_it_without_touching_the_active_key() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();

        // Establish an active key first.
        let active = load_or_create_unlinked(&store).await.unwrap();
        let active_pub = active.public_base64();

        let pending = DeviceKey::generate();
        persist_pending_key(&store, &pending, "2026-07-09T10:00:00Z")
            .await
            .unwrap();
        assert!(load_pending_key(&store).await.unwrap().is_some());

        clear_pending_key(&store).await.unwrap();

        assert!(load_pending_key(&store).await.unwrap().is_none());
        // The active key is completely untouched.
        assert_eq!(
            store.meta_get(META_PUBKEY).await.unwrap().as_deref(),
            Some(active_pub.as_str())
        );
    }

    #[tokio::test]
    async fn a_retry_reuses_the_identical_pending_key_and_timestamp() {
        // The determinism a retried rotation relies on: loading a pending key
        // twice (simulating two `rotate_key` invocations against the same
        // interrupted attempt) must yield the SAME keypair and `rotated_at` —
        // never a freshly-generated one — so a re-POSTed envelope is
        // byte-identical and the cloud's replay guard treats it as the same
        // request, not a new one.
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        let key = DeviceKey::generate();
        persist_pending_key(&store, &key, "2026-07-09T10:00:00Z")
            .await
            .unwrap();

        let (first, first_at) = load_pending_key(&store).await.unwrap().unwrap();
        let (second, second_at) = load_pending_key(&store).await.unwrap().unwrap();
        assert_eq!(first.public_base64(), second.public_base64());
        assert_eq!(first.secret_base64(), second.secret_base64());
        assert_eq!(first_at, second_at);
    }

    // --- Finding 2: the pending key mirrors the active key's keychain-first
    // ladder (rather than always landing in `meta` as plaintext) -----------

    #[tokio::test]
    async fn pending_key_secret_lands_in_the_keychain_not_meta() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        let key = DeviceKey::generate();
        persist_pending_key(&store, &key, "2026-07-09T10:00:00Z")
            .await
            .unwrap();

        // The secret landed in the keychain, under its OWN distinct account
        // (never the active key's) — exactly mirroring `persist_secret`.
        assert_eq!(
            keychain_get(KEYCHAIN_ACCOUNT_PENDING).await.as_deref(),
            Some(key.secret_base64().as_str())
        );
        // ...and the meta fallback was left empty — the pending seed is NOT
        // sitting at rest in the db as plaintext when the keychain works.
        assert_eq!(
            store
                .meta_get(META_PENDING_SECRET)
                .await
                .unwrap()
                .filter(|s| !s.is_empty()),
            None,
            "the pending secret must not be persisted to meta when the keychain succeeded"
        );

        // load_pending_key resolves it via the keychain.
        let (loaded, rotated_at) = load_pending_key(&store).await.unwrap().unwrap();
        assert_eq!(loaded.secret_base64(), key.secret_base64());
        assert_eq!(rotated_at, "2026-07-09T10:00:00Z");
    }

    #[tokio::test]
    async fn pending_key_falls_back_to_meta_when_the_keychain_has_no_entry() {
        // Mirrors the ACTIVE key's meta-fallback resolution (`load_key`
        // falls through to `META_SECRET_FALLBACK` when the keychain has
        // nothing under its account): the same end state a keychain-
        // unavailable `persist_pending_secret` would have left — the secret
        // sitting ONLY in `META_PENDING_SECRET` — must still resolve.
        let _lock = env_lock().await;
        use_mock_keychain(); // fresh, empty store — no entry under either account
        let store = Store::open_in_memory().await.unwrap();
        let key = DeviceKey::generate();

        store
            .meta_set(META_PENDING_SECRET, &key.secret_base64())
            .await
            .unwrap();
        store
            .meta_set(META_PENDING_PUBKEY, &key.public_base64())
            .await
            .unwrap();
        store
            .meta_set(META_PENDING_ROTATED_AT, "2026-07-09T10:00:00Z")
            .await
            .unwrap();

        let (loaded, rotated_at) = load_pending_key(&store).await.unwrap().unwrap();
        assert_eq!(loaded.secret_base64(), key.secret_base64());
        assert_eq!(rotated_at, "2026-07-09T10:00:00Z");
    }

    #[tokio::test]
    async fn clear_pending_key_clears_both_the_keychain_and_the_meta_fallback() {
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        let key = DeviceKey::generate();
        persist_pending_key(&store, &key, "2026-07-09T10:00:00Z")
            .await
            .unwrap();
        // Confirm it actually landed in the keychain before clearing.
        assert!(keychain_get(KEYCHAIN_ACCOUNT_PENDING).await.is_some());

        // Also simulate a stale leftover in the meta fallback slot (e.g. an
        // earlier attempt fell back to meta before a working keychain came
        // back) — clearing must not leave THIS behind either.
        store
            .meta_set(META_PENDING_SECRET, "stale-leftover-b64")
            .await
            .unwrap();

        clear_pending_key(&store).await.unwrap();

        assert!(
            keychain_get(KEYCHAIN_ACCOUNT_PENDING).await.is_none(),
            "the keychain entry must be deleted, not just shadowed by an empty meta value"
        );
        assert_eq!(
            store
                .meta_get(META_PENDING_SECRET)
                .await
                .unwrap()
                .filter(|s| !s.is_empty()),
            None
        );
        assert!(load_pending_key(&store).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn try_pending_key_flush_shares_the_same_keychain_ladder() {
        // The daemon (`dirad::sync::try_pending_key_flush`) and the CLI
        // (`dira::device::resume_rotation`) both resolve a pending key
        // through `load_pending_key`/`promote_pending_key`, which now read
        // the SAME keychain service+account this test writes to directly —
        // this is the shared code path both processes rely on, exercised
        // here without pulling in either binary crate.
        let _lock = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        let key = DeviceKey::generate();
        persist_pending_key(&store, &key, "2026-07-09T10:00:00Z")
            .await
            .unwrap();

        // A fresh entry for the SAME service+account (as a second process
        // attaching to the same OS keychain would use) reads it back.
        let reattached = keychain_entry(KEYCHAIN_ACCOUNT_PENDING)
            .unwrap()
            .get_password()
            .unwrap();
        assert_eq!(reattached, key.secret_base64());

        promote_pending_key(&store).await.unwrap();
        assert_eq!(
            store.meta_get(META_PUBKEY).await.unwrap().as_deref(),
            Some(key.public_base64().as_str())
        );
    }

    #[tokio::test]
    async fn a_named_secret_is_in_the_keychain_and_not_in_the_store() {
        let _guard = env_lock().await;
        use_mock_keychain();
        let store = Store::open_in_memory().await.unwrap();
        assert!(named_secret_set(&store, "otel-target:a", "k1")
            .await
            .unwrap());
        assert_eq!(store.meta_get("secret:otel-target:a;").await.unwrap(), None);
        let get = |a: &'static str| named_secret_get(&store, a);
        assert_eq!(get("otel-target:a").await.unwrap().as_deref(), Some("k1"));
        assert_eq!(get("otel-target:ab").await.unwrap(), None);
        named_secret_delete(&store, "otel-target:a").await.unwrap();
        assert_eq!(get("otel-target:a").await.unwrap(), None);

        // A test identity keeps the machine's keychain out of it.
        let _clear = ClearEnvSecret;
        std::env::set_var(ENV_DEVICE_SECRET, "x");
        assert!(!named_secret_set(&store, "otel-target:a", "k2")
            .await
            .unwrap());
        assert!(keychain_get("otel-target:a").await.is_none());
        named_secret_set(&store, "otel-target:ab", "k3")
            .await
            .unwrap();
        named_secret_delete(&store, "otel-target:a").await.unwrap();
        assert_eq!(
            named_secret_get(&store, "otel-target:ab")
                .await
                .unwrap()
                .as_deref(),
            Some("k3")
        );
    }
}
