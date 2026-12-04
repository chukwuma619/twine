use super::Engine;
use super::rules::{
    BUYER_UNPAID_REASON, CHAT_KEY_REQUIRED, FIAT_OWED_REASON, FIAT_WINDOW_CLOSED,
    PAYOUT_INVOICE_EXPIRED, RECORD_ALREADY, cant_do, fiat_owed_timeout, party_replies,
    payment_missing, refund_reason,
};
use crate::constant::INVOICE_EXPIRY_SECS;
use crate::fiber::FiberRpc;
use crate::state::{apply_clock, apply_expired};
use crate::types::{
    Decision, EXPIRED, Envelope, InvoiceStatus, NewInvoicePayload, OUTCOME_BUYER_UNPAID,
    OUTCOME_FIAT_OWED, OUTCOME_SETTLED, OUTCOME_UNRESOLVED, Outbound, Phase, REFUNDING, SETTLED,
    TRADE_RECORD, TradeRecord, TradeRecordNotice,
};
use crate::types::{Order, Trade};
use crate::util::{hold_secs_for_payout, unix_now};
use anyhow::{Result, anyhow, bail};
use tracing::warn;

impl<F: FiberRpc + 'static> Engine<F> {
    pub async fn on_hold_status(&self, trade_id: &str) -> Result<Vec<Outbound>> {
        let _trade_guard = self.lock_trade(trade_id).await;
        let Some(mut trade) = self.db.get_trade(trade_id)? else {
            bail!("trade {trade_id} not found");
        };
        let phase = trade.phase()?;
        if phase == Phase::WaitingInvoice {
            return self.expire_waiting_invoice(&trade).await;
        }
        if !phase.watched() {
            return Ok(Vec::new());
        }
        let payment_hash = trade
            .hold_payment_hash
            .clone()
            .ok_or_else(|| anyhow!("trade missing hold hash"))?;
        let invoice = self.fiber.get_invoice(&payment_hash).await?;
        let status = InvoiceStatus::parse(&invoice.status)
            .ok_or_else(|| anyhow!("unknown invoice status {}", invoice.status))?;
        let order = self.require_order(&trade.order_id)?;
        // Fiber Expired is Open + wall-clock only; Received stays settleable. Paid or a
        // successful payout during release should settle locally before we expire.
        if status == InvoiceStatus::Paid
            && matches!(phase, Phase::Releasing | Phase::AwaitingInvoice)
            && let Some(outbound) = self.finish_hold_after_payout(&trade).await?
        {
            return Ok(outbound);
        }
        if status == InvoiceStatus::Expired {
            if matches!(phase, Phase::Releasing | Phase::AwaitingInvoice) {
                if let Some(outbound) = self.finish_hold_after_payout(&trade).await? {
                    return Ok(outbound);
                }
                // Wait while a payout may still land or a preimage is already known.
                if self.preimage_pending(&trade)? {
                    warn!(
                        trade_id = %trade.id,
                        "hold reports Expired with a stored preimage; waiting to settle"
                    );
                    return Ok(Vec::new());
                }
                // Reload: a concurrent payout poll may have recorded the hash after we loaded.
                let trade = self.db.get_trade(&trade.id)?.unwrap_or(trade);
                // Twine pays the hold hash; prefer the recorded payout hash, else the hold.
                if let Some(hash) = trade
                    .payout_payment_hash
                    .as_deref()
                    .or(trade.hold_payment_hash.as_deref())
                {
                    match self.fiber.get_payment(hash).await {
                        Ok(payment) if payment.status == "Failed" => {}
                        Ok(payment) => {
                            warn!(
                                trade_id = %trade.id,
                                status = %payment.status,
                                "hold reports Expired during payout; waiting to settle or confirm"
                            );
                            return Ok(Vec::new());
                        }
                        Err(error) if payment_missing(&error) => {
                            if trade.payout_payment_hash.is_some() {
                                warn!(
                                    trade_id = %trade.id,
                                    "hold reports Expired and payout is not in Fiber yet; waiting"
                                );
                                return Ok(Vec::new());
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
                return self.expire_trade(&order, &trade).await;
            }
            return self.expire_trade(&order, &trade).await;
        }
        if status == InvoiceStatus::Cancelled && phase == Phase::WaitingHold {
            return self.complete_cancel(&order, &trade).await;
        }
        // A seller payment can land as Paid when Fiber settles the hold before
        // this poll observes Received. Either status means the coins arrived.
        // Both still need the inbound TLC expiry so pay_by / release clocks exist.
        if phase == Phase::WaitingHold
            && matches!(status, InvoiceStatus::Received | InvoiceStatus::Paid)
        {
            if trade.hold_expires_at_ms.is_none() {
                if let Some(hold) = self.fiber.inbound_hold(&payment_hash).await? {
                    let outbound = self.after_hold_locked(&mut trade, &order, hold).await?;
                    if !outbound.is_empty() {
                        return Ok(outbound);
                    }
                } else if status == InvoiceStatus::Received {
                    // Fiber leaves the invoice Received after the TLC is gone, and
                    // this daemon never stored an expiry, so the refund clock cannot
                    // start. Return the slice. Do not open fiat.
                    return self.expire_trade(&order, &trade).await;
                } else {
                    return Ok(Vec::new());
                }
            } else if trade
                .route_by()
                .is_some_and(|deadline| unix_now() < deadline)
            {
                // Later may retry while the payout can still start. Do not slide
                // the lock time; that would pin the seller past the trade window.
                let outbound = self.finish_route_probe(&trade, &order).await?;
                if !outbound.is_empty() {
                    return Ok(outbound);
                }
            }
            let Some(reloaded) = self.db.get_trade(&trade.id)? else {
                bail!("trade {} disappeared", trade.id);
            };
            trade = reloaded;
        }
        if matches!(status, InvoiceStatus::Received | InvoiceStatus::Paid)
            && trade.hold_expires_at_ms.is_none()
        {
            self.remember_hold_expiry(&mut trade, &payment_hash).await?;
        }
        if trade.phase()? == Phase::Refunding && self.preimage_pending(&trade)? {
            return self.settle_hold(&trade, None).await;
        }
        let mut refund = self.refund_if_due(&trade).await?;
        let Some(trade) = self.db.get_trade(&trade.id)? else {
            bail!("trade {} disappeared", trade.id);
        };
        if let Some(done) = self.finish_returned_hold(&order, &trade, status).await? {
            if done.is_empty() && !refund.is_empty() {
                let mut published = self.publish_fiat_owed_if_due(&trade)?;
                published.append(&mut refund);
                return Ok(published);
            }
            if done.is_empty() {
                let unresolved = self.publish_fiat_owed_if_due(&trade)?;
                if !unresolved.is_empty() {
                    return Ok(unresolved);
                }
            }
            return Ok(done);
        }
        if !refund.is_empty() {
            let mut published = self.publish_fiat_owed_if_due(&trade)?;
            published.append(&mut refund);
            return Ok(published);
        }
        let unresolved = self.publish_fiat_owed_if_due(&trade)?;
        if !unresolved.is_empty() {
            return Ok(unresolved);
        }
        self.release_due_notice(&trade)
    }

    /// After `refunding`, credit the slice once Fiber shows `Received` and the inbound TLC is gone.
    pub(super) async fn finish_returned_hold(
        &self,
        order: &Order,
        trade: &Trade,
        status: InvoiceStatus,
    ) -> Result<Option<Vec<Outbound>>> {
        if trade.phase()? != Phase::Refunding {
            return Ok(None);
        }
        if status == InvoiceStatus::Paid {
            let outbound = self
                .finish_hold_after_payout(trade)
                .await?
                .unwrap_or_default();
            return Ok(Some(outbound));
        }
        if status != InvoiceStatus::Received {
            return Ok(None);
        }
        if let Some(outbound) = self.finish_hold_after_payout(trade).await? {
            return Ok(Some(outbound));
        }
        if self.preimage_pending(trade)? {
            return Ok(Some(self.settle_hold(trade, None).await?));
        }
        let Some(hash) = trade.hold_payment_hash.as_deref() else {
            return Ok(None);
        };
        if self.fiber.inbound_hold(hash).await?.is_some() {
            return Ok(None);
        }
        Ok(Some(self.expire_trade(order, trade).await?))
    }

    pub(crate) async fn expire_trade(&self, order: &Order, trade: &Trade) -> Result<Vec<Outbound>> {
        match apply_expired(trade.phase()?) {
            Decision::Ok(_) => {
                // Prefer settle if a payout already revealed the preimage.
                if matches!(trade.phase()?, Phase::Releasing | Phase::AwaitingInvoice)
                    && let Some(outbound) = self.finish_hold_after_payout(trade).await?
                {
                    return Ok(outbound);
                }
                // Stop claiming before the slice goes back on the book. Refunding is
                // watched, so a crash here retries the drop instead of bricking boot.
                if trade.phase()? != Phase::Refunding && !self.db.enter_refunding(&trade.id)? {
                    return Ok(Vec::new());
                }
                if self.preimage_pending(trade)? {
                    self.drop_preimage(trade).await?;
                }
                if !self.finish_terminal(order, trade, Phase::Expired)? {
                    return Ok(Vec::new());
                }
                let order = self.require_order(&order.id)?;
                let mut outbound =
                    party_replies(trade, Envelope::new(EXPIRED).with_trade(&trade.id));
                if trade.fiat_acknowledged {
                    let mut published = self.publish_outcome(
                        trade,
                        OUTCOME_FIAT_OWED,
                        crate::types::RESOLUTION_FIAT_OWED,
                    )?;
                    published.append(&mut outbound);
                    outbound = published;
                } else {
                    let mut published = self.publish_fiat_owed_if_due(trade)?;
                    published.append(&mut outbound);
                    outbound = published;
                }
                outbound.insert(0, Outbound::PublicOrder(order.public()));
                Ok(outbound)
            }
            Decision::Reject(_) => Ok(Vec::new()),
            Decision::NoOp => Ok(Vec::new()),
        }
    }

    /// Settle locally when Fiber already paid the hold, or when the buyer payout
    /// succeeded and the preimage is available. Open+Expired cannot settle on Fiber.
    pub(super) async fn finish_hold_after_payout(
        &self,
        trade: &Trade,
    ) -> Result<Option<Vec<Outbound>>> {
        let Some(hash) = trade.hold_payment_hash.clone() else {
            return Ok(None);
        };
        let hold = self.fiber.get_invoice(&hash).await?;
        let hold_status = InvoiceStatus::parse(&hold.status);
        let payment = match self.fiber.get_payment(&hash).await {
            Ok(payment) => Some(payment),
            Err(error) if payment_missing(&error) => None,
            Err(error) => return Err(error),
        };
        let payout_ok = payment
            .as_ref()
            .is_some_and(|payment| payment.status == "Success");
        let preimage_ready = self.preimage_pending(trade)?
            || payment
                .as_ref()
                .and_then(|payment| payment.preimage.as_deref())
                .is_some();
        if !preimage_ready && payout_ok {
            return Ok(Some(Vec::new()));
        }
        if hold_status != Some(InvoiceStatus::Paid) && !preimage_ready && !payout_ok {
            // Inflight under the hold hash — pause so a stale payout_payment_hash=None
            // snapshot cannot expire while send_payment is live.
            if payment
                .as_ref()
                .is_some_and(|payment| payment.status != "Failed")
            {
                return Ok(Some(Vec::new()));
            }
            return Ok(None);
        }
        if trade.phase()? != Phase::Releasing {
            self.db
                .set_trade_state(&trade.id, Phase::Releasing.as_str())?;
        }
        if trade.payout_payment_hash.is_none()
            && let Some(invoice) = trade.payout_invoice.as_deref()
        {
            self.db.set_payout(&trade.id, invoice, Some(&hash))?;
        }
        let Some(trade) = self.db.get_trade(&trade.id)? else {
            bail!("trade {} disappeared", trade.id);
        };
        let revealed = payment.and_then(|payment| payment.preimage);
        match self.settle_hold(&trade, revealed.as_deref()).await {
            Ok(outbound) => Ok(Some(outbound)),
            Err(error)
                if hold_status == Some(InvoiceStatus::Expired) && (payout_ok || preimage_ready) =>
            {
                // Buyer already got CKB; keep the watchtower preimage and finish locally.
                warn!(
                    trade_id = %trade.id,
                    %error,
                    "payout succeeded but hold is Expired; marking settled without Fiber settle"
                );
                if !self.db.transition_trade_state(
                    &trade.id,
                    &[Phase::Releasing],
                    Phase::Settled,
                )? {
                    return Ok(Some(Vec::new()));
                }
                Ok(Some(party_replies(
                    &trade,
                    Envelope::new(SETTLED).with_trade(&trade.id),
                )))
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn remember_hold_expiry(
        &self,
        trade: &mut Trade,
        payment_hash: &str,
    ) -> Result<()> {
        let Some(hold) = self.fiber.inbound_hold(payment_hash).await? else {
            return Ok(());
        };
        let locked_at = trade.hold_received_at.unwrap_or_else(unix_now);
        let order_hold_secs = self
            .db
            .get_order(&trade.order_id)?
            .map_or(crate::constant::HOLD_SECS, |order| order.hold_secs);
        let hold_secs = trade
            .payout_invoice
            .as_deref()
            .map(|invoice| hold_secs_for_payout(invoice, order_hold_secs))
            .unwrap_or(order_hold_secs);
        let expires_at_ms =
            crate::util::hold_window_end_ms(hold.expires_at_ms, locked_at, hold_secs);
        self.db
            .set_hold_timing(&trade.id, expires_at_ms, hold.claim_margin_ms)?;
        trade.hold_expires_at_ms = Some(expires_at_ms);
        trade.claim_margin_ms = Some(hold.claim_margin_ms);
        if trade.hold_received_at.is_none() {
            let now = unix_now();
            self.db.set_hold_received_at(&trade.id, now)?;
            trade.hold_received_at = Some(now);
        }
        Ok(())
    }

    pub(super) async fn refund_if_due(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        let phase = trade.phase()?;
        let (deadline, reason) = match phase {
            Phase::WaitingHold => (trade.route_by(), None),
            Phase::AwaitingRoute | Phase::WaitingFiat => (trade.pay_by(), Some(FIAT_WINDOW_CLOSED)),
            Phase::FiatSent | Phase::AwaitingInvoice | Phase::Releasing => (trade.route_by(), None),
            _ => (None, None),
        };
        match apply_clock(phase, unix_now(), deadline) {
            Decision::Ok(Phase::Refunding) => self.refund_for(trade, reason).await,
            Decision::NoOp => Ok(Vec::new()),
            other => bail!("invalid clock: {other:?}"),
        }
    }

    /// Opens a dispute once, after the seller's 2-hour grace, while a payout can still start.
    pub(super) fn release_due_notice(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        if !matches!(trade.phase()?, Phase::FiatSent | Phase::AwaitingInvoice)
            || trade.fiat_acknowledged
            || trade.release_prompted
        {
            return Ok(Vec::new());
        }
        let Some(release_by) = trade.release_by() else {
            return Ok(Vec::new());
        };
        if unix_now() < release_by {
            return Ok(Vec::new());
        }
        self.db.set_release_prompted(&trade.id)?;
        if trade.dispute_open() {
            return Ok(Vec::new());
        }
        crate::app::dispute::open_dispute(self, trade, crate::types::DISPUTE_BY_AUTO)
    }

    /// Solver found the buyer did not pay. Counts on the public trade record.
    pub(crate) async fn record_buyer_unpaid(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        if trade.outcome.is_some() {
            bail!("trade {} already has a public record", trade.id);
        }
        self.db.set_fiat_acknowledged(&trade.id, false)?;
        let open = trade.dispute_open();
        if open {
            self.db.close_dispute(
                &trade.id,
                crate::types::DISPUTE_BUYER_UNPAID,
                crate::types::RESOLUTION_BUYER_UNPAID,
            )?;
        }
        let mut outbound = if open {
            self.refund_for(trade, Some(BUYER_UNPAID_REASON)).await?
        } else {
            party_replies(
                trade,
                Envelope::new(REFUNDING)
                    .with_trade(&trade.id)
                    .with_payload(NewInvoicePayload {
                        reason: BUYER_UNPAID_REASON.to_string(),
                    })?,
            )
        };
        let mut published = self.publish_outcome(
            trade,
            OUTCOME_BUYER_UNPAID,
            crate::types::RESOLUTION_BUYER_UNPAID,
        )?;
        published.append(&mut outbound);
        Ok(published)
    }

    /// Fiat arrived and the payout can no longer start. The CKB returns to the seller.
    pub(crate) async fn record_fiat_owed(
        &self,
        trade: &Trade,
        sender: &str,
    ) -> Result<Vec<Outbound>> {
        if trade.outcome.is_some() {
            return Ok(vec![cant_do(
                sender,
                Some(trade.id.clone()),
                RECORD_ALREADY,
            )]);
        }
        if !trade.chat_key_shared {
            return Ok(vec![cant_do(
                sender,
                Some(trade.id.clone()),
                CHAT_KEY_REQUIRED,
            )]);
        }
        self.db.set_fiat_acknowledged(&trade.id, true)?;
        if trade.dispute_open() {
            self.db.close_dispute(
                &trade.id,
                crate::types::DISPUTE_FIAT_OWED,
                crate::types::RESOLUTION_FIAT_OWED,
            )?;
            return self.begin_refund(trade).await;
        }
        let mut outbound = party_replies(
            trade,
            Envelope::new(REFUNDING)
                .with_trade(&trade.id)
                .with_payload(NewInvoicePayload {
                    reason: FIAT_OWED_REASON.to_string(),
                })?,
        );
        let mut published =
            self.publish_outcome(trade, OUTCOME_FIAT_OWED, crate::types::RESOLUTION_FIAT_OWED)?;
        published.append(&mut outbound);
        Ok(published)
    }

    pub(crate) async fn begin_refund(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        self.refund_for(trade, None).await
    }

    pub(super) async fn refund_for(
        &self,
        trade: &Trade,
        reason: Option<&str>,
    ) -> Result<Vec<Outbound>> {
        if let Some(outbound) = self.settle_if_buyer_paid(trade).await? {
            return Ok(outbound);
        }
        if !self.db.enter_refunding(&trade.id)? {
            return Ok(Vec::new());
        }
        self.drop_preimage(trade).await?;
        let acknowledged = self
            .db
            .get_trade(&trade.id)?
            .is_some_and(|current| current.fiat_acknowledged);
        let text = refund_reason(reason, acknowledged);
        let mut envelope = Envelope::new(REFUNDING).with_trade(&trade.id);
        if let Some(text) = &text {
            envelope = envelope.with_payload(NewInvoicePayload {
                reason: text.clone(),
            })?;
        }
        let mut outbound = party_replies(trade, envelope);
        if acknowledged {
            let mut published =
                self.publish_outcome(trade, OUTCOME_FIAT_OWED, crate::types::RESOLUTION_FIAT_OWED)?;
            published.append(&mut outbound);
            outbound = published;
        }
        Ok(outbound)
    }

    /// Settle instead of refund when the buyer payout already revealed Sb.
    pub(super) async fn settle_if_buyer_paid(
        &self,
        trade: &Trade,
    ) -> Result<Option<Vec<Outbound>>> {
        let Some(hash) = trade.hold_payment_hash.as_deref() else {
            return Ok(None);
        };
        let phase = trade.phase()?;
        if self.preimage_pending(trade)?
            && matches!(
                phase,
                Phase::Releasing | Phase::Refunding | Phase::AwaitingInvoice
            )
        {
            return Ok(Some(self.settle_hold(trade, None).await?));
        }
        match self.fiber.get_payment(hash).await {
            Ok(payment) if payment.status == "Success" => Ok(Some(
                self.settle_hold(trade, payment.preimage.as_deref()).await?,
            )),
            Ok(_) => Ok(None),
            Err(error) if payment_missing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Public record plus the same outcome for the two apps. The first write sticks.
    pub(super) fn publish_outcome(
        &self,
        trade: &Trade,
        outcome: &str,
        resolution: &str,
    ) -> Result<Vec<Outbound>> {
        if !self.db.set_outcome_once(&trade.id, outcome, resolution)? {
            return Ok(Vec::new());
        }
        let order = self.require_order(&trade.order_id)?;
        let record = match outcome {
            OUTCOME_FIAT_OWED => TradeRecord::fiat_owed(trade, &order.fiat_currency, resolution),
            OUTCOME_BUYER_UNPAID => {
                TradeRecord::buyer_unpaid(trade, &order.fiat_currency, resolution)
            }
            OUTCOME_UNRESOLVED => TradeRecord::unresolved(trade, &order.fiat_currency, resolution),
            OUTCOME_SETTLED => TradeRecord::settled(trade, &order.fiat_currency, resolution),
            _ => bail!("unknown trade outcome {outcome}"),
        };
        let mut outbound = party_replies(
            trade,
            Envelope::new(TRADE_RECORD)
                .with_trade(&trade.id)
                .with_payload(TradeRecordNotice {
                    outcome: outcome.to_string(),
                    resolution: resolution.to_string(),
                })?,
        );
        outbound.insert(0, Outbound::TradeRecord(record));
        Ok(outbound)
    }

    /// The buyer's report stands: publish `fiat-owed` and keep the CKB from being released later.
    pub(crate) fn publish_fiat_owed_if_due(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        if !fiat_owed_timeout(trade, unix_now()) {
            return Ok(Vec::new());
        }
        if trade.dispute_open() {
            self.db.close_dispute(
                &trade.id,
                crate::types::DISPUTE_FIAT_OWED,
                crate::types::RESOLUTION_FIAT_OWED,
            )?;
        }
        self.db.set_fiat_acknowledged(&trade.id, true)?;
        self.publish_outcome(trade, OUTCOME_FIAT_OWED, crate::types::RESOLUTION_FIAT_OWED)
    }

    pub(super) async fn refund_expired_invoice(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        warn!(
            trade_id = %trade.id,
            "payout invoice expired; refunding the seller"
        );
        self.refund_for(trade, Some(PAYOUT_INVOICE_EXPIRED)).await
    }

    pub(crate) async fn expire_waiting_invoice(&self, trade: &Trade) -> Result<Vec<Outbound>> {
        let Some(created) = trade.hold_created_at else {
            return Ok(Vec::new());
        };
        if unix_now() < created + INVOICE_EXPIRY_SECS as i64 {
            return Ok(Vec::new());
        }
        let order = self.require_order(&trade.order_id)?;
        self.complete_cancel(&order, trade).await
    }

    pub(crate) async fn drop_preimage(&self, trade: &Trade) -> Result<()> {
        let Some(hash) = trade.hold_payment_hash.as_deref() else {
            return Ok(());
        };
        if self.db.get_preimage(hash)?.is_none() {
            return Ok(());
        }
        self.fiber.remove_preimage(hash).await?;
        self.db.delete_preimage(hash)?;
        Ok(())
    }

    pub(crate) async fn refund_due_outbound(&self, trade: &Trade) -> Result<Option<Vec<Outbound>>> {
        let outbound = self.refund_if_due(trade).await?;
        if outbound.is_empty() {
            Ok(None)
        } else {
            Ok(Some(outbound))
        }
    }
}
