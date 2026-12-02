use crate::constant::INVOICE_EXPIRY_SECS;
use crate::fiber::{ParsedInvoice, SendFailureKind, classify_send_failure, route_not_ready};
use crate::types::{
    CANT_DO, CantDoPayload, Envelope, Outbound, PAY_INVOICE, PayInvoicePayload, Phase,
};
use crate::types::{Order, Trade};
use crate::util::unix_now;
use anyhow::Result;
use tracing::warn;

pub(crate) fn party_replies(trade: &Trade, envelope: Envelope) -> Vec<Outbound> {
    vec![
        Outbound::Reply {
            to: trade.seller_nostr.clone(),
            envelope: envelope.clone(),
        },
        Outbound::Reply {
            to: trade.buyer_nostr.clone(),
            envelope,
        },
    ]
}

pub(crate) fn cant_do(to: &str, trade_id: Option<String>, reason: &str) -> Outbound {
    let mut envelope = Envelope::new(CANT_DO);
    envelope.trade_id = trade_id;
    envelope.payload = serde_json::to_value(CantDoPayload {
        reason: reason.to_string(),
    })
    .ok();
    Outbound::Reply {
        to: to.to_string(),
        envelope,
    }
}

pub(super) fn pay_invoice_replies(
    trade: &Trade,
    order: &Order,
    invoice: String,
    created_at: i64,
    hold_secs: u64,
    amounts: crate::util::HoldAmounts,
) -> Result<Vec<Outbound>> {
    let pay = Envelope::new(PAY_INVOICE)
        .with_trade(&trade.id)
        .with_payload(PayInvoicePayload {
            invoice,
            amount_shannons: trade.shannons.to_string(),
            invoice_shannons: amounts.invoice_shannons.to_string(),
            lock_shannons: amounts.lock_shannons.to_string(),
            routing_budget_shannons: amounts.routing_budget_shannons.to_string(),
            fee_shannons: amounts.fee_shannons.to_string(),
            buyer_fee_shannons: amounts.buyer_fee_shannons.to_string(),
            seller_fee_shannons: amounts.seller_fee_shannons.to_string(),
            order_id: order.id.clone(),
            seller_nostr: trade.seller_nostr.clone(),
            buyer_nostr: trade.buyer_nostr.clone(),
            lock_by: Some(created_at + INVOICE_EXPIRY_SECS as i64),
            hold_ends_at: Some(created_at + hold_secs as i64),
        })?;
    Ok(vec![
        Outbound::PublicOrder(order.public()),
        Outbound::Reply {
            to: trade.seller_nostr.clone(),
            envelope: pay.clone(),
        },
        Outbound::Reply {
            to: trade.buyer_nostr.clone(),
            envelope: pay,
        },
    ])
}

pub(super) fn same_hash(left: &str, right: &str) -> bool {
    left.trim().eq_ignore_ascii_case(right.trim())
}

pub(super) fn same_party(left: &Option<String>, right: &Option<String>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        (None, None) => true,
        _ => false,
    }
}

pub(super) fn payment_missing(error: &anyhow::Error) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("not found") || text.contains("no such")
}

pub(super) fn payout_window_closed(trade: &Trade) -> bool {
    trade
        .route_by()
        .is_some_and(|deadline| unix_now() >= deadline)
}

pub(super) const PAYOUT_NO_ROUTE: &str = "no route to the payout invoice. The wallet has to be able to receive, then send this invoice again. Do not send fiat until the trade asks for it";

const PAYOUT_REUSED_INVOICE: &str = "this payout invoice was already used on this hub. Create a fresh invoice with a new payment hash, then send it again";

pub(super) const FIAT_OWED_REASON: &str = "The buyer had already paid. The CKB is returning to the seller, who owes that fiat back. This desk cannot move the fiat.";

pub(super) const BUYER_UNPAID_REASON: &str =
    "The solver found the buyer did not pay. The CKB is returning to the seller.";

pub(super) const CHAT_KEY_REQUIRED: &str = "send this trade's chat to the solver. The solver cannot read this chat without it, so the solver cannot pay the buyer";

pub(super) const FIAT_WINDOW_CLOSED: &str = "the fiat window has closed. It has to leave 2 hours for the seller to release and 4 hours for the solver before Fiber can no longer start the payout";

pub(crate) const WINDOW_ENDED: &str = "the solver window has ended. The CKB returns to the seller";

pub(crate) const RECORD_ALREADY: &str = "this trade already has a public record";

/// Release stops once the 6-hour window has ended, or once a public record is stored.
pub(crate) fn release_refusal(trade: &Trade, now: i64) -> Option<&'static str> {
    if trade
        .solver_deadline()
        .is_some_and(|deadline| now >= deadline)
    {
        return Some(WINDOW_ENDED);
    }
    if trade.outcome.is_some() {
        return Some(RECORD_ALREADY);
    }
    None
}

pub(super) enum PayoutProbe {
    Ready { tlc_expiry_limit_ms: u64 },
    NoRoute(String),
    SessionExists(String),
    InvoiceExpired,
    WindowClosed,
    Later,
}

pub(super) fn probe_from_failure(failed_error: Option<&str>) -> PayoutProbe {
    match classify_send_failure(failed_error) {
        SendFailureKind::InvoiceExpired => PayoutProbe::InvoiceExpired,
        SendFailureKind::SessionExists => PayoutProbe::SessionExists(PAYOUT_REUSED_INVOICE.into()),
        SendFailureKind::NoRoute | SendFailureKind::ExpiryLimited => {
            PayoutProbe::NoRoute(PAYOUT_NO_ROUTE.into())
        }
        SendFailureKind::AttemptsInflight | SendFailureKind::Other => {
            if let Some(error) = failed_error {
                warn!(%error, "dry run failed");
            }
            PayoutProbe::Later
        }
    }
}

pub(super) fn probe_from_error(error: &anyhow::Error) -> PayoutProbe {
    let text = error.to_string();
    match classify_send_failure(Some(&text)) {
        SendFailureKind::InvoiceExpired => PayoutProbe::InvoiceExpired,
        SendFailureKind::SessionExists => PayoutProbe::SessionExists(PAYOUT_REUSED_INVOICE.into()),
        SendFailureKind::NoRoute | SendFailureKind::ExpiryLimited => {
            PayoutProbe::NoRoute(PAYOUT_NO_ROUTE.into())
        }
        SendFailureKind::AttemptsInflight => PayoutProbe::Later,
        SendFailureKind::Other if route_not_ready(error) => {
            PayoutProbe::NoRoute(PAYOUT_NO_ROUTE.into())
        }
        SendFailureKind::Other => {
            warn!(%error, "dry run could not be checked");
            PayoutProbe::Later
        }
    }
}

/// The solver window ended after fiat was marked sent, and nobody decided.
pub(crate) fn fiat_owed_timeout(trade: &Trade, now: i64) -> bool {
    if trade.fiat_sent_at.is_none() || trade.fiat_acknowledged || trade.outcome.is_some() {
        return false;
    }
    let Some(deadline) = trade.solver_deadline() else {
        return false;
    };
    if now < deadline {
        return false;
    }
    matches!(
        trade.phase().ok(),
        Some(Phase::FiatSent | Phase::AwaitingInvoice | Phase::Refunding | Phase::Expired)
    )
}

pub(super) fn refund_reason(reason: Option<&str>, fiat_acknowledged: bool) -> Option<String> {
    match (reason, fiat_acknowledged) {
        (Some(existing), true) => Some(format!("{existing} {FIAT_OWED_REASON}")),
        (None, true) => Some(FIAT_OWED_REASON.to_string()),
        (Some(existing), false) => Some(existing.to_string()),
        (None, false) => None,
    }
}

pub(super) const PAYOUT_INVOICE_EXPIRED: &str = "the payout invoice expired. The wallet cannot replace that payment hash, so the hold is returning the CKB to the seller";

pub(super) fn payout_invoice_ok(
    parsed: &ParsedInvoice,
    currency: &str,
    shannons: u128,
) -> Result<(), String> {
    if parsed.has_udt {
        return Err("payout invoice is a UDT invoice, not CKB".into());
    }
    if parsed.currency != currency {
        return Err("payout invoice currency does not match this node".into());
    }
    match parsed.amount {
        Some(amount) if amount == shannons => Ok(()),
        Some(amount) => Err(format!(
            "payout invoice must be for {shannons} shannons, got {amount}"
        )),
        None => Err("payout invoice amount is required".into()),
    }
}
