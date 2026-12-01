use crate::engine::{
    Engine, RECORD_ALREADY, WINDOW_ENDED, cant_do, party_replies, release_refusal,
};
use crate::fiber::FiberRpc;
use crate::types::Outbound;
use crate::{
    Actor, Envelope, Phase, RELEASING, ResolvePayload, SolverPermission, Winner, apply_resolve,
    parse_winner, same_nostr, unix_now,
};
use anyhow::Result;

pub(crate) async fn on_resolve<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let Some(trade_id) = envelope.trade_id.clone() else {
        return Ok(vec![cant_do(sender, None, "trade_id is required")]);
    };
    let payload: ResolvePayload = match envelope.decode_payload() {
        Ok(payload) => payload,
        Err(_) => {
            return Ok(vec![cant_do(
                sender,
                Some(trade_id),
                "invalid resolve payload",
            )]);
        }
    };
    let Some(winner) = parse_winner(&payload.winner) else {
        return Ok(vec![cant_do(
            sender,
            Some(trade_id),
            "winner must be buyer, seller, or fiat-owed",
        )]);
    };
    let Some(trade) = engine.db.get_trade(&trade_id)? else {
        return Ok(vec![cant_do(sender, Some(trade_id), "trade not found")]);
    };
    let actor = engine.trade_actor(&trade, sender);
    let phase = trade.phase()?;
    let open = trade.dispute_open();
    let assigned = engine.db.assigned_solver(&trade.id)?;
    let holder_permission = match assigned.as_deref() {
        Some(holder) => engine.db.solver_permission(holder)?,
        None => None,
    };
    // A dispute with nobody live on it has to be taken. Once the hold is already
    // refunding, a read-write solver can still write the record if the holder was removed.
    if holder_permission.is_none()
        && (open || (assigned.is_none() && matches!(phase, Phase::Refunding | Phase::Expired)))
    {
        return Ok(vec![cant_do(
            sender,
            Some(trade_id),
            "a solver has not taken this dispute",
        )]);
    }
    if holder_permission == Some(SolverPermission::Read)
        && assigned
            .as_deref()
            .is_some_and(|holder| same_nostr(holder, sender))
    {
        return Ok(vec![cant_do(
            sender,
            Some(trade_id),
            "a read solver cannot resolve a dispute",
        )]);
    }
    let window_closed = trade
        .route_by()
        .is_some_and(|deadline| unix_now() >= deadline);
    if actor == Actor::Solver && trade.outcome.is_some() {
        return Ok(vec![cant_do(sender, Some(trade_id), RECORD_ALREADY)]);
    }
    // The missed window is already `fiat-owed`. A payout must not start in the gap
    // before Fiber's routing deadline. A decision after that deadline still records
    // an outcome when none has been published.
    if actor == Actor::Solver && !window_closed && release_refusal(&trade, unix_now()).is_some() {
        return Ok(vec![cant_do(sender, Some(trade_id), WINDOW_ENDED)]);
    }
    if matches!(phase, Phase::Refunding | Phase::Expired) || (open && window_closed) {
        if actor != Actor::Solver {
            return Ok(vec![cant_do(
                sender,
                Some(trade_id),
                "only the solver can resolve a dispute",
            )]);
        }
        return match winner {
            Winner::Seller => engine.record_buyer_unpaid(&trade).await,
            Winner::Buyer | Winner::FiatOwed => engine.record_fiat_owed(&trade, sender).await,
        };
    }
    if payload
        .invoice
        .as_deref()
        .is_some_and(|invoice| !invoice.trim().is_empty())
    {
        return Ok(vec![cant_do(
            sender,
            Some(trade_id),
            "the solver cannot replace the payout invoice",
        )]);
    }
    let has_invoice = trade
        .payout_invoice
        .as_deref()
        .is_some_and(|invoice| !invoice.trim().is_empty());
    match apply_resolve(open, actor, winner, has_invoice, trade.chat_key_shared) {
        crate::Decision::Ok(Phase::Refunding) => match winner {
            Winner::Seller => engine.record_buyer_unpaid(&trade).await,
            Winner::Buyer | Winner::FiatOwed => engine.record_fiat_owed(&trade, sender).await,
        },
        crate::Decision::Ok(Phase::Releasing) => {
            engine.db.close_dispute(
                &trade.id,
                crate::DISPUTE_AWARDED,
                crate::RESOLUTION_SOLVER_AWARD,
            )?;
            match engine.start_release(&trade.id)? {
            Ok(()) => {
                engine.watch(&trade.id)?;
                Ok(party_replies(
                    &trade,
                    Envelope::new(RELEASING).with_trade(&trade.id),
                ))
            }
            Err(reason) => Ok(vec![cant_do(sender, Some(trade_id), reason)]),
            }
        }
        crate::Decision::Ok(_) => Ok(Vec::new()),
        crate::Decision::Reject(reason) => Ok(vec![cant_do(sender, Some(trade_id), reason)]),
        crate::Decision::NoOp => Ok(Vec::new()),
    }
}
