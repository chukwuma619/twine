mod donations;
mod events;
mod node;
mod orders;
mod outbox;
mod preimage;
mod solvers;
mod trades;

pub(crate) use donations::Donation;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use rusqlite::Connection;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

tokio::task_local! {
    /// Nostr gift-wrap id of the action running on this task.
    /// Order and take writes store it so a replay continues that same row.
    pub static ACTION_EVENT: String;
}

pub fn current_action_event() -> Option<String> {
    ACTION_EVENT.try_with(|id| id.clone()).ok()
}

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
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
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
        conn.busy_timeout(Duration::from_secs(5))?;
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
                hold_secs INTEGER NOT NULL,
                payment_method TEXT NOT NULL DEFAULT '',
                source_event TEXT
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
                claim_margin_ms INTEGER,
                final_tlc_expiry_delta_ms INTEGER,
                fiat_acknowledged INTEGER NOT NULL DEFAULT 0,
                fiat_opened INTEGER NOT NULL DEFAULT 0,
                fiat_sent_at INTEGER,
                chat_key_shared INTEGER NOT NULL DEFAULT 0,
                release_prompted INTEGER NOT NULL DEFAULT 0,
                outcome TEXT,
                solver_evidence TEXT,
                evidence_pending INTEGER NOT NULL DEFAULT 0,
                assigned_solver TEXT,
                dispute_status TEXT,
                dispute_by TEXT,
                resolution TEXT,
                seal_challenge TEXT,
                coordinator INTEGER NOT NULL DEFAULT 0,
                source_event TEXT,
                FOREIGN KEY(order_id) REFERENCES orders(id)
            );
            CREATE TABLE IF NOT EXISTS preimages (
                payment_hash TEXT PRIMARY KEY,
                preimage TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS processed_events (
                event_id TEXT PRIMARY KEY,
                seen_at INTEGER NOT NULL DEFAULT 0,
                durable INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS fiber_node (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                pubkey TEXT NOT NULL,
                addresses TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE IF NOT EXISTS solvers (
                pubkey TEXT PRIMARY KEY,
                permission TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS donations (
                payment_hash TEXT PRIMARY KEY,
                invoice TEXT NOT NULL,
                shannons INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                paid_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS outbound_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                payload TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_retry_at INTEGER NOT NULL DEFAULT 0
            );
            ",
        )?;

        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version < 1 {
            migrate_v1(&conn)?;
            conn.pragma_update(None, "user_version", 1)?;
        }
        if version < 2 {
            migrate_v2(&conn)?;
            conn.pragma_update(None, "user_version", 2)?;
        }
        if version < 3 {
            migrate_v3(&conn)?;
            conn.pragma_update(None, "user_version", 3)?;
        }
        if version < 4 {
            migrate_v4(&conn)?;
            conn.pragma_update(None, "user_version", 4)?;
        }
        Ok(())
    }
}

fn migrate_v1(conn: &Connection) -> Result<()> {
    for (col, ddl) in [
        ("hold_created_at", "INTEGER"),
        ("buyer_fiber_addr", "TEXT"),
        ("hold_expires_at_ms", "INTEGER"),
        ("fiat_acknowledged", "INTEGER NOT NULL DEFAULT 0"),
        ("fiat_sent_at", "INTEGER"),
        ("chat_key_shared", "INTEGER NOT NULL DEFAULT 0"),
        ("release_prompted", "INTEGER NOT NULL DEFAULT 0"),
        ("outcome", "TEXT"),
        ("solver_evidence", "TEXT"),
        ("evidence_pending", "INTEGER NOT NULL DEFAULT 0"),
        ("claim_margin_ms", "INTEGER"),
        ("final_tlc_expiry_delta_ms", "INTEGER"),
        ("fiat_opened", "INTEGER NOT NULL DEFAULT 0"),
        ("assigned_solver", "TEXT"),
        ("dispute_status", "TEXT"),
        ("dispute_by", "TEXT"),
        ("resolution", "TEXT"),
        ("seal_challenge", "TEXT"),
        ("coordinator", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !has_column(conn, "trades", col)? {
            conn.execute(&format!("ALTER TABLE trades ADD COLUMN {col} {ddl}"), [])?;
        }
    }
    // Backfill: fiat instructions were offered once the trade left awaiting-route.
    conn.execute(
        "UPDATE trades SET fiat_opened = 1
         WHERE fiat_opened = 0
           AND (
               fiat_sent_at IS NOT NULL
               OR state IN (
                   'waiting-fiat', 'fiat-sent', 'awaiting-invoice',
                   'releasing', 'settled'
               )
           )",
        [],
    )?;
    if !has_column(conn, "orders", "payment_method")? {
        conn.execute(
            "ALTER TABLE orders ADD COLUMN payment_method TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if has_column(conn, "orders", "payment_details")? {
        conn.execute("ALTER TABLE orders DROP COLUMN payment_details", [])?;
    }
    conn.execute("DROP TABLE IF EXISTS payment_methods", [])?;
    conn.execute("DROP TABLE IF EXISTS supported_payment_methods", [])?;
    for column in [
        "payment_method_id",
        "payment_kind",
        "payment_label",
        "payment_currency",
    ] {
        if has_column(conn, "trades", column)? {
            conn.execute(&format!("ALTER TABLE trades DROP COLUMN {column}"), [])?;
        }
    }
    if !has_column(conn, "fiber_node", "addresses")? {
        conn.execute(
            "ALTER TABLE fiber_node ADD COLUMN addresses TEXT NOT NULL DEFAULT '[]'",
            [],
        )?;
    }
    Ok(())
}

fn migrate_v2(conn: &Connection) -> Result<()> {
    if !has_column(conn, "processed_events", "seen_at")? {
        conn.execute(
            "ALTER TABLE processed_events ADD COLUMN seen_at INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS outbound_queue (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payload TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            next_retry_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_trades_state ON trades(state);
        CREATE INDEX IF NOT EXISTS idx_trades_order_state ON trades(order_id, state);
        CREATE INDEX IF NOT EXISTS idx_trades_seller_lower ON trades(lower(seller_nostr));
        CREATE INDEX IF NOT EXISTS idx_trades_buyer_lower ON trades(lower(buyer_nostr));
        CREATE INDEX IF NOT EXISTS idx_trades_hold_hash_lower
            ON trades(lower(hold_payment_hash)) WHERE hold_payment_hash IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_trades_evidence_pending
            ON trades(evidence_pending) WHERE evidence_pending = 1;
        CREATE INDEX IF NOT EXISTS idx_processed_events_seen_at ON processed_events(seen_at);
        CREATE INDEX IF NOT EXISTS idx_outbound_queue_retry ON outbound_queue(next_retry_at);
        ",
    )?;
    Ok(())
}

fn migrate_v3(conn: &Connection) -> Result<()> {
    // Existing ids were fully handled. Only a claim from this process starts at 0.
    if !has_column(conn, "processed_events", "durable")? {
        conn.execute(
            "ALTER TABLE processed_events ADD COLUMN durable INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    if !has_column(conn, "orders", "source_event")? {
        conn.execute("ALTER TABLE orders ADD COLUMN source_event TEXT", [])?;
    }
    if !has_column(conn, "trades", "source_event")? {
        conn.execute("ALTER TABLE trades ADD COLUMN source_event TEXT", [])?;
    }
    conn.execute_batch(
        "
        CREATE UNIQUE INDEX IF NOT EXISTS idx_orders_source_event
            ON orders(source_event) WHERE source_event IS NOT NULL;
        CREATE UNIQUE INDEX IF NOT EXISTS idx_trades_source_event
            ON trades(source_event) WHERE source_event IS NOT NULL;
        ",
    )?;
    Ok(())
}

fn migrate_v4(conn: &Connection) -> Result<()> {
    if !has_column(conn, "donations", "paid_at")? {
        conn.execute("ALTER TABLE donations ADD COLUMN paid_at INTEGER", [])?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_donations_unpaid_expiry
            ON donations(expires_at) WHERE paid_at IS NULL",
        [],
    )?;
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for row in rows {
        if row?.eq_ignore_ascii_case(column) {
            return Ok(true);
        }
    }
    Ok(false)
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
