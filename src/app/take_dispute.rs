use crate::app::dispute::solver_notice;
use crate::engine::{Engine, cant_do};
use crate::fiber::FiberRpc;
use crate::state::same_nostr;
use crate::types::Outbound;
use crate::types::{DISPUTE_IN_PROGRESS, DISPUTED, DisputedPayload, Envelope, SolverPermission};
use anyhow::Result;
use rand::RngCore;

const NOT_APPOINTED: &str = "only an appointed solver can take a dispute";
const NOT_DISPUTED: &str = "take-dispute is only valid during a dispute";
const PARTY: &str = "a party to the trade cannot take the dispute";
const HELD: &str = "a solver already has this dispute";

pub(crate) fn on_take_dispute<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let Some(trade_id) = envelope.trade_id.clone() else {
        return Ok(vec![cant_do(sender, None, "trade_id is required")]);
    };
    let Some(permission) = engine.db.solver_permission(sender)? else {
        return Ok(vec![cant_do(sender, Some(trade_id), NOT_APPOINTED)]);
    };
    let Some(trade) = engine.db.get_trade(&trade_id)? else {
        return Ok(vec![cant_do(sender, Some(trade_id), "trade not found")]);
    };
    if !trade.dispute_open() {
        return Ok(vec![cant_do(sender, Some(trade_id), NOT_DISPUTED)]);
    }
    if same_nostr(sender, &trade.seller_nostr) || same_nostr(sender, &trade.buyer_nostr) {
        return Ok(vec![cant_do(sender, Some(trade_id), PARTY)]);
    }
    let current = engine.db.assigned_solver(&trade_id)?;
    if let Some(holder) = current.as_deref() {
        if same_nostr(holder, sender) {
            let by = trade.dispute_by.clone().unwrap_or_default();
            return assigned_replies(engine, &trade, sender, &by);
        }
        let holder_permission = engine.db.solver_permission(holder)?;
        let vacant = holder_permission.is_none();
        let takeover = holder_permission == Some(SolverPermission::Read)
            && permission == SolverPermission::ReadWrite;
        if !vacant && !takeover {
            return Ok(vec![cant_do(sender, Some(trade_id), HELD)]);
        }
        engine.db.clear_solver_evidence(&trade_id)?;
    }
    let Some(solver) = engine.db.solver_pubkey(sender)? else {
        return Ok(vec![cant_do(sender, Some(trade_id), NOT_APPOINTED)]);
    };
    engine.db.set_assigned_solver(&trade_id, &solver)?;
    engine
        .db
        .set_dispute_status(&trade_id, DISPUTE_IN_PROGRESS)?;
    let by = trade.dispute_by.clone().unwrap_or_default();
    let mut outbound = assigned_replies(engine, &trade, &solver, &by)?;
    if let Some(previous) = current
        && !same_nostr(&previous, &solver)
    {
        outbound.push(Outbound::Reply {
            to: previous,
            envelope: Envelope::new(DISPUTED)
                .with_trade(&trade_id)
                .with_payload(named_payload(
                    Some(solver.clone()),
                    trade.dispute_by.clone(),
                    None,
                ))?,
        });
    }
    Ok(outbound)
}

pub(crate) fn assigned_replies<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    trade: &crate::types::Trade,
    solver: &str,
    by: &str,
) -> Result<Vec<Outbound>> {
    let by = Some(by.to_string()).filter(|value| !value.is_empty());
    let challenge = current_challenge(engine, &trade.id)?;
    let mut outbound =
        vec![
            Outbound::Reply {
                to: trade.buyer_nostr.clone(),
                envelope: Envelope::new(DISPUTED).with_trade(&trade.id).with_payload(
                    named_payload(Some(solver.to_string()), by.clone(), Some(challenge)),
                )?,
            },
            Outbound::Reply {
                to: trade.seller_nostr.clone(),
                envelope: Envelope::new(DISPUTED)
                    .with_trade(&trade.id)
                    .with_payload(named_payload(Some(solver.to_string()), by, None))?,
            },
        ];
    outbound.extend(solver_notice(engine, &trade.id, Some(solver))?);
    Ok(outbound)
}

/// Reuses the challenge for the solver who already holds the case.
/// A takeover clears it first, so the next call mints a new one.
fn current_challenge<F>(engine: &Engine<F>, trade_id: &str) -> Result<String> {
    if let Some(existing) = engine
        .db
        .get_trade(trade_id)?
        .and_then(|trade| trade.seal_challenge)
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(existing);
    }
    let challenge = new_challenge();
    engine.db.set_seal_challenge(trade_id, &challenge)?;
    Ok(challenge)
}

fn new_challenge() -> String {
    let mut bytes = [0_u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn named_payload(
    solver: Option<String>,
    by: Option<String>,
    seal_challenge: Option<String>,
) -> DisputedPayload {
    DisputedPayload {
        solver,
        status: DISPUTE_IN_PROGRESS.to_string(),
        by,
        question: None,
        seal_challenge,
    }
}
