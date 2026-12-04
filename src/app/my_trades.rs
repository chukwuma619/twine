use crate::engine::Engine;
use crate::fiber::FiberRpc;
use crate::types::{Envelope, Phase, TRADES};
use crate::types::{Outbound, TradeSnapshot, TradesPayload};
use anyhow::Result;

/// Safely under NIP-44's 65,535-byte plaintext limit after rumor JSON wrapping.
const MAX_TRADES_ENVELOPE_BYTES: usize = 48_000;

pub(crate) fn on_my_trades<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
) -> Result<Vec<Outbound>> {
    let mut trades = engine.db.trades_for_party(sender)?;
    trades.sort_by_key(|trade| {
        let open = trade
            .phase()
            .ok()
            .is_some_and(|phase| Phase::open_phases().contains(&phase));
        !open
    });
    let mut snapshots = Vec::new();
    for trade in trades {
        let Some(order) = engine.db.get_order(&trade.order_id)? else {
            continue;
        };
        let hold_secs = trade
            .payout_invoice
            .as_deref()
            .map(|invoice| crate::util::hold_secs_for_payout(invoice, order.hold_secs))
            .unwrap_or(order.hold_secs);
        snapshots.push(TradeSnapshot::from_trade(
            &trade,
            &order.fiat_currency,
            hold_secs,
            &order.payment_method,
            engine.db.assigned_solver(&trade.id)?,
        ));
    }
    chunk_trade_replies(sender, snapshots)
}

pub(crate) fn chunk_trade_replies(
    sender: &str,
    snapshots: Vec<TradeSnapshot>,
) -> Result<Vec<Outbound>> {
    if snapshots.is_empty() {
        return Ok(vec![Outbound::Reply {
            to: sender.to_string(),
            envelope: Envelope::new(TRADES).with_payload(TradesPayload { trades: Vec::new() })?,
        }]);
    }
    let mut replies = Vec::new();
    let mut batch: Vec<TradeSnapshot> = Vec::new();
    for snapshot in snapshots {
        batch.push(snapshot);
        let envelope = Envelope::new(TRADES).with_payload(TradesPayload {
            trades: batch.clone(),
        })?;
        let size = serde_json::to_vec(&envelope)?.len();
        if size > MAX_TRADES_ENVELOPE_BYTES && batch.len() > 1 {
            let overflow = batch.pop().expect("len > 1");
            replies.push(Outbound::Reply {
                to: sender.to_string(),
                envelope: Envelope::new(TRADES).with_payload(TradesPayload { trades: batch })?,
            });
            batch = vec![overflow];
        }
    }
    if !batch.is_empty() {
        replies.push(Outbound::Reply {
            to: sender.to_string(),
            envelope: Envelope::new(TRADES).with_payload(TradesPayload { trades: batch })?,
        });
    }
    Ok(replies)
}
