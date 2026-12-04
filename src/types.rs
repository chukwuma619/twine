use crate::constant::{INVOICE_EXPIRY_SECS, RELEASE_GRACE_SECS};
use crate::util::{fiat_deadline_secs, payout_deadline_secs, shannons_to_ckb_string};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Pending,
    WaitingInvoice,
    WaitingHold,
    AwaitingRoute,
    WaitingFiat,
    FiatSent,
    Releasing,
    AwaitingInvoice,
    Refunding,
    Settled,
    Canceled,
    Expired,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::WaitingInvoice => "waiting-invoice",
            Self::WaitingHold => "waiting-hold",
            Self::AwaitingRoute => "awaiting-route",
            Self::WaitingFiat => "waiting-fiat",
            Self::FiatSent => "fiat-sent",
            Self::Releasing => "releasing",
            Self::AwaitingInvoice => "awaiting-invoice",
            Self::Refunding => "refunding",
            Self::Settled => "settled",
            Self::Canceled => "canceled",
            Self::Expired => "expired",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "waiting-invoice" => Some(Self::WaitingInvoice),
            "waiting-hold" => Some(Self::WaitingHold),
            "awaiting-route" => Some(Self::AwaitingRoute),
            "waiting-fiat" => Some(Self::WaitingFiat),
            "fiat-sent" => Some(Self::FiatSent),
            "releasing" => Some(Self::Releasing),
            "awaiting-invoice" => Some(Self::AwaitingInvoice),
            "refunding" => Some(Self::Refunding),
            "settled" => Some(Self::Settled),
            "canceled" => Some(Self::Canceled),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    /// Hold is still locked, or the daemon is still waiting on that hold.
    pub fn watched(self) -> bool {
        matches!(
            self,
            Self::WaitingHold
                | Self::AwaitingRoute
                | Self::WaitingFiat
                | Self::FiatSent
                | Self::Releasing
                | Self::AwaitingInvoice
                | Self::Refunding
        )
    }

    pub fn watched_phases() -> &'static [Phase] {
        &[
            Self::WaitingHold,
            Self::AwaitingRoute,
            Self::WaitingFiat,
            Self::FiatSent,
            Self::Releasing,
            Self::AwaitingInvoice,
            Self::Refunding,
        ]
    }

    /// A slice is reserved. Includes `waiting-invoice`, where no hold exists yet.
    /// A second take is refused until this one is settled, canceled, or expired.
    pub fn open_phases() -> &'static [Phase] {
        &[
            Self::WaitingInvoice,
            Self::WaitingHold,
            Self::AwaitingRoute,
            Self::WaitingFiat,
            Self::FiatSent,
            Self::Releasing,
            Self::AwaitingInvoice,
            Self::Refunding,
        ]
    }

    pub fn returns_slice(self) -> bool {
        matches!(self, Self::Canceled | Self::Expired)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderStatus {
    Open,
    Canceled,
}

impl OrderStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Canceled => "canceled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "canceled" => Some(Self::Canceled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Sell,
    Buy,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sell => "sell",
            Self::Buy => "buy",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sell" => Some(Self::Sell),
            "buy" => Some(Self::Buy),
            _ => None,
        }
    }
}

/// The maker posted the order. On a trade, seller and buyer are the CKB sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    Maker,
    Seller,
    Buyer,
    Solver,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvoiceStatus {
    Open,
    Cancelled,
    Expired,
    Received,
    Paid,
}

impl InvoiceStatus {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "Open" => Some(Self::Open),
            "Cancelled" | "Canceled" => Some(Self::Cancelled),
            "Expired" => Some(Self::Expired),
            "Received" => Some(Self::Received),
            "Paid" => Some(Self::Paid),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Ok(Phase),
    NoOp,
    Reject(&'static str),
}

pub const NEW_ORDER: &str = "new-order";
pub const TAKE: &str = "take";
pub const PAYOUT_INVOICE: &str = "payout-invoice";
pub const FIAT_SENT: &str = "fiat-sent";
pub const RELEASE: &str = "release";
pub const CANCEL: &str = "cancel";
pub const DISPUTE: &str = "dispute";
pub const RESOLVE: &str = "resolve";
pub const MY_TRADES: &str = "my-trades";
pub const ADD_SOLVER: &str = "add-solver";
pub const REMOVE_SOLVER: &str = "remove-solver";
pub const SET_SOLVER: &str = "set-solver";
pub const TAKE_DISPUTE: &str = "take-dispute";

pub const SOLVER_READ: &str = "read";
pub const SOLVER_READ_WRITE: &str = "read-write";

pub const PAY_INVOICE: &str = "pay-invoice";
pub const NEED_ROUTE: &str = "need-route";
pub const WAITING_FIAT: &str = "waiting-fiat";
pub const TRADE_RECORD: &str = "trade-record";

pub const OUTCOME_FIAT_OWED: &str = "fiat-owed";
pub const OUTCOME_BUYER_UNPAID: &str = "buyer-unpaid";
pub const OUTCOME_UNRESOLVED: &str = "unresolved";
pub const OUTCOME_SETTLED: &str = "settled";

pub const FIAT_SENT_OK: &str = "fiat-sent-ok";
pub const NEW_INVOICE: &str = "new-invoice";
pub const DISPUTED: &str = "disputed";

pub const DISPUTE_INITIATED: &str = "initiated";
pub const DISPUTE_IN_PROGRESS: &str = "in-progress";
pub const DISPUTE_RELEASED: &str = "released";
pub const DISPUTE_AWARDED: &str = "awarded";
pub const DISPUTE_BUYER_UNPAID: &str = "buyer-unpaid";
pub const DISPUTE_FIAT_OWED: &str = "fiat-owed";

pub const DISPUTE_BY_BUYER: &str = "buyer";
pub const DISPUTE_BY_SELLER: &str = "seller";
pub const DISPUTE_BY_AUTO: &str = "auto";

pub const RESOLUTION_SELLER_RELEASE: &str = "seller-release";
pub const RESOLUTION_SOLVER_AWARD: &str = "solver-award";
pub const RESOLUTION_BUYER_UNPAID: &str = "buyer-unpaid";
pub const RESOLUTION_FIAT_OWED: &str = "fiat-owed";

pub const REFUNDING: &str = "refunding";
pub const RELEASING: &str = "releasing";
pub const SETTLED: &str = "settled";
pub const CANCELED: &str = "canceled";
pub const EXPIRED: &str = "expired";
pub const CANT_DO: &str = "cant-do";
pub const TRADES: &str = "trades";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAction {
    NewOrder,
    Take,
    PayoutInvoice,
    FiatSent,
    Release,
    Cancel,
    Dispute,
    Resolve,
    MyTrades,
    AddSolver,
    RemoveSolver,
    SetSolver,
    TakeDispute,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trade_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

impl Envelope {
    pub fn new(action: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            trade_id: None,
            payload: None,
        }
    }

    pub fn with_trade(mut self, trade_id: impl Into<String>) -> Self {
        self.trade_id = Some(trade_id.into());
        self
    }

    pub fn with_payload<T: Serialize>(mut self, payload: T) -> Result<Self, serde_json::Error> {
        self.payload = Some(serde_json::to_value(payload)?);
        Ok(self)
    }

    pub fn client_action(&self) -> Option<ClientAction> {
        match self.action.as_str() {
            NEW_ORDER => Some(ClientAction::NewOrder),
            TAKE => Some(ClientAction::Take),
            PAYOUT_INVOICE => Some(ClientAction::PayoutInvoice),
            FIAT_SENT => Some(ClientAction::FiatSent),
            RELEASE => Some(ClientAction::Release),
            CANCEL => Some(ClientAction::Cancel),
            DISPUTE => Some(ClientAction::Dispute),
            RESOLVE => Some(ClientAction::Resolve),
            MY_TRADES => Some(ClientAction::MyTrades),
            ADD_SOLVER => Some(ClientAction::AddSolver),
            REMOVE_SOLVER => Some(ClientAction::RemoveSolver),
            SET_SOLVER => Some(ClientAction::SetSolver),
            TAKE_DISPUTE => Some(ClientAction::TakeDispute),
            _ => None,
        }
    }

    pub fn decode_payload<T: for<'de> Deserialize<'de>>(&self) -> Result<T, serde_json::Error> {
        match &self.payload {
            Some(value) => serde_json::from_value(value.clone()),
            None => serde_json::from_value(serde_json::Value::Null),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewOrderPayload {
    /// `sell`. A post offers CKB.
    pub side: String,
    pub available_ckb: String,
    pub fiat_currency: String,
    pub price_per_ckb: String,
    pub min: String,
    pub max: String,
    pub payment_method: String,
}

/// Someone joining a sell post. The taker buys CKB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakePayload {
    pub order_id: String,
    pub fiat_amount: String,
    /// Buyer's payout invoice. Required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoice: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayoutInvoicePayload {
    pub invoice: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiatSentPayload {
    /// Empty keeps the invoice already stored on the trade.
    #[serde(default)]
    pub invoice: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisputePayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoice: Option<String>,
    /// NIP-44 v2 ciphertext of this trade's chat key, addressed to the solver.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub solver_evidence: Vec<String>,
}

/// Admin appointment. `permission` defaults to read-write on `add-solver`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SolverAdminPayload {
    pub solver: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolverPermission {
    Read,
    ReadWrite,
}

impl SolverPermission {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            crate::types::SOLVER_READ => Some(Self::Read),
            crate::types::SOLVER_READ_WRITE => Some(Self::ReadWrite),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => crate::types::SOLVER_READ,
            Self::ReadWrite => crate::types::SOLVER_READ_WRITE,
        }
    }
}

/// One appointed solver on the kind `31421` announcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedSolver {
    pub pubkey: String,
    pub permission: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiberNodeAnnouncement {
    pub pubkey: String,
    pub solvers: Vec<PublishedSolver>,
    pub addresses: Vec<String>,
    /// Percent collected on a trade.
    pub coordinator: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<crate::fiber::HubCapacity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvePayload {
    pub winner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_challenge: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewInvoicePayload {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayInvoicePayload {
    pub invoice: String,
    pub amount_shannons: String,
    /// Buyer invoice amount. The trade minus the buyer's half.
    pub invoice_shannons: String,
    pub lock_shannons: String,
    pub routing_budget_shannons: String,
    /// Both fee halves.
    pub fee_shannons: String,
    pub buyer_fee_shannons: String,
    pub seller_fee_shannons: String,
    pub order_id: String,
    pub seller_nostr: String,
    pub buyer_nostr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_by: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_ends_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CantDoPayload {
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Outbound {
    Reply { to: String, envelope: Envelope },
    PublicOrder(PublicOrder),
    TradeRecord(TradeRecord),
    FiberNode(FiberNodeAnnouncement),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicOrder {
    pub order_id: String,
    pub side: String,
    pub maker_nostr_pubkey: String,
    pub available_ckb: String,
    pub fiat_currency: String,
    pub price_per_ckb: String,
    pub min: String,
    pub max: String,
    pub hold_hours: u64,
    /// `open` or `canceled`. A filled post stays `open` with `available_ckb` at 0.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_ckb: Option<String>,
    /// How the buyer pays. On the public book. The account is not.
    #[serde(default)]
    pub payment_method: String,
}

/// One published outcome for a trade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeRecord {
    pub trade_id: String,
    pub seller_nostr: String,
    pub buyer_nostr: String,
    pub fiat_amount: String,
    pub fiat_currency: String,
    /// `settled`, `fiat-owed`, `buyer-unpaid`, or `unresolved`.
    pub outcome: String,
    /// Who ended it: `seller-release`, `solver-award`, `buyer-unpaid`, or `fiat-owed`.
    pub resolution: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeRecordNotice {
    pub outcome: String,
    pub resolution: String,
}

impl TradeRecord {
    pub fn fiat_owed(trade: &Trade, fiat_currency: &str, resolution: &str) -> Self {
        Self::record(
            trade,
            fiat_currency,
            crate::types::OUTCOME_FIAT_OWED,
            resolution,
        )
    }

    pub fn buyer_unpaid(trade: &Trade, fiat_currency: &str, resolution: &str) -> Self {
        Self::record(
            trade,
            fiat_currency,
            crate::types::OUTCOME_BUYER_UNPAID,
            resolution,
        )
    }

    pub fn unresolved(trade: &Trade, fiat_currency: &str, resolution: &str) -> Self {
        Self::record(
            trade,
            fiat_currency,
            crate::types::OUTCOME_UNRESOLVED,
            resolution,
        )
    }

    pub fn settled(trade: &Trade, fiat_currency: &str, resolution: &str) -> Self {
        Self::record(
            trade,
            fiat_currency,
            crate::types::OUTCOME_SETTLED,
            resolution,
        )
    }

    fn record(trade: &Trade, fiat_currency: &str, outcome: &str, resolution: &str) -> Self {
        Self {
            trade_id: trade.id.clone(),
            seller_nostr: trade.seller_nostr.clone(),
            buyer_nostr: trade.buyer_nostr.clone(),
            fiat_amount: trade.fiat_amount.clone(),
            fiat_currency: fiat_currency.to_string(),
            outcome: outcome.to_string(),
            resolution: resolution.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiatSentOkPayload {
    pub release_by: i64,
    pub solver_window_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingFiatPayload {
    pub fiat_amount: String,
    pub fiat_currency: String,
    pub reference: String,
    pub seller_nostr: String,
    pub buyer_nostr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pay_by: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_by: Option<i64>,
    /// Method label from the post. The same text for the whole trade.
    #[serde(default)]
    pub payment_method: String,
}

impl WaitingFiatPayload {
    pub fn from_trade(trade: &Trade, fiat_currency: &str, payment_method: &str) -> Self {
        Self {
            fiat_amount: trade.fiat_amount.clone(),
            fiat_currency: fiat_currency.to_string(),
            reference: trade.id.clone(),
            seller_nostr: trade.seller_nostr.clone(),
            buyer_nostr: trade.buyer_nostr.clone(),
            pay_by: trade.pay_by(),
            release_by: trade.release_by(),
            payment_method: payment_method.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisputedPayload {
    /// `null` means no solver holds the case. The field is always sent.
    #[serde(default)]
    pub solver: Option<String>,
    /// `initiated`, `in-progress`, `released`, `awarded`, `buyer-unpaid`, or `fiat-owed`.
    pub status: String,
    /// `buyer`, `seller`, or `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// One question for this party. The daemon writes it and does not receive the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// Sent only to the buyer. It belongs inside the sealed chat, not in the solver's copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_challenge: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeSnapshot {
    pub trade_id: String,
    pub order_id: String,
    pub state: String,
    pub seller_nostr: String,
    pub buyer_nostr: String,
    pub fiat_amount: String,
    pub fiat_currency: String,
    pub amount_shannons: String,
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_invoice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payout_invoice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_by: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_ends_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pay_by: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_by: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Method label from the post. Public, so a reload can show it before fiat opens.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payment_method: String,
    /// Solver who holds a dispute. `null` when nobody does, including when none is open.
    #[serde(default)]
    pub solver: Option<String>,
    /// `initiated` or `in-progress` while open. A closed status names how it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispute_status: Option<String>,
    /// `buyer`, `seller`, or `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispute_by: Option<String>,
    /// `seller-release`, `solver-award`, `buyer-unpaid`, or `fiat-owed`, once written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// Percent frozen when the trade opened.
    #[serde(default)]
    pub coordinator: u64,
}

impl TradeSnapshot {
    pub fn from_trade(
        trade: &Trade,
        fiat_currency: &str,
        hold_secs: u64,
        payment_method: &str,
        solver: Option<String>,
    ) -> Self {
        let terminal = trade.phase().ok().is_some_and(|phase| {
            matches!(phase, Phase::Settled | Phase::Canceled | Phase::Expired)
        });
        Self {
            trade_id: trade.id.clone(),
            order_id: trade.order_id.clone(),
            state: trade.state.clone(),
            seller_nostr: trade.seller_nostr.clone(),
            buyer_nostr: trade.buyer_nostr.clone(),
            fiat_amount: trade.fiat_amount.clone(),
            fiat_currency: fiat_currency.to_string(),
            amount_shannons: trade.shannons.to_string(),
            reference: trade.id.clone(),
            hold_invoice: if terminal {
                None
            } else {
                trade.hold_invoice.clone()
            },
            payout_invoice: if terminal {
                None
            } else {
                trade.payout_invoice.clone()
            },
            lock_by: trade.lock_by(),
            hold_ends_at: trade.hold_ends_at(hold_secs),
            pay_by: trade.pay_by(),
            release_by: trade.release_by(),
            outcome: trade.outcome.clone(),
            payment_method: payment_method.to_string(),
            solver,
            dispute_status: trade.dispute_status.clone(),
            dispute_by: trade.dispute_by.clone(),
            resolution: trade.resolution.clone(),
            coordinator: trade.coordinator,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradesPayload {
    pub trades: Vec<TradeSnapshot>,
}

#[derive(Clone, Debug)]
pub struct Order {
    pub id: String,
    pub side: String,
    pub maker_nostr: String,
    pub maker_fiber: String,
    pub available_shannons: u128,
    pub fiat_currency: String,
    pub price_per_ckb: String,
    pub min: String,
    pub max: String,
    pub status: String,
    pub hold_secs: u64,
    pub reserved_shannons: u128,
    pub payment_method: String,
}

impl Order {
    pub fn public(&self) -> PublicOrder {
        PublicOrder {
            order_id: self.id.clone(),
            side: self.side.clone(),
            maker_nostr_pubkey: self.maker_nostr.clone(),
            available_ckb: shannons_to_ckb_string(self.available_shannons),
            fiat_currency: self.fiat_currency.clone(),
            price_per_ckb: self.price_per_ckb.clone(),
            min: self.min.clone(),
            max: self.max.clone(),
            hold_hours: self.hold_secs / 3_600,
            status: self.status.clone(),
            reserved_ckb: Some(shannons_to_ckb_string(self.reserved_shannons)),
            payment_method: self.payment_method.clone(),
        }
    }

    pub fn is_open(&self) -> bool {
        OrderStatus::parse(&self.status) == Some(OrderStatus::Open)
    }
}

#[derive(Clone, Debug)]
pub struct Trade {
    pub id: String,
    pub order_id: String,
    pub seller_nostr: String,
    pub seller_fiber: String,
    pub buyer_nostr: String,
    pub buyer_fiber: String,
    pub fiat_amount: String,
    pub shannons: u128,
    pub state: String,
    pub hold_payment_hash: Option<String>,
    pub hold_invoice: Option<String>,
    pub payout_invoice: Option<String>,
    pub payout_payment_hash: Option<String>,
    pub hold_received_at: Option<i64>,
    pub hold_created_at: Option<i64>,
    pub buyer_fiber_addr: Option<String>,
    /// Inbound TLC expiry in milliseconds.
    pub hold_expires_at_ms: Option<i64>,
    /// Claim margin derived from the inbound channel's `tlc_expiry_delta`.
    pub claim_margin_ms: Option<u64>,
    /// Buyer payout invoice `final_htlc_minimum_expiry_delta`.
    pub final_tlc_expiry_delta_ms: Option<u64>,
    /// Seller released, the solver recorded that fiat arrived, or the solver
    /// window ended after fiat was marked sent. A `fiat-sent` click does not set this.
    pub fiat_acknowledged: bool,
    /// Fiat instructions were offered (`waiting-fiat` or later). Gates dispute `fiat-sent`.
    pub fiat_opened: bool,
    /// Unix seconds when the buyer marked fiat sent. Starts the release grace.
    pub fiat_sent_at: Option<i64>,
    /// The solver returned the challenge that was inside the buyer's sealed chat.
    pub chat_key_shared: bool,
    /// Random challenge for the current solver. Only the buyer's reply carries it.
    pub seal_challenge: Option<String>,
    /// The release-grace notice has already been sent.
    pub release_prompted: bool,
    /// `settled`, `fiat-owed`, `buyer-unpaid`, or `unresolved`, once that record is published.
    pub outcome: Option<String>,
    /// `initiated` or `in-progress` while a dispute is open. A later status is how it ended.
    pub dispute_status: Option<String>,
    /// `buyer`, `seller`, or `auto`.
    pub dispute_by: Option<String>,
    /// `seller-release`, `solver-award`, `buyer-unpaid`, or `fiat-owed`.
    pub resolution: Option<String>,
    /// Percent frozen when the trade opened. Later changes to `TWINE_COORDINATOR_FEE` do not apply.
    pub coordinator: u64,
}

impl Trade {
    pub fn phase(&self) -> Result<Phase> {
        Phase::parse(&self.state).ok_or_else(|| anyhow!("unknown trade state {}", self.state))
    }

    /// A solver can still take this case, or the one who holds it can still decide.
    pub fn dispute_open(&self) -> bool {
        matches!(
            self.dispute_status.as_deref(),
            Some(crate::types::DISPUTE_INITIATED) | Some(crate::types::DISPUTE_IN_PROGRESS)
        )
    }

    pub fn lock_by(&self) -> Option<i64> {
        self.hold_created_at
            .map(|at| at + INVOICE_EXPIRY_SECS as i64)
    }

    /// TLC expiry once locked. Before that, the invoice's requested hold.
    pub fn hold_ends_at(&self, hold_secs: u64) -> Option<i64> {
        if let Some(expires_at_ms) = self.hold_expires_at_ms {
            return Some(expires_at_ms / 1000);
        }
        self.hold_created_at.map(|at| at + hold_secs as i64)
    }

    pub fn claim_margin_ms(&self) -> u64 {
        self.claim_margin_ms
            .unwrap_or(crate::constant::CLAIM_MARGIN_MS)
    }

    pub fn final_tlc_expiry_delta_ms(&self) -> u64 {
        self.final_tlc_expiry_delta_ms
            .unwrap_or(crate::constant::DEFAULT_FINAL_TLC_EXPIRY_DELTA_MS)
    }

    /// Last second the buyer may mark fiat sent.
    pub fn pay_by(&self) -> Option<i64> {
        self.hold_expires_at_ms.map(|expires| {
            fiat_deadline_secs(
                expires,
                self.claim_margin_ms(),
                self.final_tlc_expiry_delta_ms(),
            )
        })
    }

    /// Last second a payout can start.
    pub fn route_by(&self) -> Option<i64> {
        self.hold_expires_at_ms.map(|expires| {
            payout_deadline_secs(
                expires,
                self.claim_margin_ms(),
                self.final_tlc_expiry_delta_ms(),
            )
        })
    }

    /// Seller's deadline to release, measured from fiat-sent.
    pub fn release_by(&self) -> Option<i64> {
        self.fiat_sent_at
            .map(|at| at.saturating_add(RELEASE_GRACE_SECS))
    }

    /// End of the published solver window, measured from fiat-sent.
    pub fn solver_deadline(&self) -> Option<i64> {
        self.fiat_sent_at.map(|at| {
            at.saturating_add(RELEASE_GRACE_SECS)
                .saturating_add(crate::constant::SOLVER_WINDOW_SECS)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_phases_add_waiting_invoice_to_the_watched_holds() {
        let open = Phase::open_phases();
        assert_eq!(open[0], Phase::WaitingInvoice);
        assert_eq!(&open[1..], Phase::watched_phases());
    }

    #[test]
    fn envelope_roundtrip() {
        let env = Envelope::new(NEW_ORDER)
            .with_payload(NewOrderPayload {
                side: "sell".into(),
                available_ckb: "10".into(),
                fiat_currency: "USD".into(),
                price_per_ckb: "1500".into(),
                min: "1000".into(),
                max: "5000".into(),
                payment_method: "Bank transfer".into(),
            })
            .unwrap();
        let json = serde_json::to_string(&env).unwrap();
        let parsed: Envelope = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.client_action(), Some(ClientAction::NewOrder));
        let payload: NewOrderPayload = parsed.decode_payload().unwrap();
        assert_eq!(payload.fiat_currency, "USD");
    }

    #[test]
    fn a_post_names_its_side_and_maker() {
        let sell = sample_order("sell", "seller", "fiber-seller");
        assert_eq!(sell.public().side, "sell");
        assert_eq!(sell.public().maker_nostr_pubkey, "seller");
        let published = serde_json::to_string(&sell.public()).unwrap();
        assert!(!published.contains("maker_fiber_pubkey"));
        assert!(published.contains("Bank transfer"));
        assert_eq!(sell.public().payment_method, "Bank transfer");
        assert_eq!(sell.public().hold_hours, 16);
        assert_eq!(sell.public().status, "open");
        let mut closed = sample_order("sell", "seller", "fiber-seller");
        closed.status = "canceled".into();
        assert_eq!(closed.public().status, "canceled");
        assert!(published.contains("USD"));
        let buy = sample_order("buy", "buyer", "fiber-buyer");
        assert_eq!(buy.public().side, "buy");
        assert_eq!(buy.public().maker_nostr_pubkey, "buyer");
        assert_eq!(Side::parse("sell"), Some(Side::Sell));
        assert_eq!(Side::parse("buy"), Some(Side::Buy));
        assert_eq!(Side::parse("ask"), None);
    }

    fn sample_order(side: &str, maker: &str, fiber: &str) -> Order {
        Order {
            id: "order".into(),
            side: side.into(),
            maker_nostr: maker.into(),
            maker_fiber: fiber.into(),
            available_shannons: 1,
            fiat_currency: "USD".into(),
            price_per_ckb: "1".into(),
            min: "1".into(),
            max: "2".into(),
            status: "open".into(),
            hold_secs: 16 * 3_600,
            reserved_shannons: 0,
            payment_method: "Bank transfer".into(),
        }
    }
}
