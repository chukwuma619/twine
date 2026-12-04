mod hint;
#[cfg(test)]
mod http_fixture;
mod invoice;
mod node;
mod payment;
mod watchtower;

pub use hint::{HintedInvoice, decode_hinted_invoice};
pub use invoice::InvoiceRpc;
pub use node::{FiberNodeInfo, HubCapacity, InboundHold, NodeRpc};
pub use payment::{
    PaymentRpc, SendFailureKind, classify_send_failure, payment_attempts_inflight,
    payment_expiry_limited, payment_invoice_expired, payment_route_failed, payment_session_exists,
    route_not_ready,
};
pub use watchtower::WatchtowerRpc;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct InvoiceCreated {
    pub invoice: String,
    pub payment_hash: String,
}

#[derive(Debug, Clone)]
pub struct InvoiceInfo {
    pub invoice: String,
    pub payment_hash: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct PaymentInfo {
    pub payment_hash: String,
    pub status: String,
    pub preimage: Option<String>,
    pub failed_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HashAlgorithm {
    #[default]
    CkbHash,
    Sha256,
}

impl HashAlgorithm {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CkbHash => "ckb_hash",
            Self::Sha256 => "sha256",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "ckb_hash" => Ok(Self::CkbHash),
            "sha256" => Ok(Self::Sha256),
            other => bail!("unsupported hash algorithm {other}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedInvoice {
    pub payment_hash: String,
    pub currency: String,
    pub amount: Option<u128>,
    pub hash_algorithm: HashAlgorithm,
    pub final_tlc_expiry_delta_ms: u64,
    pub expires_at_ms: Option<i64>,
    pub has_udt: bool,
    pub payee: Option<String>,
    pub trampoline_hint: Option<String>,
}

pub trait FiberRpc: InvoiceRpc + WatchtowerRpc + PaymentRpc + NodeRpc {
    fn currency(&self) -> &str;
}

impl FiberRpc for HttpFiber {
    fn currency(&self) -> &str {
        &self.currency
    }
}

#[derive(Clone)]
pub struct HttpFiber {
    url: String,
    currency: String,
    auth: HeaderValue,
    http: reqwest::Client,
    open_channels_cache: Arc<tokio::sync::Mutex<Option<(Instant, Value)>>>,
    all_channels_cache: Arc<tokio::sync::Mutex<Option<(Instant, Value)>>>,
}

impl HttpFiber {
    pub fn new(
        url: impl Into<String>,
        currency: impl Into<String>,
        biscuit: impl AsRef<str>,
    ) -> Result<Self> {
        let url = require_rpc_url(&url.into())?;
        let token = biscuit.as_ref().trim();
        if token.is_empty() {
            bail!("TWINE_RPC_TOKEN is required");
        }
        let auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .context("TWINE_RPC_TOKEN is not a valid Authorization header value")?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .build()
            .context("failed to build Fiber HTTP client")?;
        Ok(Self {
            url,
            currency: currency.into(),
            auth,
            http,
            open_channels_cache: Arc::new(tokio::sync::Mutex::new(None)),
            all_channels_cache: Arc::new(tokio::sync::Mutex::new(None)),
        })
    }

    pub(super) async fn list_channels_cached(&self, include_closed: bool) -> Result<Value> {
        let (cache, ttl) = if include_closed {
            (&self.all_channels_cache, Duration::from_millis(5_000))
        } else {
            (&self.open_channels_cache, Duration::from_millis(1_500))
        };
        let mut slot = cache.lock().await;
        if let Some((at, cached)) = slot.as_ref()
            && at.elapsed() < ttl
        {
            return Ok(cached.clone());
        }
        let result = self
            .call(
                "list_channels",
                Some(json!({ "include_closed": include_closed })),
            )
            .await?;
        *slot = Some((Instant::now(), result.clone()));
        Ok(result)
    }

    async fn call(&self, method: &str, params: Option<Value>) -> Result<Value> {
        let body = match params {
            Some(params) => json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": [params],
            }),
            None => json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": [],
            }),
        };
        let response: Value = self
            .http
            .post(&self.url)
            .header(AUTHORIZATION, self.auth.clone())
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if let Some(error) = response.get("error")
            && !error.is_null()
        {
            bail!("{method} failed: {error}");
        }
        response
            .get("result")
            .cloned()
            .ok_or_else(|| anyhow!("{method} returned no result"))
    }
}

/// The biscuit is a bearer token. Plain HTTP is only allowed when the host is
/// loopback, so a reachable `TWINE_RPC` cannot send it in the clear.
pub fn require_rpc_url(url: &str) -> Result<String> {
    let url = url.trim();
    if url.is_empty() {
        bail!("TWINE_RPC is required");
    }
    let parsed = reqwest::Url::parse(url).context("TWINE_RPC is not a URL")?;
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| anyhow!("TWINE_RPC is missing a host"))?;
    match parsed.scheme() {
        "https" => Ok(url.to_string()),
        "http" if rpc_host_is_loopback(host) => Ok(url.to_string()),
        "http" => bail!(
            "TWINE_RPC over HTTP is only allowed on localhost (127.0.0.1, ::1, or localhost). Use https:// for any other host"
        ),
        _ => bail!("TWINE_RPC must be https or a localhost http URL"),
    }
}

fn rpc_host_is_loopback(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_loopback())
        }
        Err(_) => false,
    }
}

/// `true` when the caller should store `current` as the pinned Fiber node.
/// Refuses when open holds belong to a different node, or to a store that was never pinned.
pub fn accept_node_pubkey(saved: Option<&str>, current: &str, open_holds: usize) -> Result<bool> {
    match saved {
        Some(saved) if saved == current => Ok(false),
        Some(saved) if open_holds > 0 => bail!(
            "Fiber node pubkey changed from {saved} to {current} while {open_holds} holds are open"
        ),
        Some(_) => Ok(true),
        None if open_holds > 0 => {
            bail!("{open_holds} holds are open but this store has no pinned Fiber pubkey")
        }
        None => Ok(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn biscuit_header_is_a_bearer_token() {
        let fiber = HttpFiber::new("http://127.0.0.1:8229", "Fibt", "abc.def").unwrap();
        assert_eq!(fiber.auth, "Bearer abc.def");
        assert!(HttpFiber::new("http://127.0.0.1:8229", "Fibt", "  ").is_err());
        assert!(HttpFiber::new("http://localhost:8229", "Fibt", "abc.def").is_ok());
        assert!(HttpFiber::new("http://[::1]:8229", "Fibt", "abc.def").is_ok());
        assert!(HttpFiber::new("https://fiber.example:8229", "Fibt", "abc.def").is_ok());
        assert!(HttpFiber::new("http://10.0.0.5:8229", "Fibt", "abc.def").is_err());
        assert!(HttpFiber::new("http://fiber.example:8229", "Fibt", "abc.def").is_err());
    }

    #[test]
    fn a_changed_pubkey_is_refused_only_while_holds_are_open() {
        assert!(!accept_node_pubkey(Some("same"), "same", 2).unwrap());
        assert!(accept_node_pubkey(None, "node", 0).unwrap());
        assert!(accept_node_pubkey(Some("old"), "new", 0).unwrap());
        assert!(accept_node_pubkey(None, "node", 1).is_err());
        let error = accept_node_pubkey(Some("old"), "new", 3).unwrap_err();
        assert!(error.to_string().contains("old"));
        assert!(error.to_string().contains("new"));
    }
}
