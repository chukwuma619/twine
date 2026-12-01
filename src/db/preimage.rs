use super::Db;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};

impl Db {
    pub fn insert_preimage(&self, payment_hash: &str, preimage: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "INSERT OR REPLACE INTO preimages (payment_hash, preimage) VALUES (?1, ?2)",
            params![payment_hash, preimage],
        )?;
        Ok(())
    }

    pub fn get_preimage(&self, payment_hash: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db");
        let value = conn
            .query_row(
                "SELECT preimage FROM preimages WHERE payment_hash = ?1",
                params![payment_hash],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value)
    }

    pub fn delete_preimage(&self, payment_hash: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "DELETE FROM preimages WHERE payment_hash = ?1",
            params![payment_hash],
        )?;
        Ok(())
    }
}
