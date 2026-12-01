use super::Db;
use anyhow::Result;
use rusqlite::params;

impl Db {
    pub fn mark_event(&self, event_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("db");
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO processed_events (event_id) VALUES (?1)",
            params![event_id],
        )?;
        Ok(inserted == 1)
    }

    /// Drop a claimed event id so a decrypt or handle failure can be retried.
    pub fn unmark_event(&self, event_id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "DELETE FROM processed_events WHERE event_id = ?1",
            params![event_id],
        )?;
        Ok(())
    }
}
