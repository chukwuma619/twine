use crate::engine::{Engine, cant_do};
use crate::fiber::FiberRpc;
use crate::state::can_open_dispute;
use crate::types::Outbound;
use crate::types::{Actor, DISPUTE_INITIATED, DISPUTED, DisputePayload, DisputedPayload, Envelope};
use anyhow::Result;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

const MAX_EVIDENCE: usize = 32;
const MAX_BLOB_CHARS: usize = 100_000;
/// version || nonce || ciphertext || mac.
const NIP44_HEADER: usize = 1 + 32;
const NIP44_MAC: usize = 32;
/// ChaCha20 body: 2-byte plaintext length, then padding that is a multiple of 32.
const NIP44_LENGTH_PREFIX: usize = 2;
const MIN_CIPHERTEXT: usize = NIP44_LENGTH_PREFIX + 32;
const MIN_NIP44: usize = NIP44_HEADER + MIN_CIPHERTEXT + NIP44_MAC;
const MAX_NIP44: usize = 80_000;

const SEND_CHAT: &str = "send this trade's chat to the solver. The solver cannot read this chat without it, so the solver cannot pay the buyer";
pub(crate) const SEAL_MISMATCH: &str =
    "the solver has to return the challenge from the buyer's sealed chat";
const INVALID_EVIDENCE: &str = "solver evidence has to be NIP-44 messages addressed to the solver";
const NOT_TAKEN: &str = "a solver has not taken this dispute";
pub(crate) const ASK_BUYER: &str = "Did you send the fiat?";
pub(crate) const ASK_SELLER: &str = "Did the fiat arrive? A person can take this case.";

pub(crate) async fn on_dispute<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    envelope: Envelope,
) -> Result<Vec<Outbound>> {
    let Some(trade_id) = envelope.trade_id.clone() else {
        return Ok(vec![cant_do(sender, None, "trade_id is required")]);
    };
    if !engine.has_solver() {
        return Ok(vec![cant_do(
            sender,
            Some(trade_id),
            "solver is not configured",
        )]);
    }
    let Some(trade) = engine.db.get_trade(&trade_id)? else {
        return Ok(vec![cant_do(sender, Some(trade_id), "trade not found")]);
    };
    let payload: DisputePayload = envelope.decode_payload().unwrap_or_default();
    let evidence = submitted_evidence(&payload.solver_evidence);
    if trade.dispute_open() {
        return attach_evidence(engine, sender, &trade, evidence).await;
    }
    if let Some(outbound) = engine.refund_due_outbound(&trade).await? {
        return Ok(outbound);
    }
    if !matches!(evidence, SubmittedEvidence::None) {
        return Ok(vec![cant_do(sender, Some(trade_id), NOT_TAKEN)]);
    }
    let actor = engine.trade_actor(&trade, sender);
    let prior = trade.phase()?;
    if let Err(reason) = can_open_dispute(prior, actor) {
        return Ok(vec![cant_do(sender, Some(trade_id), reason)]);
    }
    if actor == Actor::Buyer
        && let Some(invoice) = payload
            .invoice
            .as_deref()
            .map(str::trim)
            .filter(|invoice| !invoice.is_empty())
    {
        let parsed = match engine.require_same_hold_hash(&trade, invoice).await? {
            Ok(parsed) => parsed,
            Err(reason) => return Ok(vec![cant_do(sender, Some(trade_id), &reason)]),
        };
        engine.db.set_payout_with_final_delta(
            &trade.id,
            invoice,
            None,
            parsed.final_tlc_expiry_delta_ms,
        )?;
    }
    if matches!(
        prior,
        crate::types::Phase::WaitingFiat
            | crate::types::Phase::FiatSent
            | crate::types::Phase::AwaitingInvoice
    ) {
        engine.db.set_fiat_opened(&trade.id)?;
    }
    let by = match actor {
        Actor::Buyer => crate::types::DISPUTE_BY_BUYER,
        Actor::Seller => crate::types::DISPUTE_BY_SELLER,
        Actor::Maker | Actor::Solver | Actor::Other => {
            return Ok(vec![cant_do(
                sender,
                Some(trade_id),
                "only a party to the trade can dispute",
            )]);
        }
    };
    engine.watch(&trade.id)?;
    open_dispute(engine, &trade, by)
}

/// Records a dispute beside the current phase and tells the solvers.
pub(crate) fn open_dispute<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    trade: &crate::types::Trade,
    by: &str,
) -> Result<Vec<Outbound>> {
    engine.db.open_dispute(&trade.id, by)?;
    let mut outbound = opening_questions(trade, by)?;
    outbound.extend(solver_notice(engine, &trade.id, None)?);
    Ok(outbound)
}

/// One question for each party, inside the gift wrap they already receive.
/// The case stays `initiated` until a person takes it.
fn opening_questions(trade: &crate::types::Trade, by: &str) -> Result<Vec<Outbound>> {
    let by = Some(by.to_string()).filter(|value| !value.is_empty());
    Ok(vec![
        party_question(&trade.buyer_nostr, &trade.id, by.clone(), ASK_BUYER)?,
        party_question(&trade.seller_nostr, &trade.id, by, ASK_SELLER)?,
    ])
}

fn party_question(
    to: &str,
    trade_id: &str,
    by: Option<String>,
    question: &str,
) -> Result<Outbound> {
    Ok(Outbound::Reply {
        to: to.to_string(),
        envelope: Envelope::new(DISPUTED)
            .with_trade(trade_id)
            .with_payload(DisputedPayload {
                solver: None,
                status: DISPUTE_INITIATED.to_string(),
                by,
                question: Some(question.to_string()),
                seal_challenge: None,
            })?,
    })
}

/// A dispute is already open. A later message can still seal this trade's chat for the solver.
async fn attach_evidence<F: FiberRpc + 'static>(
    engine: &Engine<F>,
    sender: &str,
    trade: &crate::types::Trade,
    evidence: SubmittedEvidence,
) -> Result<Vec<Outbound>> {
    let actor = engine.trade_actor(trade, sender);
    if !matches!(actor, Actor::Buyer | Actor::Seller) {
        return Ok(vec![cant_do(
            sender,
            Some(trade.id.clone()),
            "only a party to the trade can dispute",
        )]);
    }
    let Some(solver) = engine.db.assigned_solver(&trade.id)? else {
        return Ok(vec![cant_do(sender, Some(trade.id.clone()), NOT_TAKEN)]);
    };
    let blobs = match evidence {
        SubmittedEvidence::Ready(blobs) => blobs,
        SubmittedEvidence::Invalid => {
            return Ok(vec![cant_do(
                sender,
                Some(trade.id.clone()),
                INVALID_EVIDENCE,
            )]);
        }
        SubmittedEvidence::None => {
            return Ok(vec![cant_do(sender, Some(trade.id.clone()), SEND_CHAT)]);
        }
    };
    save_disclosure(engine, &trade.id, sender, blobs)?;
    solver_notice(engine, &trade.id, Some(&solver))
}

fn save_disclosure<F>(
    engine: &Engine<F>,
    trade_id: &str,
    sender: &str,
    blobs: Vec<String>,
) -> Result<()> {
    let existing = engine.db.solver_evidence(trade_id)?;
    let json = merge_disclosure(existing.as_deref(), sender, blobs)?;
    engine.db.save_solver_evidence(trade_id, &json)
}

/// The stored challenge was delivered only to the buyer. Echoing it, while the
/// buyer's ciphertext is on file, is what marks the chat as shared.
pub(crate) fn require_chat_seal<F>(
    engine: &Engine<F>,
    trade: &crate::types::Trade,
    offered: Option<&str>,
) -> Result<Option<&'static str>> {
    let json = engine.db.solver_evidence(&trade.id)?;
    if !json
        .as_deref()
        .is_some_and(|json| disclosure_includes(json, &trade.buyer_nostr))
    {
        return Ok(Some(SEND_CHAT));
    }
    let Some(stored) = trade
        .seal_challenge
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(Some(SEND_CHAT));
    };
    let Some(offered) = offered.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(Some(SEAL_MISMATCH));
    };
    if !same_secret(stored, offered) {
        return Ok(Some(SEAL_MISMATCH));
    }
    Ok(None)
}

fn same_secret(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in left.iter().zip(right.iter()) {
        diff |= left ^ right;
    }
    diff == 0
}

fn disclosure_includes(json: &str, nostr: &str) -> bool {
    let rows: Vec<Disclosure> = serde_json::from_str(json).unwrap_or_default();
    rows.iter().any(|row| row.from.eq_ignore_ascii_case(nostr))
}

/// `only` is the assigned solver. `None` tells every appointed solver the case is waiting.
pub(crate) fn solver_notice<F>(
    engine: &Engine<F>,
    trade_id: &str,
    only: Option<&str>,
) -> Result<Vec<Outbound>> {
    let targets = match only {
        Some(solver) => vec![solver.to_string()],
        None => engine
            .db
            .list_solvers()?
            .into_iter()
            .map(|solver| solver.pubkey)
            .collect(),
    };
    let stored = engine.db.solver_evidence(trade_id)?;
    let mut outbound = Vec::new();
    for solver in targets {
        if let Some(json) = stored.as_deref()
            && let Some(reply) = solver_reply(&solver, trade_id, json)?
        {
            outbound.push(reply);
            continue;
        }
        let stored = engine.db.get_trade(trade_id)?;
        outbound.push(Outbound::Reply {
            to: solver,
            envelope: Envelope::new(DISPUTED).with_trade(trade_id).with_payload(
                DisputedPayload {
                    solver: only.map(str::to_string),
                    status: stored
                        .as_ref()
                        .and_then(|trade| trade.dispute_status.clone())
                        .unwrap_or_else(|| DISPUTE_INITIATED.to_string()),
                    by: stored.and_then(|trade| trade.dispute_by),
                    question: None,
                    seal_challenge: None,
                },
            )?,
        });
    }
    Ok(outbound)
}

pub(crate) fn pending_evidence_outbounds(db: &crate::db::Db) -> Result<Vec<Outbound>> {
    let mut outbound = Vec::new();
    for (trade_id, json, solver) in db.pending_solver_evidence()? {
        let Some(solver) = solver else {
            continue;
        };
        if let Some(reply) = solver_reply(&solver, &trade_id, &json)? {
            outbound.push(reply);
        }
    }
    Ok(outbound)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Disclosure {
    from: String,
    evidence: Vec<String>,
}

#[derive(Serialize)]
struct SolverDispute {
    disclosures: Vec<Disclosure>,
}

pub(crate) fn solver_reply(solver: &str, trade_id: &str, json: &str) -> Result<Option<Outbound>> {
    let disclosures: Vec<Disclosure> = serde_json::from_str(json).unwrap_or_default();
    if disclosures.is_empty() {
        return Ok(None);
    }
    Ok(Some(Outbound::Reply {
        to: solver.to_string(),
        envelope: Envelope::new(DISPUTED)
            .with_trade(trade_id)
            .with_payload(SolverDispute { disclosures })?,
    }))
}

pub(crate) fn merge_disclosure(
    existing: Option<&str>,
    from: &str,
    evidence: Vec<String>,
) -> Result<String> {
    let mut rows: Vec<Disclosure> = existing
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    rows.retain(|row| !crate::state::same_nostr(&row.from, from));
    rows.push(Disclosure {
        from: from.to_string(),
        evidence,
    });
    Ok(serde_json::to_string(&rows)?)
}

enum SubmittedEvidence {
    None,
    Invalid,
    Ready(Vec<String>),
}

fn submitted_evidence(values: &[String]) -> SubmittedEvidence {
    if values.is_empty() {
        return SubmittedEvidence::None;
    }
    if values.len() > MAX_EVIDENCE {
        return SubmittedEvidence::Invalid;
    }
    let mut ready = Vec::with_capacity(values.len());
    for value in values {
        let Some(blob) = nip44_blob(value) else {
            return SubmittedEvidence::Invalid;
        };
        ready.push(blob);
    }
    SubmittedEvidence::Ready(ready)
}

fn nip44_blob(value: &str) -> Option<String> {
    let blob = value.trim();
    if blob.is_empty()
        || blob.len() > MAX_BLOB_CHARS
        || blob.as_bytes().iter().any(u8::is_ascii_whitespace)
    {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(blob)
        .ok()?;
    if bytes.len() < MIN_NIP44 || bytes.len() > MAX_NIP44 || bytes[0] != 2 {
        return None;
    }
    let ciphertext = bytes.len() - NIP44_HEADER - NIP44_MAC;
    if ciphertext < MIN_CIPHERTEXT || ciphertext % 32 != NIP44_LENGTH_PREFIX {
        return None;
    }
    Some(blob.to_string())
}

#[cfg(test)]
pub(crate) fn sample_solver_evidence() -> String {
    let mut bytes = vec![2_u8];
    bytes.extend(std::iter::repeat_n(7, MIN_NIP44 - 1));
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversation_key_is_not_evidence() {
        let payload: DisputePayload =
            serde_json::from_str(&format!(r#"{{"conversation_key":"{}"}}"#, "ab".repeat(32)))
                .unwrap();
        assert!(payload.solver_evidence.is_empty());
        assert!(matches!(
            submitted_evidence(&["ab".repeat(32)]),
            SubmittedEvidence::Invalid
        ));
        let mut short = vec![2_u8];
        short.extend(std::iter::repeat_n(7, MIN_NIP44 - 2));
        let unaligned = base64::engine::general_purpose::STANDARD.encode(short);
        assert!(matches!(
            submitted_evidence(&[unaligned]),
            SubmittedEvidence::Invalid
        ));
        let mut aligned = vec![2_u8];
        aligned.extend(std::iter::repeat_n(7, NIP44_HEADER + 32 + NIP44_MAC - 1));
        let aligned = base64::engine::general_purpose::STANDARD.encode(aligned);
        assert!(matches!(
            submitted_evidence(&[aligned]),
            SubmittedEvidence::Invalid
        ));
        assert!(matches!(
            submitted_evidence(&[sample_solver_evidence()]),
            SubmittedEvidence::Ready(_)
        ));
    }

    #[test]
    fn both_parties_keep_their_own_disclosure() {
        let buyer = sample_solver_evidence();
        let seller = {
            let mut bytes = vec![2_u8];
            bytes.extend(std::iter::repeat_n(9, MIN_NIP44 - 1));
            base64::engine::general_purpose::STANDARD.encode(bytes)
        };
        let first = merge_disclosure(None, "buyer", vec![buyer.clone()]).unwrap();
        let second = merge_disclosure(Some(&first), "seller", vec![seller.clone()]).unwrap();
        let replaced = {
            let mut bytes = vec![2_u8];
            bytes.extend(std::iter::repeat_n(4, MIN_NIP44 - 1));
            base64::engine::general_purpose::STANDARD.encode(bytes)
        };
        let third = merge_disclosure(Some(&second), "buyer", vec![replaced.clone()]).unwrap();
        let rows: Vec<Disclosure> = serde_json::from_str(&third).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].from, "seller");
        assert_eq!(rows[0].evidence, vec![seller]);
        assert_eq!(rows[1].from, "buyer");
        assert_eq!(rows[1].evidence, vec![replaced]);

        let upper_replaced = sample_solver_evidence();
        let fourth = merge_disclosure(Some(&third), "BUYER", vec![upper_replaced.clone()]).unwrap();
        let rows: Vec<Disclosure> = serde_json::from_str(&fourth).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].from, "BUYER");
        assert_eq!(rows[1].evidence, vec![upper_replaced]);
    }
}
