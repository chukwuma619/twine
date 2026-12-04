use super::{Db, current_action_event, read_shannons, read_u64};
use crate::types::{Order, OrderStatus, Phase};
use crate::util::i64_from_shannons;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

impl Db {
    /// Insert `order`, or return the order this gift wrap already inserted.
    pub fn insert_order(&self, order: &Order) -> Result<Order> {
        let source = current_action_event();
        let conn = self.conn.lock().expect("db");
        let tx = conn.unchecked_transaction()?;
        if let Some(event_id) = source.as_deref()
            && let Some(existing) = order_by_source(&tx, event_id)?
        {
            return Ok(existing);
        }
        tx.execute(
            "INSERT INTO orders (
                id, side, maker_nostr, maker_fiber,
                available_shannons, fiat_currency, price_per_ckb, min, max,
                status, hold_secs, payment_method, source_event
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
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
                source,
            ],
        )?;
        tx.commit()?;
        Ok(order.clone())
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
        let states = open_states();
        let marks = vec!["?"; states.len()].join(",");
        let sql = format!(
            "SELECT o.id, o.side, o.maker_nostr, o.maker_fiber,
                    o.available_shannons, o.fiat_currency, o.price_per_ckb, o.min, o.max,
                    o.status, o.hold_secs, o.payment_method,
                    COALESCE(SUM(CASE WHEN t.state IN ({marks}) THEN t.shannons ELSE 0 END), 0)
             FROM orders o
             LEFT JOIN trades t ON t.order_id = o.id
             GROUP BY o.id
             ORDER BY o.id"
        );
        let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(states.len());
        for state in &states {
            values.push(state);
        }
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values.iter().copied()), |row| {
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
                reserved_shannons: read_shannons(row.get(12)?, 12)?,
                payment_method: row.get(11)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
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

fn order_by_source(conn: &Connection, event_id: &str) -> Result<Option<Order>> {
    let mut stmt = conn.prepare(
        "SELECT id, side, maker_nostr, maker_fiber,
                available_shannons, fiat_currency, price_per_ckb, min, max,
                status, hold_secs, payment_method
         FROM orders WHERE source_event = ?1",
    )?;
    let order = stmt
        .query_row(params![event_id], |row| {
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
    order.reserved_shannons = reserved_shannons_for(conn, &order.id)?;
    Ok(Some(order))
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
