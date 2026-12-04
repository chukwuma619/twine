use crate::app::dispute::solver_notice;
use crate::engine::{Engine, cant_do, party_replies};
use crate::fiber::FiberRpc;
use crate::nostr::canonical_party;
use crate::state::same_nostr;
use crate::types::Outbound;
use crate::types::{
    DISPUTE_IN_PROGRESS, DISPUTE_INITIATED, DISPUTED, DisputedPayload, Envelope,
    SolverAdminPayload, SolverPermission,
};
use anyhow::Result;
use nostr_sdk::prelude::PublicKey;

const NOT_ADMIN: &str = "only the admin can change solvers";
const NO_ADMIN: &str = "admin is not configured";
const DAEMON_KEY: &str = "the daemon key cannot be a solver";
const BAD_KEY: &str = "solver must be a hex pubkey or npub";
const BAD_PERMISSION: &str = "permission must be read or read-write";
const ALREADY: &str = "solver is already appointed";
const MISSING: &str = "solver is not appointed";

pub(crate) async fn on_add_solver<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let Some(payload) = admin_payload(&envelope) else {
        return Ok(vec![cant_do(sender, None, "invalid add-solver payload")]);
    };
    if let Some(reason) = require_admin(engine, sender) {
        return Ok(vec![cant_do(sender, None, reason)]);
    }
    let Some(pubkey) = appointed_key(&payload.solver) else {
        return Ok(vec![cant_do(sender, None, BAD_KEY)]);
    };
    if engine.daemon_is(&pubkey) {
        return Ok(vec![cant_do(sender, None, DAEMON_KEY)]);
    }
    let permission = match payload.permission.as_deref() {
        Some(value) => SolverPermission::parse(value),
        None => Some(SolverPermission::ReadWrite),
    };
    let Some(permission) = permission else {
        return Ok(vec![cant_do(sender, None, BAD_PERMISSION)]);
    };
    if engine.db.solver_permission(&pubkey)?.is_some() {
        return Ok(vec![cant_do(sender, None, ALREADY)]);
    }
    engine.db.insert_solver(&pubkey, permission)?;
    confirmed(engine, sender, &envelope.action).await
}

pub(crate) async fn on_remove_solver<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let Some(payload) = admin_payload(&envelope) else {
        return Ok(vec![cant_do(sender, None, "invalid remove-solver payload")]);
    };
    if let Some(reason) = require_admin(engine, sender) {
        return Ok(vec![cant_do(sender, None, reason)]);
    }
    let Some(pubkey) = appointed_key(&payload.solver) else {
        return Ok(vec![cant_do(sender, None, BAD_KEY)]);
    };
    if engine.db.solver_permission(&pubkey)?.is_none() {
        return Ok(vec![cant_do(sender, None, MISSING)]);
    }
    let held = engine.db.disputes_for_solver(&pubkey)?;
    engine.db.remove_solver(&pubkey)?;
    let mut outbound = confirmed(engine, sender, &envelope.action).await?;
    for (trade_id, state) in held {
        if state != DISPUTE_INITIATED && state != DISPUTE_IN_PROGRESS {
            continue;
        }
        engine.db.release_assigned_solver(&trade_id)?;
        let Some(trade) = engine.db.get_trade(&trade_id)? else {
            continue;
        };
        outbound.extend(party_replies(
            &trade,
            Envelope::new(DISPUTED)
                .with_trade(&trade.id)
                .with_payload(DisputedPayload {
                    solver: None,
                    status: DISPUTE_INITIATED.to_string(),
                    by: trade.dispute_by.clone(),
                    question: None,
                    seal_challenge: None,
                })?,
        ));
        outbound.extend(solver_notice(engine, &trade.id, None)?);
    }
    Ok(outbound)
}

pub(crate) async fn on_set_solver<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let Some(payload) = admin_payload(&envelope) else {
        return Ok(vec![cant_do(sender, None, "invalid set-solver payload")]);
    };
    if let Some(reason) = require_admin(engine, sender) {
        return Ok(vec![cant_do(sender, None, reason)]);
    }
    let Some(pubkey) = appointed_key(&payload.solver) else {
        return Ok(vec![cant_do(sender, None, BAD_KEY)]);
    };
    let Some(permission) = payload
        .permission
        .as_deref()
        .and_then(SolverPermission::parse)
    else {
        return Ok(vec![cant_do(sender, None, BAD_PERMISSION)]);
    };
    if engine.db.solver_permission(&pubkey)?.is_none() {
        return Ok(vec![cant_do(sender, None, MISSING)]);
    }
    engine.db.set_solver_permission(&pubkey, permission)?;
    confirmed(engine, sender, &envelope.action).await
}

fn admin_payload(envelope: &Envelope) -> Option<SolverAdminPayload> {
    envelope.decode_payload().ok()
}

fn require_admin<F>(engine: &Engine<F>, sender: &str) -> Option<&'static str> {
    let Some(admin) = engine.admin.as_deref() else {
        return Some(NO_ADMIN);
    };
    if same_nostr(sender, admin) {
        None
    } else {
        Some(NOT_ADMIN)
    }
}

/// Hex for a real nostr key. The seeded test label is not accepted here.
fn appointed_key(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    PublicKey::parse(trimmed)
        .ok()
        .map(|key| canonical_party(&key.to_hex()))
}

async fn confirmed<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    action: &str,
) -> Result<Vec<Outbound>> {
    let mut outbound = vec![Outbound::Reply {
        to: sender.to_string(),
        envelope: Envelope::new(action),
    }];
    if let Some(announcement) = engine.fiber_announcement().await? {
        outbound.push(announcement);
    }
    Ok(outbound)
}
