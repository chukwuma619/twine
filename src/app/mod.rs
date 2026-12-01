//! Messages an app sends the daemon. One file per action.

pub(crate) mod assistant;
pub(crate) mod cancel;
pub(crate) mod dispute;
pub(crate) mod fiat_sent;
pub(crate) mod my_trades;
pub(crate) mod new_order;
pub(crate) mod payout_invoice;
pub(crate) mod release;
pub(crate) mod resolve;
pub(crate) mod solver_admin;
pub(crate) mod take;
pub(crate) mod take_dispute;
