//! Recorded `fnn` 0.10.1 JSON-RPC bodies, served on a loopback socket.
//! `HttpFiber` is the parser under test. No Fiber node is started.

use super::{HashAlgorithm, HttpFiber, InvoiceRpc, NodeRpc, PaymentRpc, route_not_ready};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const PAYMENT_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
const PREIMAGE: &str = "0x2222222222222222222222222222222222222222222222222222222222222222";
const PUBKEY: &str = "02abababababababababababababababababababababababababababababababab";
const TOKEN: &str = "fixture-token";

struct SeenRpc {
    authorization: String,
    body: Value,
}

struct Fixture {
    url: String,
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    seen: Arc<Mutex<Vec<SeenRpc>>>,
}

impl Fixture {
    fn serve(reply: impl Fn(&Value) -> Value + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
        let addr = listener.local_addr().expect("fixture address");
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = Arc::clone(&stop);
        let seen_thread = Arc::clone(&seen);
        let join = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("read timeout");
                let Ok((headers, body)) = read_http(&mut stream) else {
                    continue;
                };
                let request: Value = serde_json::from_slice(&body).expect("json-rpc request");
                let authorization = header_value(&headers, "authorization")
                    .unwrap_or_default()
                    .to_string();
                seen_thread.lock().expect("seen").push(SeenRpc {
                    authorization,
                    body: request.clone(),
                });
                let response = serde_json::to_vec(&reply(&request)).expect("json-rpc response");
                let packet = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.len()
                );
                let mut bytes = packet.into_bytes();
                bytes.extend_from_slice(&response);
                let _ = stream.write_all(&bytes);
            }
        });
        Self {
            url: format!("http://{addr}"),
            addr,
            stop,
            join: Some(join),
            seen,
        }
    }

    fn fiber(&self) -> HttpFiber {
        HttpFiber::new(&self.url, "Fibt", TOKEN).expect("fixture client")
    }

    fn seen(&self) -> Vec<SeenRpc> {
        self.seen.lock().expect("seen").drain(..).collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(2));
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read_http(stream: &mut TcpStream) -> std::io::Result<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let read = stream.read(&mut tmp)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "client closed before headers",
            ));
        }
        buf.extend_from_slice(&tmp[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let length: usize = header_value(&headers, "content-length")
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut tmp)?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..read]);
    }
    body.truncate(length);
    Ok((headers, body))
}

fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn rpc_ok(result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": result,
    })
}

fn invoice_object() -> Value {
    json!({
        "currency": "Fibt",
        "amount": "0x5f5e100",
        "signature": null,
        "data": {
            "timestamp": "0x5",
            "payment_hash": PAYMENT_HASH,
            "attrs": [
                { "description": "twine hold" },
                { "hash_algorithm": "ckb_hash" },
                { "final_htlc_minimum_expiry_delta": "0x36ee80" }
            ]
        }
    })
}

fn dispatch(request: &Value) -> Value {
    let method = request["method"].as_str().unwrap_or("");
    let params = &request["params"];
    match method {
        "new_invoice" => rpc_ok(json!({
            "invoice_address": "fibt1qqhold",
            "invoice": invoice_object(),
        })),
        "get_invoice" => rpc_ok(json!({
            "invoice_address": "fibt1qqhold",
            "invoice": invoice_object(),
            "status": "Received",
        })),
        "send_payment" => {
            let dry_run = params
                .get(0)
                .and_then(|param| param.get("dry_run"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if dry_run {
                rpc_ok(payment_result("Created", None))
            } else {
                rpc_ok(payment_result("Success", Some(PREIMAGE)))
            }
        }
        "parse_invoice" => rpc_ok(json!({
            "invoice": invoice_object(),
        })),
        "node_info" => rpc_ok(json!({
            "version": "0.10.1",
            "commit_hash": "fixture",
            "pubkey": PUBKEY,
            "addresses": [
                "/ip4/0.0.0.0/tcp/8228",
                "/ip4/127.0.0.1/tcp/8228",
                "/ip4/203.0.113.10/tcp/8228/p2p/QmHub"
            ],
            "channel_count": "0x1",
            "peers_count": "0x2"
        })),
        other => panic!("unexpected method {other}"),
    }
}

fn payment_result(status: &str, preimage: Option<&str>) -> Value {
    json!({
        "payment_hash": PAYMENT_HASH,
        "payment_preimage": preimage,
        "status": status,
        "created_at": "0x1",
        "last_updated_at": "0x1",
        "failed_error": null,
        "fee": "0x0",
        "custom_records": null
    })
}

fn assert_envelope(seen: &SeenRpc, method: &str) {
    assert_eq!(seen.authorization, format!("Bearer {TOKEN}"));
    assert_eq!(seen.body["jsonrpc"], "2.0");
    assert_eq!(seen.body["method"], method);
    assert!(seen.body["params"].is_array());
}

#[tokio::test]
async fn recorded_fnn_replies_drive_the_http_client() {
    let fixture = Fixture::serve(dispatch);
    let fiber = fixture.fiber();

    let created = fiber
        .new_hold_invoice(
            100_000_000,
            PAYMENT_HASH,
            HashAlgorithm::CkbHash,
            "twine hold",
            3_600_000,
            3_600,
        )
        .await
        .unwrap();
    assert_eq!(created.invoice, "fibt1qqhold");
    assert_eq!(created.payment_hash, PAYMENT_HASH);

    let invoice = fiber.get_invoice(PAYMENT_HASH).await.unwrap();
    assert_eq!(invoice.status, "Received");
    assert_eq!(invoice.payment_hash, PAYMENT_HASH);
    assert_eq!(invoice.invoice, "fibt1qqhold");

    let probe = fiber.probe_payment("fibt1qqbuyer", 60_000).await.unwrap();
    assert_eq!(probe.status, "Created");
    assert_eq!(probe.payment_hash, PAYMENT_HASH);
    assert!(probe.preimage.is_none());

    let paid = fiber.send_payment("fibt1qqbuyer", 60_000).await.unwrap();
    assert_eq!(paid.status, "Success");
    assert_eq!(paid.preimage.as_deref(), Some(PREIMAGE));

    let info = fiber.node_info().await.unwrap();
    assert_eq!(info.pubkey, PUBKEY);
    assert_eq!(info.addresses, vec!["/ip4/203.0.113.10/tcp/8228/p2p/QmHub"]);

    let seen = fixture.seen();
    assert_eq!(seen.len(), 7);
    assert_envelope(&seen[0], "new_invoice");
    let hold = &seen[0].body["params"][0];
    assert_eq!(hold["amount"], "0x5f5e100");
    assert_eq!(hold["currency"], "Fibt");
    assert_eq!(hold["payment_hash"], PAYMENT_HASH);
    assert_eq!(hold["hash_algorithm"], "ckb_hash");
    assert_eq!(hold["final_expiry_delta"], "0x36ee80");
    assert_eq!(hold["expiry"], "0xe10");
    assert_eq!(hold["description"], "twine hold");

    assert_envelope(&seen[1], "get_invoice");
    assert_eq!(seen[1].body["params"][0]["payment_hash"], PAYMENT_HASH);

    assert_envelope(&seen[2], "parse_invoice");
    assert_envelope(&seen[3], "send_payment");
    let dry_run = &seen[3].body["params"][0];
    assert_eq!(dry_run["dry_run"], true);
    assert_eq!(dry_run["invoice"], "fibt1qqbuyer");
    assert_eq!(dry_run["tlc_expiry_limit"], "0xea60");
    assert_eq!(dry_run["max_fee_rate"], "0x5");
    assert_eq!(dry_run["max_fee_amount"], "0x7a120");
    assert!(dry_run.get("keysend").is_none());
    assert!(dry_run.get("payment_hash").is_none());

    assert_envelope(&seen[4], "parse_invoice");
    assert_envelope(&seen[5], "send_payment");
    let send = &seen[5].body["params"][0];
    assert!(send.get("dry_run").is_none());
    assert_eq!(send["invoice"], "fibt1qqbuyer");
    assert_eq!(send["max_fee_amount"], "0x7a120");

    assert_envelope(&seen[6], "node_info");
    assert_eq!(seen[6].body["params"], json!([]));
}

#[tokio::test]
async fn a_missing_route_comes_back_as_an_rpc_error() {
    let fixture = Fixture::serve(|request| match request["method"].as_str().unwrap_or("") {
        "parse_invoice" => rpc_ok(json!({
            "invoice": invoice_object(),
        })),
        _ => json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": -32603,
                "message": "Build payment route error: Failed to build route, PathFind error: no path found"
            }
        }),
    });
    let error = fixture
        .fiber()
        .probe_payment("fibt1qqbuyer", 60_000)
        .await
        .unwrap_err();
    assert!(route_not_ready(&error));
    let seen = fixture.seen();
    assert_eq!(seen.len(), 2);
    assert_envelope(&seen[0], "parse_invoice");
    assert_envelope(&seen[1], "send_payment");
    assert_eq!(seen[1].body["params"][0]["dry_run"], true);
}

#[tokio::test]
async fn trampoline_fee_cap_uses_the_fiber_amount() {
    let mut payee = [0x22u8; 33];
    payee[0] = 0x02;
    let mut trampoline = [0x33u8; 33];
    trampoline[0] = 0x03;
    let invoice = super::hint::test_invoice::encode_hinted_invoice(
        "fibt10000000000",
        1_000,
        &[0x11; 32],
        None,
        Some(86_400_000),
        &payee,
        0,
        &trampoline,
    );
    let hinted = super::decode_hinted_invoice(&invoice).expect("hint");
    let fiber_amount = 1_000_000u128;
    let amount_hex = crate::util::hex_u128(fiber_amount);
    let payment_hash = hinted.payment_hash.clone();
    let payee_hex = hinted.payee.clone();
    let trampoline_hex = hinted.trampoline_hint.clone();
    let fixture = Fixture::serve(
        move |request| match request["method"].as_str().unwrap_or("") {
            "parse_invoice" => rpc_ok(json!({
                "invoice": {
                    "currency": "Fibt",
                    "amount": amount_hex.clone(),
                    "data": {
                        "timestamp": "0x5",
                        "payment_hash": payment_hash.clone(),
                        "attrs": [
                            { "hash_algorithm": "ckb_hash" },
                            { "payee_public_key": payee_hex.clone() },
                            { "trampoline_route_hint": trampoline_hex.clone() }
                        ]
                    }
                }
            })),
            "send_payment" => rpc_ok(payment_result("Created", None)),
            other => panic!("unexpected method {other}"),
        },
    );
    let paid = fixture
        .fiber()
        .send_payment(&invoice, 60_000)
        .await
        .expect("pay");
    assert_eq!(paid.status, "Created");
    let seen = fixture.seen();
    assert_eq!(seen.len(), 2);
    assert_envelope(&seen[0], "parse_invoice");
    assert_envelope(&seen[1], "send_payment");
    let params = &seen[1].body["params"][0];
    let capped =
        super::payment::send_payment_params(&invoice, 60_000, false, Some(fiber_amount), true)
            .expect("cap");
    let hrp =
        super::payment::send_payment_params(&invoice, 60_000, false, Some(10_000_000_000), true)
            .expect("hrp cap");
    assert_eq!(params["max_fee_amount"], capped["max_fee_amount"]);
    assert_eq!(params["max_fee_rate"], capped["max_fee_rate"]);
    assert_ne!(params["max_fee_amount"], hrp["max_fee_amount"]);
    assert_eq!(params["invoice"], invoice);
}

#[tokio::test]
async fn list_channels_fixture_drives_capacity_and_open_first_inbound_hold() {
    let fixture = Fixture::serve(|request| match request["method"].as_str().unwrap_or("") {
        "list_channels" => {
            let include_closed = request["params"][0]["include_closed"]
                .as_bool()
                .unwrap_or(false);
            if include_closed {
                rpc_ok(json!({
                    "channels": [{
                        "state": { "state_name": "Closed" },
                        "tlc_expiry_delta": "0x1b77400",
                        "pending_tlcs": [{
                            "payment_hash": PAYMENT_HASH,
                            "expiry": "0x64",
                            "status": { "Inbound": "Committed" }
                        }]
                    }]
                }))
            } else {
                rpc_ok(json!({
                    "channels": [{
                        "state": { "state_name": "ChannelReady" },
                        "local_balance": "0x2540be400",
                        "remote_balance": "0x5f5e100",
                        "tlc_expiry_delta": "0x1b77400",
                        "pending_tlcs": []
                    }]
                }))
            }
        }
        other => panic!("unexpected method {other}"),
    });
    let fiber = fixture.fiber();
    let cap = fiber.hub_capacity().await.unwrap().unwrap();
    assert_eq!(cap.open_channels, 1);
    assert_eq!(cap.max_outbound_shannons, 10_000_000_000);
    assert_eq!(cap.max_inbound_shannons, 100_000_000);

    // Falls back to include_closed=true when open channels do not contain the hold.
    let hold = fiber.inbound_hold(PAYMENT_HASH).await.unwrap().unwrap();
    assert_eq!(hold.expires_at_ms, 0x64);
    let seen = fixture.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body["params"][0]["include_closed"], false);
    assert_eq!(seen[1].body["params"][0]["include_closed"], true);
}

#[tokio::test]
async fn a_donation_invoice_is_a_normal_receive_with_an_expiry() {
    let fixture = Fixture::serve(dispatch);
    let fiber = fixture.fiber();
    let created = fiber
        .new_donation_invoice(
            100_000_000,
            crate::constant::DONATION_DESCRIPTION,
            crate::constant::MIN_TLC_EXPIRY_LIMIT_MS,
            crate::constant::INVOICE_EXPIRY_SECS,
        )
        .await
        .unwrap();
    assert_eq!(created.invoice, "fibt1qqhold");
    assert_eq!(created.payment_hash, PAYMENT_HASH);
    let seen = fixture.seen();
    let params = &seen[0].body["params"][0];
    assert_eq!(params["amount"], "0x5f5e100");
    assert_eq!(params["currency"], "Fibt");
    assert!(params.get("payment_hash").is_none());
    assert_eq!(params["description"], "Twine donation");
    assert_eq!(
        params["expiry"],
        crate::util::hex_u64(crate::constant::INVOICE_EXPIRY_SECS)
    );
    assert_eq!(
        params["final_expiry_delta"],
        crate::util::hex_u64(crate::constant::MIN_TLC_EXPIRY_LIMIT_MS)
    );
}
