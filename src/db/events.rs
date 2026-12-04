use super::Db;
use crate::util::unix_now;
use anyhow::Result;
use rusqlite::params;

impl Db {
    /// Claim an event id. `durable = 0` until `handle` finishes. `seen_at` is
    /// recorded for a later retention window and does not limit subscriptions.
    pub fn mark_event(&self, event_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("db");
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO processed_events (event_id, seen_at, durable) VALUES (?1, ?2, 0)",
            params![event_id, unix_now()],
        )?;
        Ok(inserted == 1)
    }

    /// Keep this id across restarts. A sealed id is not replayed.
    pub fn seal_event(&self, event_id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "UPDATE processed_events SET durable = 1 WHERE event_id = ?1",
            params![event_id],
        )?;
        Ok(())
    }

    /// Drop a claim that has not been sealed, so the gift wrap can be retried.
    pub fn unmark_event(&self, event_id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "DELETE FROM processed_events WHERE event_id = ?1 AND durable = 0",
            params![event_id],
        )?;
        Ok(())
    }

    /// Drop claims left by a process that died before `handle` finished.
    /// Sealed ids, including ones written before the durable column existed, stay.
    pub fn forget_unsealed_events(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("db");
        let deleted = conn.execute("DELETE FROM processed_events WHERE durable = 0", [])?;
        Ok(deleted)
    }
}
