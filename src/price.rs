//! CKB priced in fiat. A failed poll leaves the previous map in place.

use anyhow::{Context, Result, bail};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::{Duration, Instant};

const SUPPORTED_URL: &str = "https://api.coingecko.com/api/v3/simple/supported_vs_currencies";
const PRICE_URL: &str = "https://api.coingecko.com/api/v3/simple/price";
const COIN_ID: &str = "nervos-network";
const DEMO_KEY_HEADER: HeaderName = HeaderName::from_static("x-cg-demo-api-key");
const CHUNK_SIZE: usize = 80;
const CHUNK_GAP: Duration = Duration::from_secs(1);
const CURRENCY_LIST_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CkbRates {
    pub published_at: i64,
    pub rates: BTreeMap<String, String>,
}

pub struct CkbPriceFeed {
    http: reqwest::Client,
    currencies: Vec<String>,
    currencies_at: Option<Instant>,
}

impl CkbPriceFeed {
    pub fn from_env() -> Result<Self> {
        let mut headers = HeaderMap::new();
        if let Some(key) = demo_api_key() {
            headers.insert(DEMO_KEY_HEADER, key);
        }
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent("Twine-Daemon/0.1 (CKB rate feed)")
            .default_headers(headers)
            .build()
            .context("coingecko client failed")?;
        Ok(Self {
            http,
            currencies: Vec::new(),
            currencies_at: None,
        })
    }

    pub async fn fetch(&mut self) -> Result<CkbRates> {
        self.refresh_currencies().await?;
        if self.currencies.is_empty() {
            bail!("coingecko returned no currencies");
        }
        let mut rates = BTreeMap::new();
        let mut published_at = i64::MAX;
        for (index, chunk) in self.currencies.chunks(CHUNK_SIZE).enumerate() {
            if index > 0 {
                tokio::time::sleep(CHUNK_GAP).await;
            }
            let vs = chunk
                .iter()
                .map(|code| code.to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(",");
            let body = get_text(
                self.http.get(PRICE_URL).query(&[
                    ("ids", COIN_ID),
                    ("vs_currencies", vs.as_str()),
                    ("precision", "full"),
                    ("include_last_updated_at", "true"),
                ]),
                "coingecko price",
            )
            .await?;
            let parsed = parse_price_body(&body)?;
            published_at = published_at.min(parsed.published_at);
            rates.extend(parsed.rates);
        }
        Ok(CkbRates {
            published_at,
            rates,
        })
    }

    async fn refresh_currencies(&mut self) -> Result<()> {
        if !self.currencies.is_empty()
            && self
                .currencies_at
                .is_some_and(|at| at.elapsed() < CURRENCY_LIST_TTL)
        {
            return Ok(());
        }
        let codes = match fetch_currencies(&self.http).await {
            Ok(codes) => codes,
            Err(error) if !self.currencies.is_empty() => {
                tracing::warn!(%error, "coingecko currency list unchanged");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if codes.is_empty() {
            if !self.currencies.is_empty() {
                return Ok(());
            }
            bail!("coingecko returned no currencies");
        }
        self.currencies = codes;
        self.currencies_at = Some(Instant::now());
        Ok(())
    }
}

fn demo_api_key() -> Option<HeaderValue> {
    let Ok(raw) = std::env::var("TWINE_COINGECKO_API_KEY") else {
        return None;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match HeaderValue::from_str(trimmed) {
        Ok(value) => Some(value),
        Err(_) => {
            tracing::warn!(
                "TWINE_COINGECKO_API_KEY is not a valid header; calling CoinGecko without it"
            );
            None
        }
    }
}

async fn fetch_currencies(http: &reqwest::Client) -> Result<Vec<String>> {
    let body = get_text(http.get(SUPPORTED_URL), "coingecko currency list").await?;
    parse_supported_currencies(&body)
}

async fn get_text(request: reqwest::RequestBuilder, what: &str) -> Result<String> {
    let response = request
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .with_context(|| format!("{what} request failed"))?;
    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        bail!("{what} rate limit; keeping the previous CKB rates");
    }
    response
        .error_for_status()
        .with_context(|| format!("{what} request was refused"))?
        .text()
        .await
        .with_context(|| format!("{what} body was unreadable"))
}

pub fn parse_supported_currencies(body: &str) -> Result<Vec<String>> {
    let value: Value =
        serde_json::from_str(body).context("coingecko currency list was not json")?;
    let Some(items) = value.as_array() else {
        bail!("coingecko currency list was not an array");
    };
    let mut codes = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            continue;
        };
        let Some(code) = fiat_code(text) else {
            continue;
        };
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    codes.sort();
    Ok(codes)
}

pub fn parse_price_body(body: &str) -> Result<CkbRates> {
    let value: Value = serde_json::from_str(body).context("coingecko price body was not json")?;
    let Some(quotes) = value.get(COIN_ID).and_then(Value::as_object) else {
        bail!("coingecko price body had no CKB quotes");
    };
    let Some(published_at) = quotes.get("last_updated_at").and_then(unix_stamp) else {
        bail!("coingecko price had no last_updated_at");
    };
    let mut rates = BTreeMap::new();
    for (code, price) in quotes {
        let Some(code) = fiat_code(code) else {
            continue;
        };
        let Some(amount) = rate_amount(price) else {
            continue;
        };
        rates.insert(code, amount);
    }
    if rates.is_empty() {
        bail!("coingecko price body had no usable quotes");
    }
    Ok(CkbRates {
        published_at,
        rates,
    })
}

fn fiat_code(raw: &str) -> Option<String> {
    let code = raw.trim();
    if code.len() != 3 || !code.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(code.to_ascii_uppercase())
}

fn rate_amount(value: &Value) -> Option<String> {
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    let decimal = Decimal::from_str(&text).ok()?;
    if decimal <= Decimal::ZERO {
        return None;
    }
    Some(decimal.normalize().to_string())
}

fn unix_stamp(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().filter(|stamp| *stamp > 0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_list_keeps_three_letter_codes() {
        let codes =
            parse_supported_currencies(r#"["usd","krw","gbp","usdt","btc","x","",null,3,"eur"]"#)
                .unwrap();
        assert_eq!(codes, vec!["BTC", "EUR", "GBP", "KRW", "USD"]);
    }

    #[test]
    fn a_null_quote_does_not_drop_the_others() {
        let rates = parse_price_body(
            r#"{"nervos-network":{"usd":0.0028,"gbp":"6.40","jpy":0,"bgn":null,"usdt":1.2,"eur":-1,"last_updated_at":1795911482}}"#,
        )
        .unwrap();
        assert_eq!(rates.published_at, 1_795_911_482);
        assert_eq!(rates.rates.get("USD").map(String::as_str), Some("0.0028"));
        assert_eq!(rates.rates.get("GBP").map(String::as_str), Some("6.4"));
        assert!(!rates.rates.contains_key("JPY"));
        assert!(!rates.rates.contains_key("BGN"));
        assert!(!rates.rates.contains_key("USDT"));
        assert!(!rates.rates.contains_key("EUR"));
        assert!(!rates.rates.contains_key("LAST_UPDATED_AT"));
    }

    #[test]
    fn full_precision_keeps_a_sub_cent_ckb_price() {
        let rates = parse_price_body(
            r#"{"nervos-network":{"usd":0.0007782611204247069,"gbp":1.0557501229121362,"last_updated_at":1795911482}}"#,
        )
        .unwrap();
        assert_eq!(
            rates.rates.get("USD").map(String::as_str),
            Some("0.0007782611204247069")
        );
        assert_eq!(
            rates.rates.get("GBP").map(String::as_str),
            Some("1.0557501229121362")
        );
    }

    #[test]
    fn a_missing_timestamp_is_an_error() {
        assert!(parse_price_body(r#"{"nervos-network":{"usd":1}}"#).is_err());
        assert!(
            parse_price_body(r#"{"nervos-network":{"usd":1,"last_updated_at":null}}"#).is_err()
        );
        assert!(parse_price_body(r#"{"bitcoin":{"usd":1,"last_updated_at":10}}"#).is_err());
    }
}
