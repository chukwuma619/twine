use crate::constant::SHANNONS_PER_CKB;
use anyhow::{Context, Result};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn unix_now_ms() -> i64 {
    unix_now() * 1000
}

/// Fiber can fail a received TLC once the channel delta plus the channel-check
/// interval remains. The claim margin stops there so a payout cannot start after that.
pub fn claim_margin_ms(channel_tlc_expiry_delta_ms: Option<u64>) -> u64 {
    let delay = channel_tlc_expiry_delta_ms.unwrap_or(crate::constant::FIBER_TLC_EXPIRY_DELAY_MS);
    delay
        .saturating_add(crate::constant::FIBER_CHECK_CHANNELS_MS)
        .max(crate::constant::CLAIM_MARGIN_MS)
}

/// Extra shannons locked on the hold so the hub can pay Fiber's routing fee.
/// Unused budget on a direct channel stays in the hub's channel. There is no second hop.
pub fn routing_budget_shannons(principal: u128, fee_per_thousand: u64) -> u128 {
    if principal == 0 || fee_per_thousand == 0 {
        return 0;
    }
    principal
        .saturating_mul(u128::from(fee_per_thousand))
        .div_ceil(1_000)
}

/// Coordinator fee in shannons: `ceil(principal * percent / 100)`.
pub fn coordinator_fee_shannons(principal: u128, percent: u64) -> u128 {
    if principal == 0 || percent == 0 {
        return 0;
    }
    principal.saturating_mul(u128::from(percent)).div_ceil(100)
}

/// How the coordinator is split. An odd shannon stays on the seller's half.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeSplit {
    pub total_shannons: u128,
    pub buyer_shannons: u128,
    pub seller_shannons: u128,
    /// Principal minus the buyer's half.
    pub invoice_shannons: u128,
}

pub fn fee_split(principal: u128, percent: u64) -> Result<FeeSplit> {
    let total_shannons = coordinator_fee_shannons(principal, percent);
    let buyer_shannons = total_shannons / 2;
    let seller_shannons = total_shannons - buyer_shannons;
    let invoice_shannons = principal
        .checked_sub(buyer_shannons)
        .filter(|amount| *amount > 0)
        .context("coordinator leaves nothing for the buyer to receive")?;
    Ok(FeeSplit {
        total_shannons,
        buyer_shannons,
        seller_shannons,
        invoice_shannons,
    })
}

/// Buyer invoice amount for this split.
pub fn invoice_shannons(principal: u128, percent: u64) -> Result<u128> {
    Ok(fee_split(principal, percent)?.invoice_shannons)
}

/// Seller lock: principal, the seller's half, and the routing budget on the invoice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldAmounts {
    pub lock_shannons: u128,
    pub routing_budget_shannons: u128,
    pub fee_shannons: u128,
    pub buyer_fee_shannons: u128,
    pub seller_fee_shannons: u128,
    pub invoice_shannons: u128,
}

pub fn hold_amounts(principal: u128, via_trampoline: bool, percent: u64) -> Result<HoldAmounts> {
    let split = fee_split(principal, percent)?;
    let routing_rate = if via_trampoline {
        crate::constant::TRAMPOLINE_MAX_FEE_RATE
    } else {
        crate::constant::MAX_FEE_RATE
    };
    let routing_budget_shannons = routing_budget_shannons(split.invoice_shannons, routing_rate);
    let lock_shannons = principal
        .checked_add(split.seller_shannons)
        .and_then(|sum| sum.checked_add(routing_budget_shannons))
        .context("hold amount overflows")?;
    Ok(HoldAmounts {
        lock_shannons,
        routing_budget_shannons,
        fee_shannons: split.total_shannons,
        buyer_fee_shannons: split.buyer_shannons,
        seller_fee_shannons: split.seller_shannons,
        invoice_shannons: split.invoice_shannons,
    })
}

pub fn normalize_payment_method(value: &str) -> Result<String, &'static str> {
    let method = value.trim();
    if method.is_empty() {
        return Err("payment method is required");
    }
    if method.chars().count() > crate::constant::MAX_PAYMENT_METHOD_CHARS {
        return Err("payment method is too long");
    }
    if method.chars().any(|ch| ch.is_control()) {
        return Err("payment method contains an unsupported character");
    }
    Ok(method.to_string())
}

/// When the trade's clocks treat the hold as ending. A seller paying over many hops can
/// deliver the hold with a TLC that lasts days longer than the hold asked for; the clocks
/// keep the hold's own length so a failed trade refunds the seller on time. Ending earlier
/// is always safe: the TLC stays claimable until its real expiry.
pub fn hold_window_end_ms(tlc_expires_at_ms: i64, locked_at_secs: i64, hold_secs: u64) -> i64 {
    let own = locked_at_secs
        .saturating_add(i64::try_from(hold_secs).unwrap_or(i64::MAX))
        .saturating_mul(1000);
    tlc_expires_at_ms.min(own)
}

/// Hold length for this payout invoice. Trampoline invoices (attr 10) use at least
/// [crate::constant::TRAMPOLINE_HOLD_SECS]; plain invoices keep the order's hold.
pub fn hold_secs_for_payout(invoice: &str, order_hold_secs: u64) -> u64 {
    hold_secs_for_trampoline(
        crate::fiber::decode_hinted_invoice(invoice).is_ok(),
        order_hold_secs,
    )
}

pub fn hold_secs_for_trampoline(via_trampoline: bool, order_hold_secs: u64) -> u64 {
    if via_trampoline {
        order_hold_secs.max(crate::constant::TRAMPOLINE_HOLD_SECS)
    } else {
        order_hold_secs
    }
}

/// Last second a payout can still start before Fiber drops the incoming TLC.
pub fn payout_deadline_secs(expires_at_ms: i64, claim_margin_ms: u64, final_delta_ms: u64) -> i64 {
    let needed =
        final_delta_ms.saturating_add(crate::constant::FIBER_RANDOM_EXPIRY_RESERVE_MS) as i64;
    expires_at_ms
        .saturating_sub(claim_margin_ms as i64)
        .saturating_sub(needed)
        / 1000
}

/// Last second the buyer may mark fiat sent.
///
/// Leaves the 2-hour release grace and the 4-hour solver window in front of
/// [payout_deadline_secs]. That routing deadline is at least [crate::constant::ROUTE_BUFFER_SECS]
/// before the hold ends, and longer when Fiber needs more TLC time.
pub fn fiat_deadline_secs(expires_at_ms: i64, claim_margin_ms: u64, final_delta_ms: u64) -> i64 {
    payout_deadline_secs(expires_at_ms, claim_margin_ms, final_delta_ms)
        .saturating_sub(crate::constant::RELEASE_GRACE_SECS)
        .saturating_sub(crate::constant::SOLVER_WINDOW_SECS)
}

/// Seconds a payout invoice must still be payable when the hold is created.
pub fn payout_invoice_must_last_secs(
    hold_secs: u64,
    claim_margin_ms: u64,
    final_delta_ms: u64,
) -> u64 {
    let slack_secs = (claim_margin_ms
        .saturating_add(final_delta_ms)
        .saturating_add(crate::constant::FIBER_RANDOM_EXPIRY_RESERVE_MS))
        / 1000;
    crate::constant::INVOICE_EXPIRY_SECS
        .saturating_add(hold_secs)
        .saturating_sub(slack_secs)
}

/// No expiry stays payable. Fiber still accepts an invoice at the exact expiry instant.
pub fn invoice_payable_through(expires_at_ms: Option<i64>, until_ms: i64) -> bool {
    match expires_at_ms {
        None => true,
        Some(expires_at_ms) => expires_at_ms >= until_ms,
    }
}

/// `tlc_expiry_limit` for this invoice, or a shorter invoice, or a refund.
pub fn payout_budget(
    expires_at_ms: i64,
    now_ms: i64,
    claim_margin_ms: u64,
    final_delta_ms: u64,
) -> PayoutBudget {
    let budget = expires_at_ms
        .saturating_sub(claim_margin_ms as i64)
        .saturating_sub(now_ms);
    let budget = u64::try_from(budget).unwrap_or(0);
    let needed = final_delta_ms.saturating_add(crate::constant::FIBER_RANDOM_EXPIRY_RESERVE_MS);
    let shortest = crate::constant::MIN_TLC_EXPIRY_LIMIT_MS
        .saturating_add(crate::constant::FIBER_RANDOM_EXPIRY_RESERVE_MS);
    if budget >= needed {
        PayoutBudget::Send {
            tlc_expiry_limit_ms: budget.min(crate::constant::MAX_TLC_EXPIRY_LIMIT_MS),
        }
    } else if budget >= shortest {
        PayoutBudget::ShorterInvoice
    } else {
        PayoutBudget::Refund
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayoutBudget {
    Send { tlc_expiry_limit_ms: u64 },
    ShorterInvoice,
    Refund,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AmountError {
    #[error("{0}")]
    Invalid(&'static str),
}

pub fn parse_decimal(value: &str, field: &'static str) -> Result<Decimal, AmountError> {
    let parsed = value
        .trim()
        .parse::<Decimal>()
        .map_err(|_| AmountError::Invalid(field))?;
    if parsed.is_sign_negative() {
        return Err(AmountError::Invalid(field));
    }
    Ok(parsed)
}

/// Donation amount in CKB. Exact shannons, at least 1,000 CKB, and small enough to store.
pub fn parse_donation_ckb(raw: &str) -> Result<u128, AmountError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 20 {
        return Err(AmountError::Invalid("amount_ckb"));
    }
    if !trimmed
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
        || trimmed.matches('.').count() > 1
        || trimmed.starts_with('.')
        || trimmed.ends_with('.')
    {
        return Err(AmountError::Invalid("amount_ckb"));
    }
    let (whole, frac) = match trimmed.split_once('.') {
        Some((whole, frac)) => (whole, frac),
        None => (trimmed, ""),
    };
    if whole.is_empty() || whole.len() > 11 || frac.len() > 8 {
        return Err(AmountError::Invalid("amount_ckb"));
    }
    if whole.len() > 1 && whole.starts_with('0') {
        return Err(AmountError::Invalid("amount_ckb"));
    }
    let whole: u128 = whole
        .parse()
        .map_err(|_| AmountError::Invalid("amount_ckb"))?;
    let frac_shannons = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<8}")
            .parse()
            .map_err(|_| AmountError::Invalid("amount_ckb"))?
    };
    let shannons = whole
        .checked_mul(SHANNONS_PER_CKB)
        .and_then(|value| value.checked_add(frac_shannons))
        .ok_or(AmountError::Invalid("amount_ckb"))?;
    if shannons < crate::constant::MIN_DONATION_SHANNONS || shannons > i64::MAX as u128 {
        return Err(AmountError::Invalid("amount_ckb"));
    }
    Ok(shannons)
}

pub fn ckb_to_shannons(ckb: Decimal) -> Result<u128, AmountError> {
    let shannons = (ckb * Decimal::from(SHANNONS_PER_CKB))
        .round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero);
    shannons
        .to_u128()
        .ok_or(AmountError::Invalid("available_ckb"))
}

pub fn shannons_to_ckb(shannons: u128) -> Decimal {
    Decimal::from(shannons) / Decimal::from(SHANNONS_PER_CKB)
}

pub fn shannons_to_ckb_string(shannons: u128) -> String {
    shannons_to_ckb(shannons).normalize().to_string()
}

pub fn fiat_to_shannons(fiat: Decimal, price_per_ckb: Decimal) -> Result<u128, AmountError> {
    if price_per_ckb.is_zero() {
        return Err(AmountError::Invalid("price_per_ckb"));
    }
    let ckb = fiat / price_per_ckb;
    ckb_to_shannons(ckb)
}

pub fn hex_u128(value: u128) -> String {
    format!("0x{value:x}")
}

pub fn hex_u64(value: u64) -> String {
    format!("0x{value:x}")
}

/// Fiber `connect_peer` multiaddr. Loopback and LAN addresses are refused.
#[cfg(test)]
pub fn parse_fiber_addr(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(trimmed) = value.map(str::trim).filter(|addr| !addr.is_empty()) else {
        return Ok(None);
    };
    if !trimmed.starts_with('/') {
        return Err("fiber listen address must be a multiaddr, like /ip4/1.2.3.4/tcp/8228".into());
    }
    if !fiber_addr_is_reachable(trimmed) {
        return Err(
            "fiber listen address must be reachable from the internet, not 127.0.0.1 or a LAN address. Connect your node to the hub instead".into(),
        );
    }
    Ok(Some(trimmed.to_string()))
}

pub fn fiber_addr_is_reachable(addr: &str) -> bool {
    let parts: Vec<&str> = addr
        .trim()
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let Some(protocol) = parts.first().copied() else {
        return false;
    };
    let Some(value) = parts.get(1).copied() else {
        return false;
    };
    match protocol {
        "ip4" | "ip6" => value
            .parse::<std::net::IpAddr>()
            .ok()
            .is_some_and(ip_is_reachable),
        "dns" | "dns4" | "dns6" => {
            let host = value.to_ascii_lowercase();
            host != "localhost" && !host.ends_with(".localhost")
        }
        "onion" | "onion3" => true,
        _ => false,
    }
}

fn ip_is_reachable(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_broadcast())
        }
        std::net::IpAddr::V6(ip) => {
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_unicast_link_local()
                || (ip.segments()[0] & 0xfe00) == 0xfc00)
        }
    }
}

pub fn i64_from_shannons(value: u128) -> Result<i64> {
    i64::try_from(value).context("trade amount does not fit sqlite integer")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_window_keeps_the_hold_length() {
        let locked_at = 1_000_000;
        let hold = crate::constant::HOLD_SECS;
        let own_end = (locked_at + hold as i64) * 1000;
        // A long seller route: the TLC lasts 132h, the trade still ends at 48h.
        let long_tlc = (locked_at + 132 * 3_600) * 1000;
        assert_eq!(hold_window_end_ms(long_tlc, locked_at, hold), own_end);
        // A TLC that ends first is kept: never later than the TLC.
        let short_tlc = own_end - 60_000;
        assert_eq!(hold_window_end_ms(short_tlc, locked_at, hold), short_tlc);
    }

    #[test]
    fn trampoline_payouts_use_the_longer_hold() {
        assert_eq!(
            hold_secs_for_trampoline(false, crate::constant::HOLD_SECS),
            crate::constant::HOLD_SECS
        );
        assert_eq!(
            hold_secs_for_trampoline(true, crate::constant::HOLD_SECS),
            crate::constant::TRAMPOLINE_HOLD_SECS
        );
        assert_eq!(crate::constant::TRAMPOLINE_HOLD_HOURS, 68);
        // About 11h for fiat on a 68h hold behind a 4h inbound channel.
        let claim_4h = claim_margin_ms(Some(crate::constant::FIBER_RANDOM_EXPIRY_RESERVE_MS));
        let window = fiat_deadline_secs(
            crate::constant::TRAMPOLINE_HOLD_SECS as i64 * 1_000,
            claim_4h,
            24 * 3_600 * 1_000 + crate::constant::TRAMPOLINE_SLACK_MS,
        );
        assert!(window >= 11 * 3_600, "fiat window {window}s");
        // A 24h trampoline final (plus Fiber segment slack) still leaves fiat time.
        let final_ms = 24 * 3_600 * 1_000 + crate::constant::TRAMPOLINE_SLACK_MS;
        assert!(
            fiat_deadline_secs(
                crate::constant::TRAMPOLINE_HOLD_SECS as i64 * 1_000,
                crate::constant::CLAIM_MARGIN_MS,
                final_ms,
            ) > 0
        );
        assert!(
            fiat_deadline_secs(
                crate::constant::HOLD_SECS as i64 * 1_000,
                crate::constant::CLAIM_MARGIN_MS,
                final_ms,
            ) <= 0
        );
        // Plain strings are not trampoline invoices.
        assert_eq!(
            hold_secs_for_payout("not-an-invoice", crate::constant::HOLD_SECS),
            crate::constant::HOLD_SECS
        );
    }

    #[test]
    fn fiat_deadline_leaves_the_release_grace_and_solver_window() {
        let expires_at_ms = 50_000_000_000_i64;
        let claim = crate::constant::CLAIM_MARGIN_MS;
        let final_delta = crate::constant::MIN_TLC_EXPIRY_LIMIT_MS;
        let route = payout_deadline_secs(expires_at_ms, claim, final_delta);
        let fiat = fiat_deadline_secs(expires_at_ms, claim, final_delta);
        let hold_end = expires_at_ms / 1000;
        assert_eq!(
            fiat,
            route - crate::constant::RELEASE_GRACE_SECS - crate::constant::SOLVER_WINDOW_SECS
        );
        assert!(route <= hold_end - crate::constant::ROUTE_BUFFER_SECS);
        assert!(
            fiat <= hold_end
                - crate::constant::RELEASE_GRACE_SECS
                - crate::constant::SOLVER_WINDOW_SECS
                - crate::constant::ROUTE_BUFFER_SECS
        );
    }

    #[test]
    fn deadlines_follow_the_invoice_lock_and_channel_delay() {
        let expires_at_ms = 50_000_000_000_i64;
        let short = payout_deadline_secs(
            expires_at_ms,
            crate::constant::CLAIM_MARGIN_MS,
            crate::constant::MIN_TLC_EXPIRY_LIMIT_MS,
        );
        let long = payout_deadline_secs(
            expires_at_ms,
            crate::constant::CLAIM_MARGIN_MS,
            crate::constant::DEFAULT_FINAL_TLC_EXPIRY_DELTA_MS,
        );
        assert!(long < short);
        let slow_channel = claim_margin_ms(Some(8 * 60 * 60 * 1000));
        assert_eq!(
            slow_channel,
            8 * 60 * 60 * 1000 + crate::constant::FIBER_CHECK_CHANNELS_MS
        );
        assert!(slow_channel > crate::constant::CLAIM_MARGIN_MS);
        assert!(
            payout_deadline_secs(
                expires_at_ms,
                slow_channel,
                crate::constant::MIN_TLC_EXPIRY_LIMIT_MS
            ) < short
        );
    }

    #[test]
    fn a_payout_invoice_has_to_outlast_the_hold() {
        let must_last = payout_invoice_must_last_secs(
            crate::constant::HOLD_SECS,
            crate::constant::CLAIM_MARGIN_MS,
            crate::constant::MIN_TLC_EXPIRY_LIMIT_MS,
        );
        assert!(must_last > 24 * 3_600);
        assert!(must_last < crate::constant::HOLD_SECS);
        let now = 1_000_000_i64;
        let until = now + i64::try_from(must_last).unwrap() * 1000;
        assert!(invoice_payable_through(None, until));
        assert!(invoice_payable_through(Some(until), until));
        assert!(!invoice_payable_through(Some(until - 1), until));
    }

    #[test]
    fn fiber_addr_is_a_multiaddr() {
        assert_eq!(parse_fiber_addr(None).unwrap(), None);
        assert_eq!(parse_fiber_addr(Some("  ")).unwrap(), None);
        assert_eq!(
            parse_fiber_addr(Some("/ip4/1.2.3.4/tcp/8228")).unwrap(),
            Some("/ip4/1.2.3.4/tcp/8228".into())
        );
        assert!(parse_fiber_addr(Some("1.2.3.4:8228")).is_err());
        assert!(parse_fiber_addr(Some("/ip4/127.0.0.1/tcp/8228")).is_err());
        assert!(parse_fiber_addr(Some("/ip4/192.168.1.10/tcp/8228")).is_err());
        assert!(parse_fiber_addr(Some("/dns4/localhost/tcp/8228")).is_err());
        assert!(fiber_addr_is_reachable(
            "/dns4/bottle.fiber.channel/tcp/8119"
        ));
    }

    #[test]
    fn the_desk_fee_is_split_and_the_route_uses_the_invoice() {
        let plain = hold_amounts(100_000_000, false, 0).unwrap();
        assert_eq!(plain.invoice_shannons, 100_000_000);
        assert_eq!(plain.routing_budget_shannons, 500_000);
        assert_eq!(plain.fee_shannons, 0);
        assert_eq!(plain.lock_shannons, 100_500_000);
        let charged = hold_amounts(100_000_000, false, 1).unwrap();
        assert_eq!(charged.buyer_fee_shannons, 500_000);
        assert_eq!(charged.seller_fee_shannons, 500_000);
        assert_eq!(charged.invoice_shannons, 99_500_000);
        assert_eq!(charged.routing_budget_shannons, 497_500);
        assert_eq!(charged.lock_shannons, 100_997_500);
        let ten = hold_amounts(100_000_000, false, 10).unwrap();
        assert_eq!(ten.fee_shannons, 10_000_000);
        assert_eq!(ten.buyer_fee_shannons, 5_000_000);
        assert_eq!(ten.invoice_shannons, 95_000_000);
        let trampoline = hold_amounts(100_000_000, true, 1).unwrap();
        assert_eq!(trampoline.routing_budget_shannons, 1_990_000);
        assert_eq!(trampoline.lock_shannons, 102_490_000);
        let odd = fee_split(100, 1).unwrap();
        assert_eq!(odd.total_shannons, 1);
        assert_eq!(odd.buyer_shannons, 0);
        assert_eq!(odd.seller_shannons, 1);
        assert_eq!(coordinator_fee_shannons(100_000_000, 0), 0);
        assert_eq!(coordinator_fee_shannons(100_000_000, 10), 10_000_000);
    }

    #[test]
    fn donation_amounts_are_exact_shannons() {
        assert_eq!(parse_donation_ckb("1000").unwrap(), 100_000_000_000);
        assert_eq!(parse_donation_ckb(" 1000.5 ").unwrap(), 100_050_000_000);
        assert_eq!(
            parse_donation_ckb("10000.00000001").unwrap(),
            1_000_000_000_001
        );
        assert!(parse_donation_ckb("999.99999999").is_err());
        assert!(parse_donation_ckb("0.5").is_err());
        assert!(parse_donation_ckb("0").is_err());
        assert!(parse_donation_ckb("92233720369").is_err());
        assert!(parse_donation_ckb("01").is_err());
        assert!(parse_donation_ckb("1.").is_err());
        assert!(parse_donation_ckb("1e2").is_err());
        assert!(parse_donation_ckb("+10").is_err());
        assert!(parse_donation_ckb("1.123456789").is_err());
    }

    #[test]
    fn converts_whole_ckb() {
        assert_eq!(ckb_to_shannons(Decimal::from(1)).unwrap(), 100_000_000);
        assert_eq!(shannons_to_ckb_string(250_000_000), "2.5");
    }

    #[test]
    fn rounds_half_up_to_one_shannon() {
        let fiat = Decimal::new(15, 1); // 1.5
        let price = Decimal::from(1);
        assert_eq!(fiat_to_shannons(fiat, price).unwrap(), 150_000_000);
        let odd = Decimal::new(1, 0) / Decimal::from(3);
        let shannons = fiat_to_shannons(odd, Decimal::from(1)).unwrap();
        assert_eq!(shannons, 33_333_333);
    }
}
