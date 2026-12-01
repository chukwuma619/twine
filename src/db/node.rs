use super::Db;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

impl Db {
    pub fn fiber_pubkey(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db");
        let value = conn
            .query_row("SELECT pubkey FROM fiber_node WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(value)
    }

    pub fn fiber_addresses(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().expect("db");
        let raw: Option<String> = conn
            .query_row("SELECT addresses FROM fiber_node WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()?;
        decode_fiber_addresses(raw.as_deref())
    }

    /// An empty address list keeps the previous multiaddrs when the pubkey is unchanged.
    pub fn set_fiber_node(&self, pubkey: &str, addresses: &[String]) -> Result<()> {
        let same_node = self.fiber_pubkey()?.as_deref() == Some(pubkey);
        let kept = if addresses.is_empty() && same_node {
            self.fiber_addresses()?
        } else {
            addresses.to_vec()
        };
        let encoded = serde_json::to_string(&kept).context("fiber node multiaddrs")?;
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "INSERT INTO fiber_node (id, pubkey, addresses) VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET pubkey = excluded.pubkey, addresses = excluded.addresses",
            params![pubkey, encoded],
        )?;
        Ok(())
    }

    /// Updates multiaddrs only when `pubkey` is the pinned node.
    /// An empty list keeps the addresses already stored.
    pub fn update_pinned_addresses(&self, pubkey: &str, addresses: &[String]) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let Some((saved, _)) = fiber_node_row(&conn)? else {
            return Ok(());
        };
        if saved != pubkey || addresses.is_empty() {
            return Ok(());
        }
        write_fiber_node(&conn, &saved, addresses)
    }
}

fn fiber_node_row(conn: &Connection) -> Result<Option<(String, Vec<String>)>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT pubkey, addresses FROM fiber_node WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match row {
        Some((pubkey, raw)) => Ok(Some((pubkey, decode_fiber_addresses(Some(raw.as_str()))?))),
        None => Ok(None),
    }
}

fn write_fiber_node(conn: &Connection, pubkey: &str, addresses: &[String]) -> Result<()> {
    let encoded = serde_json::to_string(addresses).context("fiber node multiaddrs")?;
    conn.execute(
        "INSERT INTO fiber_node (id, pubkey, addresses) VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET pubkey = excluded.pubkey, addresses = excluded.addresses",
        params![pubkey, encoded],
    )?;
    Ok(())
}

fn decode_fiber_addresses(raw: Option<&str>) -> Result<Vec<String>> {
    let Some(raw) = raw.filter(|value| !value.is_empty()) else {
        return Ok(Vec::new());
    };
    serde_json::from_str(raw).context("fiber node multiaddrs")
}
