//! Events. Every setting change is one, so monitoring sees it. Claims and
//! synchronous operations emit the SEP-56 `deposit` / `withdraw` events, and
//! every movement of shares its SEP-41 `mint` / `burn` / `transfer`.

use soroban_sdk::{contractevent, Address};

use crate::{
    fees::{FeeKind, FeeRates},
    settlement::Guardrails,
    State, SyncMode,
};

// ---------------------------------------------------------------- requests

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DepositRequested {
    #[topic]
    pub controller: Address,
    #[topic]
    pub owner: Address,
    pub epoch: u64,
    pub assets: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DepositCancelled {
    #[topic]
    pub controller: Address,
    pub epoch: u64,
    pub assets: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemRequested {
    #[topic]
    pub controller: Address,
    #[topic]
    pub owner: Address,
    pub epoch: u64,
    pub shares: i128,
    pub standby: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemCancelled {
    #[topic]
    pub controller: Address,
    pub epoch: u64,
    pub shares: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperatorSet {
    #[topic]
    pub controller: Address,
    #[topic]
    pub operator: Address,
    pub approved: bool,
}

// ---------------------------------------------------------------- valuation

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValuationProposed {
    pub total_assets: i128,
    /// Epochs the requests made from now on join.
    pub deposit_epoch: u64,
    pub redeem_epoch: u64,
    /// Proposed by the owner, outside the guardrails.
    pub by_owner: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValuationSettled {
    pub total_assets: i128,
    pub expiration: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValuationExpired {
    pub caller: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DepositsSettled {
    #[topic]
    pub settle_id: u64,
    pub epoch: u64,
    /// After the settlement of this side, as `total_supply`.
    pub total_assets: i128,
    pub total_supply: i128,
    pub assets: i128,
    pub shares: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemsSettled {
    #[topic]
    pub settle_id: u64,
    pub epoch: u64,
    /// After the settlement of this side, as `total_supply`.
    pub total_assets: i128,
    pub total_supply: i128,
    pub assets: i128,
    pub shares: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemPicked {
    #[topic]
    pub controller: Address,
    pub settle_id: u64,
    pub shares: i128,
    pub assets: i128,
    /// Shares that keep waiting.
    pub remaining: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeeTaken {
    #[topic]
    pub receiver: Address,
    pub kind: FeeKind,
    pub shares: i128,
    pub bps: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HaircutTaken {
    #[topic]
    pub owner: Address,
    pub shares: i128,
    pub bps: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StateSet {
    pub state: State,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Released {
    #[topic]
    pub to: Address,
    pub amount: i128,
}

// ---------------------------------------------------------------- settings

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EngineSet {
    pub engine: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianSet {
    pub guardian: Option<Address>,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianPaused {
    pub guardian: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValuationManagerSet {
    pub valuation_manager: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettlerSet {
    pub settler: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncModeSet {
    pub mode: SyncMode,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LifespanSet {
    pub secs: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AsyncOnlySet {}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardrailsSet {
    pub guardrails: Guardrails,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardrailsActiveSet {
    pub active: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeeRatesSet {
    pub rates: FeeRates,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeeReceiverSet {
    pub fee_receiver: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaxCapSet {
    pub assets: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MinDepositSet {
    pub assets: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MinRedeemSet {
    pub shares: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaxNavGapSet {
    pub bps: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedeemCherryPickSet {
    pub enabled: bool,
}
