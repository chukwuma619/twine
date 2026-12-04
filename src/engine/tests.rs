use super::rules::payout_invoice_ok;
use super::support::{
    TestContext, cant_do_reason, fiat_sent, open_order, outbound_replies, pay_hold,
    replies_contain, take,
};
use super::*;
use crate::app::dispute::sample_solver_evidence;
use crate::fiber::{
    FiberNodeInfo, FiberRpc, HashAlgorithm, InboundHold, InvoiceCreated, InvoiceInfo, InvoiceRpc,
    NodeRpc, ParsedInvoice, PaymentInfo, PaymentRpc, WatchtowerRpc,
};
use crate::types::{
    CANCEL, CANCELED, CANT_DO, DISPUTE, DISPUTED, DisputePayload, EXPIRED, FIAT_SENT, FIAT_SENT_OK,
    FiatSentPayload, NEW_INVOICE, NEW_ORDER, NewInvoicePayload, NewOrderPayload, OrderStatus,
    PAY_INVOICE, PAYOUT_INVOICE, PayInvoicePayload, PayoutInvoicePayload, REFUNDING, RELEASE,
    RELEASING, RESOLVE, ResolvePayload, SETTLED, TAKE, TakePayload, WAITING_FIAT,
    WaitingFiatPayload,
};
use crate::util::unix_now_ms;
use async_trait::async_trait;
use std::sync::Mutex as StdMutex;

fn marker(invoice: &str, key: &str) -> Option<String> {
    invoice.split_whitespace().find_map(|piece| {
        let (name, value) = piece.split_once('=')?;
        (name == key).then(|| value.to_ascii_lowercase())
    })
}

struct FakeFiber {
    status: StdMutex<String>,
    removed: StdMutex<bool>,
    preimages: StdMutex<HashSet<String>>,
    payment_status: StdMutex<String>,
    payment_preimage: StdMutex<Option<String>>,
    payment_failed_error: StdMutex<Option<String>>,
    parsed_amount: StdMutex<u128>,
    invoice_algorithm: StdMutex<HashAlgorithm>,
    hold_algorithm: StdMutex<HashAlgorithm>,
    get_payment_missing: StdMutex<bool>,
    get_payment_missing_times: StdMutex<u32>,
    send_count: StdMutex<u32>,
    send_status: StdMutex<String>,
    send_failed_error: StdMutex<Option<String>>,
    send_error: StdMutex<Option<String>>,
    inbound_missing: StdMutex<bool>,
    inbound_expiry: StdMutex<Option<i64>>,
    inbound_claim_margin_ms: StdMutex<Option<u64>>,
    last_tlc_expiry_limit: StdMutex<Option<u64>>,
    final_delta_ms: StdMutex<u64>,
    expires_at_ms: StdMutex<Option<i64>>,
    probe_error: StdMutex<Option<String>>,
    probe_preimage: StdMutex<bool>,
    udt: StdMutex<bool>,
    hold_amount: StdMutex<u128>,
    cancelled_hashes: StdMutex<Vec<String>>,
}

impl FakeFiber {
    fn new(status: &str, parsed_amount: u128) -> Self {
        Self {
            status: StdMutex::new(status.to_string()),
            removed: StdMutex::new(false),
            preimages: StdMutex::new(HashSet::new()),
            payment_status: StdMutex::new("Inflight".to_string()),
            payment_preimage: StdMutex::new(None),
            payment_failed_error: StdMutex::new(None),
            parsed_amount: StdMutex::new(parsed_amount),
            invoice_algorithm: StdMutex::new(HashAlgorithm::CkbHash),
            hold_algorithm: StdMutex::new(HashAlgorithm::CkbHash),
            get_payment_missing: StdMutex::new(false),
            get_payment_missing_times: StdMutex::new(0),
            send_count: StdMutex::new(0),
            send_status: StdMutex::new("Success".into()),
            send_failed_error: StdMutex::new(None),
            send_error: StdMutex::new(None),
            inbound_missing: StdMutex::new(false),
            inbound_expiry: StdMutex::new(None),
            inbound_claim_margin_ms: StdMutex::new(None),
            last_tlc_expiry_limit: StdMutex::new(None),
            // Short lock so a 48h hold still fits the published 2h + 4h windows in tests.
            final_delta_ms: StdMutex::new(crate::constant::MIN_TLC_EXPIRY_LIMIT_MS),
            expires_at_ms: StdMutex::new(None),
            probe_error: StdMutex::new(None),
            probe_preimage: StdMutex::new(false),
            udt: StdMutex::new(false),
            hold_amount: StdMutex::new(0),
            cancelled_hashes: StdMutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl InvoiceRpc for FakeFiber {
    async fn new_hold_invoice(
        &self,
        amount: u128,
        payment_hash: &str,
        hash_algorithm: HashAlgorithm,
        _: &str,
        _: u64,
        _: u64,
    ) -> Result<InvoiceCreated> {
        *self.hold_algorithm.lock().expect("hold algorithm") = hash_algorithm;
        *self.hold_amount.lock().expect("hold amount") = amount;
        Ok(InvoiceCreated {
            invoice: format!("hold-{payment_hash}"),
            payment_hash: payment_hash.to_string(),
        })
    }
    async fn new_payout_invoice(&self, _: u128, _: &str, _: u64) -> Result<InvoiceCreated> {
        bail!("unused")
    }
    async fn get_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo> {
        Ok(InvoiceInfo {
            invoice: String::new(),
            payment_hash: payment_hash.to_string(),
            status: self.status.lock().expect("status").clone(),
        })
    }
    async fn cancel_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo> {
        self.cancelled_hashes
            .lock()
            .expect("cancelled")
            .push(payment_hash.to_string());
        Ok(InvoiceInfo {
            invoice: String::new(),
            payment_hash: payment_hash.to_string(),
            status: "Cancelled".into(),
        })
    }
    async fn settle_invoice(&self, _: &str, _: &str) -> Result<()> {
        let status = self.status.lock().expect("status").clone();
        if status == "Expired" {
            bail!("Invoice is already expired");
        }
        if status == "Paid" {
            bail!("Invoice is already paid");
        }
        *self.status.lock().expect("status") = "Paid".into();
        Ok(())
    }
    async fn parse_invoice(&self, invoice: &str) -> Result<ParsedInvoice> {
        if invoice.starts_with("unsupported-") {
            bail!("unsupported hash algorithm blake2b");
        }
        let hash_algorithm = if invoice.starts_with("hold-") {
            *self.hold_algorithm.lock().expect("hold algorithm")
        } else {
            *self.invoice_algorithm.lock().expect("algorithm")
        };
        Ok(ParsedInvoice {
            payment_hash: "hash".into(),
            currency: "Fibt".into(),
            amount: Some(*self.parsed_amount.lock().expect("amount")),
            hash_algorithm,
            final_tlc_expiry_delta_ms: *self.final_delta_ms.lock().expect("final delta"),
            expires_at_ms: *self.expires_at_ms.lock().expect("expires"),
            has_udt: *self.udt.lock().expect("udt"),
            payee: marker(invoice, "payee"),
            trampoline_hint: marker(invoice, "trampoline"),
        })
    }
}

#[async_trait]
impl WatchtowerRpc for FakeFiber {
    async fn create_preimage(&self, payment_hash: &str, _: &str) -> Result<()> {
        self.preimages
            .lock()
            .expect("preimages")
            .insert(payment_hash.to_string());
        Ok(())
    }
    async fn remove_preimage(&self, payment_hash: &str) -> Result<()> {
        self.preimages
            .lock()
            .expect("preimages")
            .remove(payment_hash);
        *self.removed.lock().expect("removed") = true;
        Ok(())
    }
}

#[async_trait]
impl PaymentRpc for FakeFiber {
    async fn probe_payment(&self, _: &str, _: u64) -> Result<PaymentInfo> {
        if let Some(error) = self.probe_error.lock().expect("probe").clone() {
            bail!("{error}");
        }
        Ok(PaymentInfo {
            payment_hash: "hash".into(),
            status: "Created".into(),
            preimage: self
                .probe_preimage
                .lock()
                .expect("probe preimage")
                .then(|| "preimage".to_string()),
            failed_error: None,
        })
    }
    async fn send_payment(&self, _: &str, tlc_expiry_limit_ms: u64) -> Result<PaymentInfo> {
        *self.send_count.lock().expect("send") += 1;
        *self.last_tlc_expiry_limit.lock().expect("limit") = Some(tlc_expiry_limit_ms);
        if let Some(error) = self.send_error.lock().expect("send error").clone() {
            bail!("{error}");
        }
        let status = self.send_status.lock().expect("send status").clone();
        Ok(PaymentInfo {
            payment_hash: "hash".into(),
            preimage: (status == "Success").then(|| "preimage".to_string()),
            failed_error: self.send_failed_error.lock().expect("send failed").clone(),
            status,
        })
    }
    async fn get_payment(&self, payment_hash: &str) -> Result<PaymentInfo> {
        let mut times = self
            .get_payment_missing_times
            .lock()
            .expect("missing times");
        if *times > 0 {
            *times -= 1;
            bail!("payment not found");
        }
        if *self.get_payment_missing.lock().expect("missing") {
            bail!("payment not found");
        }
        Ok(PaymentInfo {
            payment_hash: payment_hash.to_string(),
            status: self.payment_status.lock().expect("payment").clone(),
            preimage: self.payment_preimage.lock().expect("preimage").clone(),
            failed_error: self.payment_failed_error.lock().expect("failed").clone(),
        })
    }
}

#[async_trait]
impl NodeRpc for FakeFiber {
    async fn node_info(&self) -> Result<FiberNodeInfo> {
        Ok(FiberNodeInfo {
            pubkey: "fiber-hub".into(),
            addresses: Vec::new(),
        })
    }

    async fn inbound_hold(&self, _: &str) -> Result<Option<InboundHold>> {
        if *self.inbound_missing.lock().expect("missing tlc") {
            return Ok(None);
        }
        Ok(Some(InboundHold {
            expires_at_ms: self
                .inbound_expiry
                .lock()
                .expect("expiry")
                .unwrap_or_else(|| unix_now_ms() + crate::constant::HOLD_SECS as i64 * 1000),
            claim_margin_ms: self
                .inbound_claim_margin_ms
                .lock()
                .expect("claim margin")
                .unwrap_or(crate::constant::CLAIM_MARGIN_MS),
        }))
    }
}

impl FiberRpc for FakeFiber {
    fn currency(&self) -> &str {
        "Fibt"
    }
}

fn fake_engine(status: &str) -> (Engine<FakeFiber>, Arc<FakeFiber>) {
    let fiber = Arc::new(FakeFiber::new(status, 100_000_000));
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.insert_order(&Order {
        id: "order".into(),
        side: "sell".into(),
        maker_nostr: "seller".into(),
        maker_fiber: "fiber-seller".into(),
        available_shannons: 1_000_000_000,
        fiat_currency: "USD".into(),
        price_per_ckb: "1000".into(),
        min: "1000".into(),
        max: "10000".into(),
        status: OrderStatus::Open.as_str().into(),
        hold_secs: crate::constant::HOLD_SECS,
        reserved_shannons: 0,
        payment_method: "Bank transfer".into(),
    })
    .unwrap();
    db.insert_trade(&Trade {
        id: "trade".into(),
        order_id: "order".into(),
        seller_nostr: "seller".into(),
        seller_fiber: "fiber-seller".into(),
        buyer_nostr: "buyer".into(),
        buyer_fiber: "fiber-buyer".into(),
        fiat_amount: "1000".into(),
        shannons: 100_000_000,
        state: Phase::WaitingHold.as_str().into(),
        hold_payment_hash: Some("hash".into()),
        hold_invoice: Some("inv".into()),
        payout_invoice: Some("buyer-invoice".into()),
        payout_payment_hash: None,
        hold_received_at: None,
        hold_created_at: Some(unix_now()),
        buyer_fiber_addr: None,
        hold_expires_at_ms: None,
        claim_margin_ms: None,
        final_tlc_expiry_delta_ms: Some(crate::constant::MIN_TLC_EXPIRY_LIMIT_MS),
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
    })
    .unwrap();
    db.insert_solver("solver", crate::types::SolverPermission::ReadWrite)
        .unwrap();
    let engine = Engine::new(db, fiber.clone());
    (engine, fiber)
}

async fn take_dispute(engine: &Engine<FakeFiber>) -> Vec<Outbound> {
    engine
        .handle(
            "solver",
            Envelope::new(crate::types::TAKE_DISPUTE).with_trade("trade"),
        )
        .await
        .unwrap()
}

fn buyer_seal(outbound: &[Outbound]) -> String {
    outbound
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { to, envelope }
                if to == "buyer" && envelope.action == crate::types::DISPUTED =>
            {
                envelope
                    .decode_payload::<crate::types::DisputedPayload>()
                    .ok()
                    .and_then(|payload| payload.seal_challenge)
            }
            _ => None,
        })
        .expect("buyer seal challenge")
}

#[tokio::test]
async fn admin_appoints_solvers_and_a_read_solver_cannot_close() {
    use nostr_sdk::prelude::{Keys, ToBech32};

    let (mut engine, _) = fake_engine("Received");
    let admin = Keys::generate();
    let daemon = Keys::generate();
    let writer = Keys::generate();
    let reader = Keys::generate();
    engine.set_operator(
        Some(admin.public_key().to_hex()),
        Some(daemon.public_key().to_hex()),
    );
    let stranger = engine
        .handle(
            "buyer",
            Envelope::new(crate::types::ADD_SOLVER)
                .with_payload(crate::types::SolverAdminPayload {
                    solver: writer.public_key().to_bech32().unwrap(),
                    permission: Some("read".into()),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&stranger).contains("only the admin"));

    let daemon_solver = engine
        .handle(
            &admin.public_key().to_hex(),
            Envelope::new(crate::types::ADD_SOLVER)
                .with_payload(crate::types::SolverAdminPayload {
                    solver: daemon.public_key().to_hex(),
                    permission: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&daemon_solver).contains("daemon key"));

    engine
        .handle(
            &admin.public_key().to_hex(),
            Envelope::new(crate::types::ADD_SOLVER)
                .with_payload(crate::types::SolverAdminPayload {
                    solver: reader.public_key().to_bech32().unwrap(),
                    permission: Some("read".into()),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine
        .handle(
            &admin.public_key().to_hex(),
            Envelope::new(crate::types::ADD_SOLVER)
                .with_payload(crate::types::SolverAdminPayload {
                    solver: writer.public_key().to_hex(),
                    permission: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let duplicate = engine
        .handle(
            &admin.public_key().to_hex(),
            Envelope::new(crate::types::ADD_SOLVER)
                .with_payload(crate::types::SolverAdminPayload {
                    solver: writer.public_key().to_hex(),
                    permission: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&duplicate).contains("already"));

    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    engine
        .handle(
            &reader.public_key().to_hex(),
            Envelope::new(crate::types::TAKE_DISPUTE).with_trade("trade"),
        )
        .await
        .unwrap();
    let refused = engine
        .handle(
            &reader.public_key().to_hex(),
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "seller".into(),
                    invoice: None,
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&refused).contains("read solver"));

    let moved = engine
        .handle(
            &writer.public_key().to_hex(),
            Envelope::new(crate::types::TAKE_DISPUTE).with_trade("trade"),
        )
        .await
        .unwrap();
    assert!(moved.iter().any(|item| match item {
        Outbound::Reply { to, envelope } => {
            to == &reader.public_key().to_hex() && envelope.action == DISPUTED
        }
        _ => false,
    }));
    let blocked = engine
        .handle(
            "solver",
            Envelope::new(crate::types::TAKE_DISPUTE).with_trade("trade"),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&blocked).contains("already"));

    engine
        .db
        .insert_solver("buyer", crate::types::SolverPermission::ReadWrite)
        .unwrap();
    let party = engine
        .handle(
            "buyer",
            Envelope::new(crate::types::TAKE_DISPUTE).with_trade("trade"),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&party).contains("party"));

    let removed = engine
        .handle(
            &admin.public_key().to_hex(),
            Envelope::new(crate::types::REMOVE_SOLVER)
                .with_payload(crate::types::SolverAdminPayload {
                    solver: writer.public_key().to_hex(),
                    permission: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(removed.iter().any(|item| match item {
        Outbound::Reply { to, envelope } => {
            to == "buyer"
                && envelope.action == DISPUTED
                && envelope
                    .decode_payload::<crate::types::DisputedPayload>()
                    .ok()
                    .is_some_and(|payload| payload.solver.is_none())
        }
        _ => false,
    }));
    assert!(engine.db.assigned_solver("trade").unwrap().is_none());
    engine
        .handle(
            &reader.public_key().to_hex(),
            Envelope::new(crate::types::TAKE_DISPUTE).with_trade("trade"),
        )
        .await
        .unwrap();
    let assigned = engine.db.assigned_solver("trade").unwrap().unwrap();
    assert!(crate::state::same_nostr(
        &assigned,
        &reader.public_key().to_hex()
    ));
}

#[tokio::test]
async fn opening_a_dispute_asks_each_party_and_leaves_the_case_free() {
    use nostr_sdk::prelude::Keys;

    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    let early = engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: vec![sample_solver_evidence()],
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&early).contains("not taken"));
    let opened = engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();

    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::WaitingFiat.as_str());
    assert_eq!(
        trade.dispute_status.as_deref(),
        Some(crate::types::DISPUTE_INITIATED)
    );
    assert_eq!(
        trade.dispute_by.as_deref(),
        Some(crate::types::DISPUTE_BY_BUYER)
    );
    assert!(engine.db.assigned_solver("trade").unwrap().is_none());
    assert!(trade.seal_challenge.is_none());
    let question = |to: &str| {
        opened.iter().find_map(|item| match item {
            Outbound::Reply { to: dest, envelope } if dest == to && envelope.action == DISPUTED => {
                envelope
                    .decode_payload::<crate::types::DisputedPayload>()
                    .ok()
            }
            _ => None,
        })
    };
    let buyer = question("buyer").expect("buyer question");
    let seller = question("seller").expect("seller question");
    assert_eq!(
        buyer.question.as_deref(),
        Some(crate::app::dispute::ASK_BUYER)
    );
    assert_eq!(
        seller.question.as_deref(),
        Some(crate::app::dispute::ASK_SELLER)
    );
    assert!(buyer.solver.is_none());
    assert!(buyer.seal_challenge.is_none());
    assert!(seller.seal_challenge.is_none());
    let notice = question("solver").expect("solver notice");
    assert!(notice.question.is_none());
    assert!(notice.seal_challenge.is_none());

    let reader = Keys::generate();
    engine
        .db
        .insert_solver(
            &reader.public_key().to_hex(),
            crate::types::SolverPermission::Read,
        )
        .unwrap();
    let first = engine
        .handle(
            &reader.public_key().to_hex(),
            Envelope::new(crate::types::TAKE_DISPUTE).with_trade("trade"),
        )
        .await
        .unwrap();
    let first_challenge = buyer_seal(&first);
    let refused = engine
        .handle(
            &reader.public_key().to_hex(),
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "seller".into(),
                    invoice: None,
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&refused).contains("read solver"));
    let taken = take_dispute(&engine).await;
    let rotated = buyer_seal(&taken);
    assert_ne!(first_challenge, rotated);
    assert!(taken.iter().any(|item| match item {
        Outbound::Reply { to, envelope } if to == "seller" && envelope.action == DISPUTED => {
            envelope
                .decode_payload::<crate::types::DisputedPayload>()
                .ok()
                .is_some_and(|payload| payload.seal_challenge.is_none())
        }
        _ => false,
    }));
    assert_eq!(
        engine.db.assigned_solver("trade").unwrap().as_deref(),
        Some("solver")
    );
}

#[tokio::test]
async fn fiat_window_refunds_without_revealing_preimage() {
    let (engine, fiber) = fake_engine("Received");
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&waiting, WAITING_FIAT));
    let details: WaitingFiatPayload = waiting
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { envelope, .. } if envelope.action == WAITING_FIAT => {
                Some(envelope.decode_payload().unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(details.fiat_currency, "USD");
    assert_eq!(details.reference, "trade");
    assert_eq!(details.seller_nostr, "seller");
    assert_eq!(details.buyer_nostr, "buyer");
    assert_eq!(details.payment_method, "Bank transfer");
    assert!(details.pay_by.is_some());
    assert!(details.release_by.is_none());
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert!(trade.hold_received_at.is_some());
    assert_eq!(details.pay_by, trade.pay_by());
    assert!(details.release_by.is_none());
    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    let refunding = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&refunding, REFUNDING));
    assert!(
        !refunding
            .iter()
            .any(|item| matches!(item, Outbound::TradeRecord(_)))
    );
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Refunding.as_str()
    );

    *fiber.status.lock().unwrap() = "Expired".into();
    let expired = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&expired, EXPIRED));
    let order = engine.db.get_order("order").unwrap().unwrap();
    assert_eq!(order.available_shannons, 1_100_000_000);
}

#[tokio::test]
async fn a_received_hold_expires_once_when_the_tlc_is_gone() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::Refunding.as_str())
        .unwrap();
    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms() - 1_000)
        .unwrap();
    *fiber.inbound_missing.lock().unwrap() = true;
    *fiber.get_payment_missing.lock().unwrap() = true;
    let expired = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&expired, EXPIRED));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Expired.as_str()
    );
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_100_000_000
    );
    let again = engine.on_hold_status("trade").await.unwrap();
    assert!(again.is_empty());
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_100_000_000
    );
}

#[tokio::test]
async fn a_second_cancel_does_not_credit_the_slice_again() {
    let (engine, _) = fake_engine("Cancelled");
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let order = engine.db.get_order("order").unwrap().unwrap();
    let canceled = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&canceled, CANCELED));
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_100_000_000
    );
    let again = engine.complete_cancel(&order, &trade).await.unwrap();
    assert!(again.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Canceled.as_str()
    );
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_100_000_000
    );
}

#[tokio::test]
async fn a_later_probe_still_hits_the_refund_clock() {
    let (engine, fiber) = fake_engine("Received");
    *fiber.probe_preimage.lock().unwrap() = true;
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::WaitingHold.as_str());
    assert!(!trade.fiat_opened);
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
    let locked_at = trade.hold_received_at;
    let retry = engine.on_hold_status("trade").await.unwrap();
    assert!(retry.is_empty());
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.hold_received_at, locked_at);
    assert_eq!(trade.state, Phase::WaitingHold.as_str());

    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    *fiber.get_payment_missing.lock().unwrap() = true;
    let refunding = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&refunding, REFUNDING));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Refunding.as_str()
    );
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_000_000_000
    );

    *fiber.inbound_missing.lock().unwrap() = true;
    let expired = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&expired, EXPIRED));
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_100_000_000
    );
}

#[tokio::test]
async fn an_inflight_payout_is_not_expired_when_the_tlc_is_gone() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::Refunding.as_str())
        .unwrap();
    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.inbound_missing.lock().unwrap() = true;
    *fiber.payment_status.lock().unwrap() = "Inflight".into();
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Refunding.as_str()
    );
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_000_000_000
    );
}

#[tokio::test]
async fn a_udt_invoice_is_rejected() {
    let (engine, fiber) = fake_engine("Open");
    *fiber.udt.lock().unwrap() = true;
    engine
        .db
        .set_trade_state("trade", Phase::WaitingInvoice.as_str())
        .unwrap();
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let rejected = engine
        .bind_buyer_hold(&trade, "buyer-invoice")
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejected.contains("UDT"));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::WaitingInvoice.as_str()
    );

    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", None)
        .unwrap();
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, NEW_INVOICE));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    let reason = outbound.iter().find_map(|item| match item {
        Outbound::Reply { envelope, .. } if envelope.action == NEW_INVOICE => {
            envelope.decode_payload::<NewInvoicePayload>().ok()
        }
        _ => None,
    });
    assert!(reason.is_some_and(|payload| payload.reason.contains("UDT")));
}

#[tokio::test]
async fn paid_hold_opens_the_fiat_step() {
    let (engine, _) = fake_engine("Paid");
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&waiting, WAITING_FIAT));
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::WaitingFiat.as_str());
    assert!(trade.hold_received_at.is_some());
    assert!(trade.hold_expires_at_ms.is_some());
    assert!(trade.pay_by().is_some());
}

#[tokio::test]
async fn a_paid_hold_without_tlc_does_not_start_the_fiat_window() {
    let (engine, fiber) = fake_engine("Paid");
    *fiber.inbound_missing.lock().unwrap() = true;
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::WaitingHold.as_str());
    assert!(trade.hold_expires_at_ms.is_none());
    assert!(trade.pay_by().is_none());
}

#[tokio::test]
async fn a_reused_invoice_session_asks_for_a_fresh_invoice() {
    let (engine, fiber) = fake_engine("Received");
    *fiber.probe_error.lock().unwrap() =
        Some("Payment session already exists: 0xhash with payment session status: Inflight".into());
    let blocked = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&blocked, crate::types::NEED_ROUTE));
    assert!(!replies_contain(&blocked, WAITING_FIAT));
    let reason = blocked.iter().find_map(|item| match item {
        Outbound::Reply { envelope, .. } if envelope.action == crate::types::NEED_ROUTE => {
            envelope.decode_payload::<NewInvoicePayload>().ok()
        }
        _ => None,
    });
    assert!(
        reason
            .as_ref()
            .is_some_and(|payload| payload.reason.contains("fresh invoice"))
    );
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::AwaitingRoute.as_str()
    );
}

#[tokio::test]
async fn release_with_existing_session_waits_instead_of_asking_for_a_fresh_invoice() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    *fiber.get_payment_missing.lock().unwrap() = true;
    *fiber.probe_error.lock().unwrap() =
        Some("Payment session already exists: 0xhash with payment session status: Inflight".into());
    let waiting = engine.on_payout_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Releasing.as_str()
    );
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

#[tokio::test]
async fn release_with_existing_session_settles_when_get_payment_is_live() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    // Miss once to pass the gate, then return Success for the live session.
    *fiber.get_payment_missing_times.lock().unwrap() = 1;
    *fiber.payment_status.lock().unwrap() = "Success".into();
    *fiber.payment_preimage.lock().unwrap() = Some("preimage".into());
    *fiber.probe_error.lock().unwrap() =
        Some("Payment session already exists: 0xhash with payment session status: Success".into());
    let settled = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

#[tokio::test]
async fn inflight_attempts_on_failed_session_wait_for_next_poll() {
    let (engine, fiber) = fake_engine("Received");
    *fiber.probe_error.lock().unwrap() =
        Some("Payment session 0xhash has attempts that are in flight state, can not retry".into());
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::WaitingHold.as_str()
    );

    *fiber.probe_error.lock().unwrap() = None;
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    *fiber.get_payment_missing.lock().unwrap() = true;
    *fiber.send_status.lock().unwrap() = "Failed".into();
    *fiber.send_failed_error.lock().unwrap() =
        Some("Payment session 0xhash has attempts that are in flight state, can not retry".into());
    let releasing = engine.on_payout_status("trade").await.unwrap();
    assert!(releasing.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Releasing.as_str()
    );
}

#[tokio::test]
async fn a_missing_route_holds_fiat_until_the_same_invoice_routes() {
    let (engine, fiber) = fake_engine("Received");
    *fiber.probe_error.lock().unwrap() =
        Some("send_payment failed: Failed to build route, no path found".into());
    let blocked = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&blocked, crate::types::NEED_ROUTE));
    assert!(!replies_contain(&blocked, WAITING_FIAT));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::AwaitingRoute.as_str()
    );
    let paid = engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: "buyer-invoice".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&paid).contains("cannot receive"));
    *fiber.probe_error.lock().unwrap() = None;
    let opened = engine
        .handle(
            "buyer",
            Envelope::new(crate::types::PAYOUT_INVOICE)
                .with_trade("trade")
                .with_payload(crate::types::PayoutInvoicePayload {
                    invoice: "buyer-invoice".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&opened, WAITING_FIAT));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::WaitingFiat.as_str()
    );
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

#[tokio::test]
async fn a_dry_run_preimage_does_not_open_fiat() {
    let (engine, fiber) = fake_engine("Received");
    *fiber.probe_preimage.lock().unwrap() = true;
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::WaitingHold.as_str()
    );
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
}

#[tokio::test]
async fn solver_fiat_owed_refunds_and_records_the_fiat() {
    let (engine, _fiber) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .fiat_acknowledged
    );
    engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    let taken = take_dispute(&engine).await;
    let challenge = buyer_seal(&taken);
    engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: vec![sample_solver_evidence()],
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let resolved = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "fiat-owed".into(),
                    invoice: None,
                    seal_challenge: Some(challenge),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&resolved, REFUNDING));
    let record = resolved.iter().find_map(|item| match item {
        Outbound::TradeRecord(record) => Some(record),
        _ => None,
    });
    let record = record.expect("fiat-owed record");
    assert_eq!(record.outcome, "fiat-owed");
    assert_eq!(record.seller_nostr, "seller");
    assert_eq!(record.fiat_currency, "USD");
    let reason = resolved.iter().find_map(|item| match item {
        Outbound::Reply { envelope, .. } if envelope.action == REFUNDING => {
            let payload: NewInvoicePayload = envelope.decode_payload().unwrap();
            Some(payload.reason)
        }
        _ => None,
    });
    assert!(reason.unwrap().contains("owes that fiat"));
    assert!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .fiat_acknowledged
    );
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
    let corrected = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "seller".into(),
                    invoice: None,
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&corrected).contains("public record"));
    assert!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .fiat_acknowledged
    );
    assert_eq!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .outcome
            .as_deref(),
        Some(crate::types::OUTCOME_FIAT_OWED)
    );
}

#[tokio::test]
async fn a_dispute_before_fiat_still_ends_at_the_fiat_deadline() {
    let (engine, _fiber) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: Vec::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let route_by = trade.route_by().expect("route deadline");
    let pay_by = trade.pay_by().expect("fiat deadline");
    assert!(pay_by < route_by);
    let expires_at_ms = unix_now_ms()
        + 3_600_000
        + crate::constant::CLAIM_MARGIN_MS as i64
        + crate::constant::MIN_TLC_EXPIRY_LIMIT_MS as i64
        + crate::constant::FIBER_RANDOM_EXPIRY_RESERVE_MS as i64;
    engine
        .db
        .set_hold_expires_at_ms("trade", expires_at_ms)
        .unwrap();
    let fresh = engine.db.get_trade("trade").unwrap().unwrap();
    assert!(fresh.pay_by().expect("pay") < unix_now());
    assert!(fresh.route_by().expect("route") > unix_now());
    let refunding = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&refunding, REFUNDING));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Refunding.as_str()
    );
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
}

#[tokio::test]
async fn fiat_sent_during_a_dispute_starts_the_release_clock() {
    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    assert!(engine.db.get_trade("trade").unwrap().unwrap().fiat_opened);
    engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    let sent = engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&sent, FIAT_SENT_OK));
    let payload = sent.iter().find_map(|item| match item {
        Outbound::Reply { envelope, .. } if envelope.action == FIAT_SENT_OK => {
            let body: crate::types::FiatSentOkPayload = envelope.decode_payload().unwrap();
            Some(body)
        }
        _ => None,
    });
    let payload = payload.expect("fiat-sent payload");
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::FiatSent.as_str());
    assert!(trade.dispute_open());
    let sent_at = trade.fiat_sent_at.expect("fiat sent at");
    assert_eq!(
        payload.release_by,
        sent_at + crate::constant::RELEASE_GRACE_SECS
    );
    assert_eq!(
        payload.solver_window_secs,
        crate::constant::SOLVER_WINDOW_SECS
    );
    assert!(!trade.fiat_acknowledged);
}

#[tokio::test]
async fn fiat_sent_during_a_dispute_cannot_bypass_awaiting_route() {
    let (engine, fiber) = fake_engine("Received");
    *fiber.probe_error.lock().unwrap() =
        Some("Failed to build route, PathFind error: no path found".into());
    engine.on_hold_status("trade").await.unwrap();
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::AwaitingRoute.as_str());
    assert!(!trade.fiat_opened);
    engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    let refused = engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&refused).contains("cannot receive yet"));
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::AwaitingRoute.as_str());
    assert!(trade.dispute_open());
    assert!(trade.fiat_sent_at.is_none());
    assert!(!trade.fiat_opened);
}

#[tokio::test]
async fn release_then_expiry_records_fiat_owed() {
    let (engine, fiber) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine
        .handle("seller", Envelope::new(RELEASE).with_trade("trade"))
        .await
        .unwrap();
    assert!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .fiat_acknowledged
    );
    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    *fiber.get_payment_missing.lock().unwrap() = true;
    let refunding = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&refunding, REFUNDING));
    assert!(
        refunding
            .iter()
            .any(|item| matches!(item, Outbound::TradeRecord(_)))
    );
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

#[tokio::test]
async fn solver_seller_win_refunds_and_buyer_win_needs_invoice() {
    let (engine, fiber) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    let opened = engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    assert!(replies_contain(&opened, DISPUTED));
    let waiting = opened.iter().find_map(|item| match item {
        Outbound::Reply { to, envelope } if to == "buyer" && envelope.action == DISPUTED => {
            envelope.payload.clone()
        }
        _ => None,
    });
    assert!(
        waiting
            .as_ref()
            .and_then(|payload| payload.get("solver"))
            .is_some_and(serde_json::Value::is_null)
    );
    let taken = take_dispute(&engine).await;
    let challenge = buyer_seal(&taken);
    let buyer_payload = taken.iter().find_map(|item| match item {
        Outbound::Reply { to, envelope } if to == "buyer" && envelope.action == DISPUTED => {
            envelope.payload.clone()
        }
        _ => None,
    });
    assert_eq!(
        buyer_payload
            .as_ref()
            .and_then(|payload| payload.get("solver"))
            .and_then(|value| value.as_str()),
        Some("solver")
    );
    assert!(
        buyer_payload
            .as_ref()
            .and_then(|payload| payload.get("seal_challenge"))
            .and_then(|value| value.as_str())
            .is_some()
    );
    assert!(taken.iter().all(|item| {
        match item {
            Outbound::Reply { to, envelope } if to != "buyer" => envelope
                .decode_payload::<crate::types::DisputedPayload>()
                .ok()
                .is_none_or(|payload| payload.seal_challenge.is_none()),
            _ => true,
        }
    }));
    let disputed = engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: vec![sample_solver_evidence()],
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let evidence = sample_solver_evidence();
    let solver_payload = disputed.iter().find_map(|item| match item {
        Outbound::Reply { to, envelope } if to == "solver" && envelope.action == DISPUTED => {
            envelope.payload.clone()
        }
        _ => None,
    });
    let disclosure = solver_payload
        .as_ref()
        .and_then(|payload| payload.get("disclosures"))
        .and_then(|value| value.as_array())
        .and_then(|rows| rows.first());
    assert_eq!(
        disclosure
            .and_then(|row| row.get("from"))
            .and_then(|value| value.as_str()),
        Some("buyer")
    );
    assert_eq!(
        disclosure
            .and_then(|row| row.get("evidence"))
            .and_then(|value| value.as_array())
            .and_then(|blobs| blobs.first())
            .and_then(|blob| blob.as_str()),
        Some(evidence.as_str())
    );
    assert!(solver_payload.unwrap().get("conversation_key").is_none());
    assert!(engine.db.evidence_is_pending("trade").unwrap());
    let pending = engine.pending_evidence_outbounds().unwrap();
    assert_eq!(pending.len(), 1);
    engine.note_evidence_delivered(&disputed).unwrap();
    assert!(!engine.db.evidence_is_pending("trade").unwrap());
    assert!(engine.pending_evidence_outbounds().unwrap().is_empty());
    engine.db.set_payout("trade", "", None).unwrap();
    let missing = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: None,
                    seal_challenge: Some(challenge.clone()),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", None)
        .unwrap();
    assert!(cant_do_reason(&missing).contains("payout invoice"));
    assert!(
        !engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .chat_key_shared
    );
    let sneaky = engine
        .handle(
            "buyer",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: Some("evil".into()),
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&sneaky).contains("solver"));
    assert_eq!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .payout_invoice
            .as_deref(),
        Some("buyer-invoice")
    );
    let seller = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "seller".into(),
                    invoice: None,
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&seller, REFUNDING));
    let record = seller.iter().find_map(|item| match item {
        Outbound::TradeRecord(record) => Some(record),
        _ => None,
    });
    assert_eq!(record.expect("buyer-unpaid record").outcome, "buyer-unpaid");
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Refunding.as_str()
    );
    assert!(!fiber.preimages.lock().unwrap().contains("hash"));
}

#[tokio::test]
async fn fiat_sent_after_the_deadline_refunds_without_a_fiat_record() {
    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    let refunding = engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&refunding, REFUNDING));
    let reason = refunding.iter().find_map(|item| match item {
        Outbound::Reply { envelope, .. } if envelope.action == REFUNDING => {
            let payload: NewInvoicePayload = envelope.decode_payload().unwrap();
            Some(payload.reason)
        }
        _ => None,
    });
    assert!(reason.unwrap().contains("2 hours"));
    assert!(
        !refunding
            .iter()
            .any(|item| matches!(item, Outbound::TradeRecord(_)))
    );
}

#[tokio::test]
async fn release_grace_asks_the_buyer_to_dispute_once() {
    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    let sent = engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let payload: crate::types::FiatSentOkPayload = sent
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { envelope, .. } if envelope.action == FIAT_SENT_OK => {
                Some(envelope.decode_payload().unwrap())
            }
            _ => None,
        })
        .unwrap();
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let sent_at = trade.fiat_sent_at.expect("fiat sent");
    assert_eq!(
        payload.release_by,
        sent_at + crate::constant::RELEASE_GRACE_SECS
    );
    assert_eq!(
        payload.solver_window_secs,
        crate::constant::SOLVER_WINDOW_SECS
    );
    assert!(engine.on_hold_status("trade").await.unwrap().is_empty());
    engine
        .db
        .set_fiat_sent_at(
            "trade",
            unix_now() - crate::constant::RELEASE_GRACE_SECS - 1,
        )
        .unwrap();
    let due = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&due, crate::types::DISPUTED));
    assert_eq!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .dispute_by
            .as_deref(),
        Some(crate::types::DISPUTE_BY_AUTO)
    );
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::FiatSent.as_str()
    );
    assert!(engine.on_hold_status("trade").await.unwrap().is_empty());
}

#[tokio::test]
async fn waiting_fiat_is_not_probed_until_the_buyer_marks_sent() {
    let (engine, fiber) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    *fiber.probe_error.lock().unwrap() =
        Some("send_payment failed: Failed to build route, no path found".into());
    assert!(engine.on_hold_status("trade").await.unwrap().is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::WaitingFiat.as_str()
    );
    let sent = engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&sent, FIAT_SENT_OK));
    assert!(replies_contain(&sent, NEW_INVOICE));
    assert!(cant_do_reason(&sent).is_empty());
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::AwaitingInvoice.as_str());
    assert!(trade.fiat_sent_at.is_some());
    assert!(!trade.fiat_acknowledged);

    // Restoring the route before seller release returns to fiat-sent instead of paying out.
    *fiber.probe_error.lock().unwrap() = None;
    let retried = engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: "buyer-invoice".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&retried, FIAT_SENT_OK));
    assert!(!replies_contain(&retried, NEW_INVOICE));
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::FiatSent.as_str());
    assert!(!trade.fiat_acknowledged);
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

#[tokio::test]
async fn seller_can_release_after_post_fiat_route_loss() {
    let (engine, fiber) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    *fiber.probe_error.lock().unwrap() =
        Some("send_payment failed: Failed to build route, no path found".into());
    engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::AwaitingInvoice.as_str()
    );
    // Seller can still release while awaiting-invoice; once the route is back, payout settles.
    *fiber.probe_error.lock().unwrap() = None;
    *fiber.get_payment_missing.lock().unwrap() = true;
    let released = engine
        .handle("seller", Envelope::new(RELEASE).with_trade("trade"))
        .await
        .unwrap();
    assert!(cant_do_reason(&released).is_empty());
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::Releasing.as_str());
    assert!(trade.fiat_acknowledged);
    let settled = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    let record = settled.iter().find_map(|item| match item {
        Outbound::TradeRecord(record) => Some(record.outcome.as_str()),
        _ => None,
    });
    assert_eq!(record, Some(crate::types::OUTCOME_SETTLED));
}

#[tokio::test]
async fn a_missed_solver_window_publishes_fiat_owed() {
    let (engine, fiber) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine
        .db
        .set_fiat_sent_at(
            "trade",
            unix_now()
                - crate::constant::RELEASE_GRACE_SECS
                - crate::constant::SOLVER_WINDOW_SECS
                - 1,
        )
        .unwrap();
    engine.db.set_release_prompted("trade").unwrap();
    let noted = engine.on_hold_status("trade").await.unwrap();
    let record = noted.iter().find_map(|item| match item {
        Outbound::TradeRecord(record) => Some(record.outcome.as_str()),
        _ => None,
    });
    assert_eq!(record, Some(crate::types::OUTCOME_FIAT_OWED));
    assert!(replies_contain(&noted, crate::types::TRADE_RECORD));
    assert!(!replies_contain(&noted, REFUNDING));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::FiatSent.as_str()
    );
    assert_eq!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .outcome
            .as_deref(),
        Some(crate::types::OUTCOME_FIAT_OWED)
    );
    let late_release = engine
        .handle("seller", Envelope::new(RELEASE).with_trade("trade"))
        .await
        .unwrap();
    assert!(cant_do_reason(&late_release).contains("solver window"));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::FiatSent.as_str()
    );
    assert!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .fiat_acknowledged
    );
    let late_decision = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: None,
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&late_decision).contains("public record"));
    assert!(engine.on_hold_status("trade").await.unwrap().is_empty());

    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    let refunding = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&refunding, REFUNDING));
    assert!(
        !refunding
            .iter()
            .any(|item| matches!(item, Outbound::TradeRecord(_)))
    );
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
}

#[tokio::test]
async fn buyer_award_without_the_chat_key_is_refused() {
    let (engine, fiber) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: Vec::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let taken = take_dispute(&engine).await;
    let challenge = buyer_seal(&taken);
    let refused = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: None,
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&refused).contains("trade's chat"));
    assert!(!*fiber.removed.lock().unwrap());
    let mut legacy = Envelope::new(DISPUTE).with_trade("trade");
    legacy.payload = Some(serde_json::json!({
        "conversation_key": "ab".repeat(32),
    }));
    let legacy = engine.handle("buyer", legacy).await.unwrap();
    assert!(cant_do_reason(&legacy).contains("trade's chat"));
    let garbage = engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: vec!["not-a-nip44-message".into()],
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&garbage).contains("NIP-44"));
    assert!(
        !engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .chat_key_shared
    );
    let sealed = engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: vec![sample_solver_evidence()],
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(sealed.iter().any(|item| match item {
        Outbound::Reply { to, envelope } => {
            to == "solver"
                && envelope
                    .payload
                    .as_ref()
                    .is_some_and(|payload| payload.get("disclosures").is_some())
        }
        _ => false,
    }));
    assert!(
        !engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .chat_key_shared
    );
    let wrong = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: None,
                    seal_challenge: Some("00".repeat(32)),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&wrong).contains("challenge"));
    assert!(
        !engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .chat_key_shared
    );
    let awarded = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: None,
                    seal_challenge: Some(challenge),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&awarded, RELEASING));
    let stored = engine.db.get_trade("trade").unwrap().unwrap();
    assert!(stored.chat_key_shared);
    assert_eq!(stored.state, Phase::Releasing.as_str());
    assert_eq!(
        stored.dispute_status.as_deref(),
        Some(crate::types::DISPUTE_AWARDED)
    );
    assert_eq!(
        stored.resolution.as_deref(),
        Some(crate::types::RESOLUTION_SOLVER_AWARD)
    );
}

#[tokio::test]
async fn seller_disclosure_alone_does_not_mark_chat_shared() {
    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle("seller", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    take_dispute(&engine).await;
    engine
        .handle(
            "seller",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: vec![sample_solver_evidence()],
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .chat_key_shared
    );
    let refused = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: None,
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&refused).contains("trade's chat"));
}

#[tokio::test]
async fn a_late_solver_decision_records_fiat_owed_after_the_refund() {
    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    let taken = take_dispute(&engine).await;
    let challenge = buyer_seal(&taken);
    engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: vec![sample_solver_evidence()],
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    let refunding = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&refunding, REFUNDING));
    assert!(
        !refunding
            .iter()
            .any(|item| matches!(item, Outbound::TradeRecord(_)))
    );
    let noted = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "fiat-owed".into(),
                    invoice: None,
                    seal_challenge: Some(challenge),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let record = noted.iter().find_map(|item| match item {
        Outbound::TradeRecord(record) => Some(record.outcome.as_str()),
        _ => None,
    });
    assert_eq!(record, Some("fiat-owed"));
}

#[tokio::test]
async fn restart_rearms_a_claimable_hold_and_settles_a_refund_with_preimage() {
    let (engine, fiber) = fake_engine("Received");
    engine.db.insert_preimage("hash", "preimage").unwrap();
    engine
        .db
        .set_trade_state("trade", Phase::WaitingFiat.as_str())
        .unwrap();
    fiber.preimages.lock().unwrap().clear();
    engine.arm_watchtower().await.unwrap();
    assert!(fiber.preimages.lock().unwrap().contains("hash"));

    engine
        .db
        .set_trade_state("trade", Phase::Refunding.as_str())
        .unwrap();
    engine.arm_watchtower().await.unwrap();
    assert!(fiber.preimages.lock().unwrap().contains("hash"));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Settled.as_str()
    );
}

#[tokio::test]
async fn refund_after_buyer_payout_success_settles_the_hold() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Success".into();
    *fiber.payment_preimage.lock().unwrap() = Some("preimage".into());
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let outbound = engine.refund_for(&trade, None).await.unwrap();
    assert!(replies_contain(&outbound, SETTLED));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Settled.as_str()
    );
    assert_eq!(fiber.status.lock().unwrap().as_str(), "Paid");
}

#[tokio::test]
async fn settle_leaves_the_watchtower_preimage() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Success".into();
    *fiber.payment_preimage.lock().unwrap() = Some("preimage".into());
    let settled = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert!(fiber.preimages.lock().unwrap().contains("hash"));
    assert!(!*fiber.removed.lock().unwrap());
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
}

#[tokio::test]
async fn paid_hold_during_release_finishes_settle_on_hold_poll() {
    let (engine, fiber) = fake_engine("Paid");
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Success".into();
    *fiber.payment_preimage.lock().unwrap() = Some("preimage".into());
    let settled = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Settled.as_str()
    );
    assert!(fiber.preimages.lock().unwrap().contains("hash"));
    assert!(!*fiber.removed.lock().unwrap());
}

#[tokio::test]
async fn expired_hold_during_release_settles_locally_after_payout_success() {
    let (engine, fiber) = fake_engine("Expired");
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    engine.db.insert_preimage("hash", "preimage").unwrap();
    *fiber.payment_status.lock().unwrap() = "Success".into();
    *fiber.payment_preimage.lock().unwrap() = Some("preimage".into());
    let settled = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Settled.as_str()
    );
    assert!(fiber.preimages.lock().unwrap().contains("hash"));
    assert!(!*fiber.removed.lock().unwrap());
}

#[tokio::test]
async fn expired_hold_during_release_waits_while_payout_is_inflight() {
    let (engine, fiber) = fake_engine("Expired");
    engine.db.delete_preimage("hash").unwrap();
    fiber.preimages.lock().unwrap().clear();
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Created".into();
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Releasing.as_str()
    );
    assert!(!*fiber.removed.lock().unwrap());
}

#[tokio::test]
async fn expired_hold_during_release_waits_on_hold_hash_without_payout_hash() {
    // Concurrent hold poll can still see payout_payment_hash=None after send_payment
    // started under the hold hash. Do not expire while that payment is live.
    let (engine, fiber) = fake_engine("Expired");
    engine.db.delete_preimage("hash").unwrap();
    fiber.preimages.lock().unwrap().clear();
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", None)
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Created".into();
    let waiting = engine.on_hold_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Releasing.as_str()
    );
}

#[tokio::test]
async fn paid_hold_during_release_settles_without_a_preimage_copy() {
    let (engine, fiber) = fake_engine("Paid");
    engine.db.delete_preimage("hash").unwrap();
    fiber.preimages.lock().unwrap().clear();
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Inflight".into();
    *fiber.payment_preimage.lock().unwrap() = None;
    let settled = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Settled.as_str()
    );
}

#[tokio::test]
async fn expired_hold_during_release_expires_after_payout_failed() {
    let (engine, fiber) = fake_engine("Expired");
    engine.db.delete_preimage("hash").unwrap();
    fiber.preimages.lock().unwrap().clear();
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Failed".into();
    let expired = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&expired, EXPIRED));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Expired.as_str()
    );
}

#[tokio::test]
async fn a_revealed_preimage_settles_after_fiber_returns_it() {
    let (engine, fiber) = fake_engine("Received");
    engine.db.delete_preimage("hash").unwrap();
    fiber.preimages.lock().unwrap().clear();
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Success".into();
    let waiting = engine.on_payout_status("trade").await.unwrap();
    assert!(waiting.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Releasing.as_str()
    );

    *fiber.payment_preimage.lock().unwrap() = Some("revealed".into());
    let settled = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert!(fiber.preimages.lock().unwrap().contains("hash"));
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
}

#[tokio::test]
async fn payout_rejects_an_invoice_for_the_wrong_amount() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", None)
        .unwrap();
    *fiber.parsed_amount.lock().unwrap() = 1;
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, NEW_INVOICE));
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::AwaitingInvoice.as_str());
    assert!(trade.payout_payment_hash.is_none());
}

#[test]
fn payout_invoice_must_match_the_trade() {
    let invoice = ParsedInvoice {
        payment_hash: "h".into(),
        currency: "Fibt".into(),
        amount: Some(10),
        hash_algorithm: HashAlgorithm::CkbHash,
        final_tlc_expiry_delta_ms: crate::constant::MIN_TLC_EXPIRY_LIMIT_MS,
        expires_at_ms: None,
        has_udt: false,
        payee: None,
        trampoline_hint: None,
    };
    assert!(payout_invoice_ok(&invoice, "Fibt", 10).is_ok());
    assert!(payout_invoice_ok(&invoice, "Fibb", 10).is_err());
    let wrong = ParsedInvoice {
        amount: Some(11),
        ..invoice
    };
    assert!(payout_invoice_ok(&wrong, "Fibt", 10).is_err());
    let open = ParsedInvoice {
        amount: None,
        ..wrong
    };
    assert!(payout_invoice_ok(&open, "Fibt", 10).is_err());
    let udt = ParsedInvoice {
        has_udt: true,
        ..open
    };
    assert_eq!(
        payout_invoice_ok(&udt, "Fibt", 10),
        Err("payout invoice is a UDT invoice, not CKB".into())
    );
}

#[tokio::test]
async fn the_hold_uses_the_buyer_invoice_algorithm() {
    let (engine, fiber) = fake_engine("Open");
    engine
        .db
        .set_trade_state("trade", Phase::WaitingInvoice.as_str())
        .unwrap();
    *fiber.invoice_algorithm.lock().unwrap() = HashAlgorithm::Sha256;
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    engine
        .bind_buyer_hold(&trade, "buyer-invoice")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*fiber.hold_algorithm.lock().unwrap(), HashAlgorithm::Sha256);
    assert_eq!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .hold_payment_hash
            .as_deref(),
        Some("hash")
    );
}

#[tokio::test]
async fn an_unsupported_buyer_algorithm_is_rejected_before_the_hold() {
    let (engine, fiber) = fake_engine("Open");
    engine
        .db
        .set_trade_state("trade", Phase::WaitingInvoice.as_str())
        .unwrap();
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let before = trade.hold_payment_hash.clone();
    let rejected = engine
        .bind_buyer_hold(&trade, "unsupported-invoice")
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejected.contains("unsupported hash algorithm"));
    assert_eq!(
        *fiber.hold_algorithm.lock().unwrap(),
        HashAlgorithm::CkbHash
    );
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.hold_payment_hash, before);
    assert_eq!(trade.state, Phase::WaitingInvoice.as_str());
}

#[tokio::test]
async fn a_short_lived_invoice_is_refused_before_the_hold() {
    let (engine, fiber) = fake_engine("Open");
    engine
        .db
        .set_trade_state("trade", Phase::WaitingInvoice.as_str())
        .unwrap();
    *fiber.expires_at_ms.lock().unwrap() = Some(unix_now_ms());
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let rejected = engine
        .bind_buyer_hold(&trade, "buyer-invoice")
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejected.contains("expires before the hold"));
    assert!(rejected.contains("no expiry"));
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.hold_payment_hash.as_deref(), Some("hash"));
    assert_eq!(trade.hold_invoice.as_deref(), Some("inv"));
    assert_eq!(trade.state, Phase::WaitingInvoice.as_str());
}

#[tokio::test]
async fn an_invoice_lock_longer_than_the_hold_is_refused_before_the_hold() {
    let (engine, fiber) = fake_engine("Open");
    engine
        .db
        .set_trade_state("trade", Phase::WaitingInvoice.as_str())
        .unwrap();
    *fiber.final_delta_ms.lock().unwrap() = 40 * 60 * 60 * 1000;
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let rejected = engine
        .bind_buyer_hold(&trade, "buyer-invoice")
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejected.contains("longer than the hold"));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::WaitingInvoice.as_str()
    );
}

#[tokio::test]
async fn fiber_default_final_delta_fits_the_hold() {
    let (engine, fiber) = fake_engine("Open");
    engine
        .db
        .set_trade_state("trade", Phase::WaitingInvoice.as_str())
        .unwrap();
    *fiber.final_delta_ms.lock().unwrap() = crate::constant::DEFAULT_FINAL_TLC_EXPIRY_DELTA_MS;
    *fiber.expires_at_ms.lock().unwrap() = None;
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let outbound = engine
        .bind_buyer_hold(&trade, "buyer-invoice")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*fiber.hold_amount.lock().unwrap(), 100_500_000);
    let pay: PayInvoicePayload = outbound
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { envelope, .. } if envelope.action == PAY_INVOICE => {
                Some(envelope.decode_payload().unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(pay.amount_shannons, "100000000");
    assert_eq!(pay.invoice_shannons, "100000000");
    assert_eq!(pay.lock_shannons, "100500000");
    assert_eq!(pay.routing_budget_shannons, "500000");
    assert_eq!(pay.fee_shannons, "0");
    assert_eq!(pay.buyer_fee_shannons, "0");
    assert_eq!(pay.seller_fee_shannons, "0");
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::WaitingHold.as_str()
    );
}

#[tokio::test]
async fn a_desk_fee_is_locked_beside_the_routing_budget() {
    let (mut engine, fiber) = fake_engine("Open");
    engine.db.set_trade_coordinator("trade", 1).unwrap();
    engine.coordinator = 10;
    engine
        .db
        .set_trade_state("trade", Phase::WaitingInvoice.as_str())
        .unwrap();
    *fiber.final_delta_ms.lock().unwrap() = crate::constant::DEFAULT_FINAL_TLC_EXPIRY_DELTA_MS;
    *fiber.expires_at_ms.lock().unwrap() = None;
    *fiber.parsed_amount.lock().unwrap() = 99_500_000;
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let outbound = engine
        .bind_buyer_hold(&trade, "buyer-invoice")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*fiber.hold_amount.lock().unwrap(), 100_997_500);
    let pay: PayInvoicePayload = outbound
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { envelope, .. } if envelope.action == PAY_INVOICE => {
                Some(envelope.decode_payload().unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(pay.amount_shannons, "100000000");
    assert_eq!(pay.invoice_shannons, "99500000");
    assert_eq!(pay.buyer_fee_shannons, "500000");
    assert_eq!(pay.seller_fee_shannons, "500000");
    assert_eq!(pay.lock_shannons, "100997500");
    assert_eq!(pay.routing_budget_shannons, "497500");
    assert_eq!(pay.fee_shannons, "1000000");
}

#[tokio::test]
async fn a_replacement_invoice_must_use_the_hold_algorithm() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_hold("trade", "hash", "hold-hash", unix_now())
        .unwrap();
    *fiber.hold_algorithm.lock().unwrap() = HashAlgorithm::CkbHash;
    *fiber.invoice_algorithm.lock().unwrap() = HashAlgorithm::Sha256;
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let rejected = engine
        .require_same_hold_hash(&trade, "buyer-invoice")
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejected.contains("hash algorithm"));
}

#[tokio::test]
async fn a_replacement_invoice_cannot_change_the_payee() {
    let (engine, _) = fake_engine("Received");
    engine
        .db
        .set_payout("trade", "buyer-invoice payee=aa trampoline=bb", None)
        .unwrap();
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let other = engine
        .require_same_hold_hash(&trade, "next payee=cc trampoline=bb")
        .await
        .unwrap()
        .unwrap_err();
    assert!(other.contains("same payee"));
    let hop = engine
        .require_same_hold_hash(&trade, "next payee=aa trampoline=dd")
        .await
        .unwrap()
        .unwrap_err();
    assert!(hop.contains("trampoline"));
    let kept = engine
        .require_same_hold_hash(&trade, "next payee=AA trampoline=bb")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.payee.as_deref(), Some("aa"));
}

#[tokio::test]
async fn the_solver_cannot_post_take_or_replace_the_invoice() {
    let (engine, _) = fake_engine("Open");
    let posted = engine
        .handle(
            "solver",
            Envelope::new(NEW_ORDER)
                .with_payload(NewOrderPayload {
                    side: "sell".into(),
                    available_ckb: "10".into(),
                    fiat_currency: "USD".into(),
                    price_per_ckb: "1000".into(),
                    min: "1000".into(),
                    max: "10000".into(),
                    payment_method: "Bank transfer".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&posted).contains("solver"));
    let taken = engine
        .handle(
            "solver",
            Envelope::new(TAKE)
                .with_payload(TakePayload {
                    order_id: "order".into(),
                    fiat_amount: "1000".into(),
                    invoice: Some("buyer-invoice".into()),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&taken).contains("solver"));
    engine
        .db
        .set_trade_state("trade", Phase::FiatSent.as_str())
        .unwrap();
    let redirected = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: Some("other payee=cc".into()),
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&redirected).contains("cannot replace"));
    assert_eq!(
        engine
            .db
            .get_trade("trade")
            .unwrap()
            .unwrap()
            .payout_invoice
            .as_deref(),
        Some("buyer-invoice")
    );
}

#[tokio::test]
async fn payout_refuses_an_invoice_whose_algorithm_differs_from_the_hold() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_hold("trade", "hash", "hold-hash", unix_now())
        .unwrap();
    *fiber.hold_algorithm.lock().unwrap() = HashAlgorithm::CkbHash;
    *fiber.invoice_algorithm.lock().unwrap() = HashAlgorithm::Sha256;
    releasing_payout(&engine, &fiber).await;
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, NEW_INVOICE));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

#[tokio::test]
async fn an_open_hold_without_a_preimage_still_boots() {
    let (engine, fiber) = fake_engine("Received");
    engine.db.delete_preimage("hash").unwrap();
    fiber.preimages.lock().unwrap().clear();
    engine
        .db
        .set_trade_state("trade", Phase::WaitingFiat.as_str())
        .unwrap();
    engine.arm_watchtower().await.unwrap();
    assert!(fiber.preimages.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_buyer_buys_the_sellers_offer() {
    let fiber = Arc::new(FakeFiber::new("Open", 10_000_000_000));
    let engine = Engine::new(Arc::new(Db::open_in_memory().unwrap()), fiber.clone());
    let posted = engine
        .handle(
            "seller",
            Envelope::new(NEW_ORDER)
                .with_payload(NewOrderPayload {
                    side: "sell".into(),
                    available_ckb: "100".into(),
                    fiat_currency: "USD".into(),
                    price_per_ckb: "1000".into(),
                    min: "100000".into(),
                    max: "100000".into(),
                    payment_method: "Bank transfer".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let Outbound::PublicOrder(public) = &posted[0] else {
        panic!("expected a public order");
    };
    assert_eq!(public.hold_hours, 48);
    assert_eq!(public.side, "sell");
    assert_eq!(public.maker_nostr_pubkey, "seller");
    let published = serde_json::to_string(public).unwrap();
    assert!(!published.contains("maker_fiber_pubkey"));
    assert!(!published.contains("0123456789"));
    assert!(published.contains("Bank transfer"));
    assert_eq!(public.payment_method, "Bank transfer");
    assert_eq!(public.fiat_currency, "USD");
    let order_id = public.order_id.clone();

    let own = engine
        .handle(
            "seller",
            Envelope::new(TAKE)
                .with_payload(TakePayload {
                    order_id: order_id.clone(),
                    fiat_amount: "100000".into(),
                    invoice: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&own).contains("your own order"));

    let taken = engine
        .handle(
            "buyer",
            Envelope::new(TAKE)
                .with_payload(TakePayload {
                    order_id,
                    fiat_amount: "100000".into(),
                    invoice: Some("buyer-invoice".into()),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(reply_to(&taken, "seller", PAY_INVOICE));
    assert!(reply_to(&taken, "buyer", PAY_INVOICE));
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
    assert!(fiber.preimages.lock().unwrap().is_empty());
    let trade_id = taken
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { envelope, .. } => envelope.trade_id.clone(),
            _ => None,
        })
        .unwrap();

    *fiber.status.lock().unwrap() = "Received".into();
    let waiting = engine.on_hold_status(&trade_id).await.unwrap();
    assert!(replies_contain(&waiting, WAITING_FIAT));
    let details: WaitingFiatPayload = waiting
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { envelope, .. } if envelope.action == WAITING_FIAT => {
                Some(envelope.decode_payload().unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(details.reference, trade_id);
    assert_eq!(details.fiat_currency, "USD");
    assert_eq!(details.seller_nostr, "seller");
    assert_eq!(details.buyer_nostr, "buyer");
    assert_eq!(details.payment_method, "Bank transfer");
    assert!(details.pay_by.is_some());
    assert!(details.release_by.is_none());

    let seller_fiat = engine
        .handle(
            "seller",
            Envelope::new(FIAT_SENT)
                .with_trade(&trade_id)
                .with_payload(FiatSentPayload {
                    invoice: "seller-invoice".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&seller_fiat).contains("buyer"));

    let fiat = engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade(&trade_id)
                .with_payload(FiatSentPayload {
                    invoice: "buyer-invoice".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&fiat, FIAT_SENT_OK));

    let buyer_release = engine
        .handle("buyer", Envelope::new(RELEASE).with_trade(&trade_id))
        .await
        .unwrap();
    assert!(cant_do_reason(&buyer_release).contains("seller"));
    engine
        .handle("seller", Envelope::new(RELEASE).with_trade(&trade_id))
        .await
        .unwrap();
    assert_eq!(
        engine.db.get_trade(&trade_id).unwrap().unwrap().state,
        Phase::Releasing.as_str()
    );
}

async fn releasing_payout(engine: &Engine<FakeFiber>, fiber: &FakeFiber) {
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", None)
        .unwrap();
    *fiber.get_payment_missing.lock().unwrap() = true;
}

#[tokio::test]
async fn payout_pays_the_invoice() {
    let (mut engine, fiber) = fake_engine("Received");
    engine.coordinator = 10;
    releasing_payout(&engine, &fiber).await;
    let settled = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(*fiber.send_count.lock().unwrap(), 1);
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    let expires_at_ms = trade.hold_expires_at_ms.expect("tlc expiry");
    let limit = fiber
        .last_tlc_expiry_limit
        .lock()
        .unwrap()
        .expect("tlc expiry limit");
    assert!(
        unix_now_ms() + limit as i64 + crate::constant::CLAIM_MARGIN_MS as i64
            <= expires_at_ms + 2_000
    );
}

#[tokio::test]
async fn a_late_observation_keeps_the_tlc_expiry() {
    let (engine, fiber) = fake_engine("Received");
    let expires_at_ms = unix_now_ms() + 5 * 3_600 * 1000;
    *fiber.inbound_expiry.lock().unwrap() = Some(expires_at_ms);
    let waiting = engine.on_hold_status("trade").await.unwrap();
    // Five hours cannot fit Fiber's route reserve, so fiat stays closed.
    assert!(replies_contain(&waiting, REFUNDING));
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.hold_expires_at_ms, Some(expires_at_ms));
    assert_eq!(
        trade.pay_by(),
        Some(crate::util::fiat_deadline_secs(
            expires_at_ms,
            trade.claim_margin_ms(),
            trade.final_tlc_expiry_delta_ms(),
        ))
    );
}

#[tokio::test]
async fn a_received_hold_with_no_tlc_and_no_clock_returns_the_slice() {
    let (engine, fiber) = fake_engine("Received");
    *fiber.inbound_missing.lock().unwrap() = true;
    let expired = engine.on_hold_status("trade").await.unwrap();
    assert!(replies_contain(&expired, EXPIRED));
    assert!(!replies_contain(&expired, WAITING_FIAT));
    let trade = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(trade.state, Phase::Expired.as_str());
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_100_000_000
    );
    let again = engine.on_hold_status("trade").await.unwrap();
    assert!(again.is_empty());
    assert_eq!(
        engine
            .db
            .get_order("order")
            .unwrap()
            .unwrap()
            .available_shannons,
        1_100_000_000
    );
}

#[tokio::test]
async fn a_long_payout_invoice_is_rejected_before_send() {
    let (engine, fiber) = fake_engine("Received");
    *fiber.final_delta_ms.lock().unwrap() = 40 * 3_600 * 1000;
    releasing_payout(&engine, &fiber).await;
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, NEW_INVOICE));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

#[tokio::test]
async fn an_outgoing_lock_that_does_not_fit_is_not_treated_as_a_missing_route() {
    let (engine, fiber) = fake_engine("Received");
    recorded_payout(
        &engine,
        &fiber,
        "Failed",
        Some("Failed to build route, payment hop expiry 10 exceeds tlc_expiry_limit 9"),
    );
    *fiber.send_status.lock().unwrap() = "Failed".into();
    *fiber.send_failed_error.lock().unwrap() =
        Some("Failed to build route, payment hop expiry 10 exceeds tlc_expiry_limit 9".into());
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(outbound.is_empty());
    assert_eq!(*fiber.send_count.lock().unwrap(), 1);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Releasing.as_str()
    );
}

#[tokio::test]
async fn payout_asks_for_a_new_invoice_when_send_has_no_route() {
    let (engine, fiber) = fake_engine("Received");
    releasing_payout(&engine, &fiber).await;
    *fiber.send_status.lock().unwrap() = "Failed".into();
    *fiber.send_failed_error.lock().unwrap() =
        Some("Build payment route error: PathFind error: no path found".into());
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, NEW_INVOICE));
    let reason = outbound.iter().find_map(|item| match item {
        Outbound::Reply { envelope, .. } if envelope.action == NEW_INVOICE => {
            let payload: NewInvoicePayload = envelope.decode_payload().unwrap();
            Some(payload.reason)
        }
        _ => None,
    });
    assert!(reason.unwrap().contains("no route"));
    assert_eq!(*fiber.send_count.lock().unwrap(), 1);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::AwaitingInvoice.as_str()
    );
}

#[tokio::test]
async fn payout_refunds_when_the_incoming_tlc_can_no_longer_be_claimed() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    releasing_payout(&engine, &fiber).await;
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, REFUNDING));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Refunding.as_str()
    );
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
}

#[tokio::test]
async fn a_payment_already_sent_still_settles_inside_the_safety_window() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_hold_expires_at_ms("trade", unix_now_ms())
        .unwrap();
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Success".into();
    *fiber.payment_preimage.lock().unwrap() = Some("preimage".into());
    let settled = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

fn recorded_payout(
    engine: &Engine<FakeFiber>,
    fiber: &FakeFiber,
    status: &str,
    error: Option<&str>,
) {
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", Some("hash"))
        .unwrap();
    *fiber.payment_status.lock().unwrap() = status.into();
    *fiber.payment_failed_error.lock().unwrap() = error.map(str::to_string);
}

#[tokio::test]
async fn a_missing_path_asks_for_a_new_invoice() {
    let (engine, fiber) = fake_engine("Received");
    recorded_payout(
        &engine,
        &fiber,
        "Failed",
        Some("Build payment route error: Failed to build route, PathFind error: no path found"),
    );
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, NEW_INVOICE));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::AwaitingInvoice.as_str()
    );
}

#[tokio::test]
async fn a_resubmitted_invoice_is_sent_again_after_a_missing_path() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", None)
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Failed".into();
    *fiber.payment_failed_error.lock().unwrap() = Some("PathFind error: no path found".into());
    let settled = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(*fiber.send_count.lock().unwrap(), 1);
}

#[tokio::test]
async fn an_expired_invoice_refunds_instead_of_asking_for_a_replacement() {
    let (engine, fiber) = fake_engine("Received");
    recorded_payout(&engine, &fiber, "Failed", Some("invoice expired"));
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, REFUNDING));
    assert!(outbound_replies(&outbound).iter().any(|envelope| {
        envelope.action == REFUNDING
            && envelope.payload.as_ref().is_some_and(|payload| {
                payload["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("expired"))
            })
    }));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Refunding.as_str()
    );
    assert!(engine.db.get_preimage("hash").unwrap().is_none());
}

#[tokio::test]
async fn an_invoice_that_expires_before_send_refunds() {
    let (engine, fiber) = fake_engine("Received");
    releasing_payout(&engine, &fiber).await;
    *fiber.expires_at_ms.lock().unwrap() = Some(unix_now_ms() - 1);
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, REFUNDING));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Refunding.as_str()
    );
}

#[tokio::test]
async fn a_failed_payout_that_is_not_a_route_still_asks_for_a_new_invoice() {
    let (engine, fiber) = fake_engine("Received");
    recorded_payout(&engine, &fiber, "Failed", Some("payment hash mismatch"));
    let outbound = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&outbound, NEW_INVOICE));
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::AwaitingInvoice.as_str()
    );
}

#[tokio::test]
async fn payout_invoice_retries_awaiting_invoice_after_release() {
    let (engine, fiber) = fake_engine("Received");
    recorded_payout(&engine, &fiber, "Failed", Some("payment hash mismatch"));
    engine.on_payout_status("trade").await.unwrap();
    engine.db.set_fiat_acknowledged("trade", true).unwrap();
    let outbound = engine
        .handle(
            "buyer",
            Envelope::new(PAYOUT_INVOICE)
                .with_trade("trade")
                .with_payload(PayoutInvoicePayload {
                    invoice: "buyer-invoice".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(outbound.is_empty());
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Releasing.as_str()
    );
}

#[tokio::test]
async fn a_payout_that_succeeded_after_a_route_failure_settles() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_trade_state("trade", Phase::AwaitingInvoice.as_str())
        .unwrap();
    engine
        .db
        .set_payout("trade", "buyer-invoice", None)
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Success".into();
    *fiber.payment_preimage.lock().unwrap() = Some("preimage".into());
    let settled = engine.on_payout_status("trade").await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Settled.as_str()
    );
    assert_eq!(*fiber.send_count.lock().unwrap(), 0);
}

#[tokio::test]
async fn a_buy_post_cannot_be_created_or_taken() {
    let fiber = Arc::new(FakeFiber::new("Open", 0));
    let engine = Engine::new(Arc::new(Db::open_in_memory().unwrap()), fiber);
    let rejected = engine
        .handle(
            "buyer",
            Envelope::new(NEW_ORDER)
                .with_payload(NewOrderPayload {
                    side: "buy".into(),
                    available_ckb: "10".into(),
                    fiat_currency: "USD".into(),
                    price_per_ckb: "1000".into(),
                    min: "1000".into(),
                    max: "10000".into(),
                    payment_method: "Bank transfer".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&rejected).contains("sell"));
    assert!(engine.db.orders().unwrap().is_empty());

    engine
        .db
        .insert_order(&Order {
            id: "buy-1".into(),
            side: "buy".into(),
            maker_nostr: "buyer".into(),
            maker_fiber: "fiber-buyer".into(),
            available_shannons: 1_000_000_000,
            fiat_currency: "USD".into(),
            price_per_ckb: "1000".into(),
            min: "1000".into(),
            max: "10000".into(),
            status: OrderStatus::Open.as_str().into(),
            hold_secs: 36 * 3_600,
            reserved_shannons: 0,
            payment_method: "Bank transfer".into(),
        })
        .unwrap();
    let taken = engine
        .handle(
            "seller",
            Envelope::new(TAKE)
                .with_payload(TakePayload {
                    order_id: "buy-1".into(),
                    fiat_amount: "1000".into(),
                    invoice: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&taken).contains("sell"));
    assert!(engine.db.open_trade_for_order("buy-1").unwrap().is_none());
}

#[tokio::test]
async fn a_post_must_be_sell() {
    let fiber = Arc::new(FakeFiber::new("Open", 0));
    let engine = Engine::new(Arc::new(Db::open_in_memory().unwrap()), fiber);
    let rejected = engine
        .handle(
            "maker",
            Envelope::new(NEW_ORDER)
                .with_payload(NewOrderPayload {
                    side: "swap".into(),
                    available_ckb: "10".into(),
                    fiat_currency: "USD".into(),
                    price_per_ckb: "1000".into(),
                    min: "1000".into(),
                    max: "10000".into(),
                    payment_method: "Bank transfer".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&rejected).contains("sell"));
}

#[tokio::test]
async fn a_post_needs_a_payment_method() {
    let fiber = Arc::new(FakeFiber::new("Open", 0));
    let engine = Engine::new(Arc::new(Db::open_in_memory().unwrap()), fiber);
    let rejected = engine
        .handle(
            "maker",
            Envelope::new(NEW_ORDER)
                .with_payload(NewOrderPayload {
                    side: "sell".into(),
                    available_ckb: "10".into(),
                    fiat_currency: "USD".into(),
                    price_per_ckb: "1000".into(),
                    min: "1000".into(),
                    max: "10000".into(),
                    payment_method: "  ".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&rejected).contains("payment method"));
    assert!(engine.db.orders().unwrap().is_empty());
}

#[tokio::test]
async fn only_the_poster_can_cancel_an_open_post() {
    let fiber = Arc::new(FakeFiber::new("Open", 0));
    let engine = Engine::new(Arc::new(Db::open_in_memory().unwrap()), fiber);
    let posted = engine
        .handle(
            "buyer",
            Envelope::new(NEW_ORDER)
                .with_payload(NewOrderPayload {
                    side: "sell".into(),
                    available_ckb: "100".into(),
                    fiat_currency: "USD".into(),
                    price_per_ckb: "1000".into(),
                    min: "100000".into(),
                    max: "100000".into(),
                    payment_method: "Bank transfer".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let Outbound::PublicOrder(public) = &posted[0] else {
        panic!("expected a public order");
    };
    assert_eq!(public.status, "open");
    let order_id = public.order_id.clone();
    let stranger = engine
        .handle(
            "seller",
            Envelope::new(CANCEL)
                .with_payload(crate::types::CancelPayload {
                    order_id: Some(order_id.clone()),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&stranger).contains("poster"));
    let canceled = engine
        .handle(
            "buyer",
            Envelope::new(CANCEL)
                .with_payload(crate::types::CancelPayload {
                    order_id: Some(order_id.clone()),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&canceled, CANCELED));
    let published = canceled.iter().find_map(|item| match item {
        Outbound::PublicOrder(order) => Some(order),
        Outbound::Reply { .. } | Outbound::TradeRecord(_) | Outbound::FiberNode(_) => None,
    });
    assert_eq!(published.unwrap().status, "canceled");
    let reply = canceled.iter().find_map(|item| match item {
        Outbound::Reply { envelope, .. } if envelope.action == CANCELED => Some(envelope),
        _ => None,
    });
    let payload: crate::types::CancelPayload = reply.unwrap().decode_payload().unwrap();
    assert_eq!(payload.order_id.as_deref(), Some(order_id.as_str()));
}

fn reply_to(out: &[Outbound], to: &str, action: &str) -> bool {
    out.iter().any(|item| match item {
        Outbound::Reply { to: dest, envelope } => dest == to && envelope.action == action,
        Outbound::PublicOrder(_) | Outbound::TradeRecord(_) | Outbound::FiberNode(_) => false,
    })
}

#[tokio::test]
#[ignore = "requires multi-fnn e2e (make e2e)"]
async fn take_creates_hold_and_registers_preimage() {
    let ctx = TestContext::new().await;
    let order_id = open_order(&ctx.engine, "seller").await;
    let (trade_id, invoice, amount) = take(&ctx, "buyer", &order_id).await;
    assert!(!invoice.is_empty());
    assert_eq!(amount, "10000000000");
    let trade = ctx.engine.db.get_trade(&trade_id).unwrap().unwrap();
    let hash = trade.hold_payment_hash.unwrap();
    assert!(ctx.engine.db.get_preimage(&hash).unwrap().is_none());
    let info = ctx.fiber.get_invoice(&hash).await.unwrap();
    assert_eq!(info.status, "Open");
}

#[tokio::test]
#[ignore = "requires multi-fnn e2e (make e2e)"]
async fn pay_invoice_never_includes_preimage() {
    let ctx = TestContext::new().await;
    let order_id = open_order(&ctx.engine, "seller").await;
    let payout_node = ctx.buyer.as_ref().unwrap_or(&ctx.fiber);
    let payout = payout_node
        .new_payout_invoice(
            10_000_000_000,
            "twine payout",
            crate::constant::MIN_TLC_EXPIRY_LIMIT_MS,
        )
        .await
        .unwrap();
    let outbound = ctx
        .engine
        .handle(
            "buyer",
            Envelope::new(TAKE)
                .with_payload(TakePayload {
                    order_id,
                    fiat_amount: "100000".into(),
                    invoice: Some(payout.invoice),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&outbound, PAY_INVOICE));
    let json = serde_json::to_string(&outbound_replies(&outbound)).unwrap();
    assert!(!json.contains("preimage"));
    assert!(!json.contains("payment_preimage"));
}

#[tokio::test]
#[ignore = "requires multi-fnn e2e (make e2e)"]
async fn cancel_open_hold() {
    let ctx = TestContext::new().await;
    let order_id = open_order(&ctx.engine, "seller").await;
    let (trade_id, _, _) = take(&ctx, "buyer", &order_id).await;
    let hash = ctx
        .engine
        .db
        .get_trade(&trade_id)
        .unwrap()
        .unwrap()
        .hold_payment_hash
        .unwrap();
    let canceled = ctx
        .engine
        .handle("seller", Envelope::new(CANCEL).with_trade(&trade_id))
        .await
        .unwrap();
    assert!(replies_contain(&canceled, CANCELED));
    let info = ctx.fiber.get_invoice(&hash).await.unwrap();
    assert_eq!(info.status, "Cancelled");
}

#[tokio::test]
async fn a_take_starts_the_hold_watch_and_locked_is_unknown() {
    let (engine, _) = fake_engine("Open");
    let polling = Arc::new(StdMutex::new(HashSet::new()));
    engine.bind_polls(Client::default(), Keys::generate(), polling.clone());
    engine.watch("trade").unwrap();
    assert!(polling.lock().unwrap().contains("hold:trade"));
    assert!(!polling.lock().unwrap().contains("pay:trade"));

    let locked = engine
        .handle("seller", Envelope::new("locked").with_trade("trade"))
        .await
        .unwrap();
    assert!(cant_do_reason(&locked).contains("unknown"));
}

#[tokio::test]
async fn seller_can_release_during_a_dispute() {
    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    let missing = engine
        .handle("seller", Envelope::new(RELEASE).with_trade("trade"))
        .await
        .unwrap();
    assert!(cant_do_reason(&missing).contains("fiat"));
    engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: Some("buyer-invoice".into()),
                    solver_evidence: Vec::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let blocked = engine
        .handle("buyer", Envelope::new(RELEASE).with_trade("trade"))
        .await
        .unwrap();
    assert!(cant_do_reason(&blocked).contains("seller"));
    engine
        .handle("seller", Envelope::new(RELEASE).with_trade("trade"))
        .await
        .unwrap();
    let released = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(released.state, Phase::Releasing.as_str());
    assert_eq!(
        released.dispute_status.as_deref(),
        Some(crate::types::DISPUTE_RELEASED)
    );
    assert_eq!(
        released.resolution.as_deref(),
        Some(crate::types::RESOLUTION_SELLER_RELEASE)
    );
}

#[tokio::test]
async fn a_waiting_fiat_award_closes_only_after_the_payout_starts() {
    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    let taken = take_dispute(&engine).await;
    let challenge = buyer_seal(&taken);
    engine
        .handle(
            "buyer",
            Envelope::new(DISPUTE)
                .with_trade("trade")
                .with_payload(DisputePayload {
                    invoice: None,
                    solver_evidence: vec![sample_solver_evidence()],
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine.db.set_payout("trade", "", None).unwrap();
    let missing = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: None,
                    seal_challenge: Some(challenge.clone()),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cant_do_reason(&missing).contains("payout invoice"));
    let stuck = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(stuck.state, Phase::WaitingFiat.as_str());
    assert_eq!(
        stuck.dispute_status.as_deref(),
        Some(crate::types::DISPUTE_IN_PROGRESS)
    );
    assert!(!stuck.chat_key_shared);
    engine
        .db
        .set_payout("trade", "buyer-invoice", None)
        .unwrap();
    let awarded = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "buyer".into(),
                    invoice: None,
                    seal_challenge: Some(challenge),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replies_contain(&awarded, RELEASING));
    let stored = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(stored.state, Phase::Releasing.as_str());
    assert_eq!(
        stored.dispute_status.as_deref(),
        Some(crate::types::DISPUTE_AWARDED)
    );
    assert_eq!(
        stored.resolution.as_deref(),
        Some(crate::types::RESOLUTION_SOLVER_AWARD)
    );
}

#[tokio::test]
async fn a_late_seller_win_stands_as_fiat_owed() {
    let (engine, _) = fake_engine("Received");
    engine.on_hold_status("trade").await.unwrap();
    engine
        .handle(
            "buyer",
            Envelope::new(FIAT_SENT)
                .with_trade("trade")
                .with_payload(FiatSentPayload {
                    invoice: String::new(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    engine
        .handle("buyer", Envelope::new(DISPUTE).with_trade("trade"))
        .await
        .unwrap();
    take_dispute(&engine).await;
    engine
        .db
        .set_fiat_sent_at(
            "trade",
            unix_now()
                - crate::constant::RELEASE_GRACE_SECS
                - crate::constant::SOLVER_WINDOW_SECS
                - 1,
        )
        .unwrap();
    let late = engine
        .handle(
            "solver",
            Envelope::new(RESOLVE)
                .with_trade("trade")
                .with_payload(ResolvePayload {
                    winner: "seller".into(),
                    invoice: None,
                    seal_challenge: None,
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let record = late.iter().find_map(|item| match item {
        Outbound::TradeRecord(record) => Some(record.outcome.as_str()),
        _ => None,
    });
    assert_eq!(record, Some(crate::types::OUTCOME_FIAT_OWED));
    let stored = engine.db.get_trade("trade").unwrap().unwrap();
    assert_eq!(
        stored.outcome.as_deref(),
        Some(crate::types::OUTCOME_FIAT_OWED)
    );
    assert_ne!(
        stored.outcome.as_deref(),
        Some(crate::types::OUTCOME_BUYER_UNPAID)
    );
    assert_eq!(
        stored.dispute_status.as_deref(),
        Some(crate::types::DISPUTE_FIAT_OWED)
    );
    assert_eq!(
        stored.resolution.as_deref(),
        Some(crate::types::RESOLUTION_FIAT_OWED)
    );
}

#[tokio::test]
#[ignore = "requires multi-fnn e2e (make e2e)"]
async fn lock_poll_and_release_pay_the_buyer_first() {
    let ctx = TestContext::new().await;
    let order_id = open_order(&ctx.engine, "seller").await;
    let (trade_id, hold_invoice, _) = take(&ctx, "buyer", &order_id).await;
    let hash = ctx
        .engine
        .db
        .get_trade(&trade_id)
        .unwrap()
        .unwrap()
        .hold_payment_hash
        .clone()
        .unwrap();

    pay_hold(&ctx, &hold_invoice, &hash).await;
    let info = ctx.fiber.get_invoice(&hash).await.unwrap();
    assert_eq!(info.status, "Received");
    let waiting = ctx.engine.on_hold_status(&trade_id).await.unwrap();
    assert!(replies_contain(&waiting, WAITING_FIAT));

    let payout = ctx
        .require_buyer()
        .new_payout_invoice(
            10_000_000_000,
            "twine buyer",
            crate::constant::MIN_TLC_EXPIRY_LIMIT_MS,
        )
        .await
        .unwrap();
    fiat_sent(&ctx.engine, "buyer", &trade_id, &payout.invoice).await;

    ctx.engine
        .handle("seller", Envelope::new(RELEASE).with_trade(&trade_id))
        .await
        .unwrap();
    let settled = ctx.engine.on_payout_status(&trade_id).await.unwrap();
    assert!(replies_contain(&settled, SETTLED));
    assert_eq!(
        ctx.engine.db.get_trade(&trade_id).unwrap().unwrap().state,
        Phase::Settled.as_str()
    );
    assert!(ctx.engine.db.get_preimage(&hash).unwrap().is_none());
}

#[tokio::test]
#[ignore = "requires multi-fnn e2e (make e2e)"]
async fn reject_cancel_after_hold_received() {
    let ctx = TestContext::new().await;
    let order_id = open_order(&ctx.engine, "seller").await;
    let (trade_id, hold_invoice, _) = take(&ctx, "buyer", &order_id).await;
    let hash = ctx
        .engine
        .db
        .get_trade(&trade_id)
        .unwrap()
        .unwrap()
        .hold_payment_hash
        .unwrap();
    pay_hold(&ctx, &hold_invoice, &hash).await;
    ctx.engine.on_hold_status(&trade_id).await.unwrap();
    let rejected = ctx
        .engine
        .handle("seller", Envelope::new(CANCEL).with_trade(&trade_id))
        .await
        .unwrap();
    assert!(cant_do_reason(&rejected).contains("timelock"));
    assert!(replies_contain(&rejected, CANT_DO));
}

#[tokio::test]
async fn my_trades_returns_only_the_caller() {
    let (engine, _) = fake_engine("Received");
    let mine = engine
        .handle("buyer", Envelope::new(crate::types::MY_TRADES))
        .await
        .unwrap();
    let payload: crate::types::TradesPayload = mine
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { to, envelope }
                if to == "buyer" && envelope.action == crate::types::TRADES =>
            {
                Some(envelope.decode_payload().unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(payload.trades.len(), 1);
    assert_eq!(payload.trades[0].trade_id, "trade");
    assert_eq!(payload.trades[0].buyer_nostr, "buyer");
    assert!(payload.trades[0].lock_by.is_some());
    assert_eq!(payload.trades[0].payment_method, "Bank transfer");
    let stranger = engine
        .handle("stranger", Envelope::new(crate::types::MY_TRADES))
        .await
        .unwrap();
    let empty: crate::types::TradesPayload = stranger
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { to, envelope }
                if to == "stranger" && envelope.action == crate::types::TRADES =>
            {
                Some(envelope.decode_payload().unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert!(empty.trades.is_empty());
    let reserved = engine.db.get_order("order").unwrap().unwrap();
    assert_eq!(reserved.reserved_shannons, 100_000_000);
    assert_eq!(reserved.public().reserved_ckb.as_deref(), Some("1"));
}

#[tokio::test]
async fn my_trades_chunks_large_history_and_omits_terminal_invoices() {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.insert_order(&Order {
        id: "order".into(),
        side: "sell".into(),
        maker_nostr: "seller".into(),
        maker_fiber: "fiber-seller".into(),
        available_shannons: 100_000_000,
        fiat_currency: "USD".into(),
        price_per_ckb: "1000".into(),
        min: "1000".into(),
        max: "10000".into(),
        status: OrderStatus::Open.as_str().into(),
        hold_secs: crate::constant::HOLD_SECS,
        reserved_shannons: 0,
        payment_method: "Bank transfer".into(),
    })
    .unwrap();

    let long_invoice = format!("fibt1{}", "q".repeat(900));
    for i in 0..200 {
        let state = if i == 199 {
            Phase::WaitingFiat.as_str()
        } else {
            Phase::Settled.as_str()
        };
        db.insert_trade(&Trade {
            id: format!("trade-{i:03}"),
            order_id: "order".into(),
            seller_nostr: "seller".into(),
            seller_fiber: "fiber-seller".into(),
            buyer_nostr: "buyer".into(),
            buyer_fiber: "fiber-buyer".into(),
            fiat_amount: "100000".into(),
            shannons: 10_000_000_000,
            state: state.into(),
            hold_payment_hash: Some(format!("0x{i:064x}")),
            hold_invoice: Some(long_invoice.clone()),
            payout_invoice: Some(long_invoice.clone()),
            payout_payment_hash: None,
            hold_received_at: Some(1_700_000_000),
            hold_created_at: Some(1_700_000_000),
            buyer_fiber_addr: None,
            hold_expires_at_ms: None,
            claim_margin_ms: None,
            final_tlc_expiry_delta_ms: None,
            fiat_acknowledged: false,
            fiat_opened: true,
            fiat_sent_at: None,
            chat_key_shared: false,
            release_prompted: false,
            outcome: None,
            dispute_status: None,
            dispute_by: None,
            resolution: None,
            seal_challenge: None,
            coordinator: 0,
        })
        .unwrap();
    }

    let fiber = Arc::new(FakeFiber::new("Received", 10_000_000_000));
    let engine = Engine::new(db, fiber);
    let replies = engine
        .handle("buyer", Envelope::new(crate::types::MY_TRADES))
        .await
        .unwrap();
    assert!(replies.len() >= 2, "expected multiple TRADES chunks");

    let mut seen_ids = Vec::new();
    for item in replies {
        let Outbound::Reply { to, envelope } = item else {
            panic!("expected reply");
        };
        assert_eq!(to, "buyer");
        assert_eq!(envelope.action, crate::types::TRADES);
        let serialized = serde_json::to_vec(&envelope).unwrap();
        assert!(
            serialized.len() <= 48_000,
            "chunk exceeded NIP-44 safe limit: {}",
            serialized.len()
        );
        let payload: crate::types::TradesPayload = envelope.decode_payload().unwrap();
        for snap in payload.trades {
            if snap.trade_id == "trade-199" {
                assert!(snap.hold_invoice.is_some());
                assert!(snap.payout_invoice.is_some());
            } else {
                assert!(snap.hold_invoice.is_none());
                assert!(snap.payout_invoice.is_none());
            }
            seen_ids.push(snap.trade_id);
        }
    }
    assert_eq!(seen_ids[0], "trade-199");
    assert_eq!(seen_ids.len(), 200);
}

#[tokio::test]
async fn new_order_normalizes_fiat_currency_and_amounts() {
    let db = Arc::new(Db::open_in_memory().unwrap());
    let fiber = Arc::new(FakeFiber::new("Open", 10_000_000_000));
    let engine = Engine::new(db.clone(), fiber);
    let out = engine
        .handle(
            "seller",
            Envelope::new(NEW_ORDER)
                .with_payload(NewOrderPayload {
                    side: "sell".into(),
                    available_ckb: " 100 ".into(),
                    fiat_currency: " usd ".into(),
                    price_per_ckb: " 1000 ".into(),
                    min: " 100000 ".into(),
                    max: " 100000 ".into(),
                    payment_method: "Bank transfer".into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let Outbound::PublicOrder(order) = &out[0] else {
        panic!("expected public order");
    };
    assert_eq!(order.fiat_currency, "USD");
    assert_eq!(order.price_per_ckb, "1000");
    assert_eq!(order.min, "100000");
    assert_eq!(order.max, "100000");
}

#[tokio::test]
async fn bind_buyer_hold_cancels_invoice_when_db_bind_fails() {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.insert_order(&Order {
        id: "order".into(),
        side: "sell".into(),
        maker_nostr: "seller".into(),
        maker_fiber: String::new(),
        available_shannons: 10_000_000_000,
        fiat_currency: "USD".into(),
        price_per_ckb: "1000".into(),
        min: "100000".into(),
        max: "100000".into(),
        status: OrderStatus::Open.as_str().into(),
        hold_secs: crate::constant::HOLD_SECS,
        reserved_shannons: 0,
        payment_method: "Bank transfer".into(),
    })
    .unwrap();
    let trade = Trade {
        id: "trade-missing".into(),
        order_id: "order".into(),
        seller_nostr: "seller".into(),
        seller_fiber: String::new(),
        buyer_nostr: "buyer".into(),
        buyer_fiber: String::new(),
        fiat_amount: "100000".into(),
        shannons: 10_000_000_000,
        state: Phase::WaitingInvoice.as_str().into(),
        hold_payment_hash: None,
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
    };
    let fiber = Arc::new(FakeFiber::new("Open", 10_000_000_000));
    let engine = Engine::new(db, fiber.clone());
    // Trade row was not inserted in DB, so bind_hold_and_payout fails after new_hold_invoice.
    let err = engine
        .bind_buyer_hold(&trade, "fibt10000000000payout")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no longer waiting"));
    assert_eq!(
        fiber.cancelled_hashes.lock().unwrap().as_slice(),
        &["hash".to_string()]
    );
}

#[tokio::test]
async fn concurrent_hold_and_payout_status_settles_once() {
    let (engine, fiber) = fake_engine("Received");
    engine
        .db
        .set_payout("trade", "fibt1payout", Some("hash"))
        .unwrap();
    engine
        .db
        .set_trade_state("trade", Phase::Releasing.as_str())
        .unwrap();
    *fiber.payment_status.lock().unwrap() = "Success".into();
    *fiber.payment_preimage.lock().unwrap() = Some("0xpreimage".into());

    let (hold_res, payout_res) = tokio::join!(
        engine.on_hold_status("trade"),
        engine.on_payout_status("trade")
    );
    let mut all_outbound = hold_res.unwrap();
    all_outbound.extend(payout_res.unwrap());

    let settled_count = all_outbound
        .iter()
        .filter(
            |item| matches!(item, Outbound::Reply { envelope, .. } if envelope.action == SETTLED),
        )
        .count();
    let record_count = all_outbound
        .iter()
        .filter(|item| matches!(item, Outbound::TradeRecord(_)))
        .count();
    assert_eq!(settled_count, 2); // 1 for seller, 1 for buyer (no duplicate!)
    assert_eq!(record_count, 1);
    assert_eq!(
        engine.db.get_trade("trade").unwrap().unwrap().state,
        Phase::Settled.as_str()
    );
}
