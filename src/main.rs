use anyhow::{Context, Result, bail};
use nostr_sdk::prelude::*;
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, warn};
use twine_daemon::db::Db;
use twine_daemon::engine::Engine;
use twine_daemon::fiber::{FiberNodeInfo, HttpFiber, NodeRpc, accept_node_pubkey};
use twine_daemon::nostr::{
    accepted_relays, action_subscription_id, ckb_rates_event, connect, connected_relay_urls,
    ensure_action_subscription, fiber_node_event, open_action, public_order_event,
    publish_ckb_rates, publish_outbounds, relays_with_everything, wake_disconnected,
};
use twine_daemon::price::{CkbPriceFeed, CkbRates};
use twine_daemon::{CKB_RATE_POLL_SECS, Config, Phase};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env()?;
    if config.admin.is_none() {
        warn!("TWINE_ADMIN is unset. Nobody can appoint a solver, so disputes are refused");
    }
    let keys = Keys::parse(&config.nostr_secret)?;
    let npub = keys.public_key().to_bech32()?;
    info!(
        %npub,
        relays = %config.relays.join(","),
        "daemon address for the app"
    );

    let db = Arc::new(Db::open(&config.db_path)?);
    info!(network = %config.network, currency = %config.invoice_currency, "fiber");
    let fiber = Arc::new(HttpFiber::new(
        &config.rpc_url,
        &config.invoice_currency,
        &config.rpc_token,
    )?);
    pin_fiber_node(&db, fiber.as_ref()).await?;
    let mut engine = Engine::new(db.clone(), fiber);
    engine.set_operator(config.admin.clone(), Some(keys.public_key().to_hex()));
    let assistant = match config.assistant_secret.as_deref() {
        Some(secret) => {
            let assistant = Keys::parse(secret).context("TWINE_ASSISTANT_SECRET")?;
            let pubkey = assistant.public_key().to_hex();
            if engine.daemon_is(&pubkey) {
                bail!("the assistant key cannot be the daemon key");
            }
            if engine.db.solver_permission(&pubkey)?.is_none() {
                engine
                    .db
                    .insert_solver(&pubkey, twine_daemon::SolverPermission::Read)?;
            }
            engine.set_assistant(assistant.clone());
            info!(npub = %assistant.public_key().to_bech32()?, "dispute assistant");
            Some(assistant)
        }
        None => None,
    };
    engine.arm_watchtower().await?;
    let client = connect(&keys, &config.relays).await?;

    let polling = Arc::new(Mutex::new(HashSet::new()));
    engine.bind_polls(client.clone(), keys.clone(), polling);
    let (holds, payouts) = engine.resume_trade_ids()?;
    for trade_id in holds.into_iter().chain(payouts) {
        engine.watch(&trade_id)?;
    }

    if let Err(error) = ensure_action_subscription(&client, keys.public_key()).await {
        warn!(%error, "action subscription failed; will retry");
    }
    let rates = Arc::new(Mutex::new(None));
    spawn_ckb_rates(client.clone(), keys.clone(), rates.clone());
    spawn_relay_maintenance(
        client.clone(),
        keys.clone(),
        engine.clone(),
        assistant.clone(),
        rates,
    );

    loop {
        let mut notifications = client.notifications();
        while let Some(notification) = notifications.next().await {
            match notification {
                ClientNotification::Event { event, .. } => {
                    if event.kind != Kind::GiftWrap {
                        continue;
                    }
                    if !event
                        .tags
                        .public_keys()
                        .any(|pubkey| pubkey == keys.public_key())
                    {
                        continue;
                    }
                    let event_id = event.id.to_hex();
                    if !engine.db.mark_event(&event_id)? {
                        continue;
                    }
                    let opened = match open_action(&keys, &event) {
                        Ok(opened) => opened,
                        Err(error) => {
                            warn!(%error, "rejecting event");
                            if let Err(unmark) = engine.db.unmark_event(&event_id) {
                                warn!(%unmark, event_id = %event_id, "failed to unmark rejected event");
                            }
                            continue;
                        }
                    };
                    match engine.handle(&opened.sender, opened.envelope).await {
                        Ok(outbound) => {
                            if let Err(error) =
                                publish_outbounds(&client, &keys, assistant.as_ref(), &outbound)
                                    .await
                            {
                                warn!(%error, "publish failed");
                            } else if let Err(error) = engine.note_evidence_delivered(&outbound) {
                                warn!(%error, "solver evidence was published but not marked delivered");
                            }
                        }
                        Err(error) => {
                            warn!(%error, "handle failed");
                            if let Err(unmark) = engine.db.unmark_event(&event_id) {
                                warn!(%unmark, event_id = %event_id, "failed to unmark failed event");
                            }
                        }
                    }
                }
                ClientNotification::Message { message, .. } => {
                    let RelayMessage::Closed {
                        subscription_id, ..
                    } = message.as_ref()
                    else {
                        continue;
                    };
                    if subscription_id.as_ref() != &action_subscription_id() {
                        continue;
                    }
                    warn!("action subscription closed; re-issuing");
                    let _ = client.unsubscribe(&action_subscription_id()).await;
                    if let Err(error) = ensure_action_subscription(&client, keys.public_key()).await
                    {
                        warn!(%error, "action subscription failed; will retry");
                    }
                }
                ClientNotification::Shutdown => {
                    warn!("nostr client shut down; opening another");
                    break;
                }
            }
        }
        warn!("nostr notification stream ended; opening another");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

const RELAY_MAINTENANCE: Duration = Duration::from_secs(60);

fn spawn_ckb_rates(client: Client, keys: Keys, cache: Arc<Mutex<Option<CkbRates>>>) {
    tokio::spawn(async move {
        let mut feed = match CkbPriceFeed::from_env() {
            Ok(feed) => feed,
            Err(error) => {
                warn!(%error, "ckb rate client failed");
                return;
            }
        };
        loop {
            match feed.fetch().await {
                Ok(rates) => {
                    info!(
                        currencies = rates.rates.len(),
                        published_at = rates.published_at,
                        "ckb rates"
                    );
                    if let Ok(mut slot) = cache.lock() {
                        *slot = Some(rates.clone());
                    }
                    if let Err(error) = publish_ckb_rates(&client, &keys, &rates).await {
                        warn!(%error, "ckb rates publish failed");
                    }
                }
                Err(error) => warn!(%error, "ckb rates unchanged"),
            }
            tokio::time::sleep(Duration::from_secs(CKB_RATE_POLL_SECS)).await;
        }
    });
}

fn cached_rates(cache: &Mutex<Option<CkbRates>>) -> Option<CkbRates> {
    cache.lock().ok().and_then(|slot| slot.clone())
}

fn spawn_relay_maintenance(
    client: Client,
    keys: Keys,
    engine: Engine<HttpFiber>,
    assistant: Option<Keys>,
    rates: Arc<Mutex<Option<CkbRates>>>,
) {
    let db = engine.db.clone();
    tokio::spawn(async move {
        let mut published_to = BTreeSet::new();
        let mut reported_down = false;
        loop {
            let woken = wake_disconnected(&client).await;
            if woken > 0 {
                info!(relays = woken, "waking disconnected nostr relays");
            }
            client.connect().await;
            let up = connected_relay_urls(&client).await;
            if up.is_empty() {
                published_to.clear();
                if !reported_down {
                    warn!("no nostr relay connected; keeping the retry loop");
                    reported_down = true;
                }
            } else if reported_down {
                info!(relays = up.len(), "nostr relays connected again");
                reported_down = false;
            }
            if let Err(error) = ensure_action_subscription(&client, keys.public_key()).await {
                warn!(%error, "action subscription failed; will retry");
            }
            if !up.is_empty() && !up.is_subset(&published_to) {
                let rates = cached_rates(&rates);
                let solvers = match engine.published_solvers() {
                    Ok(solvers) => Some(solvers),
                    Err(error) => {
                        warn!(%error, "solver list failed; will retry");
                        None
                    }
                };
                if let Some(solvers) = solvers {
                    match publish_presence(&client, &keys, &db, &solvers, rates.as_ref()).await {
                        Ok(None) => published_to.extend(up.clone()),
                        Ok(Some(urls)) => published_to.extend(urls),
                        Err(error) => {
                            warn!(%error, "republish after connect failed; will retry");
                            published_to.clear();
                        }
                    }
                }
            }
            if !up.is_empty() {
                let outbound = match engine.pending_evidence_outbounds() {
                    Ok(outbound) => outbound,
                    Err(error) => {
                        warn!(%error, "solver evidence lookup failed");
                        Vec::new()
                    }
                };
                if !outbound.is_empty() {
                    if let Err(error) =
                        publish_outbounds(&client, &keys, assistant.as_ref(), &outbound).await
                    {
                        warn!(%error, "solver evidence republish failed");
                    } else if let Err(error) = engine.note_evidence_delivered(&outbound) {
                        warn!(%error, "solver evidence was published but not marked delivered");
                    }
                }
            }
            tokio::time::sleep(RELAY_MAINTENANCE).await;
        }
    });
}

/// `None` when there was nothing to publish. `Some` is the relays that stored
/// every event. A relay that missed one is left out so the next pass tries it.
async fn publish_presence(
    client: &Client,
    keys: &Keys,
    db: &Db,
    solvers: &[twine_daemon::PublishedSolver],
    rates: Option<&CkbRates>,
) -> Result<Option<BTreeSet<String>>> {
    let mut accepted = None;
    let mut sent = false;
    match db.fiber_pubkey()? {
        Some(pubkey) => {
            let addresses = db.fiber_addresses()?;
            if addresses.is_empty() {
                warn!(
                    pubkey = %pubkey,
                    "fiber node has no public multiaddr; Fiber Studio cannot dial it. Set announced_addrs"
                );
            } else {
                info!(pubkey = %pubkey, addresses = ?addresses, "fiber node for the app");
            }
            let event = fiber_node_event(keys, &pubkey, solvers, &addresses)?;
            let urls = accepted_relays(client, &event).await?;
            accepted = Some(relays_with_everything(accepted, urls));
            sent = true;
        }
        None => warn!("fiber node is not pinned"),
    }
    // Catch new relays up on open book rows. Cancel/fill already publishes on the action path.
    for order in db.orders()? {
        if !order.is_open() {
            continue;
        }
        let order_id = order.id.clone();
        // Read again immediately before signing. A trade can commit while an
        // earlier order in this batch is still waiting on a relay.
        let Some(order) = db.get_order(&order_id)? else {
            continue;
        };
        if !order.is_open() {
            continue;
        }
        let event = match public_order_event(keys, &order.public()) {
            Ok(event) => event,
            Err(error) => {
                warn!(%error, %order_id, "order event failed");
                continue;
            }
        };
        let urls = accepted_relays(client, &event).await?;
        accepted = Some(relays_with_everything(accepted, urls));
        sent = true;
    }
    if let Some(rates) = rates {
        match ckb_rates_event(keys, rates) {
            Ok(event) => {
                let urls = accepted_relays(client, &event).await?;
                accepted = Some(relays_with_everything(accepted, urls));
                sent = true;
            }
            Err(error) => warn!(%error, "ckb rates event failed"),
        }
    }
    if !sent {
        return Ok(None);
    }
    Ok(accepted)
}

async fn pin_fiber_node(db: &Db, fiber: &HttpFiber) -> Result<FiberNodeInfo> {
    let info = fiber
        .node_info()
        .await
        .context("Fiber RPC node_info failed")?;
    let open = db.trades_in_states(Phase::watched_phases())?.len();
    let saved = db.fiber_pubkey()?;
    if accept_node_pubkey(saved.as_deref(), &info.pubkey, open)? {
        db.set_fiber_node(&info.pubkey, &info.addresses)?;
        info!(pubkey = %info.pubkey, addresses = ?info.addresses, "pinned fiber node");
    } else {
        // Already this pubkey. Refresh multiaddrs without replacing the pin.
        db.update_pinned_addresses(&info.pubkey, &info.addresses)?;
        info!(pubkey = %info.pubkey, addresses = ?info.addresses, open_holds = open, "fiber node");
    }
    Ok(info)
}
