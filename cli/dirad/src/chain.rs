//! The per-device batch hash chain (DIRASH-0052).
//!
//! Every attestation batch carries `seq`, `prevBatchHash` and `chainEpoch`.
//! `seq` and `prevBatchHash` advance only when a batch is **acknowledged**, so
//! a retried batch takes the same position again. A chunk the device steps past (quarantine)
//! never advances the chain: the cloud never accepted it.
//!
//! The position is part of what is signed, so it is also part of the batch id.
//! The cloud refuses a `batchId` it holds with another payload, and the same rows
//! do go out again in another payload: at a new position after a resync, or at
//! the same one with other capture health or day rollups after a lost answer
//! (DIRASH-0104).
//!
//! State lives in `meta` (`batch_seq` = the next seq, `batch_prev_hash`,
//! `chain_epoch`). A local wipe (`Store::nuke`), a cloud data-epoch reset and a
//! new link start a new epoch at seq 0.

use dira_contract::AttestationBatch;
use dira_core::sync::{META_BATCH_ATTEMPT, META_BATCH_PREV_HASH, META_BATCH_SEQ, META_CHAIN_EPOCH};
use dira_core::Store;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Where the chain stands: the position the next batch takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    pub seq: u64,
    pub prev_hash: String,
    pub epoch: u32,
}

/// The batch last stamped: its place, what it said, and the id and time it said
/// it under.
#[derive(Serialize, Deserialize)]
struct Attempt {
    epoch: u32,
    seq: u64,
    content: String,
    batch_id: String,
    generated_at: String,
}

impl Chain {
    /// Read the chain from `meta`. Missing or blank keys are the start of
    /// epoch 0 (or of the stored epoch).
    pub async fn load(store: &Store) -> Self {
        let get = |k: &'static str| async move {
            store
                .meta_get(k)
                .await
                .ok()
                .flatten()
                .filter(|v| !v.is_empty())
        };
        Self {
            seq: get(META_BATCH_SEQ)
                .await
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            prev_hash: get(META_BATCH_PREV_HASH).await.unwrap_or_default(),
            epoch: get(META_CHAIN_EPOCH)
                .await
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        }
    }

    /// Put this position and the producing client on `batch`, and name it after
    /// all it says. Must run last before signing: whatever changes afterwards
    /// would go out under the id of another payload.
    ///
    /// A batch that says what the last one said is that one again, id and time
    /// included, so the cloud knows a plain retry by its bytes. The time in the
    /// builder's id stays: the cloud's watermark is read from it. Only a second
    /// batch at one position may move it, by a millisecond past the first: the
    /// cloud lets the larger id win there, and the later batch must.
    pub async fn stamp(&self, store: &Store, batch: &mut AttestationBatch) -> Result<(), String> {
        batch.seq = self.seq;
        batch.prev_batch_hash = self.prev_hash.clone();
        batch.chain_epoch = self.epoch;
        batch.client = Some(dira_core::sync::client_info());

        let drafted = std::mem::take(&mut batch.batch_id);
        let generated_at = std::mem::take(&mut batch.generated_at);
        let content = hash(batch)?;
        let last = store
            .meta_get(META_BATCH_ATTEMPT)
            .await
            .map_err(|e| format!("read the last batch: {e}"))?
            .and_then(|s| serde_json::from_str::<Attempt>(&s).ok());
        let attempt = match last {
            Some(again) if again.content == content => again,
            last => {
                let time = |id: &str| ulid::Ulid::from_string(id).map_or(0, |u| u.timestamp_ms());
                let mut id = batch_id(time(&drafted), &content, &generated_at);
                if let Some(first) = last.filter(|a| (a.epoch, a.seq) == (self.epoch, self.seq)) {
                    if id <= first.batch_id {
                        id = batch_id(time(&first.batch_id) + 1, &content, &generated_at);
                    }
                }
                let new = Attempt {
                    epoch: self.epoch,
                    seq: self.seq,
                    batch_id: id,
                    content,
                    generated_at,
                };
                let json = serde_json::to_string(&new).map_err(|e| e.to_string())?;
                store
                    .meta_set(META_BATCH_ATTEMPT, &json)
                    .await
                    .map_err(|e| format!("note the batch: {e}"))?;
                new
            }
        };
        batch.batch_id = attempt.batch_id;
        batch.generated_at = attempt.generated_at;
        Ok(())
    }

    /// Record that the batch hashing to `hash` was acknowledged. The seq and
    /// the hash are written in one transaction: a crash between two writes
    /// would leave seq+1 with the old hash, and the next batch would read as a
    /// fork.
    pub async fn advance(&mut self, store: &Store, hash: String) -> Result<(), String> {
        let seq = (self.seq + 1).to_string();
        store
            .meta_set_many(&[(META_BATCH_SEQ, &seq), (META_BATCH_PREV_HASH, &hash)])
            .await
            .map_err(|e| format!("advance chain: {e}"))?;
        self.seq += 1;
        self.prev_hash = hash;
        Ok(())
    }

    /// Start a new epoch at seq 0 (the cloud reset its data epoch).
    pub async fn restart(store: &Store) -> Result<(), String> {
        let epoch = Self::load(store).await.epoch + 1;
        store
            .meta_set_many(&[
                (META_CHAIN_EPOCH, &epoch.to_string()),
                (META_BATCH_SEQ, ""),
                (META_BATCH_PREV_HASH, ""),
            ])
            .await
            .map_err(|e| format!("restart chain: {e}"))
    }
}

/// The ULID of a batch: `time` in milliseconds, then 80 bits over everything
/// else in the payload.
fn batch_id(time: u64, content: &str, generated_at: &str) -> String {
    let digest = Sha256::digest(format!("{content} {generated_at}"));
    let random = digest[..10]
        .iter()
        .fold(0u128, |n, b| (n << 8) | u128::from(*b));
    ulid::Ulid::from_parts(time, random).to_string()
}

/// Lowercase hex SHA-256 of the batch's RFC 8785 encoding: the
/// `prevBatchHash` the next batch carries.
pub fn hash(batch: &AttestationBatch) -> Result<String, String> {
    let bytes = dira_core::signing::canonical_bytes(batch).map_err(|e| e.to_string())?;
    Ok(hash_canonical(&bytes))
}

/// [`hash`] over bytes already canonicalized for signing, so a sender encodes
/// once and hashes and signs the same bytes.
pub fn hash_canonical(canonical: &[u8]) -> String {
    hex::encode(Sha256::digest(canonical))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch() -> AttestationBatch {
        AttestationBatch {
            batch_id: "b".into(),
            device_id: "d".into(),
            generated_at: "t".into(),
            seq: 0,
            prev_batch_hash: String::new(),
            chain_epoch: 0,
            client: None,
            capture_health: None,
            intervals: vec![],
            sessions: vec![],
            token_usage: vec![],
            artifacts: vec![],
            day_rollups: vec![],
            meetings: vec![],
            windows: vec![],
        }
    }

    #[tokio::test]
    async fn advances_only_on_ack_and_restarts_an_epoch() {
        let store = Store::open_in_memory().await.unwrap();
        let mut chain = Chain::load(&store).await;
        assert_eq!(
            (chain.seq, chain.epoch, chain.prev_hash.as_str()),
            (0, 0, "")
        );

        let mut b = batch();
        chain.stamp(&store, &mut b).await.unwrap();
        let h = hash(&b).unwrap();
        assert_eq!(h.len(), 64);
        chain.advance(&store, h.clone()).await.unwrap();

        let reloaded = Chain::load(&store).await;
        assert_eq!((reloaded.seq, reloaded.prev_hash.clone()), (1, h));

        let mut next = batch();
        reloaded.stamp(&store, &mut next).await.unwrap();
        assert_eq!(next.seq, 1);
        assert_eq!(next.prev_batch_hash.len(), 64);
        assert!(next.client.is_some());

        Chain::restart(&store).await.unwrap();
        let fresh = Chain::load(&store).await;
        assert_eq!(
            (fresh.seq, fresh.epoch, fresh.prev_hash.as_str()),
            (0, 1, "")
        );
    }

    /// One id, one payload: the cloud refuses anything else.
    #[tokio::test]
    async fn the_id_names_the_whole_payload_and_a_plain_retry_keeps_it() {
        let store = Store::open_in_memory().await.unwrap();
        let mut chain = Chain::load(&store).await;
        let drafted = ulid::Ulid::from_parts(1_700_000_000_000, 7).to_string();
        let build = |generated_at: &str| AttestationBatch {
            batch_id: drafted.clone(),
            generated_at: generated_at.into(),
            ..batch()
        };
        let mut first = build("t1");
        chain.stamp(&store, &mut first).await.unwrap();
        let time = |b: &AttestationBatch| {
            let id = ulid::Ulid::from_string(&b.batch_id).unwrap();
            id.timestamp_ms()
        };
        assert_eq!(time(&first), 1_700_000_000_000);

        // Built again later, by a daemon that may have restarted: the same bytes.
        let mut retry = build("t2");
        Chain::load(&store)
            .await
            .stamp(&store, &mut retry)
            .await
            .unwrap();
        assert_eq!(hash(&retry).unwrap(), hash(&first).unwrap());

        // Something else to say at the same position: another batch.
        let mut other = build("t3");
        other.capture_health = Some(dira_contract::CaptureHealth {
            spooled: 1,
            ..Default::default()
        });
        chain.stamp(&store, &mut other).await.unwrap();
        assert!(other.batch_id > first.batch_id);
        assert_eq!(other.seq, first.seq);

        // The first one again, with no memory of it: never its id with a new time.
        let mut forgotten = build("t4");
        chain.stamp(&store, &mut forgotten).await.unwrap();
        assert_ne!(forgotten.batch_id, first.batch_id);

        // The same rows after a resync, at the next position.
        let h = hash(&forgotten).unwrap();
        chain.advance(&store, h).await.unwrap();
        let mut resent = build("t4");
        chain.stamp(&store, &mut resent).await.unwrap();
        assert_ne!(resent.batch_id, forgotten.batch_id);
        assert_eq!(time(&resent), 1_700_000_000_000);
    }

    /// At one position the cloud lets the larger id win. That must be the batch
    /// made later, such as a retraction after a restatement whose answer got lost.
    #[tokio::test]
    async fn a_later_batch_at_one_position_sorts_after_the_earlier() {
        let store = Store::open_in_memory().await.unwrap();
        let chain = Chain::load(&store).await;
        let drafted = ulid::Ulid::from_parts(1_700_000_000_000, 7).to_string();
        let mut before = String::new();
        for n in 0..32 {
            let mut b = AttestationBatch {
                batch_id: drafted.clone(),
                generated_at: format!("t{n}"),
                capture_health: Some(dira_contract::CaptureHealth {
                    spooled: n,
                    ..Default::default()
                }),
                ..batch()
            };
            chain.stamp(&store, &mut b).await.unwrap();
            assert!(b.batch_id > before, "{n}");
            before = b.batch_id;
        }
    }

    #[test]
    fn the_hash_covers_the_chain_position() {
        let mut a = batch();
        let mut b = batch();
        b.seq = 1;
        a.prev_batch_hash = String::new();
        assert_ne!(hash(&a).unwrap(), hash(&b).unwrap());
    }
}
