use crate::engine::Engine;
use crate::fiber::FiberRpc;
use crate::types::Outbound;
use crate::{
    ASSISTANT_ASK_BUYER, ASSISTANT_ASK_SELLER, DISPUTE_IN_PROGRESS, SolverNote, SolverPermission,
    same_nostr,
};
use anyhow::Result;

/// A configured read solver takes a fresh case and asks one question each.
/// It never resolves. A read-write solver can take the case from it.
pub(crate) fn take_fresh<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    trade: &crate::Trade,
    by: &str,
) -> Result<Option<Vec<Outbound>>> {
    let Some(solver) = engine.assistant_pubkey() else {
        return Ok(None);
    };
    if same_nostr(&solver, &trade.buyer_nostr) || same_nostr(&solver, &trade.seller_nostr) {
        return Ok(None);
    }
    if engine.db.solver_permission(&solver)? != Some(SolverPermission::Read) {
        return Ok(None);
    }
    engine.db.set_assigned_solver(&trade.id, &solver)?;
    engine
        .db
        .set_dispute_status(&trade.id, DISPUTE_IN_PROGRESS)?;
    let mut outbound = crate::app::take_dispute::assigned_replies(engine, trade, &solver, by)?;
    outbound.push(Outbound::SolverNote(SolverNote {
        to: trade.buyer_nostr.clone(),
        trade_id: trade.id.clone(),
        text: ASSISTANT_ASK_BUYER.to_string(),
    }));
    outbound.push(Outbound::SolverNote(SolverNote {
        to: trade.seller_nostr.clone(),
        trade_id: trade.id.clone(),
        text: ASSISTANT_ASK_SELLER.to_string(),
    }));
    Ok(Some(outbound))
}
