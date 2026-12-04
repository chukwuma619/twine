//! Loopback invoice listener for the website.
//!
//! The browser never calls this. The website server does, with
//! `Authorization: Bearer <TWINE_DONATE_TOKEN>`. Fiber's biscuit stays in the
//! daemon. Only hashes this process created can be read back. An unpaid invoice
//! is deleted once Fiber says it expired or was cancelled. A paid one stays.

use crate::constant::{
    DONATION_CREATES_PER_MINUTE, DONATION_DESCRIPTION, INVOICE_EXPIRY_SECS, MIN_TLC_EXPIRY_LIMIT_MS,
};
use crate::db::{Db, Donation};
use crate::fiber::{HttpFiber, InvoiceCreated, InvoiceInfo, InvoiceRpc};
use crate::types::InvoiceStatus;
use crate::util::{parse_donation_ckb, shannons_to_ckb_string, unix_now};
use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};

const BODY_LIMIT: usize = 512;
const INVOICE_LIMIT: usize = 4_096;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const DAY_SECS: u64 = 24 * 60 * 60;
const NOON_SECS: u64 = 12 * 60 * 60;
/// One noon pass. A larger backlog waits for the next day.
const SWEEP_LIMIT: usize = 200;

#[async_trait]
trait DonationNode: Send + Sync {
    async fn create_donation_invoice(&self, shannons: u128) -> Result<InvoiceCreated>;
    async fn donation_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo>;
    async fn cancel_donation_invoice(&self, payment_hash: &str) -> Result<()>;
}

#[async_trait]
impl DonationNode for HttpFiber {
    async fn create_donation_invoice(&self, shannons: u128) -> Result<InvoiceCreated> {
        self.new_donation_invoice(
            shannons,
            DONATION_DESCRIPTION,
            MIN_TLC_EXPIRY_LIMIT_MS,
            INVOICE_EXPIRY_SECS,
        )
        .await
    }

    async fn donation_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo> {
        self.get_invoice(payment_hash).await
    }

    async fn cancel_donation_invoice(&self, payment_hash: &str) -> Result<()> {
        self.cancel_invoice(payment_hash).await.map(|_| ())
    }
}

struct AppState<N> {
    node: N,
    db: Arc<Db>,
    token: String,
    currency: String,
    recent: Mutex<VecDeque<Instant>>,
}

pub async fn bind(addr: SocketAddr) -> Result<TcpListener> {
    if !addr.ip().is_loopback() {
        anyhow::bail!("donation listener must be loopback, got {addr}");
    }
    TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind donation listener on {addr}"))
}

pub async fn serve(
    listener: TcpListener,
    token: String,
    currency: String,
    db: Arc<Db>,
    fiber: Arc<HttpFiber>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    serve_with(
        listener,
        token,
        currency,
        db,
        fiber.as_ref().clone(),
        shutdown,
    )
    .await
}

async fn serve_with<N>(
    listener: TcpListener,
    token: String,
    currency: String,
    db: Arc<Db>,
    node: N,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()>
where
    N: DonationNode + 'static,
{
    let state = Arc::new(AppState {
        node,
        db,
        token,
        currency,
        recent: Mutex::new(VecDeque::new()),
    });
    let app = Router::new()
        .route("/donate", post(create_donation::<N>))
        .route("/donate/{payment_hash}", get(donation_status::<N>))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(Arc::clone(&state));
    let sweep_state = Arc::clone(&state);
    let mut sweep_shutdown = shutdown.clone();
    tokio::spawn(async move {
        loop {
            let wait = Duration::from_secs(seconds_until_utc_noon(unix_now() as u64).max(1));
            tokio::select! {
                _ = tokio::time::sleep(wait) => forget_unpaid(&sweep_state).await,
                changed = sweep_shutdown.changed() => {
                    if changed.is_err() || *sweep_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.wait_for(|stop| *stop).await;
        })
        .await
        .context("donation listener")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    amount_ckb: String,
}

async fn create_donation<N: DonationNode>(
    State(state): State<Arc<AppState<N>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.token) {
        return reject(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if !json_content(&headers) {
        return reject(StatusCode::BAD_REQUEST, "enter an amount in CKB");
    }
    let Ok(parsed) = serde_json::from_slice::<CreateBody>(&body) else {
        return reject(StatusCode::BAD_REQUEST, "enter an amount in CKB");
    };
    let Ok(shannons) = parse_donation_ckb(&parsed.amount_ckb) else {
        return reject(StatusCode::BAD_REQUEST, "at least 1000 CKB");
    };
    if !take_slot(&state.recent) {
        return reject(StatusCode::TOO_MANY_REQUESTS, "slow down");
    }
    let created = match state.node.create_donation_invoice(shannons).await {
        Ok(created) => created,
        Err(error) => {
            warn!(%error, "donation invoice failed");
            return reject(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
        }
    };
    if !payment_hash_ok(&created.payment_hash)
        || created.invoice.is_empty()
        || created.invoice.len() > INVOICE_LIMIT
        || created.invoice.chars().any(char::is_control)
    {
        warn!(
            payment_hash = %created.payment_hash,
            "donation invoice from Fiber was refused"
        );
        let _ = state
            .node
            .cancel_donation_invoice(&created.payment_hash)
            .await;
        return reject(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    let now = unix_now();
    let row = Donation {
        payment_hash: created.payment_hash.clone(),
        invoice: created.invoice.clone(),
        shannons,
        created_at: now,
        expires_at: now.saturating_add(INVOICE_EXPIRY_SECS as i64),
    };
    if let Err(error) = state.db.insert_donation(&row) {
        let stored = state
            .db
            .get_donation(&row.payment_hash)
            .ok()
            .flatten()
            .is_some();
        if !stored
            && let Err(cancel_error) = state.node.cancel_donation_invoice(&row.payment_hash).await
        {
            warn!(
                %cancel_error,
                payment_hash = %row.payment_hash,
                "failed to cancel an unstored donation invoice"
            );
        }
        warn!(%error, "failed to store donation invoice");
        return reject(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    info!(
        payment_hash = %row.payment_hash,
        amount_ckb = %shannons_to_ckb_string(shannons),
        "donation invoice"
    );
    json_ok(invoice_body(&state.currency, &row))
}

async fn donation_status<N: DonationNode>(
    State(state): State<Arc<AppState<N>>>,
    headers: HeaderMap,
    Path(payment_hash): Path<String>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return reject(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if !payment_hash_ok(&payment_hash) {
        return reject(StatusCode::NOT_FOUND, "not found");
    }
    let Some(row) = (match state.db.get_donation(&payment_hash) {
        Ok(row) => row,
        Err(error) => {
            warn!(%error, "failed to read donation");
            return reject(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
        }
    }) else {
        return reject(StatusCode::NOT_FOUND, "not found");
    };
    let info = match state.node.donation_invoice(&row.payment_hash).await {
        Ok(info) => info,
        Err(error) => {
            warn!(%error, "donation status failed");
            return reject(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
        }
    };
    if !same_hash(&info.payment_hash, &row.payment_hash) {
        warn!(
            stored = %row.payment_hash,
            got = %info.payment_hash,
            "donation status hash did not match"
        );
        return reject(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    settle(&state.db, &row.payment_hash, &info.status);
    let mut body = invoice_body(&state.currency, &row);
    body["status"] = json!(donor_status(&info.status, row.expires_at, unix_now()));
    json_ok(body)
}

fn invoice_body(currency: &str, row: &Donation) -> Value {
    json!({
        "invoice": row.invoice,
        "payment_hash": row.payment_hash,
        "amount_ckb": shannons_to_ckb_string(row.shannons),
        "expires_at": row.expires_at,
        "currency": currency,
    })
}

enum DonationFate {
    Paid,
    Drop,
    Keep,
}

fn donation_fate(status: &str) -> DonationFate {
    match InvoiceStatus::parse(status) {
        Some(InvoiceStatus::Paid | InvoiceStatus::Received) => DonationFate::Paid,
        Some(InvoiceStatus::Expired | InvoiceStatus::Cancelled) => DonationFate::Drop,
        Some(InvoiceStatus::Open) | None => DonationFate::Keep,
    }
}

fn settle(db: &Db, payment_hash: &str, fiber_status: &str) {
    match donation_fate(fiber_status) {
        DonationFate::Paid => note_paid(db, payment_hash),
        DonationFate::Drop => {
            if let Err(error) = db.delete_unpaid_donation(payment_hash) {
                warn!(%error, payment_hash, "failed to delete an expired donation");
            }
        }
        DonationFate::Keep => {}
    }
}

fn note_paid(db: &Db, payment_hash: &str) {
    match db.mark_donation_paid(payment_hash, unix_now()) {
        Ok(false) => {}
        Ok(true) => match db.donated_shannons() {
            Ok(total) => info!(
                payment_hash,
                total_ckb = %shannons_to_ckb_string(total),
                "donation paid"
            ),
            Err(error) => {
                warn!(%error, payment_hash, "donation paid but the total could not be read");
            }
        },
        Err(error) => warn!(%error, payment_hash, "failed to record a paid donation"),
    }
}

async fn forget_unpaid<N: DonationNode>(state: &AppState<N>) {
    let hashes = match state.db.expired_unpaid(unix_now(), SWEEP_LIMIT) {
        Ok(hashes) => hashes,
        Err(error) => {
            warn!(%error, "failed to list expired donations");
            return;
        }
    };
    for hash in hashes {
        let info = match state.node.donation_invoice(&hash).await {
            Ok(info) => info,
            Err(error) => {
                warn!(%error, payment_hash = %hash, "expired donation left in place");
                continue;
            }
        };
        if !same_hash(&info.payment_hash, &hash) {
            warn!(
                stored = %hash,
                got = %info.payment_hash,
                "expired donation hash did not match"
            );
            continue;
        }
        settle(&state.db, &hash, &info.status);
    }
}

/// Seconds until the next 12:00 UTC. Exactly noon waits until the next day.
fn seconds_until_utc_noon(now_secs: u64) -> u64 {
    let since_midnight = now_secs % DAY_SECS;
    if since_midnight < NOON_SECS {
        NOON_SECS - since_midnight
    } else {
        DAY_SECS - since_midnight + NOON_SECS
    }
}

fn donor_status(fiber_status: &str, expires_at: i64, now: i64) -> &'static str {
    let status = match InvoiceStatus::parse(fiber_status) {
        Some(InvoiceStatus::Open) => "open",
        // A normal invoice settles itself. Received means the payment has arrived.
        Some(InvoiceStatus::Paid | InvoiceStatus::Received) => "paid",
        Some(InvoiceStatus::Expired) => "expired",
        Some(InvoiceStatus::Cancelled) => "cancelled",
        None => "pending",
    };
    if status == "open" && now >= expires_at {
        "expired"
    } else {
        status
    }
}

fn take_slot(recent: &Mutex<VecDeque<Instant>>) -> bool {
    let mut recent = recent.lock().expect("donation rate");
    let now = Instant::now();
    while recent
        .front()
        .is_some_and(|at| now.saturating_duration_since(*at) >= RATE_WINDOW)
    {
        recent.pop_front();
    }
    if recent.len() >= DONATION_CREATES_PER_MINUTE {
        return false;
    }
    recent.push_back(now);
    true
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    tokens_match(provided, token)
}

fn tokens_match(provided: &str, expected: &str) -> bool {
    let provided = provided.as_bytes();
    let expected = expected.as_bytes();
    let mut diff = provided.len() ^ expected.len();
    for (index, byte) in expected.iter().enumerate() {
        diff |= usize::from(provided.get(index).copied().unwrap_or(0) ^ byte);
    }
    diff == 0
}

fn json_content(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        })
}

fn payment_hash_ok(value: &str) -> bool {
    let hex = value.strip_prefix("0x").unwrap_or(value);
    hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn same_hash(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn json_ok(body: Value) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}

fn reject(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "error": message })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::atomic::{AtomicU64, Ordering};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[derive(Clone)]
    struct FakeNode {
        status: Arc<Mutex<String>>,
        creates: Arc<AtomicU64>,
        fixed_hash: Option<String>,
        cancels: Arc<Mutex<Vec<String>>>,
    }

    impl FakeNode {
        fn open() -> Self {
            Self {
                status: Arc::new(Mutex::new("Open".into())),
                creates: Arc::new(AtomicU64::new(0)),
                fixed_hash: None,
                cancels: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl DonationNode for FakeNode {
        async fn create_donation_invoice(&self, _shannons: u128) -> Result<InvoiceCreated> {
            let n = self.creates.fetch_add(1, Ordering::SeqCst) + 1;
            let payment_hash = self
                .fixed_hash
                .clone()
                .unwrap_or_else(|| format!("0x{n:064x}"));
            Ok(InvoiceCreated {
                invoice: format!("fibt1{n}"),
                payment_hash,
            })
        }

        async fn donation_invoice(&self, payment_hash: &str) -> Result<InvoiceInfo> {
            Ok(InvoiceInfo {
                invoice: "fibt1".into(),
                payment_hash: payment_hash.to_string(),
                status: self.status.lock().expect("status").clone(),
            })
        }

        async fn cancel_donation_invoice(&self, payment_hash: &str) -> Result<()> {
            self.cancels
                .lock()
                .expect("cancels")
                .push(payment_hash.to_string());
            Ok(())
        }
    }

    struct Running {
        base: String,
        node: FakeNode,
        _shutdown: watch::Sender<bool>,
    }

    async fn start(node: FakeNode) -> Running {
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let db = Arc::new(Db::open_in_memory().unwrap());
        let served = node.clone();
        tokio::spawn(async move {
            serve_with(
                listener,
                TOKEN.into(),
                "Fibt".into(),
                db,
                served,
                shutdown_rx,
            )
            .await
            .unwrap();
        });
        Running {
            base: format!("http://{addr}"),
            node,
            _shutdown: shutdown_tx,
        }
    }

    fn http() -> reqwest::Client {
        reqwest::Client::new()
    }

    async fn post_amount(base: &str, token: Option<&str>, body: &str) -> reqwest::Response {
        send_when_up(|| {
            let mut request = http().post(format!("{base}/donate")).body(body.to_string());
            request = request.header(header::CONTENT_TYPE, "application/json");
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            request
        })
        .await
    }

    async fn send_when_up(build: impl Fn() -> reqwest::RequestBuilder) -> reqwest::Response {
        let mut last = None;
        for _ in 0..30 {
            match build().send().await {
                Ok(response) => return response,
                Err(error) => {
                    last = Some(error);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
        panic!("donation listener did not accept a connection: {last:?}");
    }

    #[tokio::test]
    async fn a_donation_invoice_can_be_read_back_only_by_the_token() {
        let running = start(FakeNode::open()).await;
        let missing = post_amount(&running.base, None, r#"{"amount_ckb":"100"}"#).await;
        assert_eq!(missing.status(), 401);

        let wrong = post_amount(
            &running.base,
            Some("not-the-token"),
            r#"{"amount_ckb":"100"}"#,
        )
        .await;
        assert_eq!(wrong.status(), 401);

        let bad = post_amount(&running.base, Some(TOKEN), r#"{"amount_ckb":"0"}"#).await;
        assert_eq!(bad.status(), 400);

        let extra = post_amount(
            &running.base,
            Some(TOKEN),
            r#"{"amount_ckb":"100","note":"hi"}"#,
        )
        .await;
        assert_eq!(extra.status(), 400);

        let created = post_amount(&running.base, Some(TOKEN), r#"{"amount_ckb":"1000"}"#).await;
        assert_eq!(created.status(), 200);
        let body: Value = created.json().await.unwrap();
        assert_eq!(body["amount_ckb"], "1000");
        assert_eq!(body["currency"], "Fibt");
        assert!(body["invoice"].as_str().unwrap().starts_with("fibt1"));
        let hash = body["payment_hash"].as_str().unwrap();

        let status = http()
            .get(format!("{}/donate/{hash}", running.base))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(status.status(), 200);
        let status: Value = status.json().await.unwrap();
        assert_eq!(status["status"], "open");

        let unknown = http()
            .get(format!("{}/donate/0x{}", running.base, "ab".repeat(32)))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), 404);

        *running.node.status.lock().unwrap() = "Paid".into();
        let paid = http()
            .get(format!("{}/donate/{hash}", running.base))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .send()
            .await
            .unwrap();
        let paid: Value = paid.json().await.unwrap();
        assert_eq!(paid["status"], "paid");
    }

    #[tokio::test]
    async fn the_create_limit_stops_before_fiber_and_a_duplicate_is_not_cancelled() {
        let mut node = FakeNode::open();
        node.fixed_hash = Some(format!("0x{}", "cd".repeat(32)));
        let running = start(node).await;

        let first = post_amount(&running.base, Some(TOKEN), r#"{"amount_ckb":"1000"}"#).await;
        assert_eq!(first.status(), 200);
        let second = post_amount(&running.base, Some(TOKEN), r#"{"amount_ckb":"1000"}"#).await;
        assert_eq!(second.status(), 503);
        assert!(running.node.cancels.lock().unwrap().is_empty());

        let open = start(FakeNode::open()).await;
        for _ in 0..DONATION_CREATES_PER_MINUTE {
            let response = post_amount(&open.base, Some(TOKEN), r#"{"amount_ckb":"2000"}"#).await;
            assert_eq!(response.status(), 200);
        }
        let limited = post_amount(&open.base, Some(TOKEN), r#"{"amount_ckb":"2000"}"#).await;
        assert_eq!(limited.status(), 429);
        assert_eq!(
            open.node.creates.load(Ordering::SeqCst),
            DONATION_CREATES_PER_MINUTE as u64
        );
    }

    #[test]
    fn an_expired_invoice_is_dropped_and_a_paid_one_is_kept() {
        assert!(matches!(donation_fate("Paid"), DonationFate::Paid));
        assert!(matches!(donation_fate("Received"), DonationFate::Paid));
        assert!(matches!(donation_fate("Expired"), DonationFate::Drop));
        assert!(matches!(donation_fate("Cancelled"), DonationFate::Drop));
        assert!(matches!(donation_fate("Open"), DonationFate::Keep));
        assert!(matches!(donation_fate("nope"), DonationFate::Keep));
    }

    #[test]
    fn expired_donations_are_cleared_at_utc_noon() {
        assert_eq!(seconds_until_utc_noon(0), NOON_SECS);
        assert_eq!(seconds_until_utc_noon(NOON_SECS - 1), 1);
        assert_eq!(seconds_until_utc_noon(NOON_SECS), DAY_SECS);
        assert_eq!(seconds_until_utc_noon(NOON_SECS + 1), DAY_SECS - 1);
    }

    #[test]
    fn donor_status_treats_an_arrived_payment_as_paid() {
        assert_eq!(donor_status("Open", 100, 50), "open");
        assert_eq!(donor_status("Open", 100, 100), "expired");
        assert_eq!(donor_status("Paid", 100, 150), "paid");
        assert_eq!(donor_status("Received", 100, 50), "paid");
        assert_eq!(donor_status("Cancelled", 100, 50), "cancelled");
        assert_eq!(donor_status("nope", 100, 50), "pending");
    }
}
