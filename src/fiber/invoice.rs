use super::{HashAlgorithm, HttpFiber, InvoiceCreated, InvoiceInfo, ParsedInvoice};
use crate::util::{hex_u64, hex_u128};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

#[async_trait]
pub trait InvoiceRpc: Send + Sync {
    async fn new_hold_invoice(
        &self,
        amount: u128,
        payment_hash: &str,
        hash_algorithm: HashAlgorithm,
        description: &str,
        final_expiry_delta_ms: u64,
        expiry_secs: u64,
    ) -> Result<InvoiceCreated>;
    async fn new_payout_invoice(
        &self,
        amount: u128,
        description: &str,
        final_expiry_delta_ms: u64,
    ) -> Result<InvoiceCreated>;
    async fn get_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo>;
    async fn cancel_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo>;
    async fn settle_invoice(&self, payment_hash: &str, preimage: &str) -> Result<()>;
    async fn parse_invoice(&self, invoice: &str) -> Result<ParsedInvoice>;
}

#[async_trait]
impl InvoiceRpc for HttpFiber {
    async fn new_hold_invoice(
        &self,
        amount: u128,
        payment_hash: &str,
        hash_algorithm: HashAlgorithm,
        description: &str,
        final_expiry_delta_ms: u64,
        expiry_secs: u64,
    ) -> Result<InvoiceCreated> {
        let result = self
            .call(
                "new_invoice",
                Some(json!({
                    "amount": hex_u128(amount),
                    "currency": self.currency,
                    "payment_hash": payment_hash,
                    "hash_algorithm": hash_algorithm.as_str(),
                    "final_expiry_delta": hex_u64(final_expiry_delta_ms),
                    "expiry": hex_u64(expiry_secs),
                    "description": description,
                })),
            )
            .await?;
        let invoice = &result["invoice"];
        let got_hash = payment_hash_from_invoice(invoice)?;
        if !same_hash(&got_hash, payment_hash) {
            bail!("hold invoice hash {got_hash} does not match {payment_hash}");
        }
        let got_algorithm = hash_algorithm_from_invoice(invoice)?;
        if got_algorithm != hash_algorithm {
            bail!(
                "hold invoice algorithm {} does not match {}",
                got_algorithm.as_str(),
                hash_algorithm.as_str()
            );
        }
        match hex_amount(invoice.get("amount"))? {
            Some(got) if got == amount => {}
            Some(got) => bail!("hold invoice amount {got} does not match {amount}"),
            None => bail!("hold invoice is missing an amount"),
        }
        Ok(InvoiceCreated {
            invoice: result["invoice_address"]
                .as_str()
                .ok_or_else(|| anyhow!("new_invoice missing invoice_address"))?
                .to_string(),
            payment_hash: got_hash,
        })
    }

    async fn new_payout_invoice(
        &self,
        amount: u128,
        description: &str,
        final_expiry_delta_ms: u64,
    ) -> Result<InvoiceCreated> {
        let result = self
            .call(
                "new_invoice",
                Some(json!({
                    "amount": hex_u128(amount),
                    "currency": self.currency,
                    "final_expiry_delta": hex_u64(final_expiry_delta_ms),
                    "description": description,
                })),
            )
            .await?;
        Ok(InvoiceCreated {
            invoice: result["invoice_address"]
                .as_str()
                .ok_or_else(|| anyhow!("new_invoice missing invoice_address"))?
                .to_string(),
            payment_hash: payment_hash_from_invoice(&result["invoice"])?,
        })
    }

    async fn get_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo> {
        let result = self
            .call("get_invoice", Some(json!({ "payment_hash": payment_hash })))
            .await?;
        Ok(InvoiceInfo {
            invoice: result["invoice_address"]
                .as_str()
                .unwrap_or_default()
                .into(),
            payment_hash: payment_hash_from_invoice(&result["invoice"])?,
            status: result["status"]
                .as_str()
                .ok_or_else(|| anyhow!("get_invoice missing status"))?
                .to_string(),
        })
    }

    async fn cancel_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo> {
        let result = self
            .call(
                "cancel_invoice",
                Some(json!({ "payment_hash": payment_hash })),
            )
            .await?;
        Ok(InvoiceInfo {
            invoice: result["invoice_address"]
                .as_str()
                .unwrap_or_default()
                .into(),
            payment_hash: payment_hash.to_string(),
            status: result["status"].as_str().unwrap_or("Cancelled").to_string(),
        })
    }

    async fn settle_invoice(&self, payment_hash: &str, preimage: &str) -> Result<()> {
        self.call(
            "settle_invoice",
            Some(json!({
                "payment_hash": payment_hash,
                "payment_preimage": preimage,
            })),
        )
        .await?;
        Ok(())
    }

    async fn parse_invoice(&self, invoice: &str) -> Result<ParsedInvoice> {
        let invoice = super::hint::bare_invoice(invoice);
        let result = self
            .call("parse_invoice", Some(json!({ "invoice": invoice })))
            .await?;
        let body = &result["invoice"];
        let payment_hash = payment_hash_from_invoice(body)?;
        let hinted = super::hint::decode_hinted_invoice(invoice).ok();
        if let Some(hinted) = &hinted
            && !same_hash(&hinted.payment_hash, &payment_hash)
        {
            bail!("trampoline invoice payment hash does not match Fiber's parse");
        }
        let mut final_tlc_expiry_delta_ms = final_tlc_expiry_delta_ms(body)?;
        if hinted.is_some() {
            final_tlc_expiry_delta_ms = trampoline_route_lock(final_tlc_expiry_delta_ms);
        }
        Ok(ParsedInvoice {
            payment_hash,
            currency: body
                .get("currency")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string(),
            amount: hex_amount(body.get("amount"))?,
            hash_algorithm: hash_algorithm_from_invoice(body)?,
            final_tlc_expiry_delta_ms,
            expires_at_ms: invoice_expires_at_ms(body)?,
            has_udt: invoice_has_udt(body),
            payee: invoice_attr_pubkey(body, "payee_public_key")?,
            trampoline_hint: invoice_attr_pubkey(body, "trampoline_route_hint")?,
        })
    }
}

impl HttpFiber {
    /// A normal receive invoice. Fiber keeps the preimage and settles it on payment.
    /// No payment hash is supplied, so this cannot be used as a trade hold.
    pub(crate) async fn new_donation_invoice(
        &self,
        amount: u128,
        description: &str,
        final_expiry_delta_ms: u64,
        expiry_secs: u64,
    ) -> Result<InvoiceCreated> {
        let result = self
            .call(
                "new_invoice",
                Some(json!({
                    "amount": hex_u128(amount),
                    "currency": self.currency,
                    "final_expiry_delta": hex_u64(final_expiry_delta_ms),
                    "expiry": hex_u64(expiry_secs),
                    "description": description,
                })),
            )
            .await?;
        let invoice = &result["invoice"];
        match invoice.get("currency").and_then(Value::as_str) {
            Some(got) if got == self.currency => {}
            Some(got) => {
                bail!(
                    "donation invoice currency {got} does not match {}",
                    self.currency
                )
            }
            None => bail!("donation invoice is missing a currency"),
        }
        match hex_amount(invoice.get("amount"))? {
            Some(got) if got == amount => {}
            Some(got) => bail!("donation invoice amount {got} does not match {amount}"),
            None => bail!("donation invoice is missing an amount"),
        }
        Ok(InvoiceCreated {
            invoice: result["invoice_address"]
                .as_str()
                .ok_or_else(|| anyhow!("new_invoice missing invoice_address"))?
                .to_string(),
            payment_hash: payment_hash_from_invoice(invoice)?,
        })
    }
}

fn payment_hash_from_invoice(invoice: &Value) -> Result<String> {
    invoice
        .pointer("/data/payment_hash")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow!("invoice is missing payment_hash"))
}

pub(crate) fn final_tlc_expiry_delta_ms(invoice: &Value) -> Result<u64> {
    let Some(attrs) = invoice.pointer("/data/attrs").and_then(Value::as_array) else {
        return Ok(crate::constant::DEFAULT_FINAL_TLC_EXPIRY_DELTA_MS);
    };
    let mut found = None;
    for attr in attrs {
        let Some(value) = attr.get("final_htlc_minimum_expiry_delta") else {
            continue;
        };
        let delta = hex_u64_value(value).context("invoice final tlc expiry delta")?;
        if found.is_some_and(|previous| previous != delta) {
            bail!("invoice has conflicting final tlc expiry deltas");
        }
        found = Some(delta);
    }
    Ok(found.unwrap_or(crate::constant::DEFAULT_FINAL_TLC_EXPIRY_DELTA_MS))
}

pub(crate) fn invoice_expires_at_ms(invoice: &Value) -> Result<Option<i64>> {
    let Some(secs) = expiry_time_secs(invoice)? else {
        return Ok(None);
    };
    let timestamp_ms = invoice_timestamp_ms(invoice)?;
    let extra_ms = i64::try_from(secs)
        .ok()
        .and_then(|secs| secs.checked_mul(1_000))
        .ok_or_else(|| anyhow!("invoice expiry is too large"))?;
    Ok(Some(timestamp_ms.saturating_add(extra_ms)))
}

fn expiry_time_secs(invoice: &Value) -> Result<Option<u64>> {
    let Some(attrs) = invoice.pointer("/data/attrs").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut found = None;
    for attr in attrs {
        let Some(value) = attr.get("expiry_time") else {
            continue;
        };
        let secs = hex_u64_value(value).context("invoice expiry")?;
        if found.is_some_and(|previous| previous != secs) {
            bail!("invoice has conflicting expiry times");
        }
        found = Some(secs);
    }
    Ok(found)
}

fn invoice_timestamp_ms(invoice: &Value) -> Result<i64> {
    let value = invoice
        .pointer("/data/timestamp")
        .ok_or_else(|| anyhow!("invoice expiry is missing a timestamp"))?;
    i64::try_from(hex_u64_value(value)?).context("invoice timestamp")
}

fn hex_u64_value(value: &Value) -> Result<u64> {
    let text = value
        .as_str()
        .ok_or_else(|| anyhow!("integer is not a hex string"))?;
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u64::from_str_radix(digits, 16).context("hex integer")
}

pub(crate) fn invoice_attr_pubkey(invoice: &Value, name: &str) -> Result<Option<String>> {
    let Some(attrs) = invoice.pointer("/data/attrs").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut found = None;
    for attr in attrs {
        let Some(value) = attr.get(name).and_then(Value::as_str) else {
            continue;
        };
        let key = value
            .trim()
            .trim_start_matches("0x")
            .trim_start_matches("0X")
            .to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if found.as_ref().is_some_and(|previous| previous != &key) {
            bail!("invoice has conflicting {name}");
        }
        found = Some(key);
    }
    Ok(found)
}

pub(crate) fn invoice_has_udt(invoice: &Value) -> bool {
    let Some(attrs) = invoice.pointer("/data/attrs").and_then(Value::as_array) else {
        return false;
    };
    attrs.iter().any(|attr| match attr.get("udt_script") {
        None | Some(Value::Null) => false,
        Some(Value::String(script)) => !script.trim().is_empty(),
        Some(_) => true,
    })
}

pub(crate) fn hash_algorithm_from_invoice(invoice: &Value) -> Result<HashAlgorithm> {
    let Some(attrs) = invoice.pointer("/data/attrs").and_then(Value::as_array) else {
        return Ok(HashAlgorithm::CkbHash);
    };
    let mut found = None;
    for attr in attrs {
        let Some(value) = attr.get("hash_algorithm") else {
            continue;
        };
        let name = value
            .as_str()
            .ok_or_else(|| anyhow!("invoice hash algorithm is not a string"))?;
        let algorithm = HashAlgorithm::parse(name)?;
        if found.is_some_and(|previous| previous != algorithm) {
            bail!("invoice has conflicting hash algorithms");
        }
        found = Some(algorithm);
    }
    Ok(found.unwrap_or(HashAlgorithm::CkbHash))
}

pub(super) fn same_hash(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

pub(crate) fn hex_amount(value: Option<&Value>) -> Result<Option<u128>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let text = value
        .as_str()
        .ok_or_else(|| anyhow!("invoice amount is not a hex string"))?;
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if digits.is_empty() {
        bail!("invoice amount is empty");
    }
    let amount = u128::from_str_radix(digits, 16).context("invoice amount")?;
    Ok(Some(amount))
}

/// Payee lock plus the trampoline segment. `payout_budget` adds its own reserve.
pub(crate) fn trampoline_route_lock(payee_final_ms: u64) -> u64 {
    payee_final_ms.saturating_add(crate::constant::TRAMPOLINE_SLACK_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trampoline_route_lock_adds_the_segment_beyond_the_payee() {
        let lock = trampoline_route_lock(86_400_000);
        // 24h final + one trampoline segment (12h + 160min) + the hop to the
        // trampoline's peer (4h) + 15min margin; payout_budget adds its own 4h.
        assert_eq!(lock, 86_400_000 + crate::constant::TRAMPOLINE_SLACK_MS);
        // Measured 2026-11-12: 46.67h needed from a node one hop from the trampoline's peer.
        let needed_ms = lock + crate::constant::FIBER_RANDOM_EXPIRY_RESERVE_MS;
        assert!(needed_ms >= 46 * 3_600_000 + 40 * 60_000);
    }
    #[test]
    fn reads_a_hex_invoice_amount() {
        let invoice = json!({
            "currency": "Fibt",
            "amount": "0x5f5e100",
            "data": { "payment_hash": "0xabc" }
        });
        assert_eq!(
            hex_amount(invoice.get("amount")).unwrap(),
            Some(100_000_000)
        );
        assert!(same_hash("0xAbC", "0xabc"));
    }

    #[test]
    fn a_missing_hash_algorithm_is_ckb_hash() {
        let omitted = json!({
            "currency": "Fibt",
            "data": {
                "payment_hash": "0xabc",
                "attrs": [{ "description": "buyer" }]
            }
        });
        assert_eq!(
            hash_algorithm_from_invoice(&omitted).unwrap(),
            HashAlgorithm::CkbHash
        );
        let explicit = json!({
            "data": {
                "payment_hash": "0xabc",
                "attrs": [{ "hash_algorithm": "sha256" }]
            }
        });
        assert_eq!(
            hash_algorithm_from_invoice(&explicit).unwrap(),
            HashAlgorithm::Sha256
        );
        let unknown = json!({
            "data": {
                "attrs": [{ "hash_algorithm": "blake2b" }]
            }
        });
        assert!(hash_algorithm_from_invoice(&unknown).is_err());
        let udt = json!({
            "data": {
                "attrs": [{ "udt_script": "0x01" }, { "description": "buyer" }]
            }
        });
        assert!(invoice_has_udt(&udt));
        assert!(!invoice_has_udt(&omitted));
        let conflict = json!({
            "data": {
                "attrs": [
                    { "hash_algorithm": "ckb_hash" },
                    { "hash_algorithm": "sha256" }
                ]
            }
        });
        assert!(hash_algorithm_from_invoice(&conflict).is_err());
    }

    #[test]
    fn a_missing_final_delta_uses_fibers_one_day_default() {
        let omitted = json!({
            "data": { "attrs": [{ "description": "buyer" }] }
        });
        assert_eq!(
            final_tlc_expiry_delta_ms(&omitted).unwrap(),
            crate::constant::DEFAULT_FINAL_TLC_EXPIRY_DELTA_MS
        );
        let set = json!({
            "data": {
                "attrs": [{ "final_htlc_minimum_expiry_delta": "0x36ee80" }]
            }
        });
        assert_eq!(final_tlc_expiry_delta_ms(&set).unwrap(), 3_600_000);
    }

    #[test]
    fn an_invoice_without_expiry_does_not_expire() {
        let open = json!({
            "data": {
                "timestamp": "0x5",
                "attrs": [{ "description": "buyer" }]
            }
        });
        assert_eq!(invoice_expires_at_ms(&open).unwrap(), None);
        let set = json!({
            "data": {
                "timestamp": "0x5",
                "attrs": [{ "expiry_time": "0xe10" }]
            }
        });
        assert_eq!(invoice_expires_at_ms(&set).unwrap(), Some(5 + 3_600_000));
        let missing_timestamp = json!({
            "data": { "attrs": [{ "expiry_time": "0xe10" }] }
        });
        assert!(invoice_expires_at_ms(&missing_timestamp).is_err());
        let conflict = json!({
            "data": {
                "timestamp": "0x5",
                "attrs": [
                    { "expiry_time": "0xe10" },
                    { "expiry_time": "0x1" }
                ]
            }
        });
        assert!(invoice_expires_at_ms(&conflict).is_err());
    }
}
