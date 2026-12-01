use crate::engine::Engine;
use crate::fiber::FiberRpc;
use crate::types::{Envelope, TRADES};
use crate::types::{Outbound, TradeSnapshot, TradesPayload};
use anyhow::Result;

pub(crate) fn on_my_trades<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
) -> Result<Vec<Outbound>> {
    let trades = engine.db.trades_for_party(sender)?;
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
    Ok(vec![Outbound::Reply {
        to: sender.to_string(),
        envelope: Envelope::new(TRADES).with_payload(TradesPayload { trades: snapshots })?,
    }])
}
