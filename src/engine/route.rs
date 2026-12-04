use super::Engine;
use super::rules::{
    PayoutProbe, cant_do, party_replies, pay_invoice_replies, payout_invoice_ok, probe_from_error,
    probe_from_failure, same_hash, same_party,
};
use crate::constant::INVOICE_EXPIRY_SECS;
use crate::fiber::{FiberRpc, HashAlgorithm, ParsedInvoice};
use crate::state::{apply_route_blocked, apply_route_failed_after_fiat, apply_route_ready};
use crate::types::{
    Decision, Envelope, NEED_ROUTE, NEW_INVOICE, NewInvoicePayload, Outbound, Phase, WAITING_FIAT,
    WaitingFiatPayload,
};
use crate::types::{Order, Trade};
use crate::util::{
    PayoutBudget, hold_amounts, hold_secs_for_payout, invoice_payable_through,
    payout_invoice_must_last_secs, unix_now, unix_now_ms,
};
use anyhow::{Result, bail};
use tracing::warn;

impl<F: FiberRpc + 'static> Engine<F> {
    /// After fiat-sent is recorded, check the route separately. A missing path moves the
    /// trade to awaiting-invoice without erasing the buyer's payment report.
    pub(crate) async fn route_after_fiat_sent(
        &self,
        trade: &Trade,
    ) -> Result<Option<Vec<Outbound>>> {
        match self.probe_payout(trade).await? {
            PayoutProbe::Ready { .. } => Ok(None),
            PayoutProbe::NoRoute(reason) | PayoutProbe::SessionExists(reason) => {
                Ok(Some(self.mark_awaiting_invoice_after_fiat(trade, &reason)?))
            }
            PayoutProbe::InvoiceExpired => Ok(Some(self.refund_expired_invoice(trade).await?)),
            PayoutProbe::WindowClosed => Ok(Some(self.refund_past_deadline(trade).await?)),
            PayoutProbe::Later => Ok(Some(self.mark_awaiting_invoice_after_fiat(
                trade,
                "could not check the payout route. Send the same invoice again",
            )?)),
        }
    }

    pub(super) async fn after_hold_locked(
        &self,
        trade: &mut Trade,
        order: &Order,
        hold: crate::fiber::InboundHold,
    ) -> Result<Vec<Outbound>> {
        let received_at = unix_now();
        let hold_secs = trade
            .payout_invoice
            .as_deref()
            .map(|invoice| hold_secs_for_payout(invoice, order.hold_secs))
            .unwrap_or(order.hold_secs);
        let expires_at_ms =
            crate::util::hold_window_end_ms(hold.expires_at_ms, received_at, hold_secs);
        trade.hold_received_at = Some(received_at);
        trade.hold_expires_at_ms = Some(expires_at_ms);
        trade.claim_margin_ms = Some(hold.claim_margin_ms);
        self.db.set_hold_received(
            &trade.id,
            Phase::WaitingHold.as_str(),
            received_at,
            Some(expires_at_ms),
            Some(hold.claim_margin_ms),
        )?;
        self.finish_route_probe(trade, order).await
    }

    pub(super) async fn finish_route_probe(
        &self,
        trade: &Trade,
        order: &Order,
    ) -> Result<Vec<Outbound>> {
        match self.probe_payout(trade).await? {
            PayoutProbe::Ready { .. } => self.mark_waiting_fiat(trade, order),
            PayoutProbe::NoRoute(reason) | PayoutProbe::SessionExists(reason) => {
                self.mark_awaiting_route(trade, &reason)
            }
            PayoutProbe::InvoiceExpired => self.refund_expired_invoice(trade).await,
            PayoutProbe::WindowClosed => self.refund_past_deadline(trade).await,
            PayoutProbe::Later => Ok(Vec::new()),
        }
    }

    pub(super) fn mark_waiting_fiat(&self, trade: &Trade, order: &Order) -> Result<Vec<Outbound>> {
        match apply_route_ready(trade.phase()?) {
            Decision::Ok(phase) => {
                self.db.set_trade_state(&trade.id, phase.as_str())?;
                self.db.set_fiat_opened(&trade.id)?;
                let Some(fresh) = self.db.get_trade(&trade.id)? else {
                    bail!("trade {} disappeared", trade.id);
                };
                Ok(party_replies(
                    &fresh,
                    Envelope::new(WAITING_FIAT)
                        .with_trade(&fresh.id)
                        .with_payload(WaitingFiatPayload::from_trade(
                            &fresh,
                            &order.fiat_currency,
                            &order.payment_method,
                        ))?,
                ))
            }
            other => bail!("invalid route ready: {other:?}"),
        }
    }

    pub(super) fn mark_awaiting_route(&self, trade: &Trade, reason: &str) -> Result<Vec<Outbound>> {
        match apply_route_blocked(trade.phase()?) {
            Decision::Ok(phase) => {
                self.db.set_trade_state(&trade.id, phase.as_str())?;
                warn!(trade_id = %trade.id, reason, "payout invoice has no route yet");
                Ok(party_replies(
                    trade,
                    Envelope::new(NEED_ROUTE)
                        .with_trade(&trade.id)
                        .with_payload(NewInvoicePayload {
                            reason: reason.to_string(),
                        })?,
                ))
            }
            other => bail!("invalid route blocked: {other:?}"),
        }
    }

    pub(super) fn mark_awaiting_invoice_after_fiat(
        &self,
        trade: &Trade,
        reason: &str,
    ) -> Result<Vec<Outbound>> {
        match apply_route_failed_after_fiat(trade.phase()?) {
            Decision::Ok(phase) => {
                self.db.set_trade_state(&trade.id, phase.as_str())?;
                warn!(trade_id = %trade.id, reason, "payout route missing after fiat was marked sent");
                Ok(party_replies(
                    trade,
                    Envelope::new(NEW_INVOICE)
                        .with_trade(&trade.id)
                        .with_payload(NewInvoicePayload {
                            reason: reason.to_string(),
                        })?,
                ))
            }
            other => bail!("invalid post-fiat route failure: {other:?}"),
        }
    }

    /// Buyer sends the same payment hash again after the wallet can receive.
    pub(crate) async fn retry_payout_route(
        &self,
        trade: &Trade,
        invoice: &str,
    ) -> Result<Vec<Outbound>> {
        let parsed = match self.require_same_hold_hash(trade, invoice).await? {
            Ok(parsed) => parsed,
            Err(reason) => {
                return Ok(vec![cant_do(
                    &trade.buyer_nostr,
                    Some(trade.id.clone()),
                    &reason,
                )]);
            }
        };
        if let Some(outbound) = self.refund_due_outbound(trade).await? {
            return Ok(outbound);
        }
        self.db.set_payout_with_final_delta(
            &trade.id,
            invoice,
            None,
            parsed.final_tlc_expiry_delta_ms,
        )?;
        let Some(trade) = self.db.get_trade(&trade.id)? else {
            bail!("trade {} disappeared", trade.id);
        };
        let order = self.require_order(&trade.order_id)?;
        match self.probe_payout(&trade).await? {
            PayoutProbe::Ready { .. } => self.mark_waiting_fiat(&trade, &order),
            PayoutProbe::NoRoute(reason) | PayoutProbe::SessionExists(reason) => {
                Ok(vec![cant_do(&trade.buyer_nostr, Some(trade.id), &reason)])
            }
            PayoutProbe::InvoiceExpired => self.refund_expired_invoice(&trade).await,
            PayoutProbe::WindowClosed => self.refund_past_deadline(&trade).await,
            PayoutProbe::Later => Ok(vec![cant_do(
                &trade.buyer_nostr,
                Some(trade.id),
                "could not check the payout route. Send the same invoice again",
            )]),
        }
    }

    /// Replacement invoice while the trade is `awaiting-invoice`.
    pub(crate) async fn retry_awaiting_invoice(
        &self,
        trade: &Trade,
        invoice: &str,
    ) -> Result<Vec<Outbound>> {
        let parsed = match self.require_same_hold_hash(trade, invoice).await? {
            Ok(parsed) => parsed,
            Err(reason) => {
                return Ok(vec![cant_do(
                    &trade.buyer_nostr,
                    Some(trade.id.clone()),
                    &reason,
                )]);
            }
        };
        if let Some(outbound) = self.refund_due_outbound(trade).await? {
            return Ok(outbound);
        }
        self.db.set_payout_with_final_delta(
            &trade.id,
            invoice,
            None,
            parsed.final_tlc_expiry_delta_ms,
        )?;
        if trade.fiat_acknowledged {
            self.db
                .set_trade_state(&trade.id, Phase::Releasing.as_str())?;
            self.watch(&trade.id)?;
            return Ok(Vec::new());
        }
        let Some(trade) = self.db.get_trade(&trade.id)? else {
            bail!("trade {} disappeared", trade.id);
        };
        self.db
            .set_trade_state(&trade.id, Phase::FiatSent.as_str())?;
        self.watch(&trade.id)?;
        if let Some(route) = self.route_after_fiat_sent(&trade).await? {
            return Ok(route);
        }
        Ok(Vec::new())
    }

    /// Fiber dry run. A returned preimage is ignored and does not open fiat.
    /// Ready carries the TLC limit so release can send without a second budget pass.
    pub(super) async fn probe_payout(&self, trade: &Trade) -> Result<PayoutProbe> {
        let Some(invoice) = trade
            .payout_invoice
            .clone()
            .filter(|invoice| !invoice.trim().is_empty())
        else {
            warn!(trade_id = %trade.id, "payout invoice missing; holding fiat");
            return Ok(PayoutProbe::Later);
        };
        let parsed = match self.fiber.parse_invoice(&invoice).await {
            Ok(parsed) => parsed,
            Err(error) => {
                warn!(trade_id = %trade.id, %error, "payout invoice could not be parsed");
                return Ok(PayoutProbe::Later);
            }
        };
        if parsed
            .expires_at_ms
            .is_some_and(|expires| expires < unix_now_ms())
        {
            return Ok(PayoutProbe::InvoiceExpired);
        }
        if trade.final_tlc_expiry_delta_ms != Some(parsed.final_tlc_expiry_delta_ms) {
            self.db
                .set_final_tlc_expiry_delta_ms(&trade.id, parsed.final_tlc_expiry_delta_ms)?;
        }
        let budget = self
            .outgoing_budget(trade, parsed.final_tlc_expiry_delta_ms)
            .await?;
        let tlc_expiry_limit_ms = match budget {
            PayoutBudget::Refund => return Ok(PayoutProbe::WindowClosed),
            PayoutBudget::ShorterInvoice => {
                return Ok(PayoutProbe::NoRoute(
                    "payout invoice lock is longer than the hold has left".into(),
                ));
            }
            PayoutBudget::Send {
                tlc_expiry_limit_ms,
            } => tlc_expiry_limit_ms,
        };
        match self
            .fiber
            .probe_payment(&invoice, tlc_expiry_limit_ms)
            .await
        {
            Ok(payment) if payment.preimage.is_some() => {
                warn!(
                    trade_id = %trade.id,
                    "dry run returned a preimage; fiat stays closed"
                );
                Ok(PayoutProbe::Later)
            }
            Ok(payment) if payment.status == "Failed" => {
                Ok(probe_from_failure(payment.failed_error.as_deref()))
            }
            Ok(_) => {
                // Fiat windows need the invoice lock, not Fiber's shortest default.
                if trade.fiat_sent_at.is_none()
                    && trade.hold_expires_at_ms.is_some_and(|expires| {
                        crate::util::fiat_deadline_secs(
                            expires,
                            trade.claim_margin_ms(),
                            parsed.final_tlc_expiry_delta_ms,
                        ) <= unix_now()
                    })
                {
                    return Ok(PayoutProbe::NoRoute(
                        "payout invoice lock is longer than the hold has left".into(),
                    ));
                }
                Ok(PayoutProbe::Ready {
                    tlc_expiry_limit_ms,
                })
            }
            Err(error) => Ok(probe_from_error(&error)),
        }
    }

    /// Create the seller's hold under the buyer's payment hash. No preimage is stored.
    pub(crate) async fn bind_buyer_hold(
        &self,
        trade: &Trade,
        invoice: &str,
    ) -> Result<Result<Vec<Outbound>, String>> {
        if trade.phase()? != Phase::WaitingInvoice {
            return self.replay_bound_hold(trade);
        }
        let parsed = match self.fiber.parse_invoice(invoice).await {
            Ok(parsed) => parsed,
            Err(error) => return Ok(Err(format!("payout invoice rejected: {error}"))),
        };
        let expected = match crate::util::invoice_shannons(trade.shannons, trade.coordinator) {
            Ok(amount) => amount,
            Err(error) => return Ok(Err(error.to_string())),
        };
        if let Err(reason) = payout_invoice_ok(&parsed, self.fiber.currency(), expected) {
            return Ok(Err(reason));
        }
        if self.db.hold_hash_used(&parsed.payment_hash, &trade.id)? {
            return Ok(Err("this payout hash was already used".into()));
        }
        let order = self.require_order(&trade.order_id)?;
        let hold_secs = hold_secs_for_payout(invoice, order.hold_secs);
        if crate::util::fiat_deadline_secs(
            hold_secs as i64 * 1_000,
            crate::constant::CLAIM_MARGIN_MS,
            parsed.final_tlc_expiry_delta_ms,
        ) <= 0
        {
            return Ok(Err(
                "payout invoice lock is longer than the hold has left".into()
            ));
        }
        let must_last = payout_invoice_must_last_secs(
            hold_secs,
            crate::constant::CLAIM_MARGIN_MS,
            parsed.final_tlc_expiry_delta_ms,
        );
        let until_ms = unix_now_ms().saturating_add(must_last as i64 * 1_000);
        if !invoice_payable_through(parsed.expires_at_ms, until_ms) {
            let hours = must_last.div_ceil(3_600);
            return Ok(Err(format!(
                "payout invoice expires before the hold can be paid. It has to stay payable for {hours} hours, or have no expiry"
            )));
        }
        let via_trampoline = crate::fiber::decode_hinted_invoice(invoice).is_ok();
        let amounts = match hold_amounts(trade.shannons, via_trampoline, trade.coordinator) {
            Ok(amounts) => amounts,
            Err(error) => return Ok(Err(error.to_string())),
        };
        let lock = amounts.lock_shannons;
        let created = match self
            .fiber
            .new_hold_invoice(
                lock,
                &parsed.payment_hash,
                parsed.hash_algorithm,
                &format!("twine {}", trade.id),
                hold_secs * 1_000,
                INVOICE_EXPIRY_SECS,
            )
            .await
        {
            Ok(created) => created,
            Err(error) => return Ok(Err(format!("hold invoice failed: {error}"))),
        };
        let created_at = unix_now();
        if let Err(error) = self.db.bind_hold_and_payout(
            &trade.id,
            &parsed.payment_hash,
            &created.invoice,
            created_at,
            invoice,
            parsed.final_tlc_expiry_delta_ms,
        ) {
            let _ = self.fiber.cancel_invoice(&parsed.payment_hash).await;
            return Err(error);
        }
        self.watch(&trade.id)?;
        let order = self.require_order(&trade.order_id)?;
        Ok(Ok(pay_invoice_replies(
            trade,
            &order,
            created.invoice,
            created_at,
            hold_secs,
            amounts,
        )?))
    }

    /// The gift wrap already created this hold. Send the same pay-invoice again
    /// instead of opening another one.
    fn replay_bound_hold(&self, trade: &Trade) -> Result<Result<Vec<Outbound>, String>> {
        let (Some(invoice), Some(created_at)) = (
            trade
                .hold_invoice
                .clone()
                .filter(|invoice| !invoice.is_empty()),
            trade.hold_created_at,
        ) else {
            return Ok(Err("this trade is not waiting for an invoice".into()));
        };
        let order = self.require_order(&trade.order_id)?;
        let payout = trade.payout_invoice.as_deref().unwrap_or("");
        let hold_secs = hold_secs_for_payout(payout, order.hold_secs);
        let via_trampoline = crate::fiber::decode_hinted_invoice(payout).is_ok();
        let amounts = match hold_amounts(trade.shannons, via_trampoline, trade.coordinator) {
            Ok(amounts) => amounts,
            Err(error) => return Ok(Err(error.to_string())),
        };
        self.watch(&trade.id)?;
        Ok(Ok(pay_invoice_replies(
            trade, &order, invoice, created_at, hold_secs, amounts,
        )?))
    }

    /// A replacement invoice has to settle the hold that already exists.
    pub(crate) async fn require_same_hold_hash(
        &self,
        trade: &Trade,
        invoice: &str,
    ) -> Result<Result<ParsedInvoice, String>> {
        let Some(hold_hash) = trade.hold_payment_hash.as_deref() else {
            return Ok(Err("hold is not open yet".into()));
        };
        let parsed = match self.fiber.parse_invoice(invoice).await {
            Ok(parsed) => parsed,
            Err(error) => return Ok(Err(format!("payout invoice rejected: {error}"))),
        };
        if !same_hash(&parsed.payment_hash, hold_hash) {
            return Ok(Err(
                "this invoice uses a new payment hash. Retry with the same hash as the hold".into(),
            ));
        }
        let hold_algorithm = match self.hold_algorithm(trade).await? {
            Ok(algorithm) => algorithm,
            Err(reason) => return Ok(Err(reason)),
        };
        if parsed.hash_algorithm != hold_algorithm {
            return Ok(Err(
                "this invoice uses a different hash algorithm than the hold".into(),
            ));
        }
        let expected = match crate::util::invoice_shannons(trade.shannons, trade.coordinator) {
            Ok(amount) => amount,
            Err(error) => return Ok(Err(error.to_string())),
        };
        if let Err(reason) = payout_invoice_ok(&parsed, self.fiber.currency(), expected) {
            return Ok(Err(reason));
        }
        if let Some(current) = trade
            .payout_invoice
            .as_deref()
            .map(str::trim)
            .filter(|invoice| !invoice.is_empty())
            && current != invoice.trim()
        {
            let stored = match self.fiber.parse_invoice(current).await {
                Ok(stored) => stored,
                Err(error) => {
                    return Ok(Err(format!("stored payout invoice rejected: {error}")));
                }
            };
            if stored.payee.is_none()
                || parsed.payee.is_none()
                || !same_party(&stored.payee, &parsed.payee)
            {
                return Ok(Err(
                    "a replacement invoice has to name the same payee as the hold".into(),
                ));
            }
            if !same_party(&stored.trampoline_hint, &parsed.trampoline_hint) {
                return Ok(Err(
                    "this invoice uses a different trampoline than the hold".into(),
                ));
            }
        }
        let until_ms = trade
            .hold_expires_at_ms
            .map(|expires| {
                crate::util::payout_deadline_secs(
                    expires,
                    trade.claim_margin_ms(),
                    parsed.final_tlc_expiry_delta_ms,
                )
                .saturating_mul(1000)
            })
            .unwrap_or_else(unix_now_ms);
        if !invoice_payable_through(parsed.expires_at_ms, until_ms) {
            return Ok(Err("this invoice expires before the payout window".into()));
        }
        Ok(Ok(parsed))
    }

    pub(super) async fn hold_algorithm(
        &self,
        trade: &Trade,
    ) -> Result<Result<HashAlgorithm, String>> {
        let Some(invoice) = trade.hold_invoice.as_deref() else {
            return Ok(Err("hold is not open yet".into()));
        };
        match self.fiber.parse_invoice(invoice).await {
            Ok(parsed) => Ok(Ok(parsed.hash_algorithm)),
            Err(error) => Ok(Err(format!("hold invoice rejected: {error}"))),
        }
    }
}
