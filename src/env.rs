use crate::constant::{
    DEFAULT_DB_PATH, DEV_INVOICE_CURRENCY, DONATION_TOKEN_MIN_LEN, MAINNET_INVOICE_CURRENCY,
    MAX_COORDINATOR, TESTNET_INVOICE_CURRENCY,
};
use crate::fiber::require_rpc_url;
use anyhow::{Context, Result, bail};
use nostr_sdk::prelude::PublicKey;
use std::net::SocketAddr;
use std::path::PathBuf;

fn canonical_pubkey(value: &str, name: &str) -> Result<Option<String>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let key = PublicKey::parse(trimmed)
        .with_context(|| format!("{name} must be a hex pubkey or npub"))?;
    Ok(Some(key.to_hex()))
}

#[derive(Debug, Clone)]
pub struct Config {
    pub network: String,
    pub invoice_currency: String,
    pub nostr_secret: String,
    pub relays: Vec<String>,
    pub rpc_url: String,
    pub rpc_token: String,
    pub db_path: PathBuf,
    pub admin: Option<String>,
    pub coordinator: u64,
    pub donate: Option<DonateConfig>,
}

/// Loopback donate listener. The token is the website server's bearer secret.
#[derive(Clone)]
pub struct DonateConfig {
    pub token: String,
    pub addr: SocketAddr,
}

impl std::fmt::Debug for DonateConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DonateConfig")
            .field("addr", &self.addr)
            .field("token", &"redacted")
            .finish()
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let nostr_secret =
            std::env::var("TWINE_NOSTR_SECRET").context("TWINE_NOSTR_SECRET is required")?;
        let relays = std::env::var("TWINE_RELAYS")
            .context("TWINE_RELAYS is required")?
            .split(',')
            .map(|relay| relay.trim().to_string())
            .filter(|relay| !relay.is_empty())
            .collect::<Vec<_>>();
        if relays.is_empty() {
            bail!("TWINE_RELAYS must list at least one relay");
        }
        let rpc_url =
            require_rpc_url(&std::env::var("TWINE_RPC").context("TWINE_RPC is required")?)?;
        let rpc_token = std::env::var("TWINE_RPC_TOKEN")
            .context("TWINE_RPC_TOKEN is required")?
            .trim()
            .to_string();
        if rpc_token.is_empty() {
            bail!("TWINE_RPC_TOKEN is required");
        }
        let db_path = std::env::var("TWINE_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(DEFAULT_DB_PATH));
        let network = std::env::var("FIBER_NETWORK").unwrap_or_else(|_| "testnet".to_string());
        let currency = invoice_currency(network.trim())?.to_string();
        let network = network.trim().to_string();
        let admin = match std::env::var("TWINE_ADMIN") {
            Ok(value) => canonical_pubkey(&value, "TWINE_ADMIN")?,
            Err(_) => None,
        };
        let coordinator = coordinator_from_env()?;
        let donate = donate_from_env()?;
        Ok(Self {
            network,
            invoice_currency: currency,
            nostr_secret,
            relays,
            rpc_url,
            rpc_token,
            db_path,
            admin,
            coordinator,
            donate,
        })
    }
}

/// `TWINE_DONATE_TOKEN` unset or blank leaves the listener off.
/// A present token must be long, and `TWINE_DONATE_BIND` must be loopback.
pub fn donate_from_env() -> Result<Option<DonateConfig>> {
    let Ok(raw) = std::env::var("TWINE_DONATE_TOKEN") else {
        return Ok(None);
    };
    parse_donate(
        Some(&raw),
        std::env::var("TWINE_DONATE_BIND").ok().as_deref(),
    )
}

pub fn parse_donate(token: Option<&str>, bind: Option<&str>) -> Result<Option<DonateConfig>> {
    let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) else {
        return Ok(None);
    };
    if token.len() < DONATION_TOKEN_MIN_LEN || token.chars().any(char::is_whitespace) {
        bail!(
            "TWINE_DONATE_TOKEN must be at least {DONATION_TOKEN_MIN_LEN} characters and contain no whitespace"
        );
    }
    let bind = bind.unwrap_or("127.0.0.1:8231").trim();
    let addr: SocketAddr = bind.parse().with_context(|| {
        format!("TWINE_DONATE_BIND must be a socket address like 127.0.0.1:8231, got {bind}")
    })?;
    if !addr.ip().is_loopback() {
        bail!("TWINE_DONATE_BIND must be loopback (127.0.0.1 or ::1), got {addr}");
    }
    Ok(Some(DonateConfig {
        token: token.to_string(),
        addr,
    }))
}

/// `TWINE_COORDINATOR_FEE`. Unset or blank is 0. Above [MAX_COORDINATOR] is refused.
pub fn coordinator_from_env() -> Result<u64> {
    let Ok(value) = std::env::var("TWINE_COORDINATOR_FEE") else {
        return Ok(0);
    };
    parse_coordinator(&value)
}

fn parse_coordinator(value: &str) -> Result<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let percent: u64 = trimmed.parse().with_context(|| {
        format!("TWINE_COORDINATOR_FEE must be a whole number from 0 to {MAX_COORDINATOR}")
    })?;
    if percent > MAX_COORDINATOR {
        bail!("TWINE_COORDINATOR_FEE must be from 0 to {MAX_COORDINATOR}, got {percent}");
    }
    Ok(percent)
}

pub fn invoice_currency(network: &str) -> Result<&'static str> {
    match network {
        "testnet" => Ok(TESTNET_INVOICE_CURRENCY),
        "mainnet" => Ok(MAINNET_INVOICE_CURRENCY),
        "dev" => Ok(DEV_INVOICE_CURRENCY),
        other => bail!("FIBER_NETWORK must be testnet, mainnet, or dev, got {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{canonical_pubkey, invoice_currency};
    use nostr_sdk::prelude::{Keys, ToBech32};

    #[test]
    fn invoice_currency_follows_fiber_network() {
        assert_eq!(invoice_currency("testnet").unwrap(), "Fibt");
        assert_eq!(invoice_currency("mainnet").unwrap(), "Fibb");
        assert_eq!(invoice_currency("dev").unwrap(), "Fibd");
        assert!(invoice_currency("devnet").is_err());
    }

    #[test]
    fn admin_pubkey_is_canonical_hex() {
        let keys = Keys::generate();
        let hex = keys.public_key().to_hex();
        let npub = keys.public_key().to_bech32().unwrap();
        assert_eq!(
            canonical_pubkey(&hex.to_uppercase(), "TWINE_ADMIN")
                .unwrap()
                .as_deref(),
            Some(hex.as_str())
        );
        assert_eq!(
            canonical_pubkey(&npub, "TWINE_ADMIN").unwrap().as_deref(),
            Some(hex.as_str())
        );
        assert!(canonical_pubkey("  ", "TWINE_ADMIN").unwrap().is_none());
        assert!(canonical_pubkey("not-a-key", "TWINE_ADMIN").is_err());
    }

    #[test]
    fn donation_listener_stays_off_until_a_long_token_is_set() {
        assert!(super::parse_donate(None, None).unwrap().is_none());
        assert!(super::parse_donate(Some("  "), None).unwrap().is_none());
        assert!(super::parse_donate(Some("short-token"), None).is_err());
        let token = "0123456789abcdef0123456789abcdef";
        let donate = super::parse_donate(Some(token), None).unwrap().unwrap();
        assert_eq!(donate.addr.to_string(), "127.0.0.1:8231");
        assert_eq!(donate.token, token);
        assert!(
            super::parse_donate(Some(token), Some("0.0.0.0:8231"))
                .unwrap_err()
                .to_string()
                .contains("loopback")
        );
        assert!(super::parse_donate(Some(token), Some("not-an-address")).is_err());
        let local = super::parse_donate(Some(token), Some("[::1]:9"))
            .unwrap()
            .unwrap();
        assert!(local.addr.ip().is_loopback());
    }

    #[test]
    fn fee_rate_defaults_to_zero_and_rejects_a_typo() {
        assert_eq!(super::parse_coordinator("").unwrap(), 0);
        assert_eq!(super::parse_coordinator("  10 ").unwrap(), 10);
        assert!(super::parse_coordinator("1.5").is_err());
        assert!(super::parse_coordinator("11").is_err());
        assert!(super::parse_coordinator("101").is_err());
        assert!(super::parse_coordinator("-1").is_err());
    }
}
