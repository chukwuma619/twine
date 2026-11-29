use crate::app::dispute::solver_notice;
use crate::engine::{Engine, cant_do, party_replies};
use crate::fiber::FiberRpc;
use crate::types::Outbound;
use crate::{DISPUTED, DisputedPayload, Envelope, Phase, SolverPermission, same_nostr};
use anyhow::Result;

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
    if trade.phase()? != Phase::Disputed {
        return Ok(vec![cant_do(sender, Some(trade_id), NOT_DISPUTED)]);
    }
    if same_nostr(sender, &trade.seller_nostr) || same_nostr(sender, &trade.buyer_nostr) {
        return Ok(vec![cant_do(sender, Some(trade_id), PARTY)]);
    }
    let current = engine.db.assigned_solver(&trade_id)?;
    if let Some(holder) = current.as_deref() {
        if same_nostr(holder, sender) {
            return assigned_replies(engine, &trade, sender);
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
    let mut outbound = assigned_replies(engine, &trade, &solver)?;
    if let Some(previous) = current
        && !same_nostr(&previous, &solver)
    {
        outbound.push(Outbound::Reply {
            to: previous,
            envelope: Envelope::new(DISPUTED).with_trade(&trade_id).with_payload(
                DisputedPayload {
                    solver: Some(solver.clone()),
                },
            )?,
        });
    }
    Ok(outbound)
}

fn assigned_replies<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    trade: &crate::Trade,
    solver: &str,
) -> Result<Vec<Outbound>> {
    let mut outbound = party_replies(
        trade,
        Envelope::new(DISPUTED)
            .with_trade(&trade.id)
            .with_payload(DisputedPayload {
                solver: Some(solver.to_string()),
            })?,
    );
    outbound.extend(solver_notice(engine, &trade.id, Some(solver))?);
    Ok(outbound)
}
