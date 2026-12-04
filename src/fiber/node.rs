use super::HttpFiber;
use super::invoice::same_hash;
use crate::util::fiber_addr_is_reachable;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FiberNodeInfo {
    pub pubkey: String,
    pub addresses: Vec<String>,
}

/// Public CKB channel capacity summary for kind `31421`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HubCapacity {
    #[serde(with = "shannons_string")]
    pub max_outbound_shannons: u128,
    #[serde(with = "shannons_string")]
    pub total_outbound_shannons: u128,
    #[serde(with = "shannons_string")]
    pub max_inbound_shannons: u128,
    #[serde(with = "shannons_string")]
    pub total_inbound_shannons: u128,
    pub open_channels: usize,
}

mod shannons_string {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &u128, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u128, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.trim()
            .parse::<u128>()
            .map_err(serde::de::Error::custom)
    }
}

/// Live inbound hold TLC and the channel delay used to claim it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboundHold {
    pub expires_at_ms: i64,
    pub claim_margin_ms: u64,
}

#[async_trait]
pub trait NodeRpc: Send + Sync {
    async fn node_info(&self) -> Result<FiberNodeInfo>;
    async fn node_pubkey(&self) -> Result<String> {
        Ok(self.node_info().await?.pubkey)
    }
    async fn inbound_hold(&self, payment_hash: &str) -> Result<Option<InboundHold>>;
    async fn hub_capacity(&self) -> Result<Option<HubCapacity>> {
        Ok(None)
    }
}

#[async_trait]
impl NodeRpc for HttpFiber {
    async fn node_info(&self) -> Result<FiberNodeInfo> {
        parse_node_info(&self.call("node_info", None).await?)
    }

    async fn inbound_hold(&self, payment_hash: &str) -> Result<Option<InboundHold>> {
        let open = self.list_channels_cached(false).await?;
        if let Some(hold) = earliest_inbound_hold(&open, payment_hash) {
            return Ok(Some(hold));
        }
        let all = self.list_channels_cached(true).await?;
        Ok(earliest_inbound_hold(&all, payment_hash))
    }

    async fn hub_capacity(&self) -> Result<Option<HubCapacity>> {
        let open = self.list_channels_cached(false).await?;
        Ok(Some(parse_hub_capacity(&open)))
    }
}

pub fn parse_hub_capacity(channels: &Value) -> HubCapacity {
    let mut cap = HubCapacity::default();
    let Some(rows) = channels.get("channels").and_then(Value::as_array) else {
        return cap;
    };
    for channel in rows {
        let ready = channel
            .pointer("/state/state_name")
            .and_then(Value::as_str)
            .is_some_and(|name| name == "ChannelReady");
        if !ready {
            continue;
        }
        if channel
            .get("funding_udt_type_script")
            .is_some_and(|udt| !udt.is_null())
        {
            continue;
        }
        let outbound = channel
            .get("local_balance")
            .and_then(hex_or_u128)
            .unwrap_or(0);
        let inbound = channel
            .get("remote_balance")
            .and_then(hex_or_u128)
            .unwrap_or(0);
        cap.open_channels += 1;
        cap.max_outbound_shannons = cap.max_outbound_shannons.max(outbound);
        cap.total_outbound_shannons = cap.total_outbound_shannons.saturating_add(outbound);
        cap.max_inbound_shannons = cap.max_inbound_shannons.max(inbound);
        cap.total_inbound_shannons = cap.total_inbound_shannons.saturating_add(inbound);
    }
    cap
}

fn hex_or_u128(value: &Value) -> Option<u128> {
    if let Some(number) = value.as_u64() {
        return Some(u128::from(number));
    }
    let text = value.as_str()?.trim();
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u128::from_str_radix(digits, 16).ok()
}

fn earliest_inbound_hold(channels: &Value, payment_hash: &str) -> Option<InboundHold> {
    let mut best: Option<(i64, Option<u64>)> = None;
    let rows = channels.get("channels").and_then(Value::as_array)?;
    for channel in rows {
        let channel_delta = channel_tlc_expiry_delta_ms(channel);
        let Some(tlcs) = channel.get("pending_tlcs").and_then(Value::as_array) else {
            continue;
        };
        for tlc in tlcs {
            if !same_hash(
                tlc.get("payment_hash")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payment_hash,
            ) {
                continue;
            }
            if tlc
                .get("forwarding_channel_id")
                .and_then(Value::as_str)
                .is_some()
            {
                continue;
            }
            if !inbound_still_held(tlc.get("status")) {
                continue;
            }
            let Some(expiry) = tlc.get("expiry").and_then(hex_i64) else {
                continue;
            };
            let replace = best.is_none_or(|(current, _)| expiry < current);
            if replace {
                best = Some((expiry, channel_delta));
            }
        }
    }
    best.map(|(expires_at_ms, channel_delta)| InboundHold {
        expires_at_ms,
        claim_margin_ms: crate::util::claim_margin_ms(channel_delta),
    })
}

fn channel_tlc_expiry_delta_ms(channel: &Value) -> Option<u64> {
    channel.get("tlc_expiry_delta").and_then(hex_or_u64)
}

fn inbound_still_held(status: Option<&Value>) -> bool {
    let Some(state) = status
        .and_then(|status| status.get("Inbound"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    !matches!(state, "LocalRemoved" | "RemoveAckConfirmed")
}

fn hex_i64(value: &Value) -> Option<i64> {
    let text = value.as_str()?;
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    i64::from_str_radix(digits, 16).ok()
}

fn hex_or_u64(value: &Value) -> Option<u64> {
    if let Some(number) = value.as_u64() {
        return Some(number);
    }
    let text = value.as_str()?;
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u64::from_str_radix(digits, 16).ok()
}

fn parse_node_info(result: &Value) -> Result<FiberNodeInfo> {
    let pubkey = result["pubkey"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("node_info missing pubkey"))?
        .to_string();
    let addresses = result
        .get("addresses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|addr| fiber_addr_is_reachable(addr))
        .map(ToOwned::to_owned)
        .collect();
    Ok(FiberNodeInfo { pubkey, addresses })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn node_info_keeps_public_addresses() {
        let info = parse_node_info(&json!({
            "pubkey": "02abc",
            "addresses": [
                "/ip4/0.0.0.0/tcp/8228",
                "/ip4/127.0.0.1/tcp/8228",
                "/ip4/203.0.113.10/tcp/8228"
            ]
        }))
        .unwrap();
        assert_eq!(info.pubkey, "02abc");
        assert_eq!(info.addresses, vec!["/ip4/203.0.113.10/tcp/8228"]);
        let with_peer = parse_node_info(&json!({
            "pubkey": "02abc",
            "addresses": ["/ip4/203.0.113.10/tcp/8230/p2p/Qmabc"]
        }))
        .unwrap();
        assert_eq!(
            with_peer.addresses,
            vec!["/ip4/203.0.113.10/tcp/8230/p2p/Qmabc"]
        );
    }

    #[test]
    fn inbound_hold_keeps_the_earliest_live_tlc_and_channel_delay() {
        let channels = json!({
            "channels": [{
                "tlc_expiry_delta": "0x1b77400",
                "pending_tlcs": [
                    {
                        "payment_hash": "0xabc",
                        "expiry": "0x14",
                        "status": {"Outbound": "Committed"}
                    },
                    {
                        "payment_hash": "0xAbC",
                        "expiry": "0x64",
                        "forwarding_channel_id": "0x01",
                        "status": {"Inbound": "Committed"}
                    },
                    {
                        "payment_hash": "0xabc",
                        "expiry": "0x3c",
                        "forwarding_channel_id": null,
                        "status": {"Inbound": "LocalRemoved"}
                    },
                    {
                        "payment_hash": "0xabc",
                        "expiry": "0x50",
                        "status": {"Inbound": "Committed"}
                    },
                    {
                        "payment_hash": "0xabc",
                        "expiry": "0x28",
                        "status": {"Inbound": "RemoteAnnounced"}
                    }
                ]
            }]
        });
        let hold = earliest_inbound_hold(&channels, "0xabc").unwrap();
        assert_eq!(hold.expires_at_ms, 0x28);
        assert_eq!(
            hold.claim_margin_ms,
            crate::util::claim_margin_ms(Some(0x1b77400))
        );
        assert!(earliest_inbound_hold(&channels, "0xother").is_none());
    }

    #[test]
    fn parse_hub_capacity_sums_ready_ckb_channels_only() {
        let channels = json!({
            "channels": [
                {
                    "state": { "state_name": "ChannelReady" },
                    "local_balance": "0x12a05f200",
                    "remote_balance": "0x5f5e100",
                    "funding_udt_type_script": null
                },
                {
                    "state": { "state_name": "ChannelReady" },
                    "local_balance": "0x2540be400",
                    "remote_balance": "0x3b9aca00"
                },
                {
                    "state": { "state_name": "Closed" },
                    "local_balance": "0x3b9aca00",
                    "remote_balance": "0x3b9aca00"
                },
                {
                    "state": { "state_name": "ChannelReady" },
                    "local_balance": "0x3b9aca00",
                    "remote_balance": "0x3b9aca00",
                    "funding_udt_type_script": { "code_hash": "0x01" }
                }
            ]
        });
        let cap = parse_hub_capacity(&channels);
        assert_eq!(cap.open_channels, 2);
        assert_eq!(cap.max_outbound_shannons, 10_000_000_000);
        assert_eq!(cap.total_outbound_shannons, 15_000_000_000);
        assert_eq!(cap.max_inbound_shannons, 1_000_000_000);
        assert_eq!(cap.total_inbound_shannons, 1_100_000_000);
    }
}
