use crate::app::order::validate_new_order;
use crate::engine::{Engine, cant_do};
use crate::fiber::FiberRpc;
use crate::nostr::canonical_party;
use crate::types::{Envelope, NewOrderPayload, OrderStatus, Side};
use crate::types::{Order, Outbound};
use anyhow::Result;
use uuid::Uuid;

pub(crate) async fn on_new_order<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let payload: NewOrderPayload = match envelope.decode_payload() {
        Ok(payload) => payload,
        Err(_) => return Ok(vec![cant_do(sender, None, "invalid new-order payload")]),
    };
    if engine.solver_is(sender) {
        return Ok(vec![cant_do(
            sender,
            None,
            "the solver cannot post or take",
        )]);
    }
    if Side::parse(payload.side.trim()) != Some(Side::Sell) {
        return Ok(vec![cant_do(sender, None, "side must be sell")]);
    }
    let payment_method = match crate::util::normalize_payment_method(&payload.payment_method) {
        Ok(method) => method,
        Err(error) => return Ok(vec![cant_do(sender, None, error)]),
    };
    let available = match validate_new_order(
        &payload.available_ckb,
        &payload.price_per_ckb,
        &payload.min,
        &payload.max,
        &payload.fiat_currency,
    ) {
        Ok(value) => value,
        Err(error) => return Ok(vec![cant_do(sender, None, &error.to_string())]),
    };
    let order = Order {
        id: Uuid::new_v4().to_string(),
        side: Side::Sell.as_str().to_string(),
        maker_nostr: canonical_party(sender),
        maker_fiber: String::new(),
        available_shannons: available,
        fiat_currency: payload.fiat_currency.trim().to_ascii_uppercase(),
        price_per_ckb: payload.price_per_ckb.trim().to_string(),
        min: payload.min.trim().to_string(),
        max: payload.max.trim().to_string(),
        status: OrderStatus::Open.as_str().into(),
        hold_secs: crate::constant::HOLD_SECS,
        reserved_shannons: 0,
        payment_method,
    };
    let order = engine.db.insert_order(&order)?;
    Ok(vec![Outbound::PublicOrder(order.public())])
}
