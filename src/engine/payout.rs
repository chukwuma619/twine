use super::Engine;
use super::rules::{
    PAYOUT_NO_ROUTE, PayoutProbe, party_replies, payment_missing, payout_invoice_ok,
    payout_window_closed, same_hash,
};
use crate::fiber::{
    FiberRpc, SendFailureKind, classify_send_failure, payment_expiry_limited,
    payment_invoice_expired, payment_route_failed, route_not_ready,
};
use crate::state::{apply_release_failed, apply_release_succeeded};
use crate::types::Trade;
use crate::types::{
    Decision, Envelope, InvoiceStatus, NEW_INVOICE, NewInvoicePayload, OUTCOME_SETTLED, Outbound,
    Phase, SETTLED,
};
use crate::util::{PayoutBudget, payout_budget, unix_now_ms};
use anyhow::{Result, anyhow, bail};
use tracing::warn;

impl<F: FiberRpc + 'static> Engine<F> {
    pub async fn on_payout_status(&self, trade_id: &str) -> Result<Vec<Outbound>> {
        let _trade_guard = self.lock_trade(trade_id).await;
        let Some(mut trade) = self.db.get_trade(trade_id)? else {
            bail!("trade {trade_id} not found");
        };
        if trade.phase()? == Phase::AwaitingInvoice {
            return self.recover_awaiting_payout(&trade).await;
        }
        if trade.phase()? != Phase::Releasing {
            return Ok(Vec::new());
        }
        if let Some(hash) = trade.hold_payment_hash.clone()
            && trade.hold_expires_at_ms.is_none()
        {
            self.remember_hold_expiry(&mut trade, &hash).await?;
        }
        if trade.payout_payment_hash.is_none()
            && let Some(outbound) = self.refund_due_outbound(&trade).await?
        {
            return Ok(outbound);
        }
        let starting_fresh = trade.payout_payment_hash.is_none();
        let invoice = trade
            .payout_invoice
            .clone()
            .ok_or_else(|| anyhow!("missing payout invoice"))?;
        if trade.payout_payment_hash.is_none() {
            let hold_hash = trade
                .hold_payment_hash
                .clone()
                .ok_or_else(|| anyhow!("missing hold hash"))?;
            let parsed = match self.fiber.parse_invoice(&invoice).await {
                Ok(parsed) => parsed,
                Err(error) => {
                    return self.fail_payout(&trade, &format!("payout invoice rejected: {error}"));
                }
            };
            if !same_hash(&parsed.payment_hash, &hold_hash) {
                return self.fail_payout(&trade, "payout invoice hash does not match the hold");
            }
            let hold_algorithm = match self.hold_algorithm(&trade).await? {
                Ok(algorithm) => algorithm,
                Err(reason) => return self.fail_payout(&trade, &reason),
            };
            if parsed.hash_algorithm != hold_algorithm {
                return self.fail_payout(
                    &trade,
                    "payout invoice hash algorithm does not match the hold",
                );
            }
            let expected = match crate::util::invoice_shannons(trade.shannons, trade.coordinator) {
                Ok(amount) => amount,
                Err(error) => return self.fail_payout(&trade, &error.to_string()),
            };
            if let Err(reason) = payout_invoice_ok(&parsed, self.fiber.currency(), expected) {
                return self.fail_payout(&trade, &reason);
            }
            if parsed
                .expires_at_ms
                .is_some_and(|expires| expires < unix_now_ms())
            {
                return self.refund_expired_invoice(&trade).await;
            }
            // Record the hash before send_payment. A crash then resumes with get_payment
            // instead of paying the buyer twice.
            self.db.set_payout(&trade.id, &invoice, Some(&hold_hash))?;
            trade.payout_payment_hash = Some(hold_hash);
        }
        let payment_hash = trade
            .payout_payment_hash
            .clone()
            .ok_or_else(|| anyhow!("missing payout hash"))?;
        let hold_hash = trade
            .hold_payment_hash
            .clone()
            .ok_or_else(|| anyhow!("missing hold hash"))?;
        if !same_hash(&payment_hash, &hold_hash) {
            return self.fail_payout(&trade, "payout invoice hash does not match the hold");
        }
        match self.fiber.get_payment(&payment_hash).await {
            Err(error) if payment_missing(&error) && payout_window_closed(&trade) => {
                self.refund_past_deadline(&trade).await
            }
            Err(error) if payment_missing(&error) => {
                self.send_recorded_payout(&trade, &invoice).await
            }
            Err(error) => Err(error),
            Ok(payment) if payment.status == "Failed" && payout_window_closed(&trade) => {
                self.refund_past_deadline(&trade).await
            }
            Ok(payment)
                if payment.status == "Failed"
                    && payment_invoice_expired(payment.failed_error.as_deref()) =>
            {
                self.refund_expired_invoice(&trade).await
            }
            // Hop expiry past tlc_expiry_limit. Retry while the hold can still fit a route.
            Ok(payment)
                if payment.status == "Failed"
                    && payment_expiry_limited(payment.failed_error.as_deref()) =>
            {
                self.send_recorded_payout(&trade, &invoice).await
            }
            // Fiber records "no path" as Failed. A resubmitted invoice sends it again.
            Ok(payment)
                if starting_fresh
                    && payment.status == "Failed"
                    && payment_route_failed(payment.failed_error.as_deref()) =>
            {
                self.send_recorded_payout(&trade, &invoice).await
            }
            Ok(payment)
                if payment.status == "Failed"
                    && payment_route_failed(payment.failed_error.as_deref()) =>
            {
                self.fail_payout(&trade, PAYOUT_NO_ROUTE)
            }
            Ok(payment) => {
                self.finish_recorded_payout(&trade, &payment.status, payment.preimage)
                    .await
            }
        }
    }

    /// A payout can already be Success after the trade asked for another invoice.
    pub(super) async fn recover_awaiting_payout(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        let Some(hash) = trade.hold_payment_hash.clone() else {
            return Ok(Vec::new());
        };
        let Some(invoice) = trade
            .payout_invoice
            .clone()
            .filter(|value| !value.trim().is_empty())
        else {
            return Ok(Vec::new());
        };
        let payment = match self.fiber.get_payment(&hash).await {
            Ok(payment) => payment,
            Err(error) if payment_missing(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        if payment.status != "Success" {
            return Ok(Vec::new());
        }
        self.db
            .set_trade_state(&trade.id, Phase::Releasing.as_str())?;
        self.db.set_payout(&trade.id, &invoice, Some(&hash))?;
        self.finish_recorded_payout(trade, &payment.status, payment.preimage)
            .await
    }

    pub(super) async fn refund_past_deadline(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        warn!(trade_id = %trade.id, "payout window closed; refunding the seller");
        self.begin_refund(trade).await
    }

    pub(super) async fn send_recorded_payout(
        &self,
        trade: &Trade,
        invoice: &str,
    ) -> Result<Vec<Outbound>> {
        // Reuse probe_payout's budget; the earlier dry run did not reserve capacity.
        let tlc_expiry_limit_ms = match self.probe_payout(trade).await? {
            PayoutProbe::Ready {
                tlc_expiry_limit_ms,
            } => tlc_expiry_limit_ms,
            PayoutProbe::NoRoute(reason) => return self.fail_payout(trade, &reason),
            // Session may already be live (Fiber CCH). Wait on get_payment.
            PayoutProbe::SessionExists(_) => {
                return self.await_existing_payout(trade).await;
            }
            PayoutProbe::InvoiceExpired => return self.refund_expired_invoice(trade).await,
            PayoutProbe::WindowClosed => return self.refund_past_deadline(trade).await,
            PayoutProbe::Later => return Ok(Vec::new()),
        };
        // A transport error may mean the payment landed. Leave the hash in place
        // and let the next poll read it. Do not fail the payout and do not send again.
        match self.fiber.send_payment(invoice, tlc_expiry_limit_ms).await {
            Ok(payment) if payment.status == "Failed" => {
                self.handle_send_failure(trade, payment.failed_error.as_deref())
                    .await
            }
            Ok(payment) => {
                self.finish_recorded_payout(trade, &payment.status, payment.preimage)
                    .await
            }
            Err(error) => self.handle_send_error(trade, &error).await,
        }
    }

    /// Session already exists: prefer the live Fiber payment over failing the trade.
    pub(super) async fn await_existing_payout(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        let Some(hash) = trade
            .payout_payment_hash
            .as_deref()
            .or(trade.hold_payment_hash.as_deref())
        else {
            return Ok(Vec::new());
        };
        match self.fiber.get_payment(hash).await {
            Ok(payment) => {
                self.finish_recorded_payout(trade, &payment.status, payment.preimage)
                    .await
            }
            Err(error) if payment_missing(&error) => {
                warn!(
                    trade_id = %trade.id,
                    "session exists but get_payment is missing; waiting for the next poll"
                );
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn handle_send_failure(
        &self,
        trade: &Trade,
        failed_error: Option<&str>,
    ) -> Result<Vec<Outbound>> {
        match classify_send_failure(failed_error) {
            SendFailureKind::InvoiceExpired => self.refund_expired_invoice(trade).await,
            SendFailureKind::SessionExists => self.await_existing_payout(trade).await,
            SendFailureKind::AttemptsInflight | SendFailureKind::ExpiryLimited => Ok(Vec::new()),
            SendFailureKind::NoRoute => {
                warn!(
                    trade_id = %trade.id,
                    error = failed_error.unwrap_or("no path"),
                    "payout has no route"
                );
                self.fail_payout(trade, PAYOUT_NO_ROUTE)
            }
            SendFailureKind::Other => {
                self.fail_payout(trade, failed_error.unwrap_or("buyer payout failed"))
            }
        }
    }

    pub(super) async fn handle_send_error(
        &self,
        trade: &Trade,
        error: &anyhow::Error,
    ) -> Result<Vec<Outbound>> {
        let text = error.to_string();
        match classify_send_failure(Some(&text)) {
            SendFailureKind::InvoiceExpired => self.refund_expired_invoice(trade).await,
            SendFailureKind::SessionExists => self.await_existing_payout(trade).await,
            SendFailureKind::AttemptsInflight | SendFailureKind::ExpiryLimited => Ok(Vec::new()),
            SendFailureKind::NoRoute => {
                warn!(trade_id = %trade.id, %error, "payout has no route");
                self.fail_payout(trade, PAYOUT_NO_ROUTE)
            }
            SendFailureKind::Other if route_not_ready(error) => {
                warn!(trade_id = %trade.id, %error, "payout has no route");
                self.fail_payout(trade, PAYOUT_NO_ROUTE)
            }
            SendFailureKind::Other => Err(anyhow!("{error}")),
        }
    }

    /// `tlc_expiry_limit` from the inbound TLC. Missing expiry refunds instead of
    /// inventing Fiber's max budget, so the 2h/4h windows stay enforced.
    pub(super) async fn outgoing_budget(
        &self,
        trade: &Trade,
        final_delta_ms: u64,
    ) -> Result<PayoutBudget> {
        if let Some(expires_at_ms) = trade.hold_expires_at_ms {
            let claim_margin_ms = if let Some(margin) = trade.claim_margin_ms {
                margin
            } else if let Some(hash) = trade.hold_payment_hash.as_deref() {
                self.fiber
                    .inbound_hold(hash)
                    .await?
                    .map(|hold| hold.claim_margin_ms)
                    .unwrap_or_else(|| trade.claim_margin_ms())
            } else {
                trade.claim_margin_ms()
            };
            return Ok(payout_budget(
                expires_at_ms,
                unix_now_ms(),
                claim_margin_ms,
                final_delta_ms,
            ));
        }
        let Some(hash) = trade.hold_payment_hash.as_deref() else {
            return Ok(PayoutBudget::Refund);
        };
        if let Some(hold) = self.fiber.inbound_hold(hash).await? {
            return Ok(payout_budget(
                hold.expires_at_ms,
                unix_now_ms(),
                hold.claim_margin_ms,
                final_delta_ms,
            ));
        }
        Ok(PayoutBudget::Refund)
    }

    pub(super) async fn finish_recorded_payout(
        &self,
        trade: &Trade,
        status: &str,
        preimage: Option<String>,
    ) -> Result<Vec<Outbound>> {
        match status {
            "Success" => {
                if preimage.is_none() && !self.preimage_pending(trade)? {
                    // Fiber can report success before payment_preimage is filled in.
                    // Leave the recorded hash in place and read it again. Failing
                    // the payout here would clear that hash and could pay the buyer twice.
                    warn!(
                        trade_id = %trade.id,
                        "payout succeeded without payment_preimage; waiting for Fiber to return it"
                    );
                    return Ok(Vec::new());
                }
                self.settle_hold(trade, preimage.as_deref()).await
            }
            "Failed" => self.fail_payout(trade, "buyer payout failed"),
            _ => Ok(Vec::new()),
        }
    }

    pub(super) async fn settle_hold(
        &self,
        trade: &Trade,
        revealed: Option<&str>,
    ) -> Result<Vec<Outbound>> {
        let Some(current) = self.db.get_trade(&trade.id)? else {
            return Ok(Vec::new());
        };
        let phase = current.phase()?;
        // Settle even if a concurrent refund flipped the phase after payout success.
        if !matches!(
            phase,
            Phase::Releasing | Phase::Refunding | Phase::AwaitingInvoice
        ) {
            return Ok(Vec::new());
        }
        if phase != Phase::Releasing {
            self.db
                .set_trade_state(&trade.id, Phase::Releasing.as_str())?;
        }
        let payment_hash = trade
            .hold_payment_hash
            .as_deref()
            .ok_or_else(|| anyhow!("missing hold hash"))?;
        let preimage = match self.db.get_preimage(payment_hash)? {
            Some(stored) => Some(stored),
            None => match revealed {
                Some(revealed) => {
                    self.db.insert_preimage(payment_hash, revealed)?;
                    Some(revealed.to_string())
                }
                None => None,
            },
        };
        if let Some(preimage) = preimage.as_deref() {
            if let Err(error) = self.fiber.create_preimage(payment_hash, preimage).await {
                let text = error.to_string().to_ascii_lowercase();
                if !text.contains("exist") && !text.contains("already") {
                    return Err(error);
                }
            }
            if let Err(error) = self.fiber.settle_invoice(payment_hash, preimage).await {
                let info = self.fiber.get_invoice(payment_hash).await?;
                if InvoiceStatus::parse(&info.status) != Some(InvoiceStatus::Paid) {
                    return Err(error);
                }
            }
        } else {
            let info = self.fiber.get_invoice(payment_hash).await?;
            if InvoiceStatus::parse(&info.status) != Some(InvoiceStatus::Paid) {
                bail!("payout succeeded without a preimage");
            }
        }
        // Leave the watchtower copy. settle_invoice pays the live channel; a
        // force-close of a commitment that still holds the HTLC needs this preimage.
        match apply_release_succeeded(Phase::Releasing) {
            Decision::Ok(phase) => {
                if !self
                    .db
                    .transition_trade_state(&trade.id, &[Phase::Releasing], phase)?
                {
                    return Ok(Vec::new());
                }
                if preimage.is_some()
                    && let Err(error) = self.db.delete_preimage(payment_hash)
                {
                    warn!(%error, trade_id = %trade.id, "delete preimage after settle");
                }
                let mut outbound =
                    party_replies(trade, Envelope::new(SETTLED).with_trade(&trade.id));
                let resolution = self
                    .db
                    .get_trade(&trade.id)?
                    .and_then(|current| current.resolution)
                    .unwrap_or_else(|| crate::types::RESOLUTION_SELLER_RELEASE.to_string());
                let mut published = self.publish_outcome(trade, OUTCOME_SETTLED, &resolution)?;
                published.append(&mut outbound);
                Ok(published)
            }
            other => bail!("invalid settle: {other:?}"),
        }
    }

    pub(super) fn fail_payout(&self, trade: &Trade, reason: &str) -> Result<Vec<Outbound>> {
        match apply_release_failed(Phase::Releasing) {
            Decision::Ok(phase) => {
                if !self
                    .db
                    .transition_trade_state(&trade.id, &[Phase::Releasing], phase)?
                {
                    return Ok(Vec::new());
                }
                if let Some(invoice) = &trade.payout_invoice {
                    self.db.set_payout(&trade.id, invoice, None)?;
                }
                let envelope = Envelope::new(NEW_INVOICE)
                    .with_trade(&trade.id)
                    .with_payload(NewInvoicePayload {
                        reason: reason.to_string(),
                    })?;
                Ok(party_replies(trade, envelope))
            }
            other => bail!("invalid payout fail: {other:?}"),
        }
    }
}
