use super::{Db, read_shannons, read_u64};
use crate::types::{Order, OrderStatus, Phase};
use crate::util::i64_from_shannons;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

impl Db {
    pub fn insert_order(&self, order: &Order) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO orders (
                id, side, maker_nostr, maker_fiber,
                available_shannons, fiat_currency, price_per_ckb, min, max,
                status, hold_secs, payment_method
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                order.id,
                order.side,
                order.maker_nostr,
                order.maker_fiber,
                i64_from_shannons(order.available_shannons)?,
                order.fiat_currency,
                order.price_per_ckb,
                order.min,
                order.max,
                order.status,
                i64::try_from(order.hold_secs).context("hold does not fit sqlite integer")?,
                order.payment_method,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_order(&self, id: &str) -> Result<Option<Order>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare(
            "SELECT id, side, maker_nostr, maker_fiber,
                    available_shannons, fiat_currency, price_per_ckb, min, max,
                    status, hold_secs, payment_method
             FROM orders WHERE id = ?1",
        )?;
        let order = stmt
            .query_row(params![id], |row| {
                Ok(Order {
                    id: row.get(0)?,
                    side: row.get(1)?,
                    maker_nostr: row.get(2)?,
                    maker_fiber: row.get(3)?,
                    available_shannons: read_shannons(row.get(4)?, 4)?,
                    fiat_currency: row.get(5)?,
                    price_per_ckb: row.get(6)?,
                    min: row.get(7)?,
                    max: row.get(8)?,
                    status: row.get(9)?,
                    hold_secs: read_u64(row.get(10)?, 10)?,
                    reserved_shannons: 0,
                    payment_method: row.get(11)?,
                })
            })
            .optional()?;
        let Some(mut order) = order else {
            return Ok(None);
        };
        order.reserved_shannons = reserved_shannons_for(&conn, id)?;
        Ok(Some(order))
    }

    pub fn orders(&self) -> Result<Vec<Order>> {
        let ids = {
            let conn = self.conn.lock().expect("db");
            let mut stmt = conn.prepare("SELECT id FROM orders ORDER BY id")?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?
        };
        ids.iter()
            .map(|id| {
                self.get_order(id)?
                    .with_context(|| format!("order {id} disappeared"))
            })
            .collect()
    }

    /// Mark an order canceled only while it has no open trade, and clear the book.
    pub fn cancel_order(&self, id: &str) -> Result<()> {
        let states = open_states();
        let marks = vec!["?"; states.len()].join(",");
        let sql = format!(
            "UPDATE orders SET status = ?, available_shannons = 0
             WHERE id = ? AND status = ?
             AND NOT EXISTS (
                 SELECT 1 FROM trades
                 WHERE trades.order_id = orders.id AND trades.state IN ({marks})
             )"
        );
        let canceled = OrderStatus::Canceled.as_str();
        let open = OrderStatus::Open.as_str();
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&canceled, &id, &open];
        for state in &states {
            values.push(state);
        }
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(&sql, rusqlite::params_from_iter(values.iter().copied()))?;
        if updated == 1 {
            return Ok(());
        }
        if open_trades_for(&conn, id)? > 0 {
            bail!("order has an open trade");
        }
        bail!("order is not open");
    }
}

fn open_states() -> Vec<&'static str> {
    Phase::open_phases()
        .iter()
        .map(|phase| phase.as_str())
        .collect()
}

fn reserved_shannons_for(conn: &Connection, order_id: &str) -> Result<u128> {
    let states = open_states();
    let marks = vec!["?"; states.len()].join(",");
    let sql = format!(
        "SELECT COALESCE(SUM(shannons), 0) FROM trades WHERE order_id = ? AND state IN ({marks})"
    );
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&order_id];
    for state in &states {
        values.push(state);
    }
    let total: i64 = conn.query_row(
        &sql,
        rusqlite::params_from_iter(values.iter().copied()),
        |row| row.get(0),
    )?;
    Ok(read_shannons(total, 0)?)
}

fn open_trades_for(conn: &Connection, order_id: &str) -> Result<i64> {
    let states = open_states();
    let marks = vec!["?"; states.len()].join(",");
    let sql = format!("SELECT COUNT(*) FROM trades WHERE order_id = ? AND state IN ({marks})");
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&order_id];
    for state in &states {
        values.push(state);
    }
    let count = conn.query_row(
        &sql,
        rusqlite::params_from_iter(values.iter().copied()),
        |row| row.get(0),
    )?;
    Ok(count)
}
pub(super) fn add_available(conn: &Connection, order_id: &str, shannons: u128) -> Result<()> {
    let shannons = i64_from_shannons(shannons)?;
    let current: i64 = conn
        .query_row(
            "SELECT available_shannons FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .with_context(|| format!("order {order_id} not found"))?;
    let restored = current
        .checked_add(shannons)
        .context("order available balance overflow")?;
    conn.execute(
        "UPDATE orders SET available_shannons = ?1 WHERE id = ?2",
        params![restored, order_id],
    )?;
    Ok(())
}
