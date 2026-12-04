use super::Db;
use crate::types::Outbound;
use crate::util::unix_now;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use tracing::warn;

const MAX_BACKOFF_SECS: i64 = 300;
const BASE_BACKOFF_SECS: i64 = 10;
const TRADE_RECORD_TTL_SECS: i64 = 7 * 86_400;
const DEFAULT_TTL_SECS: i64 = 86_400;

impl Db {
    pub fn enqueue_outbounds(&self, items: &[Outbound]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let now = unix_now();
        let conn = self.conn.lock().expect("db");
        let tx = conn.unchecked_transaction()?;
        for item in items {
            let payload = serde_json::to_string(item)?;
            tx.execute(
                "INSERT INTO outbound_queue (payload, created_at, attempts, next_retry_at)
                 VALUES (?1, ?2, 0, ?2)",
                params![payload, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn due_outbounds(&self, now: i64, limit: usize) -> Result<Vec<(i64, Outbound)>> {
        let conn = self.conn.lock().expect("db");
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare(
            "SELECT id, payload FROM outbound_queue
             WHERE next_retry_at <= ?1
             ORDER BY id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        let mut bad = Vec::new();
        for row in rows {
            let (id, payload) = row?;
            match serde_json::from_str::<Outbound>(&payload) {
                Ok(outbound) => out.push((id, outbound)),
                Err(error) => {
                    warn!(%error, outbox_id = id, "dropping unreadable outbox payload");
                    bad.push(id);
                }
            }
        }
        drop(stmt);
        for id in bad {
            conn.execute("DELETE FROM outbound_queue WHERE id = ?1", params![id])?;
        }
        Ok(out)
    }

    pub fn delete_outbound(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute("DELETE FROM outbound_queue WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn bump_outbound_retry(&self, id: i64, now: i64) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let row: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT payload, created_at, attempts FROM outbound_queue WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((payload, created_at, attempts)) = row else {
            return Ok(());
        };
        let is_trade_record = matches!(
            serde_json::from_str::<Outbound>(&payload),
            Ok(Outbound::TradeRecord(_))
        );
        let max_age = if is_trade_record {
            TRADE_RECORD_TTL_SECS
        } else {
            DEFAULT_TTL_SECS
        };
        if attempts >= 5 && now.saturating_sub(created_at) >= max_age {
            conn.execute("DELETE FROM outbound_queue WHERE id = ?1", params![id])?;
            return Ok(());
        }
        let next_attempts = attempts.saturating_add(1);
        let exp = u32::try_from(attempts.clamp(0, 5)).unwrap_or(5);
        let backoff = BASE_BACKOFF_SECS
            .saturating_mul(1_i64 << exp)
            .min(MAX_BACKOFF_SECS);
        let next_retry_at = now.saturating_add(backoff);
        conn.execute(
            "UPDATE outbound_queue SET attempts = ?1, next_retry_at = ?2 WHERE id = ?3",
            params![next_attempts, next_retry_at, id],
        )?;
        Ok(())
    }
}
