use super::{HashAlgorithm, HttpFiber, InvoiceCreated, InvoiceInfo, ParsedInvoice};
use crate::{hex_u64, hex_u128};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::json;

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
        let got_hash = super::payment_hash_from_invoice(invoice)?;
        if !super::same_hash(&got_hash, payment_hash) {
            bail!("hold invoice hash {got_hash} does not match {payment_hash}");
        }
        let got_algorithm = super::hash_algorithm_from_invoice(invoice)?;
        if got_algorithm != hash_algorithm {
            bail!(
                "hold invoice algorithm {} does not match {}",
                got_algorithm.as_str(),
                hash_algorithm.as_str()
            );
        }
        match super::hex_amount(invoice.get("amount"))? {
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
            payment_hash: super::payment_hash_from_invoice(&result["invoice"])?,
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
            payment_hash: super::payment_hash_from_invoice(&result["invoice"])?,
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
        let payment_hash = super::payment_hash_from_invoice(body)?;
        let hinted = super::hint::decode_hinted_invoice(invoice).ok();
        if let Some(hinted) = &hinted
            && !super::same_hash(&hinted.payment_hash, &payment_hash)
        {
            bail!("trampoline invoice payment hash does not match Fiber's parse");
        }
        let mut final_tlc_expiry_delta_ms = super::final_tlc_expiry_delta_ms(body)?;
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
            amount: super::hex_amount(body.get("amount"))?,
            hash_algorithm: super::hash_algorithm_from_invoice(body)?,
            final_tlc_expiry_delta_ms,
            expires_at_ms: super::invoice_expires_at_ms(body)?,
            has_udt: super::invoice_has_udt(body),
            payee: super::invoice_attr_pubkey(body, "payee_public_key")?,
            trampoline_hint: super::invoice_attr_pubkey(body, "trampoline_route_hint")?,
        })
    }
}

/// Payee lock plus the trampoline segment. `payout_budget` adds its own reserve.
pub(crate) fn trampoline_route_lock(payee_final_ms: u64) -> u64 {
    payee_final_ms.saturating_add(crate::TRAMPOLINE_SLACK_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trampoline_route_lock_adds_the_segment_beyond_the_payee() {
        let lock = trampoline_route_lock(86_400_000);
        // 24h final + one trampoline segment (12h + 160min) + the hop to the
        // trampoline's peer (4h) + 15min margin; payout_budget adds its own 4h.
        assert_eq!(lock, 86_400_000 + crate::TRAMPOLINE_SLACK_MS);
        // Measured 2026-11-12: 46.67h needed from a node one hop from the trampoline's peer.
        let needed_ms = lock + crate::FIBER_RANDOM_EXPIRY_RESERVE_MS;
        assert!(needed_ms >= 46 * 3_600_000 + 40 * 60_000);
    }
}
