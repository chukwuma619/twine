mod events;
mod node;
mod orders;
mod preimage;
mod solvers;
mod trades;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use rusqlite::Connection;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        {
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.create()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        let db = Self {
            conn: Mutex::new(Connection::open_in_memory()?),
        };
        db.create()?;
        Ok(db)
    }

    fn create(&self) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute("PRAGMA foreign_keys = ON", [])?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS orders (
                id TEXT PRIMARY KEY,
                side TEXT NOT NULL,
                maker_nostr TEXT NOT NULL,
                maker_fiber TEXT NOT NULL,
                available_shannons INTEGER NOT NULL,
                fiat_currency TEXT NOT NULL,
                price_per_ckb TEXT NOT NULL,
                min TEXT NOT NULL,
                max TEXT NOT NULL,
                status TEXT NOT NULL,
                hold_secs INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS trades (
                id TEXT PRIMARY KEY,
                order_id TEXT NOT NULL,
                seller_nostr TEXT NOT NULL,
                seller_fiber TEXT NOT NULL,
                buyer_nostr TEXT NOT NULL,
                buyer_fiber TEXT NOT NULL,
                fiat_amount TEXT NOT NULL,
                shannons INTEGER NOT NULL,
                state TEXT NOT NULL,
                hold_payment_hash TEXT,
                hold_invoice TEXT,
                payout_invoice TEXT,
                payout_payment_hash TEXT,
                hold_received_at INTEGER,
                hold_created_at INTEGER,
                buyer_fiber_addr TEXT,
                hold_expires_at_ms INTEGER,
                fiat_acknowledged INTEGER NOT NULL DEFAULT 0,
                fiat_opened INTEGER NOT NULL DEFAULT 0,
                fiat_sent_at INTEGER,
                chat_key_shared INTEGER NOT NULL DEFAULT 0,
                release_prompted INTEGER NOT NULL DEFAULT 0,
                outcome TEXT,
                FOREIGN KEY(order_id) REFERENCES orders(id)
            );
            CREATE TABLE IF NOT EXISTS preimages (
                payment_hash TEXT PRIMARY KEY,
                preimage TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS processed_events (
                event_id TEXT PRIMARY KEY
            );
            CREATE TABLE IF NOT EXISTS fiber_node (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                pubkey TEXT NOT NULL,
                addresses TEXT NOT NULL DEFAULT '[]'
            );
            ",
        )?;
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN hold_created_at INTEGER", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN buyer_fiber_addr TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN hold_expires_at_ms INTEGER",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN fiat_acknowledged INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN fiat_sent_at INTEGER", []);
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN chat_key_shared INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN release_prompted INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN outcome TEXT", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN solver_evidence TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN evidence_pending INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN claim_margin_ms INTEGER", []);
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN final_tlc_expiry_delta_ms INTEGER",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN fiat_opened INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // Backfill: fiat instructions were offered once the trade left awaiting-route.
        let _ = conn.execute(
            "UPDATE trades SET fiat_opened = 1
             WHERE fiat_sent_at IS NOT NULL
                OR state IN (
                    'waiting-fiat', 'fiat-sent', 'awaiting-invoice',
                    'releasing', 'settled'
                )",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE orders ADD COLUMN payment_method TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute("ALTER TABLE orders DROP COLUMN payment_details", []);
        let _ = conn.execute("DROP TABLE IF EXISTS payment_methods", []);
        let _ = conn.execute("DROP TABLE IF EXISTS supported_payment_methods", []);
        for column in [
            "payment_method_id",
            "payment_kind",
            "payment_label",
            "payment_currency",
        ] {
            let _ = conn.execute(&format!("ALTER TABLE trades DROP COLUMN {column}"), []);
        }
        let _ = conn.execute(
            "ALTER TABLE fiber_node ADD COLUMN addresses TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN assigned_solver TEXT", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN dispute_status TEXT", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN dispute_by TEXT", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN resolution TEXT", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN seal_challenge TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN coordinator INTEGER NOT NULL DEFAULT 0",
            [],
        );
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS solvers (
                pubkey TEXT PRIMARY KEY,
                permission TEXT NOT NULL
            );
            ",
        )?;
        Ok(())
    }
}

pub(super) fn read_u64(value: i64, column: usize) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

pub(super) fn read_shannons(value: i64, column: usize) -> rusqlite::Result<u128> {
    u128::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}
