use super::*;
use crate::types::{Order, OrderStatus, Phase, Trade};
use rusqlite::params;

fn sample_order(available: u128) -> Order {
    Order {
        id: "order".into(),
        side: "sell".into(),
        maker_nostr: "seller".into(),
        maker_fiber: "fiber".into(),
        available_shannons: available,
        fiat_currency: "USD".into(),
        price_per_ckb: "1000".into(),
        min: "1000".into(),
        max: "10000".into(),
        status: OrderStatus::Open.as_str().into(),
        hold_secs: 36 * 3_600,
        reserved_shannons: 0,
        payment_method: "Bank transfer".into(),
    }
}

fn sample_trade(shannons: u128) -> Trade {
    Trade {
        id: "trade".into(),
        order_id: "order".into(),
        seller_nostr: "seller".into(),
        seller_fiber: "fiber-seller".into(),
        buyer_nostr: "buyer".into(),
        buyer_fiber: "fiber-buyer".into(),
        fiat_amount: "1000".into(),
        shannons,
        state: Phase::WaitingHold.as_str().into(),
        hold_payment_hash: Some("0xhash".into()),
        hold_invoice: None,
        payout_invoice: None,
        payout_payment_hash: None,
        hold_received_at: None,
        hold_created_at: None,
        buyer_fiber_addr: None,
        hold_expires_at_ms: None,
        claim_margin_ms: None,
        final_tlc_expiry_delta_ms: None,
        fiat_acknowledged: false,
        fiat_opened: false,
        fiat_sent_at: None,
        chat_key_shared: false,
        release_prompted: false,
        outcome: None,
        dispute_status: None,
        dispute_by: None,
        resolution: None,
        seal_challenge: None,
        coordinator: 0,
    }
}

#[test]
fn fiber_node_keeps_multiaddrs_with_the_pubkey() {
    let db = Db::open_in_memory().unwrap();
    assert!(db.fiber_pubkey().unwrap().is_none());
    assert!(db.fiber_addresses().unwrap().is_empty());

    let multiaddr = "/ip4/203.0.113.10/tcp/8230/p2p/Qmabc".to_string();
    db.set_fiber_node("02abc", std::slice::from_ref(&multiaddr))
        .unwrap();
    assert_eq!(db.fiber_pubkey().unwrap().as_deref(), Some("02abc"));
    assert_eq!(db.fiber_addresses().unwrap(), vec![multiaddr]);

    db.set_fiber_node("02abc", &[]).unwrap();
    assert_eq!(db.fiber_addresses().unwrap().len(), 1);

    db.set_fiber_node("02def", &[]).unwrap();
    assert!(db.fiber_addresses().unwrap().is_empty());
}

#[test]
fn pinned_address_refresh_cannot_replace_the_pubkey() {
    let db = Db::open_in_memory().unwrap();
    let kept = "/ip4/203.0.113.10/tcp/8230/p2p/Qmabc".to_string();
    db.set_fiber_node("02abc", std::slice::from_ref(&kept))
        .unwrap();

    db.update_pinned_addresses("02def", &["/ip4/198.51.100.2/tcp/8230".into()])
        .unwrap();
    assert_eq!(db.fiber_pubkey().unwrap().as_deref(), Some("02abc"));
    assert_eq!(db.fiber_addresses().unwrap(), vec![kept]);

    db.update_pinned_addresses("02abc", &[]).unwrap();
    assert_eq!(db.fiber_addresses().unwrap().len(), 1);

    let refreshed = "/ip4/198.51.100.8/tcp/8230/p2p/Qmdef".to_string();
    db.update_pinned_addresses("02abc", std::slice::from_ref(&refreshed))
        .unwrap();
    assert_eq!(db.fiber_pubkey().unwrap().as_deref(), Some("02abc"));
    assert_eq!(db.fiber_addresses().unwrap(), vec![refreshed]);
}

#[test]
fn orders_lists_what_was_inserted() {
    let db = Db::open_in_memory().unwrap();
    assert!(db.orders().unwrap().is_empty());
    db.insert_order(&sample_order(100_000_000)).unwrap();
    let orders = db.orders().unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].id, "order");
    assert_eq!(orders[0].fiat_currency, "USD");
}

#[test]
fn mark_event_claims_once_and_unmark_allows_retry() {
    let db = Db::open_in_memory().unwrap();
    assert!(db.mark_event("evt-1").unwrap());
    assert!(!db.mark_event("evt-1").unwrap());
    db.unmark_event("evt-1").unwrap();
    assert!(db.mark_event("evt-1").unwrap());
}

#[test]
fn take_debits_once_and_rollback_restores_the_slice() {
    let db = Db::open_in_memory().unwrap();
    db.insert_order(&sample_order(200_000_000)).unwrap();
    let trade = sample_trade(100_000_000);
    db.commit_take(&trade).unwrap();
    assert_eq!(
        db.get_order("order").unwrap().unwrap().available_shannons,
        100_000_000
    );
    assert!(db.get_preimage("0xhash").unwrap().is_none());
    assert!(db.commit_take(&trade).is_err());
    assert_eq!(
        db.get_order("order").unwrap().unwrap().available_shannons,
        100_000_000
    );
    db.rollback_take("order", "trade", "0xhash", 100_000_000)
        .unwrap();
    assert_eq!(
        db.get_order("order").unwrap().unwrap().available_shannons,
        200_000_000
    );
    assert!(db.get_trade("trade").unwrap().is_none());
    assert!(db.get_preimage("0xhash").unwrap().is_none());
}

#[test]
fn one_open_trade_blocks_the_next_take_until_it_ends() {
    let db = Db::open_in_memory().unwrap();
    db.insert_order(&sample_order(200_000_000)).unwrap();
    let mut trade = sample_trade(100_000_000);
    trade.state = Phase::WaitingInvoice.as_str().into();
    trade.hold_payment_hash = None;
    db.commit_take(&trade).unwrap();
    let order = db.get_order("order").unwrap().unwrap();
    assert_eq!(order.available_shannons, 100_000_000);
    assert_eq!(order.reserved_shannons, 100_000_000);
    assert!(db.open_trade_for_order("order").unwrap().is_some());
    assert!(db.cancel_order("order").is_err());
    trade.id = "trade-2".into();
    let rejected = db.commit_take(&trade).unwrap_err();
    assert!(rejected.to_string().contains("open trade"));
    assert_eq!(
        db.get_order("order").unwrap().unwrap().available_shannons,
        100_000_000
    );
    assert!(
        db.finish_trade("order", "trade", Phase::Settled.as_str(), None)
            .unwrap()
    );
    db.commit_take(&trade).unwrap();
    assert_eq!(
        db.get_order("order").unwrap().unwrap().available_shannons,
        0
    );
}

#[test]
fn cancel_order_refuses_an_open_trade_and_clears_a_free_book() {
    let db = Db::open_in_memory().unwrap();
    db.insert_order(&sample_order(200_000_000)).unwrap();
    db.commit_take(&sample_trade(100_000_000)).unwrap();
    assert!(db.cancel_order("order").is_err());
    assert!(
        db.finish_trade("order", "trade", Phase::Settled.as_str(), None)
            .unwrap()
    );
    db.cancel_order("order").unwrap();
    let order = db.get_order("order").unwrap().unwrap();
    assert_eq!(order.status, OrderStatus::Canceled.as_str());
    assert_eq!(order.available_shannons, 0);
}

#[test]
fn a_second_finish_does_not_credit_the_slice_again() {
    let db = Db::open_in_memory().unwrap();
    db.insert_order(&sample_order(200_000_000)).unwrap();
    db.commit_take(&sample_trade(100_000_000)).unwrap();
    assert!(
        db.finish_trade("order", "trade", Phase::Expired.as_str(), Some(100_000_000),)
            .unwrap()
    );
    assert_eq!(
        db.get_order("order").unwrap().unwrap().available_shannons,
        200_000_000
    );
    assert!(
        !db.finish_trade(
            "order",
            "trade",
            Phase::Canceled.as_str(),
            Some(100_000_000),
        )
        .unwrap()
    );
    assert_eq!(
        db.get_order("order").unwrap().unwrap().available_shannons,
        200_000_000
    );
    assert_eq!(
        db.get_trade("trade").unwrap().unwrap().state,
        Phase::Expired.as_str()
    );
}

#[test]
fn begin_release_does_not_override_unresolved_or_refunding() {
    let db = Db::open_in_memory().unwrap();
    db.insert_order(&sample_order(200_000_000)).unwrap();
    let mut trade = sample_trade(100_000_000);
    trade.state = Phase::FiatSent.as_str().into();
    trade.fiat_sent_at = Some(1_700_000_000);
    db.insert_trade(&trade).unwrap();
    assert!(
        db.set_outcome_once("trade", "unresolved", "fiat-owed")
            .unwrap()
    );
    let now = 1_700_000_000 + 60;
    assert!(!db.begin_release("trade", now).unwrap());
    let stored = db.get_trade("trade").unwrap().unwrap();
    assert_eq!(stored.state, Phase::FiatSent.as_str());
    assert!(!stored.fiat_acknowledged);
    assert_eq!(stored.outcome.as_deref(), Some("unresolved"));

    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE trades SET state = 'refunding', outcome = NULL, fiat_acknowledged = 0 WHERE id = 'trade'",
            [],
        )
        .unwrap();
    assert!(!db.begin_release("trade", now).unwrap());
    let stored = db.get_trade("trade").unwrap().unwrap();
    assert_eq!(stored.state, Phase::Refunding.as_str());
    assert!(!stored.fiat_acknowledged);

    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE trades SET state = 'fiat-sent', fiat_sent_at = ?1 WHERE id = 'trade'",
            params![now],
        )
        .unwrap();
    assert!(db.begin_release("trade", now).unwrap());
    let stored = db.get_trade("trade").unwrap().unwrap();
    assert_eq!(stored.state, Phase::Releasing.as_str());
    assert!(stored.fiat_acknowledged);
}

#[test]
fn a_negative_balance_is_not_read_as_zero() {
    let db = Db::open_in_memory().unwrap();
    db.insert_order(&sample_order(1)).unwrap();
    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE orders SET available_shannons = -1 WHERE id = 'order'",
            [],
        )
        .unwrap();
    assert!(db.get_order("order").is_err());
}
