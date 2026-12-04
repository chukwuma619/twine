use crate::engine::{Engine, cant_do};
use crate::fiber::FiberRpc;
use crate::nostr::canonical_party;
use crate::state::{apply_take, same_nostr};
use crate::types::{Envelope, Phase, Side, TakePayload};
use crate::types::{Outbound, Trade};
use crate::util::unix_now;
use anyhow::{Result, anyhow};
use uuid::Uuid;

pub(crate) async fn on_take<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let payload: TakePayload = match envelope.decode_payload() {
        Ok(payload) => payload,
        Err(_) => return Ok(vec![cant_do(sender, None, "invalid take payload")]),
    };
    if engine.solver_is(sender) {
        return Ok(vec![cant_do(
            sender,
            None,
            "the solver cannot post or take",
        )]);
    }
    let Some(order) = engine.db.get_order(&payload.order_id)? else {
        return Ok(vec![cant_do(sender, None, "order not found")]);
    };
    if !order.is_open() {
        return Ok(vec![cant_do(sender, None, "order is not open")]);
    }
    if same_nostr(sender, &order.maker_nostr) {
        return Ok(vec![cant_do(
            sender,
            None,
            "you cannot take your own order",
        )]);
    }
    let Some(side) = Side::parse(&order.side) else {
        return Ok(vec![cant_do(sender, None, "order side is invalid")]);
    };
    if side != Side::Sell {
        return Ok(vec![cant_do(sender, None, "only a sell post can be taken")]);
    }
    match apply_take(Phase::Pending) {
        crate::types::Decision::Ok(Phase::WaitingHold) => {}
        crate::types::Decision::Reject(reason) => return Ok(vec![cant_do(sender, None, reason)]),
        _ => return Ok(vec![cant_do(sender, None, "cannot take this order")]),
    }
    let shannons = match validate_take_amount(&payload, &order) {
        Ok(value) => value,
        Err(reason) => return Ok(vec![cant_do(sender, None, &reason)]),
    };
    let invoice = payload
        .invoice
        .as_deref()
        .map(str::trim)
        .filter(|invoice| !invoice.is_empty())
        .map(ToOwned::to_owned);
    let Some(invoice) = invoice else {
        return Ok(vec![cant_do(sender, None, "payout invoice is required")]);
    };
    let trade_id = Uuid::new_v4().to_string();
    let (seller_nostr, buyer_nostr) =
        (canonical_party(&order.maker_nostr), canonical_party(sender));
    let created_at = unix_now();
    let trade = Trade {
        id: trade_id.clone(),
        order_id: order.id.clone(),
        seller_nostr,
        seller_fiber: String::new(),
        buyer_nostr,
        buyer_fiber: String::new(),
        fiat_amount: payload.fiat_amount,
        shannons,
        state: Phase::WaitingInvoice.as_str().into(),
        hold_payment_hash: None,
        hold_invoice: None,
        payout_invoice: None,
        payout_payment_hash: None,
        hold_received_at: None,
        hold_created_at: Some(created_at),
        buyer_fiber_addr: None,
        hold_expires_at_ms: None,
        claim_margin_ms: None,
        final_tlc_expiry_delta_ms: None,
        fiat_acknowledged: false,
        fiat_opened: false,
        fiat_sent_at: None,
        chat_key_shared: false,
        release_prompted: false,
        outcome: None,
        dispute_status: None,
        dispute_by: None,
        resolution: None,
        seal_challenge: None,
        coordinator: engine.coordinator(),
    };
    let trade = match engine.db.commit_take(&trade) {
        Ok(trade) => trade,
        Err(error) => return Ok(vec![cant_do(sender, None, &error.to_string())]),
    };
    match engine.bind_buyer_hold(&trade, &invoice).await {
        Ok(Ok(outbound)) => Ok(outbound),
        Ok(Err(reason)) => {
            if still_waiting_invoice(engine, &trade.id)? {
                engine
                    .db
                    .rollback_take(&trade.order_id, &trade.id, "", trade.shannons)?;
            }
            Ok(vec![cant_do(sender, Some(trade.id), &reason)])
        }
        Err(error) => {
            if still_waiting_invoice(engine, &trade.id)? {
                engine
                    .db
                    .rollback_take(&trade.order_id, &trade.id, "", trade.shannons)
                    .map_err(|rollback| {
                        anyhow!("bind failed: {error:#}; rollback after bind failed: {rollback:#}")
                    })?;
            }
            Err(error)
        }
    }
}

fn still_waiting_invoice<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    trade_id: &str,
) -> Result<bool> {
    let Some(current) = engine.db.get_trade(trade_id)? else {
        return Ok(false);
    };
    Ok(current.phase().ok() == Some(Phase::WaitingInvoice))
}

fn validate_take_amount(
    payload: &TakePayload,
    order: &crate::types::Order,
) -> Result<u128, String> {
    crate::app::order::validate_take(
        &payload.fiat_amount,
        &order.min,
        &order.max,
        &order.price_per_ckb,
        order.available_shannons,
    )
    .map_err(|error| error.to_string())
}
