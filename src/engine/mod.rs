use crate::constant::FIBER_POLL_SECS;
use crate::db::Db;
use crate::fiber::FiberRpc;
use crate::nostr::publish_outbounds_detailed;
use crate::state::trade_actor;
use crate::types::{Actor, CANCELED, ClientAction, Envelope, Outbound, Phase};
use crate::types::{Order, Trade};
use crate::util::unix_now;
use anyhow::{Result, anyhow, bail};
use nostr_sdk::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch};
use tracing::warn;

mod hold;
mod payout;
mod route;
mod rules;

#[cfg(test)]
mod support;
#[cfg(test)]
mod tests;

pub(crate) use rules::{
    RECORD_ALREADY, WINDOW_ENDED, cant_do, fiat_owed_timeout, party_replies, release_refusal,
};

#[derive(Clone, Copy, Debug)]
pub enum PollKind {
    Hold,
    Payout,
}

#[derive(Clone)]
struct PollHub {
    client: Client,
    keys: Keys,
    polling: Arc<Mutex<HashSet<String>>>,
    shutdown: Option<watch::Receiver<bool>>,
}

type TradeLockMap = Arc<Mutex<HashMap<String, Weak<AsyncMutex<()>>>>>;

pub struct Engine<F> {
    pub db: Arc<Db>,
    pub(crate) fiber: Arc<F>,
    pub(crate) admin: Option<String>,
    pub(crate) daemon_pubkey: Option<String>,
    /// Percent of the trade the hub collects.
    pub(crate) coordinator: u64,
    polls: Arc<Mutex<Option<PollHub>>>,
    trade_locks: TradeLockMap,
}

impl<F> Clone for Engine<F> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            fiber: self.fiber.clone(),
            admin: self.admin.clone(),
            daemon_pubkey: self.daemon_pubkey.clone(),
            coordinator: self.coordinator,
            polls: self.polls.clone(),
            trade_locks: self.trade_locks.clone(),
        }
    }
}

impl<F: FiberRpc + 'static> Engine<F> {
    pub(crate) fn solver_is(&self, sender: &str) -> bool {
        self.db.solver_permission(sender).ok().flatten().is_some()
    }

    pub(crate) fn has_solver(&self) -> bool {
        self.db
            .list_solvers()
            .ok()
            .is_some_and(|solvers| !solvers.is_empty())
    }

    pub fn daemon_is(&self, pubkey: &str) -> bool {
        self.daemon_pubkey
            .as_deref()
            .is_some_and(|daemon| crate::state::same_nostr(daemon, pubkey))
    }

    pub fn published_solvers(&self) -> Result<Vec<crate::types::PublishedSolver>> {
        self.db.list_solvers()
    }

    pub(crate) async fn fiber_announcement(&self) -> Result<Option<Outbound>> {
        let Some(pubkey) = self.db.fiber_pubkey()? else {
            return Ok(None);
        };
        let capacity = self.fiber.hub_capacity().await.ok().flatten();
        Ok(Some(Outbound::FiberNode(
            crate::types::FiberNodeAnnouncement {
                pubkey,
                solvers: self.db.list_solvers()?,
                addresses: self.db.fiber_addresses()?,
                coordinator: self.coordinator,
                capacity,
            },
        )))
    }

    pub fn set_operator(&mut self, admin: Option<String>, daemon_pubkey: Option<String>) {
        self.admin = admin;
        self.daemon_pubkey = daemon_pubkey;
    }

    pub fn set_coordinator(&mut self, coordinator: u64) {
        self.coordinator = coordinator;
    }

    pub fn coordinator(&self) -> u64 {
        self.coordinator
    }

    pub fn new(db: Arc<Db>, fiber: Arc<F>) -> Self {
        Self {
            db,
            fiber,
            admin: None,
            daemon_pubkey: None,
            coordinator: 0,
            polls: Arc::new(Mutex::new(None)),
            trade_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn lock_trade(&self, trade_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.trade_locks.lock().expect("trade locks");
            if map.len() > 64 {
                map.retain(|_, weak| weak.strong_count() > 0);
            }
            if let Some(existing) = map.get(trade_id).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(AsyncMutex::new(()));
                map.insert(trade_id.to_string(), Arc::downgrade(&created));
                created
            }
        };
        lock.lock_owned().await
    }

    /// Solver notices still waiting on a relay. Each one goes to the solver who took the case.
    pub fn pending_evidence_outbounds(&self) -> Result<Vec<Outbound>> {
        crate::app::dispute::pending_evidence_outbounds(&self.db)
    }

    /// The solver notice in `outbound` reached a relay. Later passes leave it alone.
    pub fn note_evidence_delivered(&self, outbound: &[Outbound]) -> Result<()> {
        for item in outbound {
            let Outbound::Reply { to, envelope } = item else {
                continue;
            };
            let shared = envelope
                .payload
                .as_ref()
                .is_some_and(|payload| payload.get("disclosures").is_some());
            if !shared {
                continue;
            }
            let Some(trade_id) = envelope.trade_id.as_deref() else {
                continue;
            };
            let Some(solver) = self.db.assigned_solver(trade_id)? else {
                continue;
            };
            if !crate::state::same_nostr(to, &solver) {
                continue;
            }
            self.db.clear_evidence_pending(trade_id)?;
        }
        Ok(())
    }

    /// Nostr client used to publish what the hold and payout polls learn.
    /// Without this, `watch` does nothing. Tests leave it unset.
    pub fn bind_polls(&self, client: Client, keys: Keys, polling: Arc<Mutex<HashSet<String>>>) {
        *self.polls.lock().expect("polls") = Some(PollHub {
            client,
            keys,
            polling,
            shutdown: None,
        });
    }

    pub fn bind_polls_with_shutdown(
        &self,
        client: Client,
        keys: Keys,
        polling: Arc<Mutex<HashSet<String>>>,
        shutdown: watch::Receiver<bool>,
    ) {
        *self.polls.lock().expect("polls") = Some(PollHub {
            client,
            keys,
            polling,
            shutdown: Some(shutdown),
        });
    }

    /// Start the Fiber watch for a trade that is still open.
    /// A releasing trade also starts the payout watch.
    pub fn watch(&self, trade_id: &str) -> Result<()> {
        let hub = self.polls.lock().expect("polls").clone();
        let Some(hub) = hub else {
            return Ok(());
        };
        let Some(trade) = self.db.get_trade(trade_id)? else {
            return Ok(());
        };
        let phase = trade.phase()?;
        if phase.watched() || phase == Phase::WaitingInvoice {
            self.spawn_poll(
                PollKind::Hold,
                hub.client.clone(),
                hub.keys.clone(),
                trade_id.to_string(),
                hub.polling.clone(),
                hub.shutdown.clone(),
            );
        }
        if phase == Phase::Releasing || phase == Phase::AwaitingInvoice {
            self.spawn_poll(
                PollKind::Payout,
                hub.client,
                hub.keys,
                trade_id.to_string(),
                hub.polling,
                hub.shutdown,
            );
        }
        Ok(())
    }

    /// Re-register a preimage only after a payout has revealed it.
    /// An open hold has no preimage until the buyer is paid. That is the point.
    pub async fn arm_watchtower(&self) -> Result<()> {
        for trade in self.db.trades_in_states(Phase::watched_phases())? {
            if trade.phase()? == Phase::Refunding {
                if self.preimage_pending(&trade)? {
                    self.settle_hold(&trade, None).await?;
                }
                continue;
            }
            let Some(hash) = trade.hold_payment_hash.as_deref() else {
                bail!("trade {} is open without a hold hash", trade.id);
            };
            let Some(preimage) = self.db.get_preimage(hash)? else {
                continue;
            };
            self.fiber
                .create_preimage(hash, &preimage)
                .await
                .map_err(|error| {
                    anyhow!(
                        "watchtower create_preimage failed for trade {}: {error}",
                        trade.id
                    )
                })?;
        }
        Ok(())
    }

    pub fn resume_trade_ids(&self) -> Result<(Vec<String>, Vec<String>)> {
        let holds = {
            let mut ids: Vec<String> = self
                .db
                .trades_in_states(Phase::watched_phases())?
                .into_iter()
                .map(|trade| trade.id)
                .collect();
            ids.extend(
                self.db
                    .trades_in_states(&[Phase::WaitingInvoice])?
                    .into_iter()
                    .map(|trade| trade.id),
            );
            ids
        };
        let payouts = self
            .db
            .trades_in_states(&[Phase::Releasing, Phase::AwaitingInvoice])?
            .into_iter()
            .map(|trade| trade.id)
            .collect();
        Ok((holds, payouts))
    }

    pub async fn handle(&self, sender: &str, envelope: Envelope) -> Result<Vec<Outbound>> {
        let action = envelope.client_action();
        let _trade_guard = if matches!(
            action,
            Some(
                ClientAction::PayoutInvoice
                    | ClientAction::FiatSent
                    | ClientAction::Release
                    | ClientAction::Cancel
                    | ClientAction::Dispute
                    | ClientAction::Resolve
                    | ClientAction::TakeDispute
            )
        ) {
            match envelope.trade_id.as_deref() {
                Some(trade_id) => Some(self.lock_trade(trade_id).await),
                None => None,
            }
        } else {
            None
        };
        match action {
            Some(ClientAction::NewOrder) => {
                crate::app::new_order::on_new_order(self, sender, envelope).await
            }
            Some(ClientAction::Take) => crate::app::take::on_take(self, sender, envelope).await,
            Some(ClientAction::PayoutInvoice) => {
                crate::app::payout_invoice::on_payout_invoice(self, sender, envelope).await
            }
            Some(ClientAction::FiatSent) => {
                crate::app::fiat_sent::on_fiat_sent(self, sender, envelope).await
            }
            Some(ClientAction::Release) => {
                crate::app::release::on_release(self, sender, envelope).await
            }
            Some(ClientAction::Cancel) => {
                crate::app::cancel::on_cancel(self, sender, envelope).await
            }
            Some(ClientAction::Dispute) => {
                crate::app::dispute::on_dispute(self, sender, envelope).await
            }
            Some(ClientAction::Resolve) => {
                crate::app::resolve::on_resolve(self, sender, envelope).await
            }
            Some(ClientAction::MyTrades) => crate::app::my_trades::on_my_trades(self, sender),
            Some(ClientAction::AddSolver) => {
                crate::app::solver_admin::on_add_solver(self, sender, envelope).await
            }
            Some(ClientAction::RemoveSolver) => {
                crate::app::solver_admin::on_remove_solver(self, sender, envelope).await
            }
            Some(ClientAction::SetSolver) => {
                crate::app::solver_admin::on_set_solver(self, sender, envelope).await
            }
            Some(ClientAction::TakeDispute) => {
                crate::app::take_dispute::on_take_dispute(self, sender, envelope)
            }
            None => Ok(vec![cant_do(
                sender,
                envelope.trade_id.clone(),
                "unknown action",
            )]),
        }
    }

    pub(crate) async fn complete_cancel(
        &self,
        order: &Order,
        trade: &Trade,
    ) -> Result<Vec<Outbound>> {
        if !self.finish_terminal(order, trade, Phase::Canceled)? {
            return Ok(Vec::new());
        }
        if let Err(error) = self.drop_preimage(trade).await {
            warn!(%error, trade_id = %trade.id, "remove preimage");
        }
        let order = self.require_order(&order.id)?;
        let mut outbound = party_replies(trade, Envelope::new(CANCELED).with_trade(&trade.id));
        outbound.insert(0, Outbound::PublicOrder(order.public()));
        Ok(outbound)
    }

    pub(super) fn preimage_pending(&self, trade: &Trade) -> Result<bool> {
        let Some(hash) = trade.hold_payment_hash.as_deref() else {
            return Ok(false);
        };
        Ok(self.db.get_preimage(hash)?.is_some())
    }

    pub(crate) fn finish_terminal(
        &self,
        order: &Order,
        trade: &Trade,
        phase: Phase,
    ) -> Result<bool> {
        let restore = phase.returns_slice().then_some(trade.shannons);
        self.db
            .finish_trade(&order.id, &trade.id, phase.as_str(), restore)
    }

    /// Conditional release. `Err(reason)` is the refusal when the row did not move.
    pub(crate) fn start_release(&self, trade_id: &str) -> Result<Result<(), &'static str>> {
        let now = unix_now();
        if self.db.begin_release(trade_id, now)? {
            return Ok(Ok(()));
        }
        let Some(trade) = self.db.get_trade(trade_id)? else {
            bail!("trade {trade_id} not found");
        };
        if trade.phase()? == Phase::Releasing {
            return Ok(Ok(()));
        }
        Ok(Err(release_refusal(&trade, now).unwrap_or(
            "release is only valid after fiat is sent or during a dispute",
        )))
    }

    pub(crate) fn trade_actor(&self, trade: &Trade, sender: &str) -> Actor {
        let assigned = self.db.assigned_solver(&trade.id).ok().flatten();
        let live =
            assigned.filter(|pubkey| self.db.solver_permission(pubkey).ok().flatten().is_some());
        let solver = match live {
            Some(assigned) => Some(assigned),
            None if self.db.solver_permission(sender).ok().flatten()
                == Some(crate::types::SolverPermission::ReadWrite) =>
            {
                Some(sender.to_string())
            }
            None => None,
        };
        trade_actor(
            &trade.seller_nostr,
            &trade.buyer_nostr,
            solver.as_deref(),
            sender,
        )
    }

    pub(crate) fn require_order(&self, id: &str) -> Result<Order> {
        self.db
            .get_order(id)?
            .ok_or_else(|| anyhow!("order {id} not found"))
    }

    fn spawn_poll(
        &self,
        kind: PollKind,
        client: Client,
        keys: Keys,
        trade_id: String,
        polling: Arc<Mutex<HashSet<String>>>,
        mut shutdown: Option<watch::Receiver<bool>>,
    ) {
        let key = match kind {
            PollKind::Hold => format!("hold:{trade_id}"),
            PollKind::Payout => format!("pay:{trade_id}"),
        };
        if !polling.lock().expect("poll").insert(key.clone()) {
            return;
        }
        let engine = self.clone();
        tokio::spawn(async move {
            loop {
                if shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
                    break;
                }
                let result = match kind {
                    PollKind::Hold => engine.on_hold_status(&trade_id).await,
                    PollKind::Payout => engine.on_payout_status(&trade_id).await,
                };
                match result {
                    Ok(outbound) => {
                        if !outbound.is_empty() {
                            let (succeeded, failed) =
                                publish_outbounds_detailed(&client, &keys, &outbound).await;
                            if let Err(error) = engine.note_evidence_delivered(&succeeded) {
                                warn!(%error, trade_id, "note evidence delivered failed");
                            }
                            if !failed.is_empty()
                                && let Err(error) = engine.db.enqueue_outbounds(&failed)
                            {
                                warn!(%error, trade_id, "failed to enqueue unsent outbounds");
                            }
                        }
                    }
                    Err(error) => warn!(%error, trade_id, ?kind, "fiber poll"),
                }
                let stay = match engine.db.get_trade(&trade_id) {
                    Ok(Some(trade)) => match (kind, trade.phase().ok()) {
                        (PollKind::Hold, Some(phase))
                            if phase.watched() || phase == Phase::WaitingInvoice =>
                        {
                            true
                        }
                        (PollKind::Payout, Some(Phase::Releasing | Phase::AwaitingInvoice)) => true,
                        _ => false,
                    },
                    _ => false,
                };
                if !stay {
                    break;
                }
                match shutdown.as_mut() {
                    Some(rx) => {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(FIBER_POLL_SECS)) => {}
                            _ = rx.changed() => {
                                if *rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                    None => tokio::time::sleep(Duration::from_secs(FIBER_POLL_SECS)).await,
                }
            }
            polling.lock().expect("poll").remove(&key);
        });
    }
}
