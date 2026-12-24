//! The anonymous analytics queue (DIRASH-0085, DIRASH-0097).

use super::Store;
use crate::Error;
use dira_contract::analytics::{AnalyticsEvent, AnalyticsKind};
use sqlx::Row;
use time::{Date, OffsetDateTime};

/// `meta` key: the random id this install counts under. Made with the first
/// event and deleted by [`Store::analytics_forget`].
const META_INSTALL_ID: &str = "analytics_install_id";

/// A random version 4 UUID, from the system's random source and nothing else.
fn random_uuid() -> Result<String, Error> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| Error::Crypto(format!("no random source: {e}")))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

fn day(at: Date) -> String {
    format!("{}-{:02}-{:02}", at.year(), u8::from(at.month()), at.day())
}

impl Store {
    /// Queue one event. The table keeps the newest 500.
    pub async fn analytics_push(&self, event: &AnalyticsKind) -> Result<(), Error> {
        // The name has its own column; the rest is the props.
        let mut props = serde_json::to_value(event).map_err(|e| Error::Config(e.to_string()))?;
        let name = props
            .as_object_mut()
            .and_then(|p| p.remove("name"))
            .and_then(|n| n.as_str().map(str::to_string))
            .unwrap_or_default();
        sqlx::query("INSERT INTO analytics_queue (day, name, props) VALUES (?1, ?2, ?3)")
            .bind(day(OffsetDateTime::now_utc().date()))
            .bind(name)
            .bind(props.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The oldest `limit` events. One this build cannot read is skipped; it goes
    /// when the ones after it do.
    pub async fn analytics_peek(&self, limit: usize) -> Result<Vec<AnalyticsEvent>, Error> {
        let rows =
            sqlx::query("SELECT id, day, name, props FROM analytics_queue ORDER BY id LIMIT ?1")
                .bind(limit as i64)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let mut props: serde_json::Value =
                    serde_json::from_str(&r.get::<String, _>("props")).ok()?;
                props
                    .as_object_mut()?
                    .insert("name".into(), r.get::<String, _>("name").into());
                Some(AnalyticsEvent {
                    id: r.get::<i64, _>("id").try_into().ok()?,
                    day: r.get("day"),
                    event: serde_json::from_value(props).ok()?,
                })
            })
            .collect())
    }

    /// Drop everything up to `id`: it was counted, or it never will be.
    pub async fn analytics_drop_through(&self, id: u32) -> Result<(), Error> {
        sqlx::query("DELETE FROM analytics_queue WHERE id <= ?1")
            .bind(i64::from(id))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Drop events from before `days` ago.
    pub async fn analytics_drop_older_than(&self, days: i64) -> Result<(), Error> {
        let first = OffsetDateTime::now_utc() - time::Duration::days(days);
        sqlx::query("DELETE FROM analytics_queue WHERE day < ?1")
            .bind(day(first.date()))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The id this install counts under, made on first use.
    pub async fn analytics_install_id(&self) -> Result<String, Error> {
        if let Some(id) = self.meta_get(META_INSTALL_ID).await? {
            return Ok(id);
        }
        let id = random_uuid()?;
        self.meta_set(META_INSTALL_ID, &id).await?;
        Ok(id)
    }

    /// Delete the queue and the install id. Counting again later starts as
    /// somebody new.
    pub async fn analytics_forget(&self) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM analytics_queue")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM meta WHERE key = ?1")
            .bind(META_INSTALL_ID)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dira_contract::analytics::{AnalyticsCommand, AnalyticsOutcome};

    fn ran(command: AnalyticsCommand) -> AnalyticsKind {
        AnalyticsKind::Command {
            command,
            outcome: AnalyticsOutcome::Ok,
            duration_ms: 12,
        }
    }

    #[tokio::test]
    async fn queued_events_come_back_in_order_and_are_dropped_by_id() {
        let store = Store::open_in_memory().await.unwrap();
        for c in [
            AnalyticsCommand::Status,
            AnalyticsCommand::Report,
            AnalyticsCommand::Doctor,
        ] {
            store.analytics_push(&ran(c)).await.unwrap();
        }
        // One from another build, which this one cannot read.
        sqlx::query("INSERT INTO analytics_queue (day, name) VALUES ('2026-12-23', 'later')")
            .execute(&store.pool)
            .await
            .unwrap();
        let got = store.analytics_peek(10).await.unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].event, ran(AnalyticsCommand::Status));
        assert_eq!(got[0].day, day(OffsetDateTime::now_utc().date()));
        store.analytics_drop_through(got[1].id).await.unwrap();
        let left = store.analytics_peek(10).await.unwrap();
        assert_eq!(left, got[2..]);
    }

    #[tokio::test]
    async fn an_old_event_is_dropped_and_a_recent_one_kept() {
        let store = Store::open_in_memory().await.unwrap();
        store
            .analytics_push(&ran(AnalyticsCommand::Status))
            .await
            .unwrap();
        store
            .analytics_push(&ran(AnalyticsCommand::Report))
            .await
            .unwrap();
        sqlx::query("UPDATE analytics_queue SET day = '2026-01-01' WHERE id = 1")
            .execute(&store.pool)
            .await
            .unwrap();
        store.analytics_drop_older_than(7).await.unwrap();
        let left = store.analytics_peek(10).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].event, ran(AnalyticsCommand::Report));
    }

    /// The id says nothing about the machine or the device: two stores beside
    /// each other get unrelated ones, and forgetting makes a new one.
    #[tokio::test]
    async fn the_install_id_is_random_and_forgotten_with_the_queue() {
        let (a, b) = (
            Store::open_in_memory().await.unwrap(),
            Store::open_in_memory().await.unwrap(),
        );
        for s in [&a, &b] {
            s.meta_set(crate::identity::META_PUBKEY, "same")
                .await
                .unwrap();
            s.meta_set(crate::identity::META_DEVICE_ID, "same")
                .await
                .unwrap();
        }
        let id = a.analytics_install_id().await.unwrap();
        assert_eq!(a.analytics_install_id().await.unwrap(), id, "kept");
        assert_ne!(b.analytics_install_id().await.unwrap(), id);
        assert_eq!((id.len(), &id[14..15]), (36, "4"), "{id}");

        a.analytics_push(&ran(AnalyticsCommand::Status))
            .await
            .unwrap();
        a.analytics_forget().await.unwrap();
        assert!(a.analytics_peek(10).await.unwrap().is_empty());
        assert_ne!(a.analytics_install_id().await.unwrap(), id);
    }
}
