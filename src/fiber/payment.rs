use super::{HttpFiber, InvoiceRpc, ParsedInvoice, PaymentInfo};
use crate::constant::{MAX_FEE_RATE, TRAMPOLINE_MAX_FEE_RATE};
use crate::util::{hex_u64, hex_u128};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::json;

#[async_trait]
pub trait PaymentRpc: Send + Sync {
    async fn send_payment(&self, invoice: &str, tlc_expiry_limit_ms: u64) -> Result<PaymentInfo>;
    /// Route check only. Fiber `send_payment` with `dry_run: true` builds a path,
    /// returns `Created`, and does not store a session or send an onion, so it cannot
    /// reveal the preimage. `build_router` is the wrong call: it requires `hops_info`.
    async fn probe_payment(&self, invoice: &str, tlc_expiry_limit_ms: u64) -> Result<PaymentInfo>;
    async fn get_payment(&self, payment_hash: &str) -> Result<PaymentInfo>;
}

#[async_trait]
impl PaymentRpc for HttpFiber {
    async fn send_payment(&self, invoice: &str, tlc_expiry_limit_ms: u64) -> Result<PaymentInfo> {
        self.dispatch_payment(invoice, tlc_expiry_limit_ms, false)
            .await
    }

    async fn probe_payment(&self, invoice: &str, tlc_expiry_limit_ms: u64) -> Result<PaymentInfo> {
        self.dispatch_payment(invoice, tlc_expiry_limit_ms, true)
            .await
    }

    async fn get_payment(&self, payment_hash: &str) -> Result<PaymentInfo> {
        let result = self
            .call("get_payment", Some(json!({ "payment_hash": payment_hash })))
            .await?;
        Ok(PaymentInfo {
            payment_hash: payment_hash.to_string(),
            status: result["status"]
                .as_str()
                .ok_or_else(|| anyhow!("get_payment missing status"))?
                .to_string(),
            preimage: preimage_field(&result),
            failed_error: failed_error_field(&result),
        })
    }
}

/// Params for Fiber `send_payment` `dry_run`. A missing path comes back as an
/// RPC error whose message contains `Failed to build route`, not as a stored payment.
#[cfg(test)]
pub fn probe_payment_params(
    invoice: &str,
    tlc_expiry_limit_ms: u64,
    fee_base: Option<u128>,
    via_trampoline: bool,
) -> Result<serde_json::Value> {
    send_payment_params(invoice, tlc_expiry_limit_ms, true, fee_base, via_trampoline)
}

/// Pay the invoice string. Fiber reads the secret and trampoline hop from it.
/// `fee_base` is the amount Fiber parsed. The local HRP amount is not signed
/// by this decoder, so it is never a fee cap. The absolute cap is the routing
/// budget for that amount, which keeps a desk fee on the hold out of the route.
pub fn send_payment_params(
    invoice: &str,
    tlc_expiry_limit_ms: u64,
    dry_run: bool,
    fee_base: Option<u128>,
    via_trampoline: bool,
) -> Result<serde_json::Value> {
    let invoice = super::hint::bare_invoice(invoice);
    let rate = if via_trampoline {
        TRAMPOLINE_MAX_FEE_RATE
    } else {
        MAX_FEE_RATE
    };
    let mut params = json!({
        "invoice": invoice,
        "max_fee_rate": hex_u64(rate),
        "tlc_expiry_limit": hex_u64(tlc_expiry_limit_ms),
    });
    if let Some(amount) = fee_base {
        params["max_fee_amount"] = json!(hex_u128(payment_fee_cap(amount, rate)?));
    }
    if dry_run {
        params["dry_run"] = json!(true);
    }
    Ok(params)
}

/// Fee base for a trampoline payout. `None` keeps the direct-channel fee rate.
/// A trampoline Fiber did not price is an error, not a cue to read the HRP.
pub(crate) fn trampoline_fee_amount(parsed: &ParsedInvoice) -> Result<Option<u128>> {
    if parsed.trampoline_hint.is_none() {
        return Ok(None);
    }
    match parsed.amount {
        Some(amount) => Ok(Some(amount)),
        None => bail!("trampoline invoice is missing an amount"),
    }
}

/// Absolute routing cap. Same rounding as the budget locked on the hold.
fn payment_fee_cap(amount: u128, rate: u64) -> Result<u128> {
    if amount == 0 || rate == 0 {
        return Ok(0);
    }
    amount
        .checked_mul(u128::from(rate))
        .map(|fee| fee.div_ceil(1_000))
        .ok_or_else(|| anyhow!("fee cap overflows"))
}

impl HttpFiber {
    async fn dispatch_payment(
        &self,
        invoice: &str,
        tlc_expiry_limit_ms: u64,
        dry_run: bool,
    ) -> Result<PaymentInfo> {
        let (fee_base, via_trampoline) = self.payment_fee_base(invoice).await?;
        let params = send_payment_params(
            invoice,
            tlc_expiry_limit_ms,
            dry_run,
            Some(fee_base),
            via_trampoline,
        )?;
        payment_from_send(self.call("send_payment", Some(params)).await?)
    }

    /// The cap uses Fiber's amount. The local decoder only chooses the rate.
    async fn payment_fee_base(&self, invoice: &str) -> Result<(u128, bool)> {
        let bare = super::hint::bare_invoice(invoice);
        let via_trampoline = super::hint::decode_hinted_invoice(bare).is_ok();
        let parsed = InvoiceRpc::parse_invoice(self, bare).await?;
        let amount = if via_trampoline {
            match trampoline_fee_amount(&parsed)? {
                Some(amount) => amount,
                None => parsed
                    .amount
                    .ok_or_else(|| anyhow!("trampoline invoice is missing an amount"))?,
            }
        } else {
            parsed
                .amount
                .ok_or_else(|| anyhow!("invoice is missing an amount"))?
        };
        Ok((amount, via_trampoline))
    }
}

fn payment_from_send(result: serde_json::Value) -> Result<PaymentInfo> {
    Ok(PaymentInfo {
        payment_hash: result["payment_hash"]
            .as_str()
            .ok_or_else(|| anyhow!("send_payment missing payment_hash"))?
            .to_string(),
        status: result["status"].as_str().unwrap_or("Created").to_string(),
        preimage: preimage_field(&result),
        failed_error: failed_error_field(&result),
    })
}

fn preimage_field(result: &serde_json::Value) -> Option<String> {
    text_field(result, "payment_preimage")
}

fn failed_error_field(result: &serde_json::Value) -> Option<String> {
    text_field(result, "failed_error")
}

pub fn route_not_ready(error: &anyhow::Error) -> bool {
    route_failure_text(&error.to_string())
}

/// A stored `Failed` payment can be sent again when Fiber had no path.
/// An expired invoice refunds the hold. A hash mismatch stays a real failure.
pub fn payment_route_failed(failed_error: Option<&str>) -> bool {
    failed_error.is_some_and(route_failure_text)
}

pub fn payment_invoice_expired(failed_error: Option<&str>) -> bool {
    failed_error.is_some_and(|error| error.to_ascii_lowercase().contains("invoice expired"))
}

pub fn payment_expiry_limited(failed_error: Option<&str>) -> bool {
    failed_error.is_some_and(|error| error.to_ascii_lowercase().contains("tlc_expiry_limit"))
}

pub fn payment_session_exists(failed_error: Option<&str>) -> bool {
    failed_error.is_some_and(|error| {
        error
            .to_ascii_lowercase()
            .contains("payment session already exists")
    })
}

pub fn payment_attempts_inflight(failed_error: Option<&str>) -> bool {
    failed_error.is_some_and(|error| {
        error
            .to_ascii_lowercase()
            .contains("attempts that are in flight state")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendFailureKind {
    InvoiceExpired,
    SessionExists,
    AttemptsInflight,
    ExpiryLimited,
    NoRoute,
    Other,
}

pub fn classify_send_failure(failed_error: Option<&str>) -> SendFailureKind {
    if payment_invoice_expired(failed_error) {
        SendFailureKind::InvoiceExpired
    } else if payment_session_exists(failed_error) {
        SendFailureKind::SessionExists
    } else if payment_attempts_inflight(failed_error) {
        SendFailureKind::AttemptsInflight
    } else if payment_expiry_limited(failed_error) {
        SendFailureKind::ExpiryLimited
    } else if payment_route_failed(failed_error) {
        SendFailureKind::NoRoute
    } else {
        SendFailureKind::Other
    }
}

fn route_failure_text(error: &str) -> bool {
    if payment_expiry_limited(Some(error)) {
        return false;
    }
    let text = error.to_ascii_lowercase();
    text.contains("failed to build route")
        || text.contains("no route")
        || text.contains("no path")
        || text.contains("route not found")
        || text.contains("insufficient balance")
}

fn text_field(result: &serde_json::Value, key: &str) -> Option<String> {
    result
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_asks_fiber_not_to_send() {
        let params = probe_payment_params("invoice", 60_000, None, false).unwrap();
        assert_eq!(params["dry_run"], true);
        assert_eq!(params["invoice"], "invoice");
        assert!(params.get("keysend").is_none());
    }

    #[test]
    fn trampoline_payment_requires_an_amount() {
        let mut payee = [0x22u8; 33];
        payee[0] = 0x02;
        let mut trampoline = [0x33u8; 33];
        trampoline[0] = 0x03;
        let invoice = super::super::hint::test_invoice::encode_hinted_invoice(
            "fibt",
            1_000,
            &[0x11; 32],
            None,
            Some(86_400_000),
            &payee,
            0,
            &trampoline,
        );
        let uncapped = send_payment_params(&invoice, 60_000, false, None, true).unwrap();
        assert!(uncapped.get("max_fee_amount").is_none());
        assert_eq!(uncapped["max_fee_rate"], hex_u64(TRAMPOLINE_MAX_FEE_RATE));
        let err = trampoline_fee_amount(&ParsedInvoice {
            payment_hash: "0x11".into(),
            currency: "Fibt".into(),
            amount: None,
            hash_algorithm: super::super::HashAlgorithm::CkbHash,
            final_tlc_expiry_delta_ms: 86_400_000,
            expires_at_ms: None,
            has_udt: false,
            payee: Some("02".into()),
            trampoline_hint: Some("03".into()),
        })
        .unwrap_err();
        assert!(err.to_string().contains("missing an amount"));
    }

    #[test]
    fn trampoline_payment_keeps_the_invoice_and_a_fee_cap() {
        let mut payee = [0x22u8; 33];
        payee[0] = 0x02;
        let mut trampoline = [0x33u8; 33];
        trampoline[0] = 0x03;
        let invoice = super::super::hint::test_invoice::encode_hinted_invoice(
            "fibt10000000000",
            1_000,
            &[0x11; 32],
            None,
            Some(86_400_000),
            &payee,
            0,
            &trampoline,
        );
        let params = send_payment_params(&invoice, 60_000, true, Some(1_000), true).unwrap();
        assert_eq!(params["dry_run"], true);
        assert_eq!(params["invoice"], invoice);
        assert!(params.get("trampoline_hops").is_none());
        assert_eq!(
            params["max_fee_amount"],
            hex_u128(payment_fee_cap(1_000, TRAMPOLINE_MAX_FEE_RATE).unwrap())
        );
        assert_ne!(params["max_fee_amount"], "0xbebc200");
        assert_eq!(params["max_fee_rate"], "0x14");
        assert!(params.get("payment_hash").is_none());
        assert!(params.get("target_pubkey").is_none());
        let plain = payment_fee_cap(10_000_000_000, TRAMPOLINE_MAX_FEE_RATE).unwrap();
        let half_percent = payment_fee_cap(10_000_000_000, MAX_FEE_RATE).unwrap();
        assert!(plain > half_percent);
        let direct =
            send_payment_params("invoice", 60_000, false, Some(100_000_000), false).unwrap();
        assert_eq!(direct["max_fee_rate"], hex_u64(MAX_FEE_RATE));
        assert_eq!(
            direct["max_fee_amount"],
            hex_u128(payment_fee_cap(100_000_000, MAX_FEE_RATE).unwrap())
        );
    }

    #[test]
    fn payment_preimage_is_the_field_fiber_returns() {
        assert_eq!(
            preimage_field(&json!({"payment_preimage": " 0xabc "})).as_deref(),
            Some("0xabc")
        );
        assert!(preimage_field(&json!({"status": "Success"})).is_none());
        assert!(preimage_field(&json!({"payment_preimage": ""})).is_none());
    }

    #[test]
    fn failed_error_is_kept_for_a_route_retry() {
        assert_eq!(
            failed_error_field(&json!({
                "failed_error": " Build payment route error: PathFind error: no path found "
            }))
            .as_deref(),
            Some("Build payment route error: PathFind error: no path found")
        );
        assert!(failed_error_field(&json!({"status": "Failed"})).is_none());
    }

    #[test]
    fn a_missing_path_can_be_retried() {
        assert!(payment_route_failed(Some(
            "Build payment route error: Failed to build route, PathFind error: no path found"
        )));
        assert!(payment_route_failed(Some(
            "Insufficient balance: max outbound liquidity"
        )));
        assert!(!payment_route_failed(Some("invoice expired")));
        assert!(payment_invoice_expired(Some("invoice expired")));
        assert!(!payment_invoice_expired(Some(
            "Build payment route error: PathFind error: no path found"
        )));
        assert!(!payment_route_failed(None));
        assert!(!payment_route_failed(Some(
            "Failed to build route, payment hop expiry 10 exceeds tlc_expiry_limit 9"
        )));
        assert!(payment_expiry_limited(Some(
            "tlc_expiry_limit is too small, final_tlc_expiry_delta: 1, tlc_expiry_limit: 0"
        )));
        assert!(payment_session_exists(Some(
            "Payment session already exists: 0xabc with payment session status: Inflight"
        )));
        assert!(!payment_session_exists(Some(
            "Build payment route error: PathFind error: no path found"
        )));
        assert!(payment_attempts_inflight(Some(
            "Payment session 0xabc has attempts that are in flight state, can not retry"
        )));
        assert!(!payment_attempts_inflight(Some(
            "Payment session already exists: 0xabc with payment session status: Inflight"
        )));
        assert_eq!(
            classify_send_failure(Some(
                "Payment session already exists: 0xabc with payment session status: Inflight"
            )),
            SendFailureKind::SessionExists
        );
        assert_eq!(
            classify_send_failure(Some(
                "Payment session 0xabc has attempts that are in flight state, can not retry"
            )),
            SendFailureKind::AttemptsInflight
        );
        assert_eq!(
            classify_send_failure(Some(
                "Build payment route error: PathFind error: no path found"
            )),
            SendFailureKind::NoRoute
        );
    }
}
