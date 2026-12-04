use anyhow::{Context, Result};
use nostr_sdk::prelude::*;
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Semaphore, watch};
use tracing::{info, warn};
use twine_daemon::db::{ACTION_EVENT, Db};
use twine_daemon::engine::Engine;
use twine_daemon::fiber::{FiberNodeInfo, HttpFiber, HubCapacity, NodeRpc, accept_node_pubkey};
use twine_daemon::nostr::{
    accepted_relays, action_subscription_id, ckb_rates_event, connect, connected_relay_urls,
    ensure_action_subscription, fiber_node_event, open_action, public_order_event,
    publish_ckb_rates, publish_one_outbound, publish_outbounds_detailed, relays_with_everything,
    wake_disconnected,
};
use twine_daemon::price::{CkbPriceFeed, CkbRates};
use twine_daemon::{CKB_RATE_POLL_SECS, Config, Phase};

const MAX_INFLIGHT_ACTIONS: usize = 32;
/// Longer than the Fiber HTTP timeout (20s) so an in-flight action can finish
/// and keep its event id. A task dropped before that clears the id for retry.
const ACTION_DRAIN: Duration = Duration::from_secs(60);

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
    if let Err(error) = db.forget_unsealed_events() {
        warn!(%error, "failed to drop unsealed event claims");
    }
    info!(network = %config.network, currency = %config.invoice_currency, "fiber");
    info!(coordinator = config.coordinator, "coordinator percent");
    let fiber = Arc::new(HttpFiber::new(
        &config.rpc_url,
        &config.invoice_currency,
        &config.rpc_token,
    )?);
    pin_fiber_node(&db, fiber.as_ref()).await?;
    let donation = match config.donate.clone() {
        Some(donate) => {
            let listener = twine_daemon::donate::bind(donate.addr).await?;
            info!(addr = %donate.addr, "donation listener");
            Some((donate, listener))
        }
        None => {
            info!("donation listener is off");
            None
        }
    };
    let mut engine = Engine::new(db.clone(), fiber.clone());
    engine.set_operator(config.admin.clone(), Some(keys.public_key().to_hex()));
    engine.set_coordinator(config.coordinator);
    engine.arm_watchtower().await?;
    let client = connect(&keys, &config.relays).await?;

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    spawn_shutdown_listener(shutdown_tx);
    if let Some((donate, listener)) = donation {
        let currency = config.invoice_currency.clone();
        let db = db.clone();
        let fiber = fiber.clone();
        let shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            if let Err(error) =
                twine_daemon::donate::serve(listener, donate.token, currency, db, fiber, shutdown)
                    .await
            {
                warn!(%error, "donation listener stopped");
            }
        });
    }

    let polling = Arc::new(Mutex::new(HashSet::new()));
    engine.bind_polls_with_shutdown(client.clone(), keys.clone(), polling, shutdown_rx.clone());
    let (holds, payouts) = engine.resume_trade_ids()?;
    for trade_id in holds.into_iter().chain(payouts) {
        engine.watch(&trade_id)?;
    }

    if let Err(error) = ensure_action_subscription(&client, keys.public_key()).await {
        warn!(%error, "action subscription failed; will retry");
    }
    let rates = Arc::new(Mutex::new(None));
    spawn_ckb_rates(
        client.clone(),
        keys.clone(),
        rates.clone(),
        shutdown_rx.clone(),
    );
    spawn_relay_maintenance(
        client.clone(),
        keys.clone(),
        engine.clone(),
        fiber,
        rates,
        shutdown_rx.clone(),
    );

    let action_permits = Arc::new(Semaphore::new(MAX_INFLIGHT_ACTIONS));

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let mut notifications = client.notifications();
        let shutting_down = loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break true;
                    }
                }
                maybe = notifications.next() => {
                    let Some(notification) = maybe else {
                        break false;
                    };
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
                                    // Keep permanent unwrap/signature failures marked so relays
                                    // do not replay invalid gift wraps on every reconnect.
                                    warn!(%error, %event_id, "rejecting event");
                                    if let Err(seal_error) = engine.db.seal_event(&event_id) {
                                        warn!(%seal_error, %event_id, "failed to seal rejected event");
                                    }
                                    continue;
                                }
                            };
                            let permit = tokio::select! {
                                biased;
                                _ = shutdown_rx.changed() => {
                                    if *shutdown_rx.borrow() {
                                        release_event(&engine.db, &event_id);
                                        break true;
                                    }
                                    match action_permits.clone().acquire_owned().await {
                                        Ok(permit) => permit,
                                        Err(_) => {
                                            release_event(&engine.db, &event_id);
                                            break true;
                                        }
                                    }
                                }
                                result = action_permits.clone().acquire_owned() => {
                                    match result {
                                        Ok(permit) => permit,
                                        Err(_) => {
                                            release_event(&engine.db, &event_id);
                                            break true;
                                        }
                                    }
                                }
                            };
                            let mut claim = InflightEvent {
                                db: engine.db.clone(),
                                event_id,
                                committed: false,
                            };
                            let engine = engine.clone();
                            let client = client.clone();
                            let keys = keys.clone();
                            let action_event = claim.event_id.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let handled = ACTION_EVENT
                                    .scope(
                                        action_event,
                                        engine.handle(&opened.sender, opened.envelope),
                                    )
                                    .await;
                                match handled {
                                    Ok(outbound) => {
                                        claim.committed();
                                        let (succeeded, failed) =
                                            publish_outbounds_detailed(&client, &keys, &outbound)
                                                .await;
                                        if let Err(error) = engine.note_evidence_delivered(&succeeded) {
                                            warn!(
                                                %error,
                                                "solver evidence was published but not marked delivered"
                                            );
                                        }
                                        if !failed.is_empty()
                                            && let Err(error) = engine.db.enqueue_outbounds(&failed)
                                        {
                                            warn!(%error, "failed to enqueue unsent outbounds");
                                        }
                                        if let Err(error) = claim.db.seal_event(&claim.event_id) {
                                            warn!(%error, event_id = %claim.event_id, "failed to seal event");
                                        }
                                    }
                                    Err(error) => {
                                        warn!(%error, event_id = %claim.event_id, "handle failed");
                                    }
                                }
                            });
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
                            if let Err(error) =
                                ensure_action_subscription(&client, keys.public_key()).await
                            {
                                warn!(%error, "action subscription failed; will retry");
                            }
                        }
                        ClientNotification::Shutdown => {
                            warn!("nostr client shut down; opening another");
                            break false;
                        }
                    }
                }
            }
        };
        if shutting_down {
            break;
        }
        warn!("nostr notification stream ended; opening another");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    info!("shutting down; draining in-flight actions");
    let _ = tokio::time::timeout(
        ACTION_DRAIN,
        action_permits.acquire_many(MAX_INFLIGHT_ACTIONS as u32),
    )
    .await;
    client.shutdown().await;
    info!("shutdown complete");
    Ok(())
}

const RELAY_MAINTENANCE: Duration = Duration::from_secs(60);

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn release_event(db: &Db, event_id: &str) {
    if let Err(error) = db.unmark_event(event_id) {
        warn!(%error, %event_id, "failed to unmark event during shutdown");
    }
}

/// Claimed event that `handle` has not finished. Dropping the task, including
/// when shutdown gives up, clears the id so the gift wrap is retried.
struct InflightEvent {
    db: Arc<Db>,
    event_id: String,
    committed: bool,
}

impl InflightEvent {
    fn committed(&mut self) {
        self.committed = true;
    }
}

impl Drop for InflightEvent {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Err(error) = self.db.unmark_event(&self.event_id) {
            warn!(
                %error,
                event_id = %self.event_id,
                "failed to unmark unfinished event"
            );
        }
    }
}

fn spawn_shutdown_listener(tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sigterm) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = sigterm.recv() => {}
                    }
                }
                Err(error) => {
                    warn!(%error, "failed to install SIGTERM handler; listening for Ctrl-C only");
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = tx.send(true);
    });
}

fn spawn_ckb_rates(
    client: Client,
    keys: Keys,
    cache: Arc<Mutex<Option<CkbRates>>>,
    mut shutdown: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut feed = match CkbPriceFeed::from_env() {
            Ok(feed) => feed,
            Err(error) => {
                warn!(%error, "ckb rate client failed");
                return;
            }
        };
        loop {
            if *shutdown.borrow() {
                break;
            }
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
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(CKB_RATE_POLL_SECS)) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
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
    fiber: Arc<HttpFiber>,
    rates: Arc<Mutex<Option<CkbRates>>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let db = engine.db.clone();
    let coordinator = engine.coordinator();
    tokio::spawn(async move {
        let mut published_to = BTreeSet::new();
        let mut reported_down = false;
        let mut last_capacity: Option<HubCapacity> = None;
        loop {
            if *shutdown.borrow() {
                break;
            }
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
            if !up.is_empty() {
                let current_capacity = fiber.hub_capacity().await.ok().flatten();
                if !up.is_subset(&published_to) {
                    let rates = cached_rates(&rates);
                    let solvers = match engine.published_solvers() {
                        Ok(solvers) => Some(solvers),
                        Err(error) => {
                            warn!(%error, "solver list failed; will retry");
                            None
                        }
                    };
                    if let Some(solvers) = solvers {
                        match publish_presence(
                            &client,
                            &keys,
                            &db,
                            &solvers,
                            rates.as_ref(),
                            coordinator,
                            current_capacity.as_ref(),
                        )
                        .await
                        {
                            Ok(None) => published_to.extend(up.clone()),
                            Ok(Some(urls)) => {
                                published_to.extend(urls);
                                last_capacity = current_capacity;
                            }
                            Err(error) => {
                                warn!(%error, "republish after connect failed; will retry");
                                published_to.clear();
                            }
                        }
                    }
                } else if current_capacity != last_capacity
                    && let Some(pubkey) = db.fiber_pubkey().ok().flatten()
                    && let Ok(solvers) = engine.published_solvers()
                {
                    let addresses = db.fiber_addresses().unwrap_or_default();
                    if let Ok(event) = fiber_node_event(
                        &keys,
                        &pubkey,
                        &solvers,
                        &addresses,
                        coordinator,
                        current_capacity.as_ref(),
                    ) && accepted_relays(&client, &event).await.is_ok()
                    {
                        last_capacity = current_capacity;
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
                    let (succeeded, _) =
                        publish_outbounds_detailed(&client, &keys, &outbound).await;
                    if !succeeded.is_empty()
                        && let Err(error) = engine.note_evidence_delivered(&succeeded)
                    {
                        warn!(%error, "solver evidence was published but not marked delivered");
                    }
                }
                flush_outbox(&client, &keys, &engine).await;
            }
            tokio::select! {
                _ = tokio::time::sleep(RELAY_MAINTENANCE) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });
}

async fn flush_outbox(client: &Client, keys: &Keys, engine: &Engine<HttpFiber>) {
    let now = unix_now_secs();
    let due = match engine.db.due_outbounds(now, 50) {
        Ok(due) => due,
        Err(error) => {
            warn!(%error, "outbox lookup failed");
            return;
        }
    };
    for (id, item) in due {
        match publish_one_outbound(client, keys, &item).await {
            Ok(()) => {
                if let Err(error) = engine.note_evidence_delivered(&[item]) {
                    warn!(%error, "failed to note delivered solver evidence from outbox");
                }
                if let Err(error) = engine.db.delete_outbound(id) {
                    warn!(%error, outbox_id = id, "failed to delete sent outbox item");
                }
            }
            Err(error) => {
                warn!(%error, outbox_id = id, "outbox publish retry failed");
                if let Err(bump_err) = engine.db.bump_outbound_retry(id, now) {
                    warn!(%bump_err, outbox_id = id, "failed to bump outbox retry");
                }
            }
        }
    }
}

/// `None` when there was nothing to publish. `Some` is the relays that stored
/// every event. A relay that missed one is left out so the next pass tries it.
async fn publish_presence(
    client: &Client,
    keys: &Keys,
    db: &Db,
    solvers: &[twine_daemon::PublishedSolver],
    rates: Option<&CkbRates>,
    coordinator: u64,
    capacity: Option<&HubCapacity>,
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
            let event =
                fiber_node_event(keys, &pubkey, solvers, &addresses, coordinator, capacity)?;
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
