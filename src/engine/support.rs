//! Live Fiber helpers for the engine tests.

use crate::db::Db;
use crate::engine::Engine;
use crate::env::invoice_currency;
use crate::fiber::{HttpFiber, InvoiceInfo, InvoiceRpc, NodeRpc, PaymentRpc};
use crate::types::{
    CANT_DO, Envelope, FIAT_SENT, FiatSentPayload, NEW_ORDER, NewOrderPayload, Outbound,
    PAY_INVOICE, PayInvoicePayload, TAKE, TakePayload,
};
use std::env;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_RPC: &str = "http://127.0.0.1:8229";

pub struct FiberNode {
    pub rpc: Arc<HttpFiber>,
}

impl FiberNode {
    pub fn from_env() -> Self {
        let url = env::var("TWINE_RPC").unwrap_or_else(|_| DEFAULT_RPC.to_string());
        Self {
            rpc: Arc::new(http_fiber_from_env(&url, "TWINE_RPC_TOKEN")),
        }
    }

    pub async fn require_ready(&self) {
        self.rpc
            .node_pubkey()
            .await
            .expect("Fiber RPC is not reachable; run make e2e-up");
    }
}

fn network_currency() -> &'static str {
    let network = env::var("FIBER_NETWORK").unwrap_or_else(|_| "testnet".to_string());
    invoice_currency(network.trim()).expect("FIBER_NETWORK")
}

fn http_fiber_from_env(url: &str, token_var: &str) -> HttpFiber {
    let currency = network_currency();
    let token = env::var(token_var).unwrap_or_else(|_| {
        env::var("TWINE_RPC_TOKEN").unwrap_or_else(|_| "test-token".to_string())
    });
    HttpFiber::new(url, currency, token).expect(token_var)
}

fn optional_peer(url_var: &str, token_var: &str) -> Option<Arc<HttpFiber>> {
    let url = env::var(url_var).ok()?.trim().to_string();
    if url.is_empty() {
        return None;
    }
    Some(Arc::new(http_fiber_from_env(&url, token_var)))
}

pub struct TestContext {
    pub engine: Engine<HttpFiber>,
    pub fiber: Arc<HttpFiber>,
    pub seller: Option<Arc<HttpFiber>>,
    pub buyer: Option<Arc<HttpFiber>>,
}

impl TestContext {
    pub async fn new() -> Self {
        let node = FiberNode::from_env();
        node.require_ready().await;
        let seller = optional_peer("TWINE_E2E_SELLER_RPC", "TWINE_E2E_SELLER_TOKEN");
        let buyer = optional_peer("TWINE_E2E_BUYER_RPC", "TWINE_E2E_BUYER_TOKEN");
        if let Some(seller) = seller.as_ref() {
            seller
                .node_pubkey()
                .await
                .expect("TWINE_E2E_SELLER_RPC is not reachable");
        }
        if let Some(buyer) = buyer.as_ref() {
            buyer
                .node_pubkey()
                .await
                .expect("TWINE_E2E_BUYER_RPC is not reachable");
        }
        let db = Arc::new(Db::open_in_memory().expect("sqlite"));
        Self {
            engine: Engine::new(db, node.rpc.clone()),
            fiber: node.rpc,
            seller,
            buyer,
        }
    }

    pub fn require_seller(&self) -> &HttpFiber {
        self.seller
            .as_deref()
            .expect("TWINE_E2E_SELLER_RPC; run make e2e")
    }

    pub fn require_buyer(&self) -> &HttpFiber {
        self.buyer
            .as_deref()
            .expect("TWINE_E2E_BUYER_RPC; run make e2e")
    }
}

pub async fn open_order(engine: &Engine<HttpFiber>, seller: &str) -> String {
    let outbound = engine
        .handle(
            seller,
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
    match &outbound[0] {
        Outbound::PublicOrder(order) => order.order_id.clone(),
        _ => panic!("expected public order"),
    }
}

pub async fn take(ctx: &TestContext, buyer: &str, order_id: &str) -> (String, String, String) {
    let payout_node = ctx.buyer.as_ref().unwrap_or(&ctx.fiber);
    let payout = payout_node
        .new_payout_invoice(
            crate::constant::MIN_TRADE_SHANNONS,
            "twine payout",
            crate::constant::MIN_TLC_EXPIRY_LIMIT_MS,
        )
        .await
        .unwrap();
    let outbound = ctx
        .engine
        .handle(
            buyer,
            Envelope::new(TAKE)
                .with_payload(TakePayload {
                    order_id: order_id.into(),
                    fiat_amount: "100000".into(),
                    invoice: Some(payout.invoice),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let pay = outbound
        .iter()
        .find_map(|item| match item {
            Outbound::Reply { envelope, .. } if envelope.action == PAY_INVOICE => Some(envelope),
            _ => None,
        })
        .expect("pay-invoice reply");
    let payload: PayInvoicePayload = pay.decode_payload().unwrap();
    (
        pay.trade_id.clone().unwrap(),
        payload.invoice,
        payload.amount_shannons,
    )
}

pub async fn pay_hold(ctx: &TestContext, hold_invoice: &str, payment_hash: &str) {
    ctx.require_seller()
        .send_payment(hold_invoice, crate::constant::MAX_TLC_EXPIRY_LIMIT_MS)
        .await
        .expect("pay hold");
    wait_invoice_status(
        &ctx.fiber,
        payment_hash,
        "Received",
        Duration::from_secs(120),
    )
    .await;
}

pub async fn fiat_sent(engine: &Engine<HttpFiber>, buyer: &str, trade_id: &str, invoice: &str) {
    engine
        .handle(
            buyer,
            Envelope::new(FIAT_SENT)
                .with_trade(trade_id)
                .with_payload(FiatSentPayload {
                    invoice: invoice.into(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
}

pub fn replies_contain(out: &[Outbound], action: &str) -> bool {
    out.iter().any(|item| match item {
        Outbound::Reply { envelope, .. } => envelope.action == action,
        _ => false,
    })
}

pub fn outbound_replies(out: &[Outbound]) -> Vec<Envelope> {
    out.iter()
        .filter_map(|item| match item {
            Outbound::Reply { envelope, .. } => Some(envelope.clone()),
            _ => None,
        })
        .collect()
}

pub fn cant_do_reason(out: &[Outbound]) -> String {
    out.iter()
        .find_map(|item| match item {
            Outbound::Reply { envelope, .. } if envelope.action == CANT_DO => {
                let payload: crate::types::CantDoPayload = envelope.decode_payload().ok()?;
                Some(payload.reason)
            }
            _ => None,
        })
        .unwrap_or_default()
}

pub async fn wait_invoice_status(
    fiber: &HttpFiber,
    payment_hash: &str,
    wanted: &str,
    timeout: Duration,
) -> InvoiceInfo {
    let start = tokio::time::Instant::now();
    loop {
        let info = fiber.get_invoice(payment_hash).await.expect("get_invoice");
        if info.status == wanted {
            return info;
        }
        if start.elapsed() > timeout {
            panic!(
                "invoice {payment_hash} stayed {} after {timeout:?}",
                info.status
            );
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}
