use super::orders::add_available;
use super::{Db, current_action_event, read_shannons, read_u64};
use crate::types::{OrderStatus, Phase, Trade};
use crate::util::i64_from_shannons;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

const TRADE_COLUMNS: &str = "id, order_id, seller_nostr, seller_fiber, buyer_nostr, buyer_fiber, \
     fiat_amount, shannons, state, hold_payment_hash, hold_invoice, payout_invoice, \
     payout_payment_hash, hold_received_at, hold_created_at, buyer_fiber_addr, \
     hold_expires_at_ms, claim_margin_ms, final_tlc_expiry_delta_ms, fiat_acknowledged, \
     fiat_opened, fiat_sent_at, chat_key_shared, release_prompted, outcome, \
     dispute_status, dispute_by, resolution, seal_challenge, coordinator";

impl Db {
    /// Debit the order and insert the trade, or return the trade this gift wrap
    /// already inserted. A replay does not debit twice. The hold hash may still
    /// be empty. The buyer's preimage is never stored here.
    pub fn commit_take(&self, trade: &Trade) -> Result<Trade> {
        let source = current_action_event();
        let shannons = i64_from_shannons(trade.shannons)?;
        let conn = self.conn.lock().expect("db");
        let tx = conn.unchecked_transaction()?;
        if let Some(event_id) = source.as_deref()
            && let Some(existing) = trade_by_source(&tx, event_id)?
        {
            return Ok(existing);
        }
        let open: i64 = tx.query_row(
            "SELECT COUNT(*) FROM trades
             WHERE order_id = ?1 AND state NOT IN (?2, ?3, ?4)",
            params![
                trade.order_id,
                Phase::Settled.as_str(),
                Phase::Canceled.as_str(),
                Phase::Expired.as_str(),
            ],
            |row| row.get(0),
        )?;
        if open != 0 {
            bail!("this post already has an open trade");
        }
        let updated = tx.execute(
            "UPDATE orders SET available_shannons = available_shannons - ?1
             WHERE id = ?2 AND status = ?3 AND available_shannons >= ?1",
            params![shannons, trade.order_id, OrderStatus::Open.as_str()],
        )?;
        if updated != 1 {
            bail!("order cannot fund this take");
        }
        tx.execute(
            "INSERT INTO trades (
                id, order_id, seller_nostr, seller_fiber, buyer_nostr, buyer_fiber,
                fiat_amount, shannons, state, hold_payment_hash, hold_invoice,
                payout_invoice, payout_payment_hash, hold_received_at, hold_created_at,
                buyer_fiber_addr, hold_expires_at_ms, claim_margin_ms, final_tlc_expiry_delta_ms,
                coordinator, source_event
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
            params![
                trade.id,
                trade.order_id,
                trade.seller_nostr,
                trade.seller_fiber,
                trade.buyer_nostr,
                trade.buyer_fiber,
                trade.fiat_amount,
                shannons,
                trade.state,
                trade.hold_payment_hash,
                trade.hold_invoice,
                trade.payout_invoice,
                trade.payout_payment_hash,
                trade.hold_received_at,
                trade.hold_created_at,
                trade.buyer_fiber_addr,
                trade.hold_expires_at_ms,
                trade
                    .claim_margin_ms
                    .map(i64::try_from)
                    .transpose()
                    .context("claim margin does not fit sqlite")?,
                trade
                    .final_tlc_expiry_delta_ms
                    .map(i64::try_from)
                    .transpose()
                    .context("final tlc expiry delta does not fit sqlite")?,
                i64::try_from(trade.coordinator).context("coordinator does not fit sqlite")?,
                source,
            ],
        )?;
        tx.commit()?;
        Ok(trade.clone())
    }

    pub fn rollback_take(
        &self,
        order_id: &str,
        trade_id: &str,
        payment_hash: &str,
        shannons: u128,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM preimages WHERE payment_hash = ?1",
            params![payment_hash],
        )?;
        tx.execute("DELETE FROM trades WHERE id = ?1", params![trade_id])?;
        add_available(&tx, order_id, shannons)?;
        tx.commit()?;
        Ok(())
    }

    /// Close a trade. Credits `restore` only while the slice is still held.
    pub fn finish_trade(
        &self,
        order_id: &str,
        trade_id: &str,
        state: &str,
        restore: Option<u128>,
    ) -> Result<bool> {
        let phases = Phase::open_phases();
        let marks = vec!["?"; phases.len()].join(",");
        let sql = format!("UPDATE trades SET state = ? WHERE id = ? AND state IN ({marks})");
        let names: Vec<&str> = phases.iter().map(|phase| phase.as_str()).collect();
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&state, &trade_id];
        for name in &names {
            values.push(name);
        }
        let conn = self.conn.lock().expect("db");
        let tx = conn.unchecked_transaction()?;
        let updated = tx.execute(&sql, rusqlite::params_from_iter(values.iter().copied()))?;
        if updated == 1 {
            if let Some(shannons) = restore {
                add_available(&tx, order_id, shannons)?;
            }
            tx.commit()?;
            return Ok(true);
        }
        let found: Option<String> = tx
            .query_row(
                "SELECT id FROM trades WHERE id = ?1",
                params![trade_id],
                |row| row.get(0),
            )
            .optional()?;
        if found.is_none() {
            bail!("trade {trade_id} not found");
        }
        Ok(false)
    }

    /// Move into `refunding` only from a phase that still holds the slice.
    pub fn enter_refunding(&self, id: &str) -> Result<bool> {
        let phases = Phase::open_phases();
        let marks = vec!["?"; phases.len()].join(",");
        let refunding = Phase::Refunding.as_str();
        let sql = format!("UPDATE trades SET state = ? WHERE id = ? AND state IN ({marks})");
        let names: Vec<&str> = phases.iter().map(|phase| phase.as_str()).collect();
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&refunding, &id];
        for name in &names {
            values.push(name);
        }
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(&sql, rusqlite::params_from_iter(values.iter().copied()))?;
        if updated == 1 {
            return Ok(true);
        }
        let found: Option<String> = conn
            .query_row("SELECT id FROM trades WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .optional()?;
        if found.is_none() {
            bail!("trade {id} not found");
        }
        Ok(false)
    }

    pub fn insert_trade(&self, trade: &Trade) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "INSERT INTO trades (
                id, order_id, seller_nostr, seller_fiber, buyer_nostr, buyer_fiber,
                fiat_amount, shannons, state, hold_payment_hash, hold_invoice,
                payout_invoice, payout_payment_hash, hold_received_at, hold_created_at,
                buyer_fiber_addr, hold_expires_at_ms, claim_margin_ms, final_tlc_expiry_delta_ms,
                coordinator
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![
                trade.id,
                trade.order_id,
                trade.seller_nostr,
                trade.seller_fiber,
                trade.buyer_nostr,
                trade.buyer_fiber,
                trade.fiat_amount,
                i64_from_shannons(trade.shannons)?,
                trade.state,
                trade.hold_payment_hash,
                trade.hold_invoice,
                trade.payout_invoice,
                trade.payout_payment_hash,
                trade.hold_received_at,
                trade.hold_created_at,
                trade.buyer_fiber_addr,
                trade.hold_expires_at_ms,
                trade
                    .claim_margin_ms
                    .map(i64::try_from)
                    .transpose()
                    .context("claim margin does not fit sqlite")?,
                trade
                    .final_tlc_expiry_delta_ms
                    .map(i64::try_from)
                    .transpose()
                    .context("final tlc expiry delta does not fit sqlite")?,
                i64::try_from(trade.coordinator).context("coordinator does not fit sqlite")?,
            ],
        )?;
        Ok(())
    }

    pub fn get_trade(&self, id: &str) -> Result<Option<Trade>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt =
            conn.prepare(&format!("SELECT {TRADE_COLUMNS} FROM trades WHERE id = ?1"))?;
        let trade = stmt.query_row(params![id], row_to_trade).optional()?;
        Ok(trade)
    }

    pub fn open_trade_for_order(&self, order_id: &str) -> Result<Option<Trade>> {
        let states: Vec<&str> = Phase::open_phases()
            .iter()
            .map(|phase| phase.as_str())
            .collect();
        let marks = vec!["?"; states.len()].join(",");
        let sql = format!(
            "SELECT {TRADE_COLUMNS} FROM trades WHERE order_id = ? AND state IN ({marks}) LIMIT 1"
        );
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&order_id];
        for state in &states {
            values.push(state);
        }
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare(&sql)?;
        let trade = stmt
            .query_row(
                rusqlite::params_from_iter(values.iter().copied()),
                row_to_trade,
            )
            .optional()?;
        Ok(trade)
    }

    pub fn trades_in_states(&self, phases: &[Phase]) -> Result<Vec<Trade>> {
        let states: Vec<&str> = phases.iter().map(|phase| phase.as_str()).collect();
        let conn = self.conn.lock().expect("db");
        let marks = states.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT {TRADE_COLUMNS} FROM trades WHERE state IN ({marks})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(states.iter()), row_to_trade)?;
        let mut trades = Vec::new();
        for row in rows {
            trades.push(row?);
        }
        Ok(trades)
    }

    pub fn set_fiat_acknowledged(&self, id: &str, acknowledged: bool) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET fiat_acknowledged = ?1 WHERE id = ?2",
            params![i64::from(acknowledged), id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn mark_fiat_sent(&self, id: &str, at: i64) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET state = ?1, fiat_sent_at = ?2, fiat_opened = 1, release_prompted = 0 WHERE id = ?3",
            params![Phase::FiatSent.as_str(), at, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn set_fiat_opened(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET fiat_opened = 1 WHERE id = ?1",
            params![id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn set_fiat_sent_at(&self, id: &str, at: i64) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET fiat_sent_at = ?1 WHERE id = ?2",
            params![at, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    /// Stores the ciphertext. The chat is shared only when resolve echoes the challenge.
    pub fn save_solver_evidence(&self, id: &str, evidence: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET solver_evidence = ?1, evidence_pending = 1 WHERE id = ?2",
            params![evidence, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn solver_evidence(&self, id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db");
        let value = conn
            .query_row(
                "SELECT solver_evidence FROM trades WHERE id = ?1",
                params![id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(value.flatten())
    }

    /// Pending seal, and the solver it should be resent to.
    pub fn pending_solver_evidence(&self) -> Result<Vec<(String, String, Option<String>)>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare(
            "SELECT id, solver_evidence, assigned_solver FROM trades
             WHERE evidence_pending = 1 AND solver_evidence IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn evidence_is_pending(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("db");
        let pending: Option<i64> = conn
            .query_row(
                "SELECT evidence_pending FROM trades WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(pending == Some(1))
    }

    pub fn assigned_solver(&self, id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db");
        let value = conn
            .query_row(
                "SELECT assigned_solver FROM trades WHERE id = ?1",
                params![id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(value.flatten())
    }

    pub fn set_chat_key_shared(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET chat_key_shared = 1 WHERE id = ?1",
            params![id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn set_seal_challenge(&self, id: &str, challenge: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET seal_challenge = ?1 WHERE id = ?2",
            params![challenge, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn set_assigned_solver(&self, id: &str, solver: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET assigned_solver = ?1 WHERE id = ?2",
            params![solver, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn open_dispute(&self, id: &str, by: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET dispute_status = ?1, dispute_by = ?2
             WHERE id = ?3 AND dispute_status IS NULL",
            params![crate::types::DISPUTE_INITIATED, by, id],
        )?;
        if updated != 1 {
            bail!("trade {id} already has a dispute");
        }
        Ok(())
    }

    pub fn set_dispute_status(&self, id: &str, status: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET dispute_status = ?1 WHERE id = ?2",
            params![status, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    /// Closes the sidecar and records how the trade ended. The phase stays put.
    pub fn close_dispute(&self, id: &str, status: &str, resolution: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET dispute_status = ?1, resolution = ?2 WHERE id = ?3",
            params![status, resolution, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn disputes_for_solver(&self, pubkey: &str) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare(
            "SELECT id, dispute_status, assigned_solver FROM trades WHERE assigned_solver IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut held = Vec::new();
        for row in rows {
            let (id, status, solver) = row?;
            let Some(status) = status else {
                continue;
            };
            if crate::state::same_nostr(&solver, pubkey) {
                held.push((id, status));
            }
        }
        Ok(held)
    }

    /// Drops the assignee and the seal so another solver can take the case.
    pub fn release_assigned_solver(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET assigned_solver = NULL, solver_evidence = NULL, chat_key_shared = 0,
                evidence_pending = 0, seal_challenge = NULL,
                dispute_status = CASE WHEN dispute_status = ?2 THEN ?3 ELSE dispute_status END
             WHERE id = ?1",
            params![
                id,
                crate::types::DISPUTE_IN_PROGRESS,
                crate::types::DISPUTE_INITIATED
            ],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    /// A new solver needs a fresh seal. The previous ciphertext is dropped.
    pub fn clear_solver_evidence(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET solver_evidence = NULL, chat_key_shared = 0, evidence_pending = 0, seal_challenge = NULL WHERE id = ?1",
            params![id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn clear_evidence_pending(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "UPDATE trades SET evidence_pending = 0 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Stores the public outcome the first time. A later write does not replace it.
    pub fn set_outcome_once(&self, id: &str, outcome: &str, resolution: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET outcome = ?1, resolution = ?2 WHERE id = ?3 AND outcome IS NULL",
            params![outcome, resolution, id],
        )?;
        if updated == 1 {
            return Ok(true);
        }
        let found: Option<Option<String>> = conn
            .query_row(
                "SELECT outcome FROM trades WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if found.is_none() {
            bail!("trade {id} not found");
        }
        Ok(false)
    }

    pub fn set_release_prompted(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET release_prompted = 1 WHERE id = ?1",
            params![id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    /// Seller release, or a solver decision that the fiat arrived and the invoice can be paid.
    pub fn begin_release(&self, id: &str, now: i64) -> Result<bool> {
        let window =
            crate::constant::RELEASE_GRACE_SECS.saturating_add(crate::constant::SOLVER_WINDOW_SECS);
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE trades SET state = ?1, fiat_acknowledged = 1
             WHERE id = ?2
               AND outcome IS NULL
               AND (fiat_sent_at IS NULL OR fiat_sent_at + ?3 > ?4)
               AND (
                    state IN (?5, ?6)
                    OR (
                        state = ?7
                        AND dispute_status IN (?8, ?9)
                    )
               )",
            params![
                Phase::Releasing.as_str(),
                id,
                window,
                now,
                Phase::FiatSent.as_str(),
                Phase::AwaitingInvoice.as_str(),
                Phase::WaitingFiat.as_str(),
                crate::types::DISPUTE_INITIATED,
                crate::types::DISPUTE_IN_PROGRESS,
            ],
        )?;
        if updated == 1 {
            return Ok(true);
        }
        let found: Option<String> = conn
            .query_row("SELECT id FROM trades WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .optional()?;
        if found.is_none() {
            bail!("trade {id} not found");
        }
        Ok(false)
    }

    pub fn set_trade_state(&self, id: &str, state: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "UPDATE trades SET state = ?1 WHERE id = ?2",
            params![state, id],
        )?;
        Ok(())
    }

    pub fn transition_trade_state(
        &self,
        id: &str,
        allowed_from: &[Phase],
        to: Phase,
    ) -> Result<bool> {
        if allowed_from.is_empty() {
            return Ok(false);
        }
        let marks = vec!["?"; allowed_from.len()].join(",");
        let sql = format!("UPDATE trades SET state = ? WHERE id = ? AND state IN ({marks})");
        let to_str = to.as_str();
        let from_strs: Vec<&str> = allowed_from.iter().map(|phase| phase.as_str()).collect();
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&to_str, &id];
        for state in &from_strs {
            values.push(state);
        }
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(&sql, rusqlite::params_from_iter(values.iter().copied()))?;
        if updated == 1 {
            return Ok(true);
        }
        let found: Option<String> = conn
            .query_row("SELECT id FROM trades WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .optional()?;
        if found.is_none() {
            bail!("trade {id} not found");
        }
        Ok(false)
    }

    pub fn bind_hold_and_payout(
        &self,
        id: &str,
        payment_hash: &str,
        hold_invoice: &str,
        created_at: i64,
        payout_invoice: &str,
        final_delta_ms: u64,
    ) -> Result<()> {
        let final_delta =
            i64::try_from(final_delta_ms).context("final tlc expiry delta does not fit sqlite")?;
        let conn = self.conn.lock().expect("db");
        let tx = conn.unchecked_transaction()?;
        let updated = tx.execute(
            "UPDATE trades
             SET hold_payment_hash = ?1,
                 hold_invoice = ?2,
                 hold_created_at = ?3,
                 payout_invoice = ?4,
                 payout_payment_hash = NULL,
                 final_tlc_expiry_delta_ms = ?5,
                 state = ?6
             WHERE id = ?7 AND state = ?8",
            params![
                payment_hash,
                hold_invoice,
                created_at,
                payout_invoice,
                final_delta,
                Phase::WaitingHold.as_str(),
                id,
                Phase::WaitingInvoice.as_str(),
            ],
        )?;
        if updated != 1 {
            bail!("trade {id} is no longer waiting for an invoice");
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_hold_received_at(&self, id: &str, at: i64) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "UPDATE trades SET hold_received_at = ?1 WHERE id = ?2",
            params![at, id],
        )?;
        Ok(())
    }

    pub fn set_hold_expires_at_ms(&self, id: &str, expires_at_ms: i64) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "UPDATE trades SET hold_expires_at_ms = ?1 WHERE id = ?2",
            params![expires_at_ms, id],
        )?;
        Ok(())
    }

    pub fn set_hold_timing(
        &self,
        id: &str,
        expires_at_ms: i64,
        claim_margin_ms: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let claim = i64::try_from(claim_margin_ms).context("claim margin does not fit sqlite")?;
        conn.execute(
            "UPDATE trades SET hold_expires_at_ms = ?1, claim_margin_ms = ?2 WHERE id = ?3",
            params![expires_at_ms, claim, id],
        )?;
        Ok(())
    }

    pub fn set_hold_received(
        &self,
        id: &str,
        state: &str,
        at: i64,
        expires_at_ms: Option<i64>,
        claim_margin_ms: Option<u64>,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let claim = claim_margin_ms
            .map(|value| i64::try_from(value).context("claim margin does not fit sqlite"))
            .transpose()?;
        let updated = conn.execute(
            "UPDATE trades SET state = ?1, hold_received_at = ?2, hold_expires_at_ms = ?3, claim_margin_ms = COALESCE(?4, claim_margin_ms) WHERE id = ?5",
            params![state, at, expires_at_ms, claim, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn set_final_tlc_expiry_delta_ms(&self, id: &str, final_delta_ms: u64) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let value =
            i64::try_from(final_delta_ms).context("final tlc expiry delta does not fit sqlite")?;
        let updated = conn.execute(
            "UPDATE trades SET final_tlc_expiry_delta_ms = ?1 WHERE id = ?2",
            params![value, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }

    pub fn set_hold(
        &self,
        id: &str,
        payment_hash: &str,
        invoice: &str,
        created_at: i64,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "UPDATE trades SET hold_payment_hash = ?1, hold_invoice = ?2, hold_created_at = ?3 WHERE id = ?4",
            params![payment_hash, invoice, created_at, id],
        )?;
        Ok(())
    }

    pub fn trades_for_party(&self, pubkey: &str) -> Result<Vec<Trade>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare(&format!(
            "SELECT {TRADE_COLUMNS} FROM trades
             WHERE lower(seller_nostr) = lower(?1) OR lower(buyer_nostr) = lower(?1)
             ORDER BY id"
        ))?;
        let rows = stmt.query_map(params![pubkey], row_to_trade)?;
        let mut trades = Vec::new();
        for row in rows {
            trades.push(row?);
        }
        Ok(trades)
    }

    /// True when another trade already used this hold hash.
    /// A settled payment reveals the preimage, so the hash cannot be reused.
    pub fn hold_hash_used(&self, payment_hash: &str, except_trade: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("db");
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM trades
             WHERE id != ?1 AND hold_payment_hash IS NOT NULL
             AND lower(hold_payment_hash) = lower(?2)",
            params![except_trade, payment_hash],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn set_payout(&self, id: &str, invoice: &str, payment_hash: Option<&str>) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "UPDATE trades SET payout_invoice = ?1, payout_payment_hash = ?2 WHERE id = ?3",
            params![invoice, payment_hash, id],
        )?;
        Ok(())
    }

    pub fn set_payout_with_final_delta(
        &self,
        id: &str,
        invoice: &str,
        payment_hash: Option<&str>,
        final_delta_ms: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let final_delta =
            i64::try_from(final_delta_ms).context("final tlc expiry delta does not fit sqlite")?;
        conn.execute(
            "UPDATE trades SET payout_invoice = ?1, payout_payment_hash = ?2, final_tlc_expiry_delta_ms = ?3 WHERE id = ?4",
            params![invoice, payment_hash, final_delta, id],
        )?;
        Ok(())
    }

    pub fn delete_trade(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute("DELETE FROM trades WHERE id = ?1", params![id])?;
        Ok(())
    }
}

fn trade_by_source(conn: &Connection, event_id: &str) -> Result<Option<Trade>> {
    let sql = format!("SELECT {TRADE_COLUMNS} FROM trades WHERE source_event = ?1");
    conn.query_row(&sql, params![event_id], row_to_trade)
        .optional()
        .map_err(Into::into)
}

fn row_to_trade(row: &rusqlite::Row<'_>) -> rusqlite::Result<Trade> {
    Ok(Trade {
        id: row.get(0)?,
        order_id: row.get(1)?,
        seller_nostr: row.get(2)?,
        seller_fiber: row.get(3)?,
        buyer_nostr: row.get(4)?,
        buyer_fiber: row.get(5)?,
        fiat_amount: row.get(6)?,
        shannons: read_shannons(row.get(7)?, 7)?,
        state: row.get(8)?,
        hold_payment_hash: row.get(9)?,
        hold_invoice: row.get(10)?,
        payout_invoice: row.get(11)?,
        payout_payment_hash: row.get(12)?,
        hold_received_at: row.get(13)?,
        hold_created_at: row.get(14)?,
        buyer_fiber_addr: row.get(15)?,
        hold_expires_at_ms: row.get(16)?,
        claim_margin_ms: row
            .get::<_, Option<i64>>(17)?
            .map(|value| read_u64(value, 17))
            .transpose()?,
        final_tlc_expiry_delta_ms: row
            .get::<_, Option<i64>>(18)?
            .map(|value| read_u64(value, 18))
            .transpose()?,
        fiat_acknowledged: row.get::<_, i64>(19)? != 0,
        fiat_opened: row.get::<_, i64>(20)? != 0,
        fiat_sent_at: row.get(21)?,
        chat_key_shared: row.get::<_, i64>(22)? != 0,
        release_prompted: row.get::<_, i64>(23)? != 0,
        outcome: row.get(24)?,
        dispute_status: row.get(25)?,
        dispute_by: row.get(26)?,
        resolution: row.get(27)?,
        seal_challenge: row.get(28)?,
        coordinator: read_u64(row.get(29)?, 29)?,
    })
}

#[cfg(test)]
impl Db {
    pub fn set_trade_coordinator(&self, id: &str, coordinator: u64) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        let value = i64::try_from(coordinator).context("coordinator does not fit sqlite")?;
        let updated = conn.execute(
            "UPDATE trades SET coordinator = ?1 WHERE id = ?2",
            params![value, id],
        )?;
        if updated != 1 {
            bail!("trade {id} not found");
        }
        Ok(())
    }
}
