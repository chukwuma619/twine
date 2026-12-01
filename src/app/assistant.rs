use crate::types::Outbound;
use crate::{
    ASSISTANT_ASK_BUYER, ASSISTANT_ASK_SELLER, DISPUTE_INITIATED, DISPUTED, DisputedPayload,
    Envelope,
};
use anyhow::Result;

/// One question for each party, inside the gift wrap they already receive.
/// The daemon does not keep a key that can read the answer, and it does not
/// assign itself as the solver. The case stays `initiated` until a person takes it.
pub(crate) fn opening_questions(trade: &crate::Trade, by: &str) -> Result<Vec<Outbound>> {
    let by = Some(by.to_string()).filter(|value| !value.is_empty());
    Ok(vec![
        party_question(
            &trade.buyer_nostr,
            &trade.id,
            by.clone(),
            ASSISTANT_ASK_BUYER,
        )?,
        party_question(&trade.seller_nostr, &trade.id, by, ASSISTANT_ASK_SELLER)?,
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
