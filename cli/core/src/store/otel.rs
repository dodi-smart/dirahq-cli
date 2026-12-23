//! Reduced OpenTelemetry rows (DIRASH-0085, DIRASH-0090).

use super::{enum_str, Store};
use crate::otel::compare::{Input, TranscriptRequest};
use crate::otel::reduce::{
    ApiRequest, DecisionSource, Kind, Metric, MetricPoint, Outcome, Reduced, Source, ToolCall,
};
use crate::stored_at::StoredAt;
use crate::tokens::TokenTurn;
use crate::Error;
use dira_contract::Harness;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::Row;
use time::OffsetDateTime;

/// How far a forward target has read. One count per table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtelCursor {
    pub requests: i64,
    pub tools: i64,
    pub points: i64,
}

/// Rows a batch added. A resent record adds none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OtelWritten {
    pub requests: u64,
    pub tools: u64,
    pub points: u64,
}

/// More rows than this in one table are pruned, whatever their age.
const MAX_ROWS: i64 = 500_000;

const REQUEST_COLUMNS: &str = "seq, id, at, session_id, prompt_id, request_id, model, source, \
    outcome, status_code, attempt, duration_ms, input, output, cache_read, cache_create, \
    cache_create_1h, fast, cost_usd";

fn request_row(r: &SqliteRow) -> ApiRequest {
    ApiRequest {
        id: r.get("id"),
        at: r.get::<StoredAt, _>("at").0,
        session_id: r.get("session_id"),
        prompt_id: r.get("prompt_id"),
        request_id: r.get("request_id"),
        model: r.get("model"),
        source: r.get::<Option<&str>, _>("source").and_then(Source::parse),
        outcome: Outcome::parse(r.get("outcome")).unwrap_or(Outcome::Error),
        status_code: r.get("status_code"),
        attempt: r.get("attempt"),
        duration_ms: r.get("duration_ms"),
        input: r.get("input"),
        output: r.get("output"),
        cache_read: r.get("cache_read"),
        cache_create: r.get("cache_create"),
        cache_create_1h: r.get("cache_create_1h"),
        fast: r.get("fast"),
        cost_usd: r.get("cost_usd"),
    }
}

async fn requests_after(
    db: &mut sqlx::SqliteConnection,
    seq: i64,
    limit: i64,
) -> Result<Vec<(i64, ApiRequest)>, Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {REQUEST_COLUMNS} FROM otel_api_requests WHERE seq > ?1 ORDER BY seq LIMIT ?2"
    )))
    .bind(seq)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("seq"), request_row(r)))
        .collect())
}

async fn tools_after(
    db: &mut sqlx::SqliteConnection,
    seq: i64,
    limit: i64,
) -> Result<Vec<(i64, ToolCall)>, Error> {
    let rows = sqlx::query(
        "SELECT seq, id, at, session_id, prompt_id, tool, outcome, decision_source, duration_ms
         FROM otel_tool_calls WHERE seq > ?1 ORDER BY seq LIMIT ?2",
    )
    .bind(seq)
    .bind(limit)
    .fetch_all(db)
    .await?;
    let read = |r: &SqliteRow| ToolCall {
        id: r.get("id"),
        at: r.get::<StoredAt, _>("at").0,
        session_id: r.get("session_id"),
        prompt_id: r.get("prompt_id"),
        tool: r.get("tool"),
        outcome: Outcome::parse(r.get("outcome")).unwrap_or(Outcome::Error),
        decision_source: r
            .get::<Option<&str>, _>("decision_source")
            .and_then(DecisionSource::parse),
        duration_ms: r.get("duration_ms"),
        use_id: None,
    };
    Ok(rows.iter().map(|r| (r.get("seq"), read(r))).collect())
}

impl Store {
    /// Store one reduced export. A record already stored is left as it is.
    pub async fn record_otel(&self, batch: &Reduced) -> Result<OtelWritten, Error> {
        let harness = enum_str(&Harness::ClaudeCode);
        let mut out = OtelWritten::default();
        let mut tx = self.pool.begin().await?;
        for r in &batch.requests {
            out.requests += sqlx::query(
                "INSERT INTO otel_api_requests (id, at, session_id, harness, prompt_id, request_id,
                    model, source, outcome, status_code, attempt, duration_ms, input, output,
                    cache_read, cache_create, cache_create_1h, fast, cost_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                    ?17, ?18, ?19)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&r.id)
            .bind(StoredAt(r.at))
            .bind(&r.session_id)
            .bind(&harness)
            .bind(&r.prompt_id)
            .bind(&r.request_id)
            .bind(&r.model)
            .bind(r.source.map(Source::as_str))
            .bind(r.outcome.as_str())
            .bind(r.status_code)
            .bind(r.attempt)
            .bind(r.duration_ms)
            .bind(r.input)
            .bind(r.output)
            .bind(r.cache_read)
            .bind(r.cache_create)
            .bind(r.cache_create_1h)
            .bind(r.fast)
            .bind(r.cost_usd)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        for t in &batch.tools {
            out.tools += sqlx::query(
                "INSERT INTO otel_tool_calls (id, at, session_id, harness, prompt_id, tool,
                    outcome, decision_source, duration_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&t.id)
            .bind(StoredAt(t.at))
            .bind(&t.session_id)
            .bind(&harness)
            .bind(&t.prompt_id)
            .bind(&t.tool)
            .bind(t.outcome.as_str())
            .bind(t.decision_source.map(DecisionSource::as_str))
            .bind(t.duration_ms)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        for p in &batch.points {
            out.points += sqlx::query(
                "INSERT INTO otel_metric_points (id, at, started_at, session_id, harness, metric,
                    kind, model, value)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&p.id)
            .bind(StoredAt(p.at))
            .bind(p.started_at.map(StoredAt))
            .bind(&p.session_id)
            .bind(&harness)
            .bind(p.metric.as_str())
            .bind(p.kind.map(Kind::as_str))
            .bind(&p.model)
            .bind(p.value)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        tx.commit().await?;
        Ok(out)
    }

    /// The newest row of each table: where a new target starts, so adding one
    /// never sends history.
    pub async fn otel_head(&self) -> Result<OtelCursor, Error> {
        // The sequence, not MAX(seq): it survives a prune that empties a table.
        let mut out = OtelCursor::default();
        for r in sqlx::query("SELECT name, seq FROM sqlite_sequence WHERE name LIKE 'otel_%'")
            .fetch_all(&self.pool)
            .await?
        {
            let seq = r.get("seq");
            match r.get("name") {
                "otel_api_requests" => out.requests = seq,
                "otel_tool_calls" => out.tools = seq,
                "otel_metric_points" => out.points = seq,
                _ => {}
            }
        }
        Ok(out)
    }

    /// The events past `cursor`, and the cursor after them. One snapshot: a
    /// batch committed meanwhile is wholly in it or wholly not.
    pub async fn otel_events_after(
        &self,
        cursor: OtelCursor,
        limit: i64,
    ) -> Result<(OtelCursor, Vec<ApiRequest>, Vec<ToolCall>), Error> {
        let mut tx = self.pool.begin().await?;
        let requests = requests_after(&mut tx, cursor.requests, limit).await?;
        let tools = tools_after(&mut tx, cursor.tools, limit).await?;
        tx.commit().await?;
        let next = OtelCursor {
            requests: requests.last().map_or(cursor.requests, |r| r.0),
            tools: tools.last().map_or(cursor.tools, |t| t.0),
            ..cursor
        };
        let requests = requests.into_iter().map(|r| r.1).collect();
        Ok((next, requests, tools.into_iter().map(|t| t.1).collect()))
    }

    pub async fn otel_points_after(
        &self,
        seq: i64,
        limit: i64,
    ) -> Result<Vec<(i64, MetricPoint)>, Error> {
        let rows = sqlx::query(
            "SELECT seq, id, at, started_at, session_id, metric, kind, model, value
             FROM otel_metric_points WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        )
        .bind(seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let point = MetricPoint {
                    id: r.get("id"),
                    at: r.get::<StoredAt, _>("at").0,
                    started_at: r.get::<Option<StoredAt>, _>("started_at").map(|t| t.0),
                    session_id: r.get("session_id"),
                    metric: Metric::parse(r.get("metric"))?,
                    kind: r.get::<Option<&str>, _>("kind").and_then(Kind::parse),
                    model: r.get("model"),
                    value: r.get("value"),
                };
                Some((r.get("seq"), point))
            })
            .collect())
    }

    /// Rows a target at `cursor` has not sent: `(events, metric points)`.
    pub async fn otel_backlog(&self, cursor: OtelCursor) -> Result<(u64, u64), Error> {
        let r = sqlx::query(
            "SELECT (SELECT COUNT(*) FROM otel_api_requests WHERE seq > ?1)
                  + (SELECT COUNT(*) FROM otel_tool_calls WHERE seq > ?2) AS events,
                    (SELECT COUNT(*) FROM otel_metric_points WHERE seq > ?3) AS points",
        )
        .bind(cursor.requests)
        .bind(cursor.tools)
        .bind(cursor.points)
        .fetch_one(&self.pool)
        .await?;
        Ok((
            r.get::<i64, _>("events") as u64,
            r.get::<i64, _>("points") as u64,
        ))
    }

    /// Delete rows older than `cutoff`, sent or not, and all but the newest
    /// [`MAX_ROWS`] of each table.
    pub async fn prune_otel(&self, cutoff: OffsetDateTime) -> Result<u64, Error> {
        let mut deleted = 0;
        for sql in [
            "DELETE FROM otel_api_requests WHERE at < ?1
                OR seq <= (SELECT MAX(seq) FROM otel_api_requests) - ?2",
            "DELETE FROM otel_tool_calls WHERE at < ?1
                OR seq <= (SELECT MAX(seq) FROM otel_tool_calls) - ?2",
            "DELETE FROM otel_metric_points WHERE at < ?1
                OR seq <= (SELECT MAX(seq) FROM otel_metric_points) - ?2",
        ] {
            deleted += sqlx::query(sql)
                .bind(StoredAt(cutoff))
                .bind(MAX_ROWS)
                .execute(&self.pool)
                .await?
                .rows_affected();
        }
        Ok(deleted)
    }

    /// Finished tool calls since `since` whose approval is known, and how many
    /// of them ran without asking the person.
    pub async fn otel_approvals_since(&self, since: OffsetDateTime) -> Result<(u64, u64), Error> {
        let r = sqlx::query(
            "SELECT COUNT(*) AS known, COALESCE(SUM(decision_source <> 'user'), 0) AS unasked
             FROM otel_tool_calls
             WHERE at >= ?1 AND decision_source IS NOT NULL AND outcome <> 'rejected'",
        )
        .bind(StoredAt(since))
        .fetch_one(&self.pool)
        .await?;
        Ok((
            r.get::<i64, _>("known") as u64,
            r.get::<i64, _>("unasked") as u64,
        ))
    }

    /// Both sides of `dira otel compare`, for the window from `since` and, when
    /// given, one session.
    ///
    /// The two sources stamp a request at slightly different moments, so one that
    /// falls inside the window on either side is read on both.
    pub async fn otel_compare_input(
        &self,
        since: OffsetDateTime,
        session: Option<&str>,
    ) -> Result<Input, Error> {
        let mut out = Input::default();
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {REQUEST_COLUMNS} FROM otel_api_requests
             WHERE (?2 IS NULL OR session_id = ?2) AND (at >= ?1 OR request_id IN
                (SELECT request_id FROM token_usage WHERE at >= ?1 AND request_id IS NOT NULL))
             ORDER BY at"
        )))
        .bind(StoredAt(since))
        .bind(session)
        .fetch_all(&self.pool)
        .await?;
        out.telemetry = rows.iter().map(request_row).collect();

        let rows = sqlx::query(
            "SELECT id, request_id, at, session_id, model, input, output, cache_read,
                    cache_create, cache_create_1h, COALESCE(est_cost, 0.0) AS est_cost
             FROM token_usage
             WHERE (?2 IS NULL OR session_id = ?2) AND (at >= ?1 OR request_id IN
                (SELECT request_id FROM otel_api_requests WHERE at >= ?1 AND request_id IS NOT NULL))
             ORDER BY at",
        )
        .bind(StoredAt(since))
        .bind(session)
        .fetch_all(&self.pool)
        .await?;
        let n = |r: &SqliteRow, c: &str| r.get::<i64, _>(c) as u64;
        out.transcript = rows
            .iter()
            .map(|r| TranscriptRequest {
                session_id: r.get("session_id"),
                est_cost_usd: r.get("est_cost"),
                turn: TokenTurn {
                    id: r.get("id"),
                    request_id: r.get("request_id"),
                    at: r.get("at"),
                    model: r.get("model"),
                    input: n(r, "input"),
                    output: n(r, "output"),
                    cache_read: n(r, "cache_read"),
                    cache_create: n(r, "cache_create"),
                    cache_create_1h: n(r, "cache_create_1h"),
                    cwd: None,
                },
            })
            .collect();

        for r in sqlx::query(
            "SELECT session_id, MIN(at) AS at FROM
                (SELECT session_id, at FROM otel_api_requests
                 UNION ALL SELECT session_id, at FROM otel_tool_calls
                 UNION ALL SELECT session_id, at FROM otel_metric_points)
             GROUP BY session_id",
        )
        .fetch_all(&self.pool)
        .await?
        {
            out.telemetry_since
                .insert(r.get("session_id"), r.get::<StoredAt, _>("at").0);
        }
        out.captured = sqlx::query(
            "SELECT session_id FROM events UNION SELECT session_id FROM token_usage
             UNION SELECT session_id FROM session_history",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| r.get("session_id"))
        .collect();
        Ok(out)
    }

    /// Claude Code's active seconds since `since`, per session: `(id, user, cli)`.
    pub async fn otel_active_time(
        &self,
        since: OffsetDateTime,
        session: Option<&str>,
    ) -> Result<Vec<(String, f64, f64)>, Error> {
        Ok(sqlx::query(
            "SELECT session_id,
                    SUM(CASE WHEN kind = 'user' THEN value ELSE 0.0 END) AS user,
                    SUM(CASE WHEN kind = 'cli' THEN value ELSE 0.0 END) AS cli
             FROM otel_metric_points
             WHERE metric = 'active_time' AND at >= ?1 AND (?2 IS NULL OR session_id = ?2)
             GROUP BY session_id",
        )
        .bind(StoredAt(since))
        .bind(session)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| (r.get("session_id"), r.get("user"), r.get("cli")))
        .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::Duration;

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_798_064_800).unwrap()
    }

    fn batch(id: &str, at: OffsetDateTime) -> Reduced {
        Reduced {
            requests: vec![ApiRequest {
                id: id.into(),
                at,
                session_id: "s1".into(),
                prompt_id: None,
                request_id: Some("req_1".into()),
                model: Some("claude-haiku-5-5".into()),
                source: Some(Source::Subagent),
                outcome: Outcome::Ok,
                status_code: None,
                attempt: None,
                duration_ms: Some(5),
                input: Some(1),
                output: Some(2),
                cache_read: Some(3),
                cache_create: Some(4),
                cache_create_1h: Some(4),
                fast: true,
                cost_usd: Some(0.5),
            }],
            tools: vec![ToolCall {
                id: id.into(),
                at,
                session_id: "s1".into(),
                prompt_id: Some("p".into()),
                tool: "Bash".into(),
                outcome: Outcome::Ok,
                decision_source: Some(DecisionSource::Hook),
                duration_ms: Some(9),
                use_id: None,
            }],
            points: vec![MetricPoint {
                id: id.into(),
                at,
                started_at: Some(at - Duration::seconds(60)),
                session_id: "s1".into(),
                metric: Metric::ActiveTime,
                kind: Some(Kind::User),
                model: None,
                value: 1.25,
            }],
            decisions: vec![],
        }
    }

    #[tokio::test]
    async fn a_resent_export_is_stored_once_and_reads_back() {
        let store = Store::open_in_memory().await.unwrap();
        let b = batch("a", now());
        let one = OtelWritten {
            requests: 1,
            tools: 1,
            points: 1,
        };
        assert_eq!(store.record_otel(&b).await.unwrap(), one);
        assert_eq!(store.record_otel(&b).await.unwrap(), OtelWritten::default());
        // The same request, logged again, is its own row.
        assert_eq!(store.record_otel(&batch("b", now())).await.unwrap(), one);

        let start = OtelCursor::default();
        let (next, rows, tools) = store.otel_events_after(start, 10).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], b.requests[0]);
        assert_eq!(tools[0], b.tools[0]);
        assert_eq!(
            store.otel_points_after(0, 10).await.unwrap()[0].1,
            b.points[0]
        );
        let (_, rest, _) = store.otel_events_after(next, 10).await.unwrap();
        assert!(rest.is_empty());
        let (_, rows, _) = store.otel_events_after(start, 1).await.unwrap();
        assert_eq!(rows.len(), 1);
    }

    /// Every word the reducer can produce is one the schema takes.
    #[tokio::test]
    async fn the_schema_takes_every_word_and_no_other() {
        let store = Store::open_in_memory().await.unwrap();
        let mut b = Reduced::default();
        let base = batch("x", now());
        for (i, s) in Source::ALL.iter().enumerate() {
            b.requests.push(ApiRequest {
                id: format!("r{i}"),
                source: Some(*s),
                ..base.requests[0].clone()
            });
        }
        for o in Outcome::ALL {
            for d in DecisionSource::ALL {
                b.tools.push(ToolCall {
                    id: format!("{o:?}{d:?}"),
                    outcome: *o,
                    decision_source: Some(*d),
                    ..base.tools[0].clone()
                });
            }
        }
        for m in Metric::ALL {
            for k in Kind::ALL {
                b.points.push(MetricPoint {
                    id: format!("{m:?}{k:?}"),
                    metric: *m,
                    kind: Some(*k),
                    ..base.points[0].clone()
                });
            }
        }
        store.record_otel(&b).await.unwrap();
        let mut bad = base;
        bad.requests[0].outcome = Outcome::Rejected;
        assert!(store.record_otel(&bad).await.is_err());
    }

    #[tokio::test]
    async fn a_prune_that_empties_a_table_never_rewinds_a_cursor() {
        let store = Store::open_in_memory().await.unwrap();
        store
            .record_otel(&batch("old", now() - Duration::days(20)))
            .await
            .unwrap();
        let head = store.otel_head().await.unwrap();
        assert_eq!(
            head,
            OtelCursor {
                requests: 1,
                tools: 1,
                points: 1
            }
        );
        assert_eq!(
            store.prune_otel(now() - Duration::days(14)).await.unwrap(),
            3
        );
        assert_eq!(store.otel_head().await.unwrap(), head);
        store.record_otel(&batch("new", now())).await.unwrap();
        assert_eq!(store.otel_events_after(head, 10).await.unwrap().1.len(), 1);
        assert_eq!(store.otel_backlog(head).await.unwrap(), (2, 1));
        assert_eq!(
            store.prune_otel(now() - Duration::days(14)).await.unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn a_request_at_the_edge_of_the_window_is_read_on_both_sides() {
        let store = Store::open_in_memory().await.unwrap();
        // The transcript stamps the request just before midnight, telemetry just after.
        store.record_otel(&batch("a", now())).await.unwrap();
        let turn = TokenTurn {
            id: "line".into(),
            request_id: Some("req_1".into()),
            at: StoredAt(now() - Duration::seconds(2)).text().unwrap(),
            model: "claude-haiku-5-5".into(),
            input: 1,
            output: 2,
            cache_read: 3,
            cache_create: 4,
            cache_create_1h: 0,
            cwd: None,
        };
        store.upsert_token_usage(&turn, "s1", None).await.unwrap();
        let i = store
            .otel_compare_input(now() - Duration::seconds(1), None)
            .await
            .unwrap();
        assert_eq!((i.telemetry.len(), i.transcript.len()), (1, 1));
        assert!(i.captured.contains("s1"));
        // `at` of the metric counts as telemetry having begun.
        assert_eq!(i.telemetry_since["s1"], now());
        let other = store
            .otel_compare_input(now() - Duration::seconds(1), Some("s2"))
            .await
            .unwrap();
        assert!(other.telemetry.is_empty() && other.transcript.is_empty());
    }
}
