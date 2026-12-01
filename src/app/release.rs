use crate::engine::{Engine, cant_do, release_refusal};
use crate::fiber::FiberRpc;
use crate::state::apply_release;
use crate::types::Envelope;
use crate::types::Outbound;
use crate::util::unix_now;
use anyhow::Result;

pub(crate) async fn on_release<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let Some(trade_id) = envelope.trade_id.clone() else {
        return Ok(vec![cant_do(sender, None, "trade_id is required")]);
    };
    let Some(trade) = engine.db.get_trade(&trade_id)? else {
        return Ok(vec![cant_do(sender, Some(trade_id), "trade not found")]);
    };
    if let Some(outbound) = engine.refund_due_outbound(&trade).await? {
        return Ok(outbound);
    }
    if let Some(reason) = release_refusal(&trade, unix_now()) {
        return Ok(vec![cant_do(sender, Some(trade_id), reason)]);
    }
    let actor = engine.trade_actor(&trade, sender);
    let has_invoice = trade
        .payout_invoice
        .as_deref()
        .is_some_and(|invoice| !invoice.trim().is_empty());
    match apply_release(
        trade.phase()?,
        actor,
        has_invoice,
        trade.dispute_open(),
        trade.fiat_opened,
    ) {
        crate::types::Decision::Ok(_) => match engine.start_release(&trade.id)? {
            Ok(()) => {
                if trade.dispute_open() {
                    engine.db.close_dispute(
                        &trade.id,
                        crate::types::DISPUTE_RELEASED,
                        crate::types::RESOLUTION_SELLER_RELEASE,
                    )?;
                }
                engine.watch(&trade.id)?;
                Ok(Vec::new())
            }
            Err(reason) => Ok(vec![cant_do(sender, Some(trade_id), reason)]),
        },
        crate::types::Decision::Reject(reason) => Ok(vec![cant_do(sender, Some(trade_id), reason)]),
        crate::types::Decision::NoOp => Ok(Vec::new()),
    }
}
