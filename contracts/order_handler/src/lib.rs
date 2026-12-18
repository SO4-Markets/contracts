//! Order handler — create, execute, cancel, update, and freeze orders.
//! Mirrors GMX's OrderHandler.sol.
//!
//! Supported order types (OrderType enum in gmx_types):
//!   MarketSwap, LimitSwap            → routed to swap_utils
//!   MarketIncrease, LimitIncrease    → routed to increase_position_utils
//!   MarketDecrease, LimitDecrease,
//!   StopLossDecrease, Liquidation    → routed to decrease_position_utils
//!
//! Two-step lifecycle (same as deposit/withdrawal):
//!   create_order  → pulls collateral into order_vault, stores OrderProps
//!   execute_order → keeper calls with fresh oracle prices, dispatches by type
//!   cancel_order  → refunds collateral from order_vault to account
//!   update_order  → modify trigger_price / acceptable_price / size before execution
//!   freeze_order  → mark order as frozen (keeper-side circuit breaker)
#![no_std]
// Retain the raw events().publish() call sites below rather than migrating
// to #[contractevent] here — that changes on-chain event topic/data encoding,
// which is an ABI-facing behavioural change out of scope for this fix
// (issue #529 is compilation-restoration only).
#![allow(deprecated)]
#![allow(dependency_on_unit_never_type_fallback)]

use gmx_decrease_position_utils::{decrease_position, DecreasePositionParams};
use gmx_increase_position_utils::{increase_position, IncreasePositionParams};
use gmx_keys::{
    account_order_list_key, fee_tier_position_fee_factor_key, fee_tier_volume_threshold_key,
    is_market_paused_key, keeper_heartbeat_timeout_key, last_keeper_activity_key,
    liquidation_execution_fee_key, market_index_token_key, market_long_token_key,
    market_short_token_key, max_leverage_key, open_interest_key, order_key, order_list_key,
    position_fee_factor_key, position_key, roles, saved_funding_factor_per_second_key,
    trader_volume_key, trader_volume_window_start_key, DEFAULT_KEEPER_HEARTBEAT_TIMEOUT,
    MIN_BUMP_THRESHOLD, PERSISTENT_BUMP_TARGET,
};
use gmx_math::mul_div_wide;
use gmx_position_utils::validate_position;
use gmx_swap_utils::{swap_with_path, MAX_SWAP_PATH_LENGTH};
pub use gmx_types::CreateOrderParams;
use gmx_types::PositionProps;
use gmx_types::{MarketProps, OrderProps, OrderType, PriceProps};
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, panic_with_error,
    symbol_short, Address, BytesN, Env,
};

/// Maximum number of orders allowed in a single `create_orders` batch.
pub const MAX_ORDER_BATCH_SIZE: u32 = 5;

// ─── TTL constants (#297) ─────────────────────────────────────────────────────
//
// Lazy bump: extend_ttl only fires when the remaining TTL falls below
// MIN_BUMP_THRESHOLD.  Both values are in ledger sequences; at 5 s/ledger:
//   PERSISTENT_BUMP_TARGET ≈ 30 days   (518 400 ledgers)
//   MIN_BUMP_THRESHOLD     ≈ 15 days   (259 200 ledgers)
//
// Only extend when current TTL < MIN_BUMP_THRESHOLD; target PERSISTENT_BUMP_TARGET.
// This halves unnecessary rent payments on busy markets (issue #297).
// Values shared via gmx_keys (issue #659).

// ─── Storage keys ─────────────────────────────────────────────────────────────

#[contracttype]
enum InstanceKey {
    Initialized,
    Admin,
    RoleStore,
    DataStore,
    Oracle,
    OrderVault,
    ReferralStorage,
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Unauthorized = 3,
    OrderNotFound = 4,
    InvalidOrderType = 5,
    UnsatisfiedTrigger = 6,
    PriceTooLow = 8,
    OrderFrozen = 9,
    /// Increase/swap orders require collateral to have been transferred to
    /// order_vault (via exchange_router SendTokens) before calling create_order.
    /// record_transfer_in returned zero, meaning no collateral arrived.
    ZeroCollateral = 10,
    /// A position order named `on_behalf_of`, but that owner has not
    /// registered the caller as their position manager for the market
    /// (issue #385/#535). Raised by both `create_order` and `create_orders`.
    UnauthorizedPositionManager = 11,
    /// `flag_stale_keeper` was called but the role's last activity is still
    /// within the configured heartbeat timeout (issue #249).
    KeeperNotStale = 12,
    /// Position size/collateral ratio exceeds configured maximum leverage.
    MaxLeverageExceeded = 13,
    /// `create_orders` received more than 5 orders in a single batch.
    BatchSizeLimitExceeded = 14,
    /// The target market is paused due to circuit breaker (issue #203).
    MarketPaused = 15,
    /// swap_path contains a repeated market address — would corrupt pool accounting (issue #232).
    CyclicSwapPath = 16,
    /// swap_path exceeds the maximum allowed number of hops (issue #300).
    SwapPathTooLong = 17,
    /// execution_fee is below the configured global minimum (issue #294).
    InsufficientExecutionFee = 18,
    /// create_order called with size_delta_usd = 0 on a position order (issue #269).
    ZeroSizeDelta = 19,
    /// execute_order called after the order's user-set expiry_ledger (issue #272).
    /// The order is auto-cancelled and any collateral refunded to the user.
    OrderExpired = 20,
    /// create_orders batch contains more than one increase/swap leg funded in the
    /// same collateral token (issue #454) — record_transfer_in's shared per-token
    /// balance delta can only unambiguously attribute one leg per token per batch.
    DuplicateCollateralTokenInBatch = 21,
    /// execute_adl called while the market/side's PnL-to-pool-value ratio does
    /// not exceed the configured ADL threshold (issue #417). Re-validated here,
    /// not just in the adl_handler wrapper, so the real mutating entry point
    /// can't be forced by a caller who bypasses adl_handler entirely.
    AdlRequirementNotMet = 22,
    /// execute_adl called against a position that is not currently profitable
    /// (issue #417) — ADL may only partially close profitable positions.
    AdlPositionNotProfitable = 23,
    /// Position increase would push the market/side's open interest above the
    /// configured `max_open_interest` cap (issue #450).
    MaxOpenInterestExceeded = 24,
    /// set_keeper_heartbeat_timeout called with timeout_ledgers = 0 (issue #634)
    /// — would make every keeper on the role appear stale after a single ledger.
    InvalidHeartbeatTimeout = 25,
    /// liquidate_position or execute_adl referenced a position_key with no
    /// stored PositionProps (issue #642) — distinct from OrderNotFound, which
    /// means no such *order* id, not no such position.
    PositionNotFound = 26,
    /// Issue #643: update_oracle called with the current oracle address
    /// (no-op) or with this contract's own address / another of its stored
    /// instance addresses (order_vault, data_store, role_store, admin,
    /// referral_storage) — almost certainly a copy-paste mistake, not an
    /// intentional rotation.
    InvalidOracle = 27,
    /// The supplied market address is not registered in data_store —
    /// one or more of its token addresses (index/long/short) returned None.
    /// Mirrors the InvalidMarket pattern in deposit_handler/withdrawal_handler
    /// (issue #371) so callers can match this condition as a typed error
    /// instead of a generic execution failure.
    InvalidMarket = 28,
    /// partial_liquidate_position referenced a position that is not currently
    /// liquidatable (issue #533) — re-validated here, not just in the
    /// liquidation_handler wrapper, so the real mutating entry point can't be
    /// forced by a caller who bypasses liquidation_handler entirely (mirrors
    /// AdlRequirementNotMet's rationale for execute_adl).
    NotLiquidatable = 29,
    /// flag_stale_keeper's keeper parameter does not actually hold role
    /// (issue #794) — without this check, the emitted KeeperHeartbeatMissed
    /// audit-trail event could name an arbitrary or unrelated address.
    KeeperDoesNotHoldRole = 30,
    /// The executing keeper's accumulated slash penalty has reached the
    /// configured keeper_slash_threshold (issue #587).
    KeeperSuspended = 31,
}

// ─── Position events (issue #205) ────────────────────────────────────────────

#[contracttype]
pub struct PositionOpenedEvent {
    pub key: BytesN<32>,
    pub account: Address,
    pub market: Address,
    pub size_in_usd: i128,
    pub collateral_amount: i128,
    pub is_long: bool,
    pub avg_entry_price: i128,
}

#[contracttype]
pub struct PositionIncreasedEvent {
    pub key: BytesN<32>,
    pub account: Address,
    pub market: Address,
    pub delta_size_usd: i128,
    pub delta_collateral: i128,
    pub new_size_usd: i128,
    pub avg_entry_price: i128,
}

#[contracttype]
pub struct PositionDecreasedEvent {
    pub key: BytesN<32>,
    pub account: Address,
    pub market: Address,
    pub delta_size_usd: i128,
    pub pnl_usd: i128,
    pub execution_price: i128,
}

#[contracttype]
pub struct PositionClosedEvent {
    pub key: BytesN<32>,
    pub account: Address,
    pub market: Address,
    pub pnl_usd: i128,
    pub execution_price: i128,
}

#[contracttype]
pub struct PositionLiquidatedEvent {
    pub key: BytesN<32>,
    pub account: Address,
    pub market: Address,
    pub execution_price: i128,
    pub remaining_collateral: i128,
    /// Collateral paid to the liquidation keeper as its execution fee (issue #437).
    pub keeper_execution_fee: i128,
    /// Realised PnL of the closed position (issue #437).
    pub pnl_usd: i128,
}

/// Result of `liquidate_position` returned to `liquidation_handler` (issue #437).
/// A named struct (ScMap-encoded, keyed by field name) rather than a positional
/// tuple, so a future reorder of the fields on either side fails to decode
/// instead of silently swapping values across the two independently-deployed
/// contracts.
#[contracttype]
pub struct LiquidatePositionResult {
    pub execution_price: i128,
    pub keeper_execution_fee: i128,
    pub pnl_usd: i128,
}

/// Result of `partial_liquidate_position` returned to `liquidation_handler`
/// (issue #533). `liquidated_size_usd` / `remaining_size_usd` reflect the
/// position's actual post-close state, computed from the same clamp
/// `decrease_position` itself applies, rather than a value liquidation_handler
/// derives independently and never confirms was actually applied.
#[contracttype]
pub struct PartialLiquidatePositionResult {
    pub execution_price: i128,
    pub keeper_execution_fee: i128,
    pub pnl_usd: i128,
    pub liquidated_size_usd: i128,
    pub remaining_size_usd: i128,
}

// ─── Funding rate snapshot event (issue #286) ─────────────────────────────────
//
// Historical funding rates are not stored on-chain to avoid Soroban storage
// costs. Instead, a FundingRateSnapshot is emitted after every position order
// execution. Query history via a Soroban event indexer filtering on topic
// "fund_snap" and the market address in the event payload.

#[contracttype]
pub struct FundingRateSnapshot {
    pub market: Address,
    pub funding_factor_per_second: i128,
    pub long_open_interest: u128,
    pub short_open_interest: u128,
    pub timestamp: u64,
}

// ─── External contract clients ────────────────────────────────────────────────

#[allow(dead_code)]
#[soroban_sdk::contractclient(name = "RoleStoreClient")]
trait IRoleStore {
    fn has_role(env: Env, account: Address, role: BytesN<32>) -> bool;
}

#[allow(dead_code)]
#[soroban_sdk::contractclient(name = "DataStoreClient")]
trait IDataStore {
    fn get_u128(env: Env, key: BytesN<32>) -> u128;
    /// Cache-first read for rarely-changing market config (issue #299).
    fn get_u128_cached(env: Env, key: BytesN<32>) -> u128;
    fn set_u128(env: Env, caller: Address, key: BytesN<32>, value: u128) -> u128;
    fn apply_delta_to_u128(env: Env, caller: Address, key: BytesN<32>, delta: i128) -> u128;
    fn get_i128(env: Env, key: BytesN<32>) -> i128;
    fn get_position_manager(env: Env, owner: Address, market: Address) -> Option<Address>;
    fn increment_nonce(env: Env, caller: Address) -> u64;
    fn get_address(env: Env, key: BytesN<32>) -> Option<Address>;
    fn add_bytes32_to_set(env: Env, caller: Address, set_key: BytesN<32>, value: BytesN<32>);
    fn remove_bytes32_from_set(env: Env, caller: Address, set_key: BytesN<32>, value: BytesN<32>);
    fn contains_bytes32(env: Env, set_key: BytesN<32>, value: BytesN<32>) -> bool;
    fn set_address(env: Env, caller: Address, key: BytesN<32>, value: Address) -> Address;
    fn get_bool(env: Env, key: BytesN<32>) -> bool;
    fn get_min_execution_fee(env: Env) -> u128;
    fn record_keeper_execution(
        env: Env,
        caller: Address,
        keeper: Address,
        executed_price: u128,
        expected_price: u128,
    );
    fn is_keeper_suspended(env: Env, keeper: Address) -> bool;
}

#[allow(dead_code)]
#[soroban_sdk::contractclient(name = "OracleClient")]
trait IOracle {
    fn get_primary_price(env: Env, token: Address) -> PriceProps;
}

#[allow(dead_code)]
#[soroban_sdk::contractclient(name = "OrderVaultClient")]
trait IOrderVault {
    fn record_transfer_in(env: Env, caller: Address, token: Address) -> i128;
    fn transfer_out(env: Env, caller: Address, token: Address, receiver: Address, amount: i128);
}

#[allow(dead_code)]
#[soroban_sdk::contractclient(name = "MarketTokenClient")]
trait IMarketToken {
    fn withdraw_from_pool(
        env: Env,
        caller: Address,
        pool_token: Address,
        receiver: Address,
        amount: i128,
    );
}

#[allow(dead_code)]
#[soroban_sdk::contractclient(name = "ReferralStorageClient")]
trait IReferralStorage {
    fn get_trader_referrer(env: Env, trader: Address) -> Option<Address>;
    fn increment_referrer_volume(env: Env, caller: Address, referrer: Address, volume_usd: u128);
    fn get_trader_discount_bps(env: Env, trader: Address) -> u32;
}

// ─── Position storage key (must match increase/decrease position utils) ───────

/// Positions are stored in this contract's persistent storage under this key.
/// The #[contracttype] XDR encoding must match the one in increase/decrease_position_utils.
#[contracttype]
pub enum PositionStorageKey {
    Position(BytesN<32>),
}

// ─── Order-frozen flag (stored alongside OrderProps) ──────────────────────────

#[contracttype]
pub enum OrderStorageKey {
    Order(BytesN<32>),
    OrderFrozen(BytesN<32>),
    /// Per-order ledger-sequence expiry set by the user at creation time (issue #272).
    OrderExpiry(BytesN<32>),
}
// OrderProps are stored in this contract's own persistent storage (not DataStore)
// because DataStore supports only primitive/set types, not arbitrary structs.
// DataStore holds only the index sets (order_list_key, account_order_list_key)
// for enumeration. This matches the deposit and withdrawal handler patterns (issue #25).

// ─── Events ───────────────────────────────────────────────────────────────────

/// Emitted when a keeper role is found stale (issue #249): the gap between the
/// current ledger and the role's last recorded activity has exceeded the
/// configured heartbeat timeout. Signals the admin that the keeper has gone
/// silent and its role can be revoked.
#[contractevent(topics = ["kpr_stale"])]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeeperHeartbeatMissed {
    pub role: BytesN<32>,
    pub keeper: Address,
    pub last_ledger: u64,
    pub current_ledger: u64,
}

// ─── Contract ─────────────────────────────────────────────────────────────────

#[contract]
pub struct OrderHandler;

#[contractimpl]
impl OrderHandler {
    /// One-time setup.
    pub fn initialize(
        env: Env,
        admin: Address,
        role_store: Address,
        data_store: Address,
        oracle: Address,
        order_vault: Address,
    ) {
        admin.require_auth();
        if env.storage().instance().has(&InstanceKey::Initialized) {
            panic_with_error!(&env, Error::AlreadyInitialized);
        }
        env.storage()
            .instance()
            .set(&InstanceKey::Initialized, &true);
        env.storage().instance().set(&InstanceKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&InstanceKey::RoleStore, &role_store);
        env.storage()
            .instance()
            .set(&InstanceKey::DataStore, &data_store);
        env.storage().instance().set(&InstanceKey::Oracle, &oracle);
        env.storage()
            .instance()
            .set(&InstanceKey::OrderVault, &order_vault);
    }

    /// Upgrade the contract wasm. Only the stored admin may call this.
    ///
    /// Storage layout (InstanceKey and PositionStorageKey / OrderStorageKey) must not
    /// change between versions — existing persistent entries remain readable after upgrade.
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        admin.require_auth();
        env.deployer().update_current_contract_wasm(new_wasm_hash);
    }

    pub fn update_oracle(env: Env, caller: Address, new_oracle: Address) {
        caller.require_auth();
        let admin: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        if caller != admin {
            panic_with_error!(&env, Error::Unauthorized);
        }
        // Issue #643: reject a no-op call and the most likely copy-paste
        // mistakes — pointing the oracle at this contract itself or at one
        // of its own other stored instance addresses.
        if new_oracle == env.current_contract_address() {
            panic_with_error!(&env, Error::InvalidOracle);
        }
        for key in [
            InstanceKey::Oracle,
            InstanceKey::Admin,
            InstanceKey::RoleStore,
            InstanceKey::DataStore,
            InstanceKey::OrderVault,
            InstanceKey::ReferralStorage,
        ] {
            if let Some(other) = env.storage().instance().get::<_, Address>(&key) {
                if other == new_oracle {
                    panic_with_error!(&env, Error::InvalidOracle);
                }
            }
        }
        let old_oracle: Address = env.storage().instance().get(&InstanceKey::Oracle).unwrap();
        env.storage()
            .instance()
            .set(&InstanceKey::Oracle, &new_oracle);
        // Issue #605: the oracle address every subsequent price validation
        // relies on just changed — emit an event so off-chain monitoring has
        // an audit trail for this admin action.
        env.events()
            .publish((symbol_short!("orcl_set"),), (old_oracle, new_oracle));
    }

    /// Admin-configurable heartbeat timeout for a keeper `role`, in ledgers
    /// (issue #249). When the gap since the role's last activity exceeds this,
    /// the keeper is considered stale. Unset roles use
    /// `DEFAULT_KEEPER_HEARTBEAT_TIMEOUT` (2880 ledgers, ~4h).
    pub fn set_keeper_heartbeat_timeout(
        env: Env,
        caller: Address,
        role: BytesN<32>,
        timeout_ledgers: u64,
    ) {
        caller.require_auth();
        let admin: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        if caller != admin {
            panic_with_error!(&env, Error::Unauthorized);
        }
        if timeout_ledgers == 0 {
            panic_with_error!(&env, Error::InvalidHeartbeatTimeout);
        }
        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();
        DataStoreClient::new(&env, &data_store).set_u128(
            &handler,
            &keeper_heartbeat_timeout_key(&env, &role),
            &(timeout_ledgers as u128),
        );
    }

    /// Read a keeper role's liveness status from data_store (issue #249).
    ///
    /// View-only. Returns the last-active ledger, the gap since then, and whether
    /// that gap has exceeded the configured heartbeat timeout. A role that has
    /// never recorded activity reports `last_active_ledger = 0` and is treated as
    /// stale (its full lifetime exceeds any timeout).
    pub fn check_keeper_heartbeat(
        env: Env,
        data_store: Address,
        role: BytesN<32>,
    ) -> gmx_types::KeeperHeartbeatStatus {
        let last_active_ledger = DataStoreClient::new(&env, &data_store)
            .get_u128(&last_keeper_activity_key(&env, &role))
            as u64;
        let current_ledger = env.ledger().sequence() as u64;
        let ledgers_since_last_activity = current_ledger.saturating_sub(last_active_ledger);
        let timeout = keeper_heartbeat_timeout(&env, &data_store, &role);
        let is_stale = ledgers_since_last_activity > timeout;
        gmx_types::KeeperHeartbeatStatus {
            last_active_ledger,
            ledgers_since_last_activity,
            is_stale,
        }
    }

    /// Flag a keeper as stale (issue #249). Admin-gated.
    ///
    /// Verifies the `role`'s heartbeat has lapsed and emits `KeeperHeartbeatMissed`
    /// so the staleness is recorded on-chain. The admin can then revoke the
    /// keeper's role via `role_store::revoke_role` — which has no timelock, so the
    /// replacement can be wired immediately. Panics with `KeeperNotStale` if the
    /// role is still within its heartbeat window, preventing premature flagging.
    pub fn flag_stale_keeper(env: Env, caller: Address, keeper: Address, role: BytesN<32>) {
        caller.require_auth();
        let admin: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        if caller != admin {
            panic_with_error!(&env, Error::Unauthorized);
        }
        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let role_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::RoleStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));

        // #794: keeper must actually hold role, so the emitted audit-trail
        // event can only ever name a real, current holder of the stale role.
        if !RoleStoreClient::new(&env, &role_store).has_role(&keeper, &role) {
            panic_with_error!(&env, Error::KeeperDoesNotHoldRole);
        }

        let status = Self::check_keeper_heartbeat(env.clone(), data_store.clone(), role.clone());
        if !status.is_stale {
            panic_with_error!(&env, Error::KeeperNotStale);
        }

        env.events().publish_event(&KeeperHeartbeatMissed {
            role,
            keeper,
            last_ledger: status.last_active_ledger,
            current_ledger: env.ledger().sequence() as u64,
        });
    }

    /// Register the referral_storage contract address (admin only — issue #217).
    /// Once set, execute_order calls increment_referrer_volume after each trade.
    pub fn set_referral_storage(env: Env, caller: Address, referral_storage: Address) {
        caller.require_auth();
        let admin: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        if caller != admin {
            panic_with_error!(&env, Error::Unauthorized);
        }
        env.storage()
            .instance()
            .set(&InstanceKey::ReferralStorage, &referral_storage);
    }

    /// Bump the TTL of a stored position by rewriting it to persistent storage.
    /// Allows reader/view contracts to extend the lifetime of positions they access.
    pub fn bump_position_ttl(env: Env, caller: Address, key: BytesN<32>) -> bool {
        caller.require_auth();
        let pos_key = PositionStorageKey::Position(key.clone());
        match env
            .storage()
            .persistent()
            .get::<PositionStorageKey, PositionProps>(&pos_key)
        {
            Some(p) => {
                env.storage().persistent().set(&pos_key, &p);
                true
            }
            None => false,
        }
    }

    /// Create up to 5 orders atomically in a single call (issue #219).
    ///
    /// All orders are created or none are (Soroban atomicity). For increase/swap orders,
    /// the caller must pre-fund the order_vault via SendTokens before calling this.
    /// `record_transfer_in` is called per increase/swap order to snapshot the delta.
    ///
    /// At most one increase/swap leg per distinct `initial_collateral_token` is
    /// supported per batch (issue #454): `record_transfer_in`'s balance delta is a
    /// single running counter per token, so two legs sharing a token cannot be
    /// unambiguously attributed. A batch violating this reverts up front with
    /// `DuplicateCollateralTokenInBatch` instead of a confusing `ZeroCollateral`
    /// panic partway through processing.
    ///
    /// Returns the list of created order keys in the same order as `requests`.
    pub fn create_orders(
        env: Env,
        caller: Address,
        requests: soroban_sdk::Vec<CreateOrderParams>,
    ) -> soroban_sdk::Vec<BytesN<32>> {
        caller.require_auth();

        if requests.len() > MAX_ORDER_BATCH_SIZE {
            panic_with_error!(&env, Error::BatchSizeLimitExceeded);
        }

        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let order_vault: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::OrderVault)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();
        let ds = DataStoreClient::new(&env, &data_store);
        let vault_client = OrderVaultClient::new(&env, &order_vault);

        let mut keys: soroban_sdk::Vec<BytesN<32>> = soroban_sdk::Vec::new(&env);

        let len = requests.len();

        // Issue #454: at most one increase/swap leg per distinct collateral token is
        // supported per batch — record_transfer_in's shared per-token balance delta
        // cannot unambiguously attribute funds across two legs using the same token,
        // and the second such leg would otherwise see a non-positive delta and panic
        // with a confusing ZeroCollateral rather than a clear, dedicated error.
        {
            let mut seen_tokens: soroban_sdk::Vec<Address> = soroban_sdk::Vec::new(&env);
            let mut j = 0u32;
            while j < len {
                let p = requests.get_unchecked(j);
                let is_incr_or_swap = matches!(
                    p.order_type,
                    OrderType::MarketIncrease
                        | OrderType::LimitIncrease
                        | OrderType::StopIncrease
                        | OrderType::MarketSwap
                        | OrderType::LimitSwap
                );
                if is_incr_or_swap {
                    if seen_tokens.contains(&p.initial_collateral_token) {
                        panic_with_error!(&env, Error::DuplicateCollateralTokenInBatch);
                    }
                    seen_tokens.push_back(p.initial_collateral_token.clone());
                }
                j += 1;
            }
        }
        // Issue #300: read max path length once for the entire batch.
        let raw_max = ds.get_u128(&gmx_keys::max_swap_path_length_key(&env)) as usize;
        let max_swap_len = if raw_max == 0 {
            MAX_SWAP_PATH_LENGTH
        } else {
            raw_max
        };
        // Issue #294: read min execution fee once for the entire batch.
        let min_fee = ds.get_min_execution_fee();

        let mut i = 0u32;
        while i < len {
            let params = requests.get_unchecked(i);

            // Mirrors create_order's four per-request guards (issues #203, #232, #294, #269).
            if ds.get_bool(&is_market_paused_key(&env, &params.market)) {
                panic_with_error!(&env, Error::MarketPaused);
            }

            // Issue #232 + #300: cyclic check and max path length (per-request).
            {
                let path = &params.swap_path;
                let path_len = path.len();
                if path_len as usize > max_swap_len {
                    panic_with_error!(&env, Error::SwapPathTooLong);
                }
                let mut a = 0u32;
                while a < path_len {
                    let mut b = a + 1;
                    while b < path_len {
                        if path.get(a).unwrap() == path.get(b).unwrap() {
                            panic_with_error!(&env, Error::CyclicSwapPath);
                        }
                        b += 1;
                    }
                    a += 1;
                }
            }

            // Issue #294: execution fee must cover the configured minimum (no negative fees).
            if params.execution_fee < 0 || (params.execution_fee as u128) < min_fee {
                panic_with_error!(&env, Error::InsufficientExecutionFee);
            }

            // Issue #269: position orders must carry a non-zero size.
            let is_position_order = matches!(
                params.order_type,
                OrderType::MarketIncrease
                    | OrderType::LimitIncrease
                    | OrderType::StopIncrease
                    | OrderType::MarketDecrease
                    | OrderType::LimitDecrease
                    | OrderType::StopLossDecrease
            );
            if is_position_order && params.size_delta_usd == 0 {
                panic_with_error!(&env, Error::ZeroSizeDelta);
            }

            let is_increase_or_swap = matches!(
                params.order_type,
                OrderType::MarketIncrease
                    | OrderType::LimitIncrease
                    | OrderType::StopIncrease
                    | OrderType::MarketSwap
                    | OrderType::LimitSwap
            );

            let collateral_delta_amount = if is_increase_or_swap {
                let received =
                    vault_client.record_transfer_in(&handler, &params.initial_collateral_token);
                if received <= 0 {
                    panic_with_error!(&env, Error::ZeroCollateral);
                }
                // Issue #630/#631: see create_order's identical fix — received
                // includes execution_fee from the same combined deposit.
                let net = received - params.execution_fee;
                if net <= 0 {
                    panic_with_error!(&env, Error::ZeroCollateral);
                }
                net
            } else {
                params.collateral_delta_amount
            };

            // Issue #620/#385/#535: apply the same position-manager
            // owner/receiver resolution create_order applies, so the two
            // order-creation entrypoints agree on who owns an order created
            // on someone else's behalf.
            let (actual_owner, actual_receiver) = if is_position_order {
                match &params.on_behalf_of {
                    Some(owner) => {
                        if ds.get_position_manager(owner, &params.market) != Some(caller.clone()) {
                            panic_with_error!(&env, Error::UnauthorizedPositionManager);
                        }
                        (owner.clone(), owner.clone())
                    }
                    None => (caller.clone(), params.receiver.clone()),
                }
            } else {
                (caller.clone(), params.receiver.clone())
            };

            let nonce = ds.increment_nonce(&handler);
            let key = order_key(&env, nonce);

            let order = OrderProps {
                account: actual_owner.clone(),
                receiver: actual_receiver,
                market: params.market.clone(),
                initial_collateral_token: params.initial_collateral_token.clone(),
                swap_path: params.swap_path.clone(),
                size_delta_usd: params.size_delta_usd,
                collateral_delta_amount,
                trigger_price: params.trigger_price,
                acceptable_price: params.acceptable_price,
                execution_fee: params.execution_fee,
                min_output_amount: params.min_output_amount,
                order_type: params.order_type,
                is_long: params.is_long,
                updated_at_time: env.ledger().timestamp(),
            };

            env.storage()
                .persistent()
                .set(&OrderStorageKey::Order(key.clone()), &order);
            ds.add_bytes32_to_set(&handler, &order_list_key(&env), &key);
            ds.add_bytes32_to_set(&handler, &account_order_list_key(&env, &actual_owner), &key);

            // Issue #442: include size/collateral/order_type so pending orders can
            // be displayed from the creation event without an extra RPC round-trip.
            env.events().publish(
                (symbol_short!("ord_crt"),),
                (
                    key.clone(),
                    actual_owner,
                    params.market.clone(),
                    params.size_delta_usd,
                    collateral_delta_amount,
                    params.order_type,
                ),
            );
            keys.push_back(key);

            i += 1;
        }

        keys
    }

    /// Create a new order and record collateral in the order vault.
    ///
    /// # Collateral model (canonical — issue #47)
    ///
    /// **Chosen path:** the exchange_router is responsible for transferring
    /// collateral from the caller to order_vault BEFORE invoking create_order.
    /// order_handler then calls `record_transfer_in` to snapshot the delta.
    ///
    /// **Why this model:**
    /// - The router owns the auth context for the caller's token approval.
    /// - Keeping the pull inside the router makes the vault a passive custodian
    ///   with no token-approval dependencies of its own.
    /// - Handlers never hold approvals, so they cannot silently double-pull.
    ///
    /// **Invariant enforced here:**
    /// - For increase/swap orders: `record_transfer_in` delta MUST be > 0.
    ///   A zero delta means tokens were not pre-sent; the transaction reverts
    ///   with `ZeroCollateral` before any state is written.
    /// - For decrease/stop-loss/liquidation orders: no collateral is deposited;
    ///   `collateral_delta_amount` comes from params (typically the existing position size).
    ///
    /// **Multicall sequence the router enforces for increase/swap orders:**
    /// ```text
    /// multicall([
    ///   SendTokens { token, receiver: order_vault, amount },   // 1. push collateral
    ///   CreateOrder { params },                                 // 2. snapshot + store order
    /// ])
    /// ```
    ///
    /// Returns the order key.
    pub fn create_order(env: Env, caller: Address, params: CreateOrderParams) -> BytesN<32> {
        caller.require_auth();

        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let order_vault: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::OrderVault)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();
        let ds = DataStoreClient::new(&env, &data_store);

        if ds.get_bool(&is_market_paused_key(&env, &params.market)) {
            panic_with_error!(&env, Error::MarketPaused);
        }

        // Issue #232: reject cyclic swap paths at creation time; any repeated market
        // would double-mutate pool state and corrupt price-impact accounting.
        {
            let path = &params.swap_path;
            let path_len = path.len();

            // Issue #300: enforce max path length at creation time.
            let raw_max = ds.get_u128(&gmx_keys::max_swap_path_length_key(&env)) as usize;
            let max_len = if raw_max == 0 {
                MAX_SWAP_PATH_LENGTH
            } else {
                raw_max
            };
            if path_len as usize > max_len {
                panic_with_error!(&env, Error::SwapPathTooLong);
            }

            let mut i = 0u32;
            while i < path_len {
                let mut j = i + 1;
                while j < path_len {
                    if path.get(i).unwrap() == path.get(j).unwrap() {
                        panic_with_error!(&env, Error::CyclicSwapPath);
                    }
                    j += 1;
                }
                i += 1;
            }
        }

        // Issue #294: reject orders that underpay the execution fee.
        // Validation happens here (at creation) so underpaid orders never enter the queue.
        // execution_fee is i128; reject negative values and those below the configured minimum.
        {
            let min_fee = ds.get_min_execution_fee();
            if params.execution_fee < 0 || (params.execution_fee as u128) < min_fee {
                panic_with_error!(&env, Error::InsufficientExecutionFee);
            }
        }

        // Determine whether this order type requires upfront collateral in the vault.
        // Increase and swap orders pull from the vault; decrease orders do not deposit.
        let is_increase_or_swap = matches!(
            params.order_type,
            OrderType::MarketIncrease
                | OrderType::LimitIncrease
                | OrderType::StopIncrease
                | OrderType::MarketSwap
                | OrderType::LimitSwap
        );

        // Determine if this is a position order (increase/decrease)
        let is_position_order = matches!(
            params.order_type,
            OrderType::MarketIncrease
                | OrderType::LimitIncrease
                | OrderType::StopIncrease
                | OrderType::MarketDecrease
                | OrderType::LimitDecrease
                | OrderType::StopLossDecrease
        );

        // Issue #269: position orders must carry a non-zero size.
        if is_position_order && params.size_delta_usd == 0 {
            panic_with_error!(&env, Error::ZeroSizeDelta);
        }

        // Position manager authorization (issue #385/#535):
        // For position orders, the caller either acts for themselves
        // (params.on_behalf_of == None) or names the owner they're acting
        // for; in the latter case the named owner must have registered the
        // caller as their manager via get_position_manager(owner, market).
        // A caller with their own registered manager is never redirected by
        // that fact alone — only an explicit on_behalf_of triggers delegation.
        let (actual_owner, actual_receiver) = if is_position_order {
            match &params.on_behalf_of {
                Some(owner) => {
                    if ds.get_position_manager(owner, &params.market) != Some(caller.clone()) {
                        panic_with_error!(&env, Error::UnauthorizedPositionManager);
                    }
                    // Receiver must be the owner (cannot redirect funds).
                    (owner.clone(), owner.clone())
                }
                None => (caller.clone(), params.receiver),
            }
        } else {
            // For swap orders, no position manager check needed
            (caller.clone(), params.receiver)
        };

        // Snapshot vault balance and derive received amount (canonical model — issue #47).
        // Reverts with ZeroCollateral if caller skipped the SendTokens pre-step.
        let collateral_delta_amount = if is_increase_or_swap {
            let received = OrderVaultClient::new(&env, &order_vault)
                .record_transfer_in(&handler, &params.initial_collateral_token);
            if received <= 0 {
                panic_with_error!(&env, Error::ZeroCollateral);
            }
            // Issue #630/#631: `received` is the entire router-pushed deposit for
            // this order (one record_transfer_in snapshot covers both collateral
            // and execution_fee pushed together). Subtract the fee out here so
            // collateral_delta_amount and execution_fee are mutually exclusive
            // portions of that single deposit — otherwise cancel_order's separate
            // collateral + fee refund double-refunds the fee, and execute_order
            // would fold the fee into position collateral / swap input instead
            // of paying it to the keeper.
            let net = received - params.execution_fee;
            if net <= 0 {
                panic_with_error!(&env, Error::ZeroCollateral);
            }
            net
        } else {
            // Decrease/liquidation orders: no collateral deposit required.
            params.collateral_delta_amount
        };

        // Generate unique key
        let nonce = ds.increment_nonce(&handler);
        let key = order_key(&env, nonce);

        let order = OrderProps {
            account: actual_owner.clone(),
            receiver: actual_receiver,
            market: params.market.clone(),
            initial_collateral_token: params.initial_collateral_token,
            swap_path: params.swap_path,
            size_delta_usd: params.size_delta_usd,
            collateral_delta_amount,
            trigger_price: params.trigger_price,
            acceptable_price: params.acceptable_price,
            execution_fee: params.execution_fee,
            min_output_amount: params.min_output_amount,
            order_type: params.order_type,
            is_long: params.is_long,
            updated_at_time: env.ledger().timestamp(),
        };

        env.storage()
            .persistent()
            .set(&OrderStorageKey::Order(key.clone()), &order);
        env.storage().persistent().extend_ttl(
            &OrderStorageKey::Order(key.clone()),
            MIN_BUMP_THRESHOLD,
            PERSISTENT_BUMP_TARGET,
        );

        ds.add_bytes32_to_set(&handler, &order_list_key(&env), &key);
        ds.add_bytes32_to_set(&handler, &account_order_list_key(&env, &actual_owner), &key);

        // Issue #272: persist per-order expiry if the user supplied one.
        if let Some(exp) = params.expiry_ledger {
            env.storage()
                .persistent()
                .set(&OrderStorageKey::OrderExpiry(key.clone()), &exp);
            env.storage().persistent().extend_ttl(
                &OrderStorageKey::OrderExpiry(key.clone()),
                MIN_BUMP_THRESHOLD,
                PERSISTENT_BUMP_TARGET,
            );
        }

        // Issue #442: include size/collateral/order_type so pending orders can
        // be displayed from the creation event without an extra RPC round-trip.
        env.events().publish(
            (symbol_short!("ord_crt"),),
            (
                key.clone(),
                actual_owner,
                order.market.clone(),
                order.size_delta_usd,
                order.collateral_delta_amount,
                order.order_type,
            ),
        );
        key
    }

    /// Execute a pending order (called by keeper).
    pub fn execute_order(env: Env, keeper: Address, key: BytesN<32>) {
        keeper.require_auth();
        require_order_keeper(&env, &keeper);

        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let order_vault: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::OrderVault)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let oracle: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Oracle)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();

        // Load order
        let order: OrderProps = env
            .storage()
            .persistent()
            .get(&OrderStorageKey::Order(key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::OrderNotFound));

        // Issue #272: auto-cancel if the order's user-set expiry has passed.
        if let Some(expiry) = env
            .storage()
            .persistent()
            .get::<OrderStorageKey, u64>(&OrderStorageKey::OrderExpiry(key.clone()))
        {
            if u64::from(env.ledger().sequence()) > expiry {
                // Refund collateral for increase/swap orders that deposited into the vault.
                let order_vault_addr: Address = env
                    .storage()
                    .instance()
                    .get(&InstanceKey::OrderVault)
                    .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
                let is_increase_or_swap = matches!(
                    order.order_type,
                    OrderType::MarketIncrease
                        | OrderType::LimitIncrease
                        | OrderType::StopIncrease
                        | OrderType::MarketSwap
                        | OrderType::LimitSwap
                );
                if is_increase_or_swap && order.collateral_delta_amount > 0 {
                    OrderVaultClient::new(&env, &order_vault_addr).transfer_out(
                        &env.current_contract_address(),
                        &order.initial_collateral_token,
                        &order.receiver,
                        &order.collateral_delta_amount,
                    );
                }
                // Clean up storage
                env.storage()
                    .persistent()
                    .remove(&OrderStorageKey::Order(key.clone()));
                env.storage()
                    .persistent()
                    .remove(&OrderStorageKey::OrderExpiry(key.clone()));
                let handler2 = env.current_contract_address();
                let ds2 = DataStoreClient::new(&env, &data_store);
                ds2.remove_bytes32_from_set(&handler2, &order_list_key(&env), &key);
                ds2.remove_bytes32_from_set(
                    &handler2,
                    &account_order_list_key(&env, &order.account),
                    &key,
                );
                // Match the 4-field payload published by cleanup_expired_order so
                // subscribers to this topic can rely on one stable schema; there is
                // no permissionless caller or incentive on this auto-cancel path.
                env.events().publish(
                    (symbol_short!("ord_exp"),),
                    (key.clone(), order.account.clone(), keeper.clone(), 0i128),
                );
                panic_with_error!(&env, Error::OrderExpired);
            }
        }

        // Check frozen
        let is_frozen: bool = env
            .storage()
            .persistent()
            .get(&OrderStorageKey::OrderFrozen(key.clone()))
            .unwrap_or(false);
        if is_frozen {
            panic_with_error!(&env, Error::OrderFrozen);
        }

        let ds = DataStoreClient::new(&env, &data_store);
        if ds.get_bool(&is_market_paused_key(&env, &order.market)) {
            panic_with_error!(&env, Error::MarketPaused);
        }

        // Issue #587: a keeper whose accumulated slash penalty has reached the
        // configured threshold may no longer execute orders.
        if ds.is_keeper_suspended(&keeper) {
            panic_with_error!(&env, Error::KeeperSuspended);
        }

        // Load market props
        let market = load_market_props(&env, &data_store, &order.market);

        // Fetch oracle prices
        let oracle_client = OracleClient::new(&env, &oracle);
        let index_price = oracle_client.get_primary_price(&market.index_token);
        let collateral_price = oracle_client
            .get_primary_price(&order.initial_collateral_token)
            .mid_price();

        // Trigger price checks for non-market orders
        match order.order_type {
            OrderType::LimitIncrease if index_price.min > order.trigger_price => {
                panic_with_error!(&env, Error::UnsatisfiedTrigger);
            }
            // StopIncrease fires when price rises to or above the trigger (buy-stop).
            // Reject execution while the index price is still below the trigger.
            OrderType::StopIncrease if index_price.min < order.trigger_price => {
                panic_with_error!(&env, Error::UnsatisfiedTrigger);
            }
            OrderType::LimitDecrease => {
                if order.is_long && index_price.max < order.trigger_price {
                    panic_with_error!(&env, Error::UnsatisfiedTrigger);
                }
                if !order.is_long && index_price.max > order.trigger_price {
                    panic_with_error!(&env, Error::UnsatisfiedTrigger);
                }
            }
            OrderType::StopLossDecrease => {
                if order.is_long && index_price.min > order.trigger_price {
                    panic_with_error!(&env, Error::UnsatisfiedTrigger);
                }
                if !order.is_long && index_price.min < order.trigger_price {
                    panic_with_error!(&env, Error::UnsatisfiedTrigger);
                }
            }
            // LimitSwap: execute only when the index price is at or below trigger_price.
            // A non-zero trigger_price means the user wants to swap only when the
            // index token is cheap enough (e.g. buy long_token when price <= trigger).
            // When trigger_price == 0 the check is skipped; min_output_amount is the
            // only guard in that case.
            OrderType::LimitSwap
                if order.trigger_price > 0 && index_price.min > order.trigger_price =>
            {
                panic_with_error!(&env, Error::UnsatisfiedTrigger);
            }
            _ => {}
        }

        // Issue #587: record execution quality for trigger orders so the #514
        // reputation/slashing mechanism is fed by real keeper executions.
        // The variance between the trigger the user set and the oracle price
        // the keeper executed at measures how late the keeper was; >5% slashes.
        let executed_price = index_price.mid_price();
        if order.trigger_price > 0 && executed_price > 0 {
            ds.record_keeper_execution(
                &handler,
                &keeper,
                &(executed_price as u128),
                &(order.trigger_price as u128),
            );
        }

        // Dispatch by order type
        match order.order_type {
            OrderType::MarketSwap | OrderType::LimitSwap => {
                // Transfer collateral from vault to first market in path
                let first_market = order
                    .swap_path
                    .get(0)
                    .unwrap_or_else(|| panic_with_error!(&env, Error::InvalidOrderType));
                OrderVaultClient::new(&env, &order_vault).transfer_out(
                    &handler,
                    &order.initial_collateral_token,
                    &first_market,
                    &order.collateral_delta_amount,
                );
                let (token_out, amount_out) = swap_with_path(
                    &env,
                    &data_store,
                    &handler,
                    &oracle,
                    &order.initial_collateral_token,
                    order.collateral_delta_amount,
                    &order.swap_path,
                    &order.receiver,
                );
                if amount_out < order.min_output_amount {
                    panic_with_error!(&env, Error::PriceTooLow);
                }
                // Issue #440: dedicated swap-execution event carrying the actual
                // output token/amount, instead of discarding them and falling
                // back to the generic key+account-only execution event below.
                env.events().publish(
                    (symbol_short!("ord_swp"),),
                    (
                        key.clone(),
                        order.account.clone(),
                        order.initial_collateral_token.clone(),
                        token_out,
                        order.collateral_delta_amount,
                        amount_out,
                    ),
                );
            }

            OrderType::MarketIncrease | OrderType::LimitIncrease | OrderType::StopIncrease => {
                // Transfer collateral from vault into the market pool
                OrderVaultClient::new(&env, &order_vault).transfer_out(
                    &handler,
                    &order.initial_collateral_token,
                    &market.market_token,
                    &order.collateral_delta_amount,
                );

                // Issue #204: apply fee tier based on 30-day rolling volume.
                // Only override the market's base fee when a tier actually
                // applies — overriding with 0 when none qualifies zeroed the
                // opening fee for every trader on markets without tiers.
                let tier_fee_factor = resolve_fee_tier(
                    &env,
                    &data_store,
                    &handler,
                    &order.account,
                    &market.market_token,
                    order.size_delta_usd,
                );
                let fee_key_pos = position_fee_factor_key(&env, &market.market_token, true);
                let fee_key_neg = position_fee_factor_key(&env, &market.market_token, false);
                let ds_client = DataStoreClient::new(&env, &data_store);

                // Issue #1267: fetch referral discount and fold it into the effective fee
                // factor before the position executes. The discount is capped at the full
                // fee (discount_bps is clamped to BPS_DIVISOR) so mul_div_wide can never
                // yield a discount that exceeds the original fee — preventing a malicious
                // referral configuration from extracting more than 100% of the fee.
                let referral_discount_bps: u32 = env
                    .storage()
                    .instance()
                    .get::<_, Address>(&InstanceKey::ReferralStorage)
                    .map(|addr| {
                        ReferralStorageClient::new(&env, &addr)
                            .get_trader_discount_bps(&order.account)
                    })
                    .unwrap_or(0);

                let apply_referral_discount = |base_fee: u128| -> u128 {
                    if referral_discount_bps == 0 || base_fee == 0 {
                        return base_fee;
                    }
                    // Clamp discount_bps to BPS_DIVISOR so the mul_div_wide result
                    // is always <= base_fee (overflow protection for issue #1267).
                    let capped_bps = (referral_discount_bps as u128)
                        .min(gmx_math::BPS_DIVISOR as u128);
                    let discount = mul_div_wide(
                        &env,
                        base_fee as i128,
                        capped_bps as i128,
                        gmx_math::BPS_DIVISOR as i128,
                    );
                    // Double-cap: discount cannot exceed base_fee (guards against
                    // any residual rounding that might push it over).
                    let discount = (discount as u128).min(base_fee);
                    base_fee - discount
                };

                let original_fees = {
                    let original_fee_pos = ds_client.get_u128(&fee_key_pos);
                    let original_fee_neg = ds_client.get_u128(&fee_key_neg);
                    // The effective fee is either the tier override or the market base.
                    let effective_pos = tier_fee_factor.unwrap_or(original_fee_pos);
                    let effective_neg = tier_fee_factor.unwrap_or(original_fee_neg);
                    let discounted_pos = apply_referral_discount(effective_pos);
                    let discounted_neg = apply_referral_discount(effective_neg);
                    // Only write if the value would actually change.
                    if discounted_pos != original_fee_pos || discounted_neg != original_fee_neg {
                        ds_client.set_u128(&handler, &fee_key_pos, &discounted_pos);
                        ds_client.set_u128(&handler, &fee_key_neg, &discounted_neg);
                        Some((original_fee_pos, original_fee_neg))
                    } else {
                        None
                    }
                };

                // Issue #205: snapshot pre-increase state for event
                let pos_key = position_key(
                    &env,
                    &order.account,
                    &market.market_token,
                    &order.initial_collateral_token,
                    order.is_long,
                );
                let pre_position: Option<PositionProps> = env
                    .storage()
                    .persistent()
                    .get(&PositionStorageKey::Position(pos_key.clone()));
                let is_new_position = pre_position.is_none();

                let updated = increase_position(
                    &env,
                    &IncreasePositionParams {
                        data_store: &data_store,
                        caller: &handler,
                        account: &order.account,
                        receiver: &order.receiver,
                        market: &market,
                        collateral_token: &order.initial_collateral_token,
                        size_delta_usd: order.size_delta_usd,
                        collateral_amount: order.collateral_delta_amount,
                        acceptable_price: order.acceptable_price,
                        is_long: order.is_long,
                        index_token_price: &index_price,
                        collateral_price,
                        current_time: env.ledger().timestamp(),
                        for_positive_impact: false,
                    },
                );

                // Restore original fee factors
                if let Some((original_fee_pos, original_fee_neg)) = original_fees {
                    ds_client.set_u128(&handler, &fee_key_pos, &original_fee_pos);
                    ds_client.set_u128(&handler, &fee_key_neg, &original_fee_neg);
                }

                // Issue #206: enforce max leverage. max_leverage_key is stored
                // FLOAT_PRECISION-scaled (issue #625) — every configuration
                // site in the repo (exchange_router, liquidation_handler,
                // benches, and every integration test suite) sets it to
                // `N * FLOAT_PRECISION` for an intended Nx cap, matching
                // position_utils::validate_position's own comparison, which
                // also values collateral in USD (not raw token units) before
                // dividing.
                let max_lev_key = max_leverage_key(&env, &market.market_token);
                let max_leverage = ds_client.get_u128(&max_lev_key) as i128;
                if max_leverage > 0 && updated.collateral_amount > 0 {
                    let collateral_usd = mul_div_wide(
                        &env,
                        updated.collateral_amount,
                        collateral_price,
                        gmx_math::TOKEN_PRECISION,
                    );
                    if collateral_usd > 0 {
                        let effective_leverage = mul_div_wide(
                            &env,
                            updated.size_in_usd,
                            gmx_math::FLOAT_PRECISION,
                            collateral_usd,
                        );
                        if effective_leverage > max_leverage {
                            panic_with_error!(&env, Error::MaxLeverageExceeded);
                        }
                    }
                }

                // Issue #450: enforce the market/side open-interest cap. increase_position
                // itself only applies the OI delta — it never validates against the
                // configured cap — so the real mutating entry point must check it here,
                // after the delta has been applied, using the same aggregation
                // (open_interest_for_side sums both collateral-token buckets) the cap
                // is defined against.
                if gmx_market_utils::validate_open_interest(
                    &env,
                    &data_store,
                    &market,
                    order.is_long,
                )
                .is_err()
                {
                    panic_with_error!(&env, Error::MaxOpenInterestExceeded);
                }

                // Issue: min_collateral_factor was previously only ever evaluated on
                // the decrease path (decrease_position_utils::validate_position), so a
                // brand-new or increased position could sit below the configured
                // collateral floor until its next decrease. Validate the resulting
                // position here — the same place the OI cap is enforced — mirroring
                // how decrease_position_utils validates before persisting.
                validate_position(
                    &env,
                    &data_store,
                    &updated,
                    &market,
                    collateral_price,
                    &index_price,
                );

                // Issue #205: emit position event
                let avg_price = if updated.size_in_tokens > 0 {
                    mul_div_wide(
                        &env,
                        updated.size_in_usd,
                        gmx_math::TOKEN_PRECISION,
                        updated.size_in_tokens,
                    )
                } else {
                    0
                };
                if is_new_position {
                    env.events().publish(
                        (symbol_short!("pos_open"),),
                        PositionOpenedEvent {
                            key: pos_key,
                            account: order.account.clone(),
                            market: market.market_token.clone(),
                            size_in_usd: updated.size_in_usd,
                            collateral_amount: updated.collateral_amount,
                            is_long: order.is_long,
                            avg_entry_price: avg_price,
                        },
                    );
                } else {
                    env.events().publish(
                        (symbol_short!("pos_inc"),),
                        PositionIncreasedEvent {
                            key: pos_key,
                            account: order.account.clone(),
                            market: market.market_token.clone(),
                            delta_size_usd: order.size_delta_usd,
                            delta_collateral: order.collateral_delta_amount,
                            new_size_usd: updated.size_in_usd,
                            avg_entry_price: avg_price,
                        },
                    );
                }
            }

            OrderType::MarketDecrease
            | OrderType::LimitDecrease
            | OrderType::StopLossDecrease
            | OrderType::Liquidation => {
                let pos_key = position_key(
                    &env,
                    &order.account,
                    &market.market_token,
                    &order.initial_collateral_token,
                    order.is_long,
                );
                // Issue #601: decrease_position's own storage lookup panics with
                // a raw string on a missing position. Check existence here so a
                // decrease-type order for a position that never existed (or was
                // already fully closed) reverts with a typed, matchable error
                // instead, mirroring liquidate_position/execute_adl's own
                // PositionNotFound checks above.
                if !env
                    .storage()
                    .persistent()
                    .has(&PositionStorageKey::Position(pos_key.clone()))
                {
                    panic_with_error!(&env, Error::PositionNotFound);
                }
                let result = decrease_position(
                    &env,
                    &DecreasePositionParams {
                        data_store: &data_store,
                        caller: &handler,
                        account: &order.account,
                        receiver: &order.receiver,
                        market: &market,
                        collateral_token: &order.initial_collateral_token,
                        size_delta_usd: order.size_delta_usd,
                        acceptable_price: order.acceptable_price,
                        is_long: order.is_long,
                        index_token_price: &index_price,
                        collateral_price,
                        current_time: env.ledger().timestamp(),
                        swap_path: order.swap_path.clone(),
                        oracle: &oracle,
                        retain_collateral: false,
                    },
                );

                // Issue #205: emit decrease or close event
                if result.is_fully_closed {
                    env.events().publish(
                        (symbol_short!("pos_cls"),),
                        PositionClosedEvent {
                            key: pos_key,
                            account: order.account.clone(),
                            market: market.market_token.clone(),
                            pnl_usd: result.pnl_usd,
                            execution_price: result.execution_price,
                        },
                    );
                } else {
                    env.events().publish(
                        (symbol_short!("pos_dec"),),
                        PositionDecreasedEvent {
                            key: pos_key,
                            account: order.account.clone(),
                            market: market.market_token.clone(),
                            delta_size_usd: order.size_delta_usd,
                            pnl_usd: result.pnl_usd,
                            execution_price: result.execution_price,
                        },
                    );
                }
            }
        }

        // Issue #631: pay the keeper's execution_fee now that dispatch succeeded.
        // Previously nothing referenced order.execution_fee here — it was either
        // silently folded into position collateral / swap input (via the
        // now-fixed collateral_delta_amount, see create_order/create_orders) or,
        // for decrease/liquidation orders, never paid out at all. order_vault
        // holds the fee regardless of order type, same as cancel_order and
        // cleanup_expired_order's existing execution_fee handling.
        if order.execution_fee > 0 {
            OrderVaultClient::new(&env, &order_vault).transfer_out(
                &handler,
                &order.initial_collateral_token,
                &keeper,
                &order.execution_fee,
            );
        }

        // Issue #286: emit funding rate snapshot after position order execution.
        // Swap orders do not update funding state, so they are excluded.
        let is_position_order = matches!(
            order.order_type,
            OrderType::MarketIncrease
                | OrderType::LimitIncrease
                | OrderType::StopIncrease
                | OrderType::MarketDecrease
                | OrderType::LimitDecrease
                | OrderType::StopLossDecrease
                | OrderType::Liquidation
        );
        if is_position_order {
            let funding_factor = ds.get_i128(&saved_funding_factor_per_second_key(
                &env,
                &market.market_token,
            ));
            let oi_long = ds.get_u128(&open_interest_key(
                &env,
                &market.market_token,
                &market.long_token,
                true,
            )) + ds.get_u128(&open_interest_key(
                &env,
                &market.market_token,
                &market.short_token,
                true,
            ));
            let oi_short = ds.get_u128(&open_interest_key(
                &env,
                &market.market_token,
                &market.long_token,
                false,
            )) + ds.get_u128(&open_interest_key(
                &env,
                &market.market_token,
                &market.short_token,
                false,
            ));
            env.events().publish(
                (symbol_short!("fund_snap"),),
                FundingRateSnapshot {
                    market: market.market_token.clone(),
                    funding_factor_per_second: funding_factor,
                    long_open_interest: oi_long,
                    short_open_interest: oi_short,
                    timestamp: env.ledger().timestamp(),
                },
            );
        }

        // Remove order
        remove_order(&env, &data_store, &handler, &key, &order.account);

        // Issue #217: referral tier auto-upgrade — increment volume for the trader's referrer.
        if order.size_delta_usd > 0 {
            if let Some(ref_storage_addr) = env
                .storage()
                .instance()
                .get::<_, Address>(&InstanceKey::ReferralStorage)
            {
                let ref_client = ReferralStorageClient::new(&env, &ref_storage_addr);
                if let Some(referrer) = ref_client.get_trader_referrer(&order.account) {
                    ref_client.increment_referrer_volume(
                        &handler,
                        &referrer,
                        &(order.size_delta_usd as u128),
                    );
                }
            }
        }

        // Issue #249: record keeper liveness — stamp the ORDER_KEEPER role's last
        // activity with the current ledger so the protocol has an on-chain
        // heartbeat. The handler holds CONTROLLER, so it may write to data_store.
        record_keeper_activity(&env, &data_store, &handler, &roles::order_keeper(&env));

        env.events()
            .publish((symbol_short!("ord_exe"),), (key, order.account));
    }

    /// Cancel a pending order and refund collateral to the account.
    pub fn cancel_order(env: Env, caller: Address, key: BytesN<32>) {
        caller.require_auth();

        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let order_vault: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::OrderVault)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let role_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::RoleStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();

        let order: OrderProps = env
            .storage()
            .persistent()
            .get(&OrderStorageKey::Order(key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::OrderNotFound));

        let is_keeper =
            RoleStoreClient::new(&env, &role_store).has_role(&caller, &roles::order_keeper(&env));
        if caller != order.account && !is_keeper {
            panic_with_error!(&env, Error::Unauthorized);
        }

        // Refund collateral for increase/swap order types
        let needs_refund = matches!(
            order.order_type,
            OrderType::MarketIncrease
                | OrderType::LimitIncrease
                | OrderType::StopIncrease
                | OrderType::MarketSwap
                | OrderType::LimitSwap
        );
        if needs_refund && order.collateral_delta_amount > 0 {
            OrderVaultClient::new(&env, &order_vault).transfer_out(
                &handler,
                &order.initial_collateral_token,
                &order.account,
                &order.collateral_delta_amount,
            );
        }

        // Issue #258: return execution_fee to the user on user-initiated cancellation.
        // The keeper earns execution_fee only when it actually attempts execution;
        // a user-cancelled order did no keeper work, so the full fee is refunded.
        if order.execution_fee > 0 {
            OrderVaultClient::new(&env, &order_vault).transfer_out(
                &handler,
                &order.initial_collateral_token,
                &order.account,
                &order.execution_fee,
            );
        }

        remove_order(&env, &data_store, &handler, &key, &order.account);

        env.events()
            .publish((symbol_short!("ord_can"),), (key, order.account));
    }

    /// Issue #272: cancel an order whose `expiry_ledger` has passed. Callable by
    /// anyone; caller receives a small incentive fee from the order's execution_fee.
    pub fn cleanup_expired_order(env: Env, caller: Address, key: BytesN<32>) {
        caller.require_auth();

        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let order_vault: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::OrderVault)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();

        let order: OrderProps = env
            .storage()
            .persistent()
            .get(&OrderStorageKey::Order(key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::OrderNotFound));

        let expiry: u64 = env
            .storage()
            .persistent()
            .get(&OrderStorageKey::OrderExpiry(key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::OrderNotFound));

        if u64::from(env.ledger().sequence()) <= expiry {
            panic_with_error!(&env, Error::UnsatisfiedTrigger);
        }

        // Refund collateral to the order account (minus the incentive).
        // Incentive = 10 % of execution_fee (or execution_fee if execution_fee < 10 %).
        let incentive = order.execution_fee / 10;
        let refund_amount = order.collateral_delta_amount;

        let is_increase_or_swap = matches!(
            order.order_type,
            OrderType::MarketIncrease
                | OrderType::LimitIncrease
                | OrderType::StopIncrease
                | OrderType::MarketSwap
                | OrderType::LimitSwap
        );
        if is_increase_or_swap && refund_amount > 0 {
            OrderVaultClient::new(&env, &order_vault).transfer_out(
                &handler,
                &order.initial_collateral_token,
                &order.account,
                &refund_amount,
            );
        }

        // Transfer incentive from the vault to the caller (if any execution_fee was set).
        if incentive > 0 {
            OrderVaultClient::new(&env, &order_vault).transfer_out(
                &handler,
                &order.initial_collateral_token,
                &caller,
                &incentive,
            );
        }

        remove_order(&env, &data_store, &handler, &key, &order.account);

        env.events().publish(
            (symbol_short!("ord_exp"),),
            (key, order.account, caller, incentive),
        );
    }

    /// Update a pending order's trigger/acceptable price or size delta.
    pub fn update_order(
        env: Env,
        caller: Address,
        key: BytesN<32>,
        size_delta_usd: i128,
        acceptable_price: i128,
        trigger_price: i128,
        min_output_amount: i128,
    ) {
        caller.require_auth();

        let mut order: OrderProps = env
            .storage()
            .persistent()
            .get(&OrderStorageKey::Order(key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::OrderNotFound));

        if caller != order.account {
            panic_with_error!(&env, Error::Unauthorized);
        }

        order.size_delta_usd = size_delta_usd;
        order.acceptable_price = acceptable_price;
        order.trigger_price = trigger_price;
        order.min_output_amount = min_output_amount;
        order.updated_at_time = env.ledger().timestamp();

        env.storage()
            .persistent()
            .set(&OrderStorageKey::Order(key.clone()), &order);
        env.storage().persistent().extend_ttl(
            &OrderStorageKey::Order(key.clone()),
            MIN_BUMP_THRESHOLD,
            PERSISTENT_BUMP_TARGET,
        );

        // Clear frozen flag if set (order is being updated = re-enabled)
        env.storage()
            .persistent()
            .remove(&OrderStorageKey::OrderFrozen(key.clone()));

        // Issue #441: include the account and the new field values so an
        // indexer/UI can see what changed without re-fetching the order.
        env.events().publish(
            (symbol_short!("ord_upd"),),
            (
                key,
                caller,
                order.account,
                size_delta_usd,
                acceptable_price,
                trigger_price,
                min_output_amount,
            ),
        );
    }

    /// Freeze an order that cannot currently be executed.
    pub fn freeze_order(env: Env, keeper: Address, key: BytesN<32>) {
        keeper.require_auth();
        require_order_keeper(&env, &keeper);

        let order: OrderProps = env
            .storage()
            .persistent()
            .get(&OrderStorageKey::Order(key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::OrderNotFound));

        env.storage()
            .persistent()
            .set(&OrderStorageKey::OrderFrozen(key.clone()), &true);
        env.storage().persistent().extend_ttl(
            &OrderStorageKey::OrderFrozen(key.clone()),
            MIN_BUMP_THRESHOLD,
            PERSISTENT_BUMP_TARGET,
        );

        // Issue #441: include the affected account and the freezing keeper.
        env.events()
            .publish((symbol_short!("ord_frz"),), (key, order.account, keeper));
    }

    /// Return a stored order by key, or None if not found.
    pub fn get_order(env: Env, key: BytesN<32>) -> Option<OrderProps> {
        env.storage().persistent().get(&OrderStorageKey::Order(key))
    }

    /// Return a stored position by its position_key (sha256 hash), or None.
    /// Used by liquidation_handler and adl_handler to check position health.
    pub fn get_position(env: Env, key: BytesN<32>) -> Option<PositionProps> {
        env.storage()
            .persistent()
            .get(&PositionStorageKey::Position(key))
    }

    /// Force-liquidate a position. Called by the liquidation_handler after role/health checks.
    ///
    /// Positions live in order_handler storage, so liquidation must run here.
    ///
    /// Returns a `LiquidatePositionResult` so liquidation_handler can include the
    /// price, fee, and PnL in its own confirmation event (issue #437) without
    /// re-deriving them or correlating a separate transfer event.
    pub fn liquidate_position(
        env: Env,
        keeper: Address, // must have LIQUIDATION_KEEPER role
        account: Address,
        market: Address,
        collateral_token: Address,
        is_long: bool,
    ) -> LiquidatePositionResult {
        keeper.require_auth();
        require_liquidation_keeper(&env, &keeper);

        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let oracle: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Oracle)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();

        let market_props = load_market_props(&env, &data_store, &market);
        let oracle_client = OracleClient::new(&env, &oracle);
        let index_price = oracle_client.get_primary_price(&market_props.index_token);
        let collateral_price = oracle_client
            .get_primary_price(&collateral_token)
            .mid_price();

        // Load position to get size
        use gmx_keys::position_key;
        let pk = position_key(&env, &account, &market, &collateral_token, is_long);
        let position: PositionProps = env
            .storage()
            .persistent()
            .get(&PositionStorageKey::Position(pk.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::PositionNotFound));

        // Validate liquidatability
        if !gmx_position_utils::is_liquidatable(
            &env,
            &data_store,
            &position,
            &market_props,
            collateral_price,
            &index_price,
        ) {
            panic_with_error!(&env, Error::InvalidOrderType);
        }

        // Handle keeper execution fee (feature #208): deduct from position collateral first
        let ds = DataStoreClient::new(&env, &data_store);
        let keeper_fee_key = liquidation_execution_fee_key(&env, &market);
        let keeper_execution_fee = ds.get_u128(&keeper_fee_key);

        let mut fee_to_transfer: i128 = 0;
        if keeper_execution_fee > 0 {
            let keeper_fee_i128 = keeper_execution_fee as i128;
            fee_to_transfer = if keeper_fee_i128 <= position.collateral_amount {
                keeper_fee_i128
            } else {
                position.collateral_amount
            };

            if fee_to_transfer > 0 {
                // Issue #411: by liquidation time the position's collateral lives in the
                // market pool, not order_vault (which only holds collateral in flight
                // during order creation/execution) — pay the keeper via the same
                // custodian withdrawal path decrease_position uses for its output.
                MarketTokenClient::new(&env, &market_props.market_token).withdraw_from_pool(
                    &handler,
                    &collateral_token,
                    &keeper,
                    &fee_to_transfer,
                );
                // Issue #629: withdraw_from_pool only moves real tokens — it has no
                // knowledge of data_store's pool_amount ledger. Every other real
                // withdrawal out of the pool in this codebase pairs the transfer
                // with a matching apply_delta_to_pool_amount; this one didn't,
                // permanently drifting pool_amount above the pool's real balance.
                gmx_market_utils::apply_delta_to_pool_amount(
                    &env,
                    &data_store,
                    &handler,
                    &market_props,
                    &collateral_token,
                    -fee_to_transfer,
                );

                // Reflect the fee already paid out of pool custody in the
                // position's own stored collateral before decrease_position
                // re-reads it fresh from storage — otherwise decrease_position
                // computes the account's payout off the pre-fee collateral,
                // double-paying this same fee out of the pool a second time.
                let mut position_after_fee = position.clone();
                position_after_fee.collateral_amount =
                    position.collateral_amount.saturating_sub(fee_to_transfer);
                env.storage().persistent().set(
                    &PositionStorageKey::Position(pk.clone()),
                    &position_after_fee,
                );
            }
        }

        let liq_pos_key = position_key(&env, &account, &market, &collateral_token, is_long);
        let result = decrease_position(
            &env,
            &DecreasePositionParams {
                data_store: &data_store,
                caller: &handler,
                account: &account,
                receiver: &account,
                market: &market_props,
                collateral_token: &collateral_token,
                size_delta_usd: position.size_in_usd,
                acceptable_price: 0,
                is_long,
                index_token_price: &index_price,
                collateral_price,
                current_time: env.ledger().timestamp(),
                swap_path: soroban_sdk::Vec::new(&env),
                oracle: &oracle,
                retain_collateral: false,
            },
        );

        // Issue #205 / #437: structured liquidation event, including the keeper's
        // execution fee and the realised PnL so indexers don't need to replay
        // storage state or correlate a separate transfer event.
        env.events().publish(
            (symbol_short!("pos_liq"),),
            PositionLiquidatedEvent {
                key: liq_pos_key,
                account: account.clone(),
                market: market.clone(),
                execution_price: result.execution_price,
                remaining_collateral: result.remaining_collateral,
                keeper_execution_fee: fee_to_transfer,
                pnl_usd: result.pnl_usd,
            },
        );

        LiquidatePositionResult {
            execution_price: result.execution_price,
            keeper_execution_fee: fee_to_transfer,
            pnl_usd: result.pnl_usd,
        }
    }

    /// Partially close a liquidatable position (issue #533). Called by
    /// liquidation_handler after role/health checks, mirroring `liquidate_position`
    /// and `execute_adl`'s delegation pattern: positions live in order_handler
    /// storage, so the actual size reduction — and the keeper execution fee, paid
    /// the same way `liquidate_position` pays it — must happen here, not in the
    /// wrapper. Unlike a full liquidation, the position is left open at its
    /// reduced size rather than removed.
    pub fn partial_liquidate_position(
        env: Env,
        keeper: Address, // must have LIQUIDATION_KEEPER role
        account: Address,
        market: Address,
        collateral_token: Address,
        is_long: bool,
        liquidation_factor_bps: u128,
    ) -> PartialLiquidatePositionResult {
        keeper.require_auth();
        require_liquidation_keeper(&env, &keeper);

        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let oracle: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Oracle)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();

        let market_props = load_market_props(&env, &data_store, &market);
        let oracle_client = OracleClient::new(&env, &oracle);
        let index_price = oracle_client.get_primary_price(&market_props.index_token);
        let collateral_price = oracle_client
            .get_primary_price(&collateral_token)
            .mid_price();

        let pk = position_key(&env, &account, &market, &collateral_token, is_long);
        let position: PositionProps = env
            .storage()
            .persistent()
            .get(&PositionStorageKey::Position(pk.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::PositionNotFound));

        // Re-validate liquidatability — a caller that bypasses liquidation_handler
        // and calls this entry point directly must not be able to partially close
        // a healthy position.
        if !gmx_position_utils::is_liquidatable(
            &env,
            &data_store,
            &position,
            &market_props,
            collateral_price,
            &index_price,
        ) {
            panic_with_error!(&env, Error::NotLiquidatable);
        }

        let factor = (liquidation_factor_bps.min(10_000)) as i128;
        // size_in_usd is FLOAT_PRECISION-scaled (10^30) — a naive `size * factor`
        // overflows i128 well before the division by 10_000 brings it back down,
        // so this must go through the same wide-multiply helper every other
        // FLOAT_PRECISION-scaled computation in this codebase uses.
        let liquidated_size_usd = mul_div_wide(&env, position.size_in_usd, factor, 10_000);
        let remaining_size_usd = position.size_in_usd.saturating_sub(liquidated_size_usd);

        // Handle keeper execution fee (mirrors liquidate_position's #208 handling):
        // deduct from position collateral first, capped at what the position holds.
        let ds = DataStoreClient::new(&env, &data_store);
        let keeper_fee_key = liquidation_execution_fee_key(&env, &market);
        let keeper_execution_fee = ds.get_u128(&keeper_fee_key);

        let mut fee_to_transfer: i128 = 0;
        if keeper_execution_fee > 0 {
            let keeper_fee_i128 = keeper_execution_fee as i128;
            fee_to_transfer = if keeper_fee_i128 <= position.collateral_amount {
                keeper_fee_i128
            } else {
                position.collateral_amount
            };

            if fee_to_transfer > 0 {
                MarketTokenClient::new(&env, &market_props.market_token).withdraw_from_pool(
                    &handler,
                    &collateral_token,
                    &keeper,
                    &fee_to_transfer,
                );
                gmx_market_utils::apply_delta_to_pool_amount(
                    &env,
                    &data_store,
                    &handler,
                    &market_props,
                    &collateral_token,
                    -fee_to_transfer,
                );

                // Reflect the fee already paid out of pool custody in the
                // position's own stored collateral before decrease_position
                // re-reads it fresh from storage. Without this, retain_collateral
                // (below) would keep the *pre-fee* collateral figure with the
                // position forever — silently overstating what actually backs
                // it and letting the same fee be harvested again on a later
                // partial liquidation of the same position — and a 100%-factor
                // close would double-pay the fee out of the pool exactly as a
                // full `liquidate_position` close would without this fix.
                let mut position_after_fee = position.clone();
                position_after_fee.collateral_amount =
                    position.collateral_amount.saturating_sub(fee_to_transfer);
                env.storage().persistent().set(
                    &PositionStorageKey::Position(pk.clone()),
                    &position_after_fee,
                );
            }
        }

        let result = decrease_position(
            &env,
            &DecreasePositionParams {
                data_store: &data_store,
                caller: &handler,
                account: &account,
                receiver: &account,
                market: &market_props,
                collateral_token: &collateral_token,
                size_delta_usd: liquidated_size_usd,
                acceptable_price: 0,
                is_long,
                index_token_price: &index_price,
                collateral_price,
                current_time: env.ledger().timestamp(),
                swap_path: soroban_sdk::Vec::new(&env),
                oracle: &oracle,
                retain_collateral: true,
            },
        );

        env.events().publish(
            (symbol_short!("prt_liq"),),
            (
                pk,
                account,
                liquidated_size_usd,
                remaining_size_usd,
                result.execution_price,
                fee_to_transfer,
                result.pnl_usd,
            ),
        );

        PartialLiquidatePositionResult {
            execution_price: result.execution_price,
            keeper_execution_fee: fee_to_transfer,
            pnl_usd: result.pnl_usd,
            liquidated_size_usd,
            remaining_size_usd,
        }
    }

    /// Partially close a profitable position for ADL. Called by adl_handler after checks.
    ///
    /// Issue #417: adl_handler performs these same checks before calling here, but
    /// this contract grants the ADL_KEEPER role check directly and is independently
    /// callable — so the real mutating entry point must re-validate its own
    /// preconditions rather than trust the wrapper, exactly as `liquidate_position`
    /// re-checks `is_liquidatable` instead of trusting `liquidation_handler`.
    pub fn execute_adl(
        env: Env,
        keeper: Address, // must have ADL_KEEPER role
        account: Address,
        market: Address,
        collateral_token: Address,
        is_long: bool,
        size_delta_usd: i128,
    ) {
        keeper.require_auth();
        require_adl_keeper(&env, &keeper);

        let data_store: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::DataStore)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let oracle: Address = env
            .storage()
            .instance()
            .get(&InstanceKey::Oracle)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        let handler = env.current_contract_address();

        let market_props = load_market_props(&env, &data_store, &market);
        let oracle_client = OracleClient::new(&env, &oracle);
        let index_price = oracle_client.get_primary_price(&market_props.index_token);
        let collateral_price = oracle_client
            .get_primary_price(&collateral_token)
            .mid_price();

        // Issue #417: ADL is only required when the pool's PnL ratio for this
        // market/side exceeds the configured threshold.
        let long_price = oracle_client.get_primary_price(&market_props.long_token);
        let short_price = oracle_client.get_primary_price(&market_props.short_token);
        if !gmx_market_utils::is_adl_required(
            &env,
            &data_store,
            &market_props,
            &long_price,
            &short_price,
            &index_price,
            is_long,
        ) {
            panic_with_error!(&env, Error::AdlRequirementNotMet);
        }

        // Issue #417: ADL may only partially close a position that is currently
        // profitable.
        let adl_pos_key = position_key(&env, &account, &market, &collateral_token, is_long);
        let position: PositionProps = env
            .storage()
            .persistent()
            .get(&PositionStorageKey::Position(adl_pos_key))
            .unwrap_or_else(|| panic_with_error!(&env, Error::PositionNotFound));
        let (adl_pnl_usd, _) =
            gmx_position_utils::get_position_pnl_usd(&env, &position, &index_price, size_delta_usd);
        if adl_pnl_usd <= 0 {
            panic_with_error!(&env, Error::AdlPositionNotProfitable);
        }

        let result = decrease_position(
            &env,
            &DecreasePositionParams {
                data_store: &data_store,
                caller: &handler,
                account: &account,
                receiver: &account,
                market: &market_props,
                collateral_token: &collateral_token,
                size_delta_usd,
                acceptable_price: 0,
                is_long,
                index_token_price: &index_price,
                collateral_price,
                current_time: env.ledger().timestamp(),
                swap_path: soroban_sdk::Vec::new(&env),
                oracle: &oracle,
                retain_collateral: false,
            },
        );

        env.events().publish(
            (symbol_short!("adl_exe"),),
            (account, market, size_delta_usd, result.pnl_usd),
        );
    }
}

// ─── Fee tier resolution (issue #204) ────────────────────────────────────────

/// Walk fee tiers 0-4, find the best (lowest) fee factor the trader qualifies for
/// based on their 30-day rolling volume. Returns the qualifying fee factor or 0.
fn resolve_fee_tier(
    env: &Env,
    data_store: &Address,
    caller: &Address,
    account: &Address,
    market: &Address,
    size_delta_usd: i128,
) -> Option<u128> {
    const WINDOW_LEDGERS: u32 = 518_400; // 30 days × 24h × 720 ledgers/h
    let ds = DataStoreClient::new(env, data_store);

    let vol_key = trader_volume_key(env, account, market);
    let win_key = trader_volume_window_start_key(env, account, market);

    let current_ledger: u32 = env.ledger().sequence();
    // window_start is stored as u128 but only the lower 32 bits are meaningful
    // (ledger sequence is u32).  Cast before comparison to stay in the same domain.
    let window_start = ds.get_u128(&win_key) as u32;

    // Use wrapping_sub so the expiry check is correct even when the ledger
    // sequence counter wraps through u32::MAX.  saturating_sub would return 0
    // whenever current_ledger < window_start (e.g. after a wrap), making the
    // window appear perpetually unexpired.
    let window_expired = current_ledger.wrapping_sub(window_start) > WINDOW_LEDGERS;

    // Reset window if expired
    let current_volume = if window_expired {
        ds.set_u128(caller, &win_key, &(current_ledger as u128));
        ds.set_u128(caller, &vol_key, &(size_delta_usd as u128));
        size_delta_usd as u128
    } else {
        ds.apply_delta_to_u128(caller, &vol_key, &size_delta_usd)
    };

    // Walk tiers 0-4, return best qualifying fee (None if no tier qualifies,
    // so the caller keeps the market's base position fee).
    let mut best_fee: Option<u128> = None;
    for tier in 0u32..5u32 {
        let thresh_key = fee_tier_volume_threshold_key(env, market, tier);
        let threshold = ds.get_u128(&thresh_key);
        if threshold == 0 {
            break; // tier not configured
        }
        if current_volume >= threshold {
            let factor_key = fee_tier_position_fee_factor_key(env, market, tier);
            let fee_factor = ds.get_u128(&factor_key);
            if fee_factor > 0 {
                best_fee = Some(fee_factor);
            }
        }
    }
    best_fee
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

fn require_order_keeper(env: &Env, caller: &Address) {
    let role_store: Address = env
        .storage()
        .instance()
        .get(&InstanceKey::RoleStore)
        .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized));
    if !RoleStoreClient::new(env, &role_store).has_role(caller, &roles::order_keeper(env)) {
        panic_with_error!(env, Error::Unauthorized);
    }
}

fn require_liquidation_keeper(env: &Env, caller: &Address) {
    let role_store: Address = env
        .storage()
        .instance()
        .get(&InstanceKey::RoleStore)
        .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized));
    if !RoleStoreClient::new(env, &role_store).has_role(caller, &roles::liquidation_keeper(env)) {
        panic_with_error!(env, Error::Unauthorized);
    }
}

fn require_adl_keeper(env: &Env, caller: &Address) {
    let role_store: Address = env
        .storage()
        .instance()
        .get(&InstanceKey::RoleStore)
        .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized));
    if !RoleStoreClient::new(env, &role_store).has_role(caller, &roles::adl_keeper(env)) {
        panic_with_error!(env, Error::Unauthorized);
    }
}

fn load_market_props(env: &Env, data_store: &Address, market_token: &Address) -> MarketProps {
    let ds = DataStoreClient::new(env, data_store);
    let index_token = ds
        .get_address(&market_index_token_key(env, market_token))
        .unwrap_or_else(|| panic_with_error!(env, Error::InvalidMarket));
    let long_token = ds
        .get_address(&market_long_token_key(env, market_token))
        .unwrap_or_else(|| panic_with_error!(env, Error::InvalidMarket));
    let short_token = ds
        .get_address(&market_short_token_key(env, market_token))
        .unwrap_or_else(|| panic_with_error!(env, Error::InvalidMarket));
    MarketProps {
        market_token: market_token.clone(),
        index_token,
        long_token,
        short_token,
    }
}

fn remove_order(
    env: &Env,
    data_store: &Address,
    caller: &Address,
    key: &BytesN<32>,
    account: &Address,
) {
    env.storage()
        .persistent()
        .remove(&OrderStorageKey::Order(key.clone()));
    env.storage()
        .persistent()
        .remove(&OrderStorageKey::OrderFrozen(key.clone()));
    // Issue #272: clean up any per-order expiry that was set.
    env.storage()
        .persistent()
        .remove(&OrderStorageKey::OrderExpiry(key.clone()));
    let ds = DataStoreClient::new(env, data_store);
    ds.remove_bytes32_from_set(caller, &order_list_key(env), key);
    ds.remove_bytes32_from_set(caller, &account_order_list_key(env, account), key);
}

/// Issue #249: stamp the current ledger sequence as `role`'s last activity.
/// `caller` must hold CONTROLLER in data_store (the handler does).
fn record_keeper_activity(env: &Env, data_store: &Address, caller: &Address, role: &BytesN<32>) {
    let ledger = env.ledger().sequence() as u128;
    DataStoreClient::new(env, data_store).set_u128(
        caller,
        &last_keeper_activity_key(env, role),
        &ledger,
    );
}

/// Read `role`'s configured heartbeat timeout, falling back to the default when
/// unset (issue #249).
fn keeper_heartbeat_timeout(env: &Env, data_store: &Address, role: &BytesN<32>) -> u64 {
    let stored =
        DataStoreClient::new(env, data_store).get_u128(&keeper_heartbeat_timeout_key(env, role));
    if stored == 0 {
        DEFAULT_KEEPER_HEARTBEAT_TIMEOUT
    } else {
        stored as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data_store::{DataStore, DataStoreClient as DsClient};
    use deposit_handler::{CreateDepositParams, DepositHandler, DepositHandlerClient};
    use deposit_vault::{DepositVault, DepositVaultClient as DVClient};
    use gmx_keys::{position_key, roles};
    use gmx_types::TokenPrice;
    use market_token::{MarketToken, MarketTokenClient as MtClient};
    use oracle::{Oracle, OracleClient as OClient};
    use order_vault::{OrderVault, OrderVaultClient as OVClient};
    use role_store::{RoleStore, RoleStoreClient as RsClient};
    use soroban_sdk::{
        testutils::{Address as _, BytesN as _, Ledger as _},
        token::StellarAssetClient,
        BytesN, Env, Vec,
    };

    const COLLATERAL: i128 = 10_000_000;

    #[allow(dead_code)]
    struct World {
        env: Env,
        admin: Address,
        keeper: Address,
        user: Address,
        rs: Address,
        ds: Address,
        oracle: Address,
        dep_vault: Address,
        ord_vault: Address,
        dep_handler: Address,
        ord_handler: Address,
        market_tk: Address,
        long_tk: Address,
        short_tk: Address,
        index_tk: Address,
    }

    fn setup() -> World {
        let env = Env::default();
        env.mock_all_auths();
        env.cost_estimate().budget().reset_unlimited();

        let admin = Address::generate(&env);
        let keeper = Address::generate(&env);
        let user = Address::generate(&env);

        let rs = env.register(RoleStore, ());
        let rs_c = RsClient::new(&env, &rs);
        rs_c.initialize(&admin);
        rs_c.grant_role(&admin, &admin, &roles::controller(&env));
        rs_c.grant_role(&admin, &keeper, &roles::order_keeper(&env));
        rs_c.grant_role(&admin, &keeper, &roles::liquidation_keeper(&env));

        let ds = env.register(DataStore, ());
        DsClient::new(&env, &ds).initialize(&admin, &rs);

        let oracle_addr = env.register(Oracle, ());
        let passphrase = soroban_sdk::Bytes::from_slice(&env, b"Test SDF Network ; September 2015");
        OClient::new(&env, &oracle_addr).initialize(&admin, &rs, &ds, &passphrase);

        let long_tk = env
            .register_stellar_asset_contract_v2(admin.clone())
            .address();
        let short_tk = env
            .register_stellar_asset_contract_v2(admin.clone())
            .address();

        let market_tk = env.register(MarketToken, ());
        MtClient::new(&env, &market_tk).initialize(
            &admin,
            &rs,
            &7u32,
            &soroban_sdk::String::from_str(&env, "GMX Market Token"),
            &soroban_sdk::String::from_str(&env, "GM"),
            &long_tk,
            &short_tk,
        );
        rs_c.grant_role(&admin, &market_tk, &roles::controller(&env));

        let dep_vault = env.register(DepositVault, ());
        DVClient::new(&env, &dep_vault).initialize(&admin, &rs);

        let ord_vault = env.register(OrderVault, ());
        OVClient::new(&env, &ord_vault).initialize(&admin, &rs);

        let dep_handler = env.register(DepositHandler, ());
        DepositHandlerClient::new(&env, &dep_handler).initialize(
            &admin,
            &rs,
            &ds,
            &oracle_addr,
            &dep_vault,
        );
        rs_c.grant_role(&admin, &dep_handler, &roles::controller(&env));

        let ord_handler = env.register(OrderHandler, ());
        OrderHandlerClient::new(&env, &ord_handler).initialize(
            &admin,
            &rs,
            &ds,
            &oracle_addr,
            &ord_vault,
        );
        rs_c.grant_role(&admin, &ord_handler, &roles::controller(&env));
        let index_tk = Address::generate(&env);

        let ds_c = DsClient::new(&env, &ds);
        ds_c.set_address(
            &admin,
            &gmx_keys::market_index_token_key(&env, &market_tk),
            &index_tk,
        );
        ds_c.set_address(
            &admin,
            &gmx_keys::market_long_token_key(&env, &market_tk),
            &long_tk,
        );
        ds_c.set_address(
            &admin,
            &gmx_keys::market_short_token_key(&env, &market_tk),
            &short_tk,
        );

        World {
            env,
            admin,
            keeper,
            user,
            rs,
            ds,
            oracle: oracle_addr,
            dep_vault,
            ord_vault,
            dep_handler,
            ord_handler,
            market_tk,
            long_tk,
            short_tk,
            index_tk,
        }
    }

    fn set_prices(w: &World, index_usd: i128) {
        let fp = gmx_math::FLOAT_PRECISION;
        OClient::new(&w.env, &w.oracle).set_prices_simple(
            &w.keeper,
            &Vec::from_array(
                &w.env,
                [
                    TokenPrice {
                        token: w.long_tk.clone(),
                        min: index_usd,
                        max: index_usd,
                    },
                    TokenPrice {
                        token: w.short_tk.clone(),
                        min: fp,
                        max: fp,
                    },
                    TokenPrice {
                        token: w.index_tk.clone(),
                        min: index_usd,
                        max: index_usd,
                    },
                ],
            ),
        );
    }

    fn seed_pool(w: &World) {
        let lp = Address::generate(&w.env);
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&lp, &100_000_000_i128);
        StellarAssetClient::new(&w.env, &w.short_tk).mint(&lp, &50_000_000_i128);
        set_prices(w, 2000 * gmx_math::FLOAT_PRECISION);
        let k = DepositHandlerClient::new(&w.env, &w.dep_handler).create_deposit(
            &lp,
            &CreateDepositParams {
                receiver: lp.clone(),
                market: w.market_tk.clone(),
                initial_long_token: w.long_tk.clone(),
                initial_short_token: w.short_tk.clone(),
                long_token_amount: 100_000_000,
                short_token_amount: 50_000_000,
                min_market_tokens: 1,
                execution_fee: 0,
            },
        );
        DepositHandlerClient::new(&w.env, &w.dep_handler).execute_deposit(&w.keeper, &k);
    }

    fn create_increase_order(
        w: &World,
        order_type: OrderType,
        trigger_price: i128,
    ) -> (OrderHandlerClient<'_>, BytesN<32>) {
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: COLLATERAL,
                trigger_price,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        (hc, key)
    }

    fn create_stop_increase(
        w: &World,
        user: &Address,
        collateral: i128,
        trigger_price: i128,
        acceptable_price: i128,
    ) -> BytesN<32> {
        soroban_sdk::token::Client::new(&w.env, &w.long_tk).transfer(
            user,
            &w.ord_vault,
            &collateral,
        );
        OrderHandlerClient::new(&w.env, &w.ord_handler).create_order(
            user,
            &CreateOrderParams {
                receiver: user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: collateral,
                collateral_delta_amount: collateral,
                trigger_price,
                acceptable_price,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::StopIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        )
    }

    // ── Issue #50: StopIncrease trigger-boundary tests ────────────────────────

    #[test]
    fn stop_increase_at_trigger_price_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let user = Address::generate(&w.env);
        let collateral = 10_000_000_i128;
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&user, &collateral);
        let trigger = 2000 * fp;
        set_prices(&w, trigger);
        let key = create_stop_increase(&w, &user, collateral, trigger, 0);
        set_prices(&w, trigger);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);
        assert!(
            OrderHandlerClient::new(&w.env, &w.ord_handler)
                .get_order(&key)
                .is_none(),
            "order must be removed after successful execution"
        );
    }

    #[test]
    fn stop_increase_above_trigger_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let user = Address::generate(&w.env);
        let collateral = 500_0000i128;
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&user, &collateral);
        let trigger = 1800 * fp;
        set_prices(&w, 2000 * fp);
        let key = create_stop_increase(&w, &user, collateral, trigger, 0);
        set_prices(&w, 2000 * fp);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);
        assert!(
            OrderHandlerClient::new(&w.env, &w.ord_handler)
                .get_order(&key)
                .is_none(),
            "order must be removed after successful execution above trigger"
        );
    }

    #[test]
    #[should_panic]
    fn stop_increase_below_trigger_reverts() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let user = Address::generate(&w.env);
        let collateral = 10_000_000_i128;
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&user, &collateral);
        let trigger = 2500 * fp;
        set_prices(&w, 2000 * fp);
        let key = create_stop_increase(&w, &user, collateral, trigger, 0);
        set_prices(&w, 2000 * fp);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);
    }

    #[test]
    fn stop_increase_cancel_refunds_collateral() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let user = Address::generate(&w.env);
        let collateral = 800_0000i128;
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&user, &collateral);
        let trigger = 2500 * fp;
        set_prices(&w, 2000 * fp);
        let key = create_stop_increase(&w, &user, collateral, trigger, 0);
        let bal_before = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&user);
        OrderHandlerClient::new(&w.env, &w.ord_handler).cancel_order(&user, &key);
        let bal_after = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&user);
        assert!(
            OrderHandlerClient::new(&w.env, &w.ord_handler)
                .get_order(&key)
                .is_none(),
            "order removed after cancel"
        );
        assert_eq!(
            bal_after - bal_before,
            collateral,
            "full collateral must be refunded on cancel"
        );
    }

    // ── Issue #47: collateral model guard ────────────────────────────────────

    #[test]
    #[should_panic]
    fn create_order_without_collateral_reverts() {
        let w = setup();
        OrderHandlerClient::new(&w.env, &w.ord_handler).create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
    }

    #[test]
    fn vault_balance_invariant_holds_after_create() {
        let w = setup();
        let (_hc, _key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        let ov = OVClient::new(&w.env, &w.ord_vault);
        let recorded = ov.get_recorded_balance(&w.long_tk);
        let on_chain = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.ord_vault);
        assert_eq!(recorded, on_chain, "vault recorded ≠ on-chain balance");
        assert_eq!(
            recorded, COLLATERAL,
            "vault should hold exactly the deposited collateral"
        );
    }

    #[test]
    fn cancel_order_refunds_collateral_to_user() {
        let w = setup();
        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        let before = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.user);
        hc.cancel_order(&w.user, &key);
        let after = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.user);
        assert_eq!(
            after - before,
            COLLATERAL,
            "user should receive full collateral refund"
        );
        assert!(
            hc.get_order(&key).is_none(),
            "order must be removed after cancel"
        );
        assert_eq!(
            OVClient::new(&w.env, &w.ord_vault).get_recorded_balance(&w.long_tk),
            0,
            "vault recorded balance must be zero after refund"
        );
    }

    #[test]
    #[should_panic]
    fn double_create_order_without_new_deposit_reverts() {
        let w = setup();
        let _ = create_increase_order(&w, OrderType::MarketIncrease, 0);
        OrderHandlerClient::new(&w.env, &w.ord_handler).create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
    }

    // ── Issue #49: limit increase order lifecycle ─────────────────────────────

    #[test]
    #[should_panic]
    fn limit_increase_unsatisfied_trigger_reverts() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let (hc, key) = create_increase_order(&w, OrderType::LimitIncrease, 1000 * fp);
        set_prices(&w, 2000 * fp);
        hc.execute_order(&w.keeper, &key);
    }

    #[test]
    fn limit_increase_satisfied_trigger_creates_position() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let (hc, key) = create_increase_order(&w, OrderType::LimitIncrease, 3000 * fp);
        set_prices(&w, 2000 * fp);
        hc.execute_order(&w.keeper, &key);
        assert!(
            hc.get_order(&key).is_none(),
            "order should be removed after execution"
        );
        let pk = position_key(&w.env, &w.user, &w.market_tk, &w.long_tk, true);
        let position = hc
            .get_position(&pk)
            .expect("position must exist after limit increase execution");
        assert!(
            position.size_in_usd > 0,
            "position size_in_usd must be positive"
        );
        assert_eq!(
            position.market, w.market_tk,
            "position market must match order market"
        );
        assert!(position.is_long, "position must be long");
        assert_eq!(
            position.collateral_token, w.long_tk,
            "collateral token must match"
        );
        let long_oi = DsClient::new(&w.env, &w.ds).get_u128(&gmx_keys::open_interest_key(
            &w.env,
            &w.market_tk,
            &w.long_tk,
            true,
        ));
        assert!(
            long_oi > 0,
            "long open interest must increase after limit increase execution"
        );
    }

    // ── Issue #625: max_leverage_key must be read at the same FLOAT_PRECISION
    //    scale every configuration site in the repo writes it at ─────────────

    /// A position opened within the configured max-leverage cap must succeed.
    #[test]
    fn increase_within_max_leverage_cap_succeeds() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        // Cap at 2x, in the same scale every real config site uses.
        DsClient::new(&w.env, &w.ds).set_u128(
            &w.admin,
            &gmx_keys::max_leverage_key(&w.env, &w.market_tk),
            &((2u128) * fp as u128),
        );
        set_prices(&w, 2000 * fp);
        // create_increase_order: size_delta_usd = 2000*fp against COLLATERAL
        // (1 token @ $2000) → exactly 1x, within the 2x cap.
        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);
        let pk = position_key(&w.env, &w.user, &w.market_tk, &w.long_tk, true);
        assert!(
            hc.get_position(&pk).is_some(),
            "position must be created when leverage is within the configured cap"
        );
    }

    /// A position opened beyond the configured max-leverage cap must revert —
    /// regression test for the FLOAT_PRECISION scale bug (issue #625): before
    /// the fix, this cap was silently inert against every real configuration
    /// in the repo (`N * FLOAT_PRECISION`) because the check compared it
    /// against a raw `size * 100 / collateral` value many orders of magnitude
    /// smaller.
    #[test]
    #[should_panic]
    fn increase_beyond_max_leverage_cap_reverts() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        // Cap at 2x, in the same scale every real config site uses.
        DsClient::new(&w.env, &w.ds).set_u128(
            &w.admin,
            &gmx_keys::max_leverage_key(&w.env, &w.market_tk),
            &((2u128) * fp as u128),
        );
        set_prices(&w, 2000 * fp);
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                // 1 token ($2000) of collateral backing a $10,000 position = 5x.
                size_delta_usd: 10_000 * fp,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        hc.execute_order(&w.keeper, &key);
    }

    // ── min_collateral_factor must be enforced on the increase path ──────────
    //
    // Before this fix the factor was only ever evaluated on the decrease path
    // (decrease_position_utils::validate_position), so a brand-new position
    // could be opened below the configured collateral floor and only be judged
    // at its next decrease or liquidation.

    /// Opening a position whose collateral is below the configured
    /// min_collateral_factor floor for its size must revert.
    #[test]
    #[should_panic]
    fn increase_below_min_collateral_factor_reverts() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        // 50% floor: every position needs collateral_usd >= size_in_usd / 2.
        DsClient::new(&w.env, &w.ds).set_u128(
            &w.admin,
            &gmx_keys::min_collateral_factor_key(&w.env, &w.market_tk),
            &((fp / 2) as u128),
        );
        set_prices(&w, 2000 * fp);
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                // 1 token ($2000) backing $10,000 → 20% collateral ratio < 50% floor.
                size_delta_usd: 10_000 * fp,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        hc.execute_order(&w.keeper, &key);
    }

    /// A position whose collateral meets the configured min_collateral_factor
    /// floor must still open — the new check only rejects under-collateralised ones.
    #[test]
    fn increase_meeting_min_collateral_factor_succeeds() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        DsClient::new(&w.env, &w.ds).set_u128(
            &w.admin,
            &gmx_keys::min_collateral_factor_key(&w.env, &w.market_tk),
            &((fp / 2) as u128),
        );
        set_prices(&w, 2000 * fp);
        // create_increase_order: $2000 size backed by 1 token ($2000)
        // → 100% collateral ratio ≥ 50% floor.
        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);
        let pk = position_key(&w.env, &w.user, &w.market_tk, &w.long_tk, true);
        assert!(
            hc.get_position(&pk).is_some(),
            "position meeting the min-collateral floor must be created"
        );
    }

    // ── Issue #32: order storage cleanup tests ────────────────────────────────

    #[test]
    fn cancel_order_cleans_up_storage_and_lists() {
        let w = setup();
        let env = &w.env;
        let user = Address::generate(env);
        StellarAssetClient::new(env, &w.long_tk).mint(&user, &10_000_000_i128);
        soroban_sdk::token::Client::new(env, &w.long_tk).transfer(
            &user,
            &w.ord_vault,
            &10_000_000_i128,
        );
        let hc = OrderHandlerClient::new(env, &w.ord_handler);
        let ds_c = DsClient::new(env, &w.ds);
        let key = hc.create_order(
            &user,
            &CreateOrderParams {
                receiver: user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(env),
                size_delta_usd: 5_000_000_000_i128,
                collateral_delta_amount: 10_000_000_i128,
                trigger_price: 0,
                acceptable_price: i128::MAX,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        assert!(hc.get_order(&key).is_some());
        assert!(ds_c.contains_bytes32(&gmx_keys::order_list_key(env), &key));
        assert!(ds_c.contains_bytes32(&gmx_keys::account_order_list_key(env, &user), &key));
        hc.cancel_order(&user, &key);
        assert!(
            hc.get_order(&key).is_none(),
            "record must be removed after cancel"
        );
        assert!(
            !ds_c.contains_bytes32(&gmx_keys::order_list_key(env), &key),
            "global order list must not contain key after cancel"
        );
        assert!(
            !ds_c.contains_bytes32(&gmx_keys::account_order_list_key(env, &user), &key),
            "account order list must not contain key after cancel"
        );
    }

    #[test]
    fn execute_order_cleans_up_storage_and_lists() {
        let w = setup();
        let env = &w.env;
        seed_pool(&w);
        set_prices(&w, 2000 * gmx_math::FLOAT_PRECISION);
        let user = Address::generate(env);
        StellarAssetClient::new(env, &w.long_tk).mint(&user, &10_000_000_i128);
        soroban_sdk::token::Client::new(env, &w.long_tk).transfer(
            &user,
            &w.ord_vault,
            &10_000_000_i128,
        );
        let hc = OrderHandlerClient::new(env, &w.ord_handler);
        let ds_c = DsClient::new(env, &w.ds);
        let key = hc.create_order(
            &user,
            &CreateOrderParams {
                receiver: user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(env),
                size_delta_usd: 5_000_000_000_i128,
                collateral_delta_amount: 10_000_000_i128,
                trigger_price: 0,
                acceptable_price: i128::MAX,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        assert!(hc.get_order(&key).is_some());
        assert!(ds_c.contains_bytes32(&gmx_keys::order_list_key(env), &key));
        assert!(ds_c.contains_bytes32(&gmx_keys::account_order_list_key(env, &user), &key));
        hc.execute_order(&w.keeper, &key);
        assert!(
            hc.get_order(&key).is_none(),
            "record must be removed after execute"
        );
        assert!(
            !ds_c.contains_bytes32(&gmx_keys::order_list_key(env), &key),
            "global order list must not contain key after execute"
        );
        assert!(
            !ds_c.contains_bytes32(&gmx_keys::account_order_list_key(env, &user), &key),
            "account order list must not contain key after execute"
        );
    }

    // ── Frozen order tests (Task 2) ───────────────────────────────────────────

    /// Frozen order cannot be executed — execute_order must panic with OrderFrozen.
    #[test]
    #[should_panic]
    fn execute_frozen_order_reverts() {
        let w = setup();
        let (_hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        hc.freeze_order(&w.keeper, &key);
        // Panic expected at the OrderFrozen check (before oracle is consulted)
        hc.execute_order(&w.keeper, &key);
    }

    /// update_order on a frozen order succeeds and clears the frozen flag,
    /// allowing the order to be re-executed afterward.
    #[test]
    fn update_frozen_order_clears_frozen_and_allows_execution() {
        let w = setup();
        seed_pool(&w);
        let (_hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        hc.freeze_order(&w.keeper, &key);
        // Update while frozen: size_delta_usd, acceptable_price, trigger_price, min_output_amount
        hc.update_order(
            &w.user,
            &key,
            &(2000 * gmx_math::FLOAT_PRECISION),
            &0i128,
            &0i128,
            &0i128,
        );
        // After update the freeze is cleared; execution must succeed
        set_prices(&w, 2000 * gmx_math::FLOAT_PRECISION);
        hc.execute_order(&w.keeper, &key);
        assert!(
            hc.get_order(&key).is_none(),
            "order must be consumed after re-execution"
        );
    }

    /// cancel_order on a frozen order succeeds and refunds collateral.
    #[test]
    fn cancel_frozen_order_refunds_collateral() {
        let w = setup();
        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.freeze_order(&w.keeper, &key);
        let bal_before = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.user);
        hc.cancel_order(&w.user, &key);
        let bal_after = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.user);
        assert_eq!(
            bal_after - bal_before,
            COLLATERAL,
            "frozen order cancel must refund collateral"
        );
        assert!(
            hc.get_order(&key).is_none(),
            "frozen order must be removed after cancel"
        );
    }

    /// Non-keeper cannot freeze an order — Unauthorized error expected.
    #[test]
    #[should_panic]
    fn freeze_order_by_non_keeper_reverts() {
        let w = setup();
        let (_hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        let intruder = Address::generate(&w.env);
        OrderHandlerClient::new(&w.env, &w.ord_handler).freeze_order(&intruder, &key);
    }

    // ── Issue #643: update_oracle sanity checks ───────────────────────────────

    /// update_oracle must reject pointing the oracle at this contract's own
    /// address — the most likely copy-paste mistake.
    #[test]
    #[should_panic]
    fn update_oracle_rejects_self_address() {
        let w = setup();
        OrderHandlerClient::new(&w.env, &w.ord_handler).update_oracle(&w.admin, &w.ord_handler);
    }

    /// update_oracle must reject a no-op call (new_oracle == current oracle).
    #[test]
    #[should_panic]
    fn update_oracle_rejects_noop() {
        let w = setup();
        OrderHandlerClient::new(&w.env, &w.ord_handler).update_oracle(&w.admin, &w.oracle);
    }

    /// update_oracle must reject the order_vault's address — a plausible
    /// copy-paste mistake between sibling instance addresses.
    #[test]
    #[should_panic]
    fn update_oracle_rejects_sibling_vault_address() {
        let w = setup();
        OrderHandlerClient::new(&w.env, &w.ord_handler).update_oracle(&w.admin, &w.ord_vault);
    }

    /// A genuinely different oracle address must succeed.
    #[test]
    fn update_oracle_accepts_valid_new_address() {
        let w = setup();
        let new_oracle = Address::generate(&w.env);
        OrderHandlerClient::new(&w.env, &w.ord_handler).update_oracle(&w.admin, &new_oracle);
    }

    // ── Issue #10: upgrade entrypoint tests ───────────────────────────────────

    /// Admin auth passes on upgrade; panics at WASM lookup (not auth) in unit tests.
    /// A compiled WASM binary is required for the host to accept the hash.
    #[test]
    #[should_panic]
    fn upgrade_admin_succeeds() {
        let w = setup(); // mock_all_auths active — admin.require_auth() passes silently
                         // Panics at WASM lookup (not at auth) — proves auth gate is open for admin.
        OrderHandlerClient::new(&w.env, &w.ord_handler).upgrade(&BytesN::random(&w.env));
    }

    /// Calling upgrade without the admin's authorisation must revert.
    #[test]
    #[should_panic]
    fn upgrade_non_admin_reverts() {
        // Fresh env — require_auth() is not mocked.
        let env = Env::default();

        let admin = Address::generate(&env);
        let rs = Address::generate(&env);
        let ds = Address::generate(&env);
        let oracle = Address::generate(&env);
        let ord_vault = Address::generate(&env);

        let ord = env.register(OrderHandler, ());

        // Seed instance storage directly to skip initialize() auth.
        env.as_contract(&ord, || {
            env.storage()
                .instance()
                .set(&InstanceKey::Initialized, &true);
            env.storage().instance().set(&InstanceKey::Admin, &admin);
            env.storage().instance().set(&InstanceKey::RoleStore, &rs);
            env.storage().instance().set(&InstanceKey::DataStore, &ds);
            env.storage().instance().set(&InstanceKey::Oracle, &oracle);
            env.storage()
                .instance()
                .set(&InstanceKey::OrderVault, &ord_vault);
        });

        // No auth context provided — must panic at admin.require_auth().
        let hash = BytesN::from_array(&env, &[0u8; 32]);
        OrderHandlerClient::new(&env, &ord).upgrade(&hash);
    }

    /// Orders and positions written before upgrade remain accessible after.
    /// Requires a compiled WASM binary — skipped in unit-test mode.
    #[test]
    #[ignore]
    fn upgrade_preserves_order_and_position_storage() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);

        // Create and execute an order so a position is written to persistent storage.
        set_prices(&w, 2_000 * fp);
        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);

        let pos_key = position_key(&w.env, &w.user, &w.market_tk, &w.long_tk, true);
        assert!(
            hc.get_position(&pos_key).is_some(),
            "position must exist before upgrade"
        );

        // Upgrade.
        OrderHandlerClient::new(&w.env, &w.ord_handler).upgrade(&BytesN::random(&w.env));

        // Position in persistent storage must survive the upgrade.
        assert!(
            hc.get_position(&pos_key).is_some(),
            "position must still be readable after upgrade"
        );
    }

    // ── Issue #56: limit swap order lifecycle tests ───────────────────────────
    //
    // LimitSwap trigger semantics:
    //   trigger_price > 0 → execute only when index_price.min <= trigger_price
    //   trigger_price = 0 → no price gate; min_output_amount is the only guard
    //
    // "Stale or unfavorable price" = index_price.min > trigger_price → reverts.
    // "Favorable price"            = index_price.min <= trigger_price → executes.

    fn create_limit_swap_order(
        w: &World,
        user: &Address,
        collateral: i128,
        token_in: &Address,
        trigger_price: i128,
        min_output: i128,
    ) -> BytesN<32> {
        soroban_sdk::token::Client::new(&w.env, token_in).transfer(user, &w.ord_vault, &collateral);
        OrderHandlerClient::new(&w.env, &w.ord_handler).create_order(
            user,
            &CreateOrderParams {
                receiver: user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: token_in.clone(),
                swap_path: Vec::from_array(&w.env, [w.market_tk.clone()]),
                size_delta_usd: 0,
                collateral_delta_amount: collateral,
                trigger_price,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: min_output,
                order_type: OrderType::LimitSwap,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        )
    }

    /// LimitSwap with index_price.min > trigger_price must revert (unfavorable price).
    #[test]
    #[should_panic]
    fn limit_swap_above_trigger_price_reverts() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);

        let user = Address::generate(&w.env);
        StellarAssetClient::new(&w.env, &w.short_tk).mint(&user, &10_000_000_i128);

        // Current price = 2000; trigger = 1500 → 2000 > 1500 → should revert
        let trigger = 1500 * fp;
        set_prices(&w, 2000 * fp);
        let key = create_limit_swap_order(&w, &user, 10_000_000, &w.short_tk, trigger, 0);

        // Price is still 2000, above the 1500 trigger → UnsatisfiedTrigger
        set_prices(&w, 2000 * fp);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);
    }

    /// LimitSwap with index_price.min == trigger_price must execute.
    #[test]
    fn limit_swap_at_trigger_price_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);

        let user = Address::generate(&w.env);
        StellarAssetClient::new(&w.env, &w.short_tk).mint(&user, &10_000_000_i128);

        // trigger = 2000; price = 2000 → condition: 2000 <= 2000 → must execute
        let trigger = 2000 * fp;
        set_prices(&w, trigger);
        let key = create_limit_swap_order(&w, &user, 10_000_000, &w.short_tk, trigger, 0);

        set_prices(&w, trigger);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);

        assert!(
            OrderHandlerClient::new(&w.env, &w.ord_handler)
                .get_order(&key)
                .is_none(),
            "order must be consumed after execution at trigger price"
        );
        assert!(
            soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&user) > 0,
            "user should receive long_tk output"
        );
    }

    /// LimitSwap with index_price.min < trigger_price must execute (favorable price).
    #[test]
    fn limit_swap_below_trigger_price_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);

        let user = Address::generate(&w.env);
        StellarAssetClient::new(&w.env, &w.short_tk).mint(&user, &10_000_000_i128);

        // trigger = 2500; current price = 2000 → 2000 <= 2500 → favorable
        let trigger = 2500 * fp;
        set_prices(&w, 2000 * fp);
        let key = create_limit_swap_order(&w, &user, 10_000_000, &w.short_tk, trigger, 0);

        set_prices(&w, 2000 * fp);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);

        assert!(
            OrderHandlerClient::new(&w.env, &w.ord_handler)
                .get_order(&key)
                .is_none(),
            "order must be consumed after favorable execution"
        );
        assert!(
            soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&user) > 0,
            "user should receive long_tk when limit swap executes at favorable price"
        );
    }

    /// LimitSwap with trigger_price = 0 (no price gate) must always execute.
    #[test]
    fn limit_swap_no_trigger_always_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);

        let user = Address::generate(&w.env);
        StellarAssetClient::new(&w.env, &w.short_tk).mint(&user, &10_000_000_i128);

        set_prices(&w, 2000 * fp);
        let key = create_limit_swap_order(&w, &user, 10_000_000, &w.short_tk, 0, 0);

        set_prices(&w, 2000 * fp);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);

        assert!(
            OrderHandlerClient::new(&w.env, &w.ord_handler)
                .get_order(&key)
                .is_none(),
            "limit swap with trigger_price=0 must always execute"
        );
    }

    /// LimitSwap output below min_output_amount must revert.
    #[test]
    #[should_panic]
    fn limit_swap_min_output_not_met_reverts() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);

        let user = Address::generate(&w.env);
        StellarAssetClient::new(&w.env, &w.short_tk).mint(&user, &10_000_000_i128);

        set_prices(&w, 2000 * fp);
        // min_output_amount = i128::MAX → impossible to satisfy
        let key = create_limit_swap_order(&w, &user, 10_000_000, &w.short_tk, 0, i128::MAX);

        set_prices(&w, 2000 * fp);
        // Must revert with PriceTooLow because output < min_output_amount
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);
    }

    /// LimitSwap output meeting min_output_amount must succeed and deliver tokens.
    #[test]
    fn limit_swap_min_output_met_succeeds() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);

        let user = Address::generate(&w.env);
        StellarAssetClient::new(&w.env, &w.short_tk).mint(&user, &10_000_000_i128);

        set_prices(&w, 2000 * fp);
        // min_output_amount = 1 → easy to satisfy
        let key = create_limit_swap_order(&w, &user, 10_000_000, &w.short_tk, 0, 1);

        set_prices(&w, 2000 * fp);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);

        let received = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&user);
        assert!(
            received >= 1,
            "user must receive at least min_output_amount of long_tk"
        );
        assert!(
            OrderHandlerClient::new(&w.env, &w.ord_handler)
                .get_order(&key)
                .is_none(),
            "order must be consumed after successful limit swap"
        );
    }

    /// Issue #375: a swap hop whose amount_out rounds to zero must revert
    /// instead of silently succeeding — otherwise the input tokens, already
    /// physically transferred into the market, would be stranded with no
    /// pool_amount credit and no way to sweep them back out.
    #[test]
    #[should_panic]
    fn limit_swap_zero_output_hop_reverts_instead_of_stranding_funds() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);

        let user = Address::generate(&w.env);
        StellarAssetClient::new(&w.env, &w.short_tk).mint(&user, &10_000_000_i128);

        set_prices(&w, 2000 * fp);
        // A single smallest-unit of short_tk (worth $1) converted at a
        // long_tk price of $2000 rounds down to 0 long_tk out, before fees
        // even apply. min_output_amount=0 ("no slippage floor") must not
        // let this silently succeed with amount_out == 0.
        let key = create_limit_swap_order(&w, &user, 1i128, &w.short_tk, 0, 0);

        set_prices(&w, 2000 * fp);
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_order(&w.keeper, &key);
    }

    // ── Issue #59/#60: configured max swap path length enforced ───────────────

    #[test]
    #[should_panic]
    fn swap_path_over_configured_max_reverts() {
        let w = setup();
        let env = &w.env;
        seed_pool(&w);
        set_prices(&w, 2000 * gmx_math::FLOAT_PRECISION);

        DsClient::new(env, &w.ds).set_u128(
            &w.admin,
            &gmx_keys::max_swap_path_length_key(env),
            &1u128,
        );

        let user = Address::generate(env);
        StellarAssetClient::new(env, &w.long_tk).mint(&user, &10_000_000_i128);
        soroban_sdk::token::Client::new(env, &w.long_tk).transfer(
            &user,
            &w.ord_vault,
            &10_000_000_i128,
        );

        let fake_market = Address::generate(env);
        let hc = OrderHandlerClient::new(env, &w.ord_handler);
        let key = hc.create_order(
            &user,
            &CreateOrderParams {
                receiver: user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::from_array(env, [w.market_tk.clone(), fake_market]),
                size_delta_usd: 0,
                collateral_delta_amount: 10_000_000_i128,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketSwap,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        hc.execute_order(&w.keeper, &key);
    }

    #[test]
    fn swap_path_at_configured_max_succeeds() {
        let w = setup();
        let env = &w.env;
        seed_pool(&w);
        set_prices(&w, 2000 * gmx_math::FLOAT_PRECISION);

        DsClient::new(env, &w.ds).set_u128(
            &w.admin,
            &gmx_keys::max_swap_path_length_key(env),
            &1u128,
        );

        let user = Address::generate(env);
        StellarAssetClient::new(env, &w.short_tk).mint(&user, &10_000_000_i128);
        soroban_sdk::token::Client::new(env, &w.short_tk).transfer(
            &user,
            &w.ord_vault,
            &10_000_000_i128,
        );

        let hc = OrderHandlerClient::new(env, &w.ord_handler);
        let key = hc.create_order(
            &user,
            &CreateOrderParams {
                receiver: user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.short_tk.clone(),
                swap_path: Vec::from_array(env, [w.market_tk.clone()]),
                size_delta_usd: 0,
                collateral_delta_amount: 10_000_000_i128,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketSwap,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        hc.execute_order(&w.keeper, &key);
        assert!(
            hc.get_order(&key).is_none(),
            "order consumed after single-hop swap"
        );
        assert!(
            soroban_sdk::token::Client::new(env, &w.long_tk).balance(&user) > 0,
            "user should receive long_tk from short->long swap"
        );
    }

    // ── Issue #58: multi-hop swap invariant tests ─────────────────────────────

    #[test]
    fn two_hop_swap_pool_balances_preserved() {
        let w = setup();
        let env = &w.env;

        let mid_tk = env
            .register_stellar_asset_contract_v2(w.admin.clone())
            .address();

        let market_tk1 = env.register(MarketToken, ());
        MtClient::new(env, &market_tk1).initialize(
            &w.admin,
            &w.rs,
            &7u32,
            &soroban_sdk::String::from_str(env, "Market1"),
            &soroban_sdk::String::from_str(env, "M1"),
            &w.long_tk,
            &mid_tk,
        );
        let market_tk2 = env.register(MarketToken, ());
        MtClient::new(env, &market_tk2).initialize(
            &w.admin,
            &w.rs,
            &7u32,
            &soroban_sdk::String::from_str(env, "Market2"),
            &soroban_sdk::String::from_str(env, "M2"),
            &mid_tk,
            &w.short_tk,
        );

        let ds_c = DsClient::new(env, &w.ds);
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_index_token_key(env, &market_tk1),
            &w.index_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_long_token_key(env, &market_tk1),
            &w.long_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_short_token_key(env, &market_tk1),
            &mid_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_index_token_key(env, &market_tk2),
            &w.index_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_long_token_key(env, &market_tk2),
            &mid_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_short_token_key(env, &market_tk2),
            &w.short_tk,
        );

        let fp = gmx_math::FLOAT_PRECISION;
        OClient::new(env, &w.oracle).set_prices_simple(
            &w.keeper,
            &Vec::from_array(
                env,
                [
                    TokenPrice {
                        token: w.long_tk.clone(),
                        min: 2000 * fp,
                        max: 2000 * fp,
                    },
                    TokenPrice {
                        token: mid_tk.clone(),
                        min: 1000 * fp,
                        max: 1000 * fp,
                    },
                    TokenPrice {
                        token: w.short_tk.clone(),
                        min: fp,
                        max: fp,
                    },
                    TokenPrice {
                        token: w.index_tk.clone(),
                        min: 2000 * fp,
                        max: 2000 * fp,
                    },
                ],
            ),
        );

        let pool1_long: u128 = 100_000_000;
        let pool1_mid: u128 = 50_000_000;
        let pool2_mid: u128 = 100_000_000;
        let pool2_short: u128 = 50_000_000;

        StellarAssetClient::new(env, &w.long_tk).mint(&market_tk1, &(pool1_long as i128));
        StellarAssetClient::new(env, &mid_tk).mint(&market_tk1, &(pool1_mid as i128));
        StellarAssetClient::new(env, &mid_tk).mint(&market_tk2, &(pool2_mid as i128));
        StellarAssetClient::new(env, &w.short_tk).mint(&market_tk2, &(pool2_short as i128));

        ds_c.set_u128(
            &w.admin,
            &gmx_keys::pool_amount_key(env, &market_tk1, &w.long_tk),
            &pool1_long,
        );
        ds_c.set_u128(
            &w.admin,
            &gmx_keys::pool_amount_key(env, &market_tk1, &mid_tk),
            &pool1_mid,
        );
        ds_c.set_u128(
            &w.admin,
            &gmx_keys::pool_amount_key(env, &market_tk2, &mid_tk),
            &pool2_mid,
        );
        ds_c.set_u128(
            &w.admin,
            &gmx_keys::pool_amount_key(env, &market_tk2, &w.short_tk),
            &pool2_short,
        );

        let amount_in: i128 = 1_000;
        let user = Address::generate(env);
        StellarAssetClient::new(env, &w.long_tk).mint(&user, &amount_in);
        soroban_sdk::token::Client::new(env, &w.long_tk).transfer(&user, &w.ord_vault, &amount_in);

        let hc = OrderHandlerClient::new(env, &w.ord_handler);
        let key = hc.create_order(
            &user,
            &CreateOrderParams {
                receiver: user.clone(),
                market: market_tk1.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::from_array(env, [market_tk1.clone(), market_tk2.clone()]),
                size_delta_usd: 0,
                collateral_delta_amount: amount_in,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketSwap,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        hc.execute_order(&w.keeper, &key);

        let tk_client_long = soroban_sdk::token::Client::new(env, &w.long_tk);
        let tk_client_mid = soroban_sdk::token::Client::new(env, &mid_tk);
        let tk_client_short = soroban_sdk::token::Client::new(env, &w.short_tk);

        let ds_pool1_long =
            ds_c.get_u128(&gmx_keys::pool_amount_key(env, &market_tk1, &w.long_tk)) as i128;
        let ds_pool1_mid =
            ds_c.get_u128(&gmx_keys::pool_amount_key(env, &market_tk1, &mid_tk)) as i128;
        let ds_pool2_mid =
            ds_c.get_u128(&gmx_keys::pool_amount_key(env, &market_tk2, &mid_tk)) as i128;
        let ds_pool2_short =
            ds_c.get_u128(&gmx_keys::pool_amount_key(env, &market_tk2, &w.short_tk)) as i128;

        assert_eq!(
            tk_client_long.balance(&market_tk1),
            ds_pool1_long,
            "market_tk1 on-chain long_tk balance must match DataStore pool record"
        );
        assert_eq!(
            tk_client_mid.balance(&market_tk1),
            ds_pool1_mid,
            "market_tk1 on-chain mid_tk balance must match DataStore pool record"
        );
        assert_eq!(
            tk_client_mid.balance(&market_tk2),
            ds_pool2_mid,
            "market_tk2 on-chain mid_tk balance must match DataStore pool record"
        );
        assert_eq!(
            tk_client_short.balance(&market_tk2),
            ds_pool2_short,
            "market_tk2 on-chain short_tk balance must match DataStore pool record"
        );
    }

    #[test]
    fn two_hop_swap_output_reaches_receiver() {
        let w = setup();
        let env = &w.env;

        let mid_tk = env
            .register_stellar_asset_contract_v2(w.admin.clone())
            .address();

        let market_tk1 = env.register(MarketToken, ());
        MtClient::new(env, &market_tk1).initialize(
            &w.admin,
            &w.rs,
            &7u32,
            &soroban_sdk::String::from_str(env, "Market1"),
            &soroban_sdk::String::from_str(env, "M1"),
            &w.long_tk,
            &mid_tk,
        );
        let market_tk2 = env.register(MarketToken, ());
        MtClient::new(env, &market_tk2).initialize(
            &w.admin,
            &w.rs,
            &7u32,
            &soroban_sdk::String::from_str(env, "Market2"),
            &soroban_sdk::String::from_str(env, "M2"),
            &mid_tk,
            &w.short_tk,
        );

        let ds_c = DsClient::new(env, &w.ds);
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_index_token_key(env, &market_tk1),
            &w.index_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_long_token_key(env, &market_tk1),
            &w.long_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_short_token_key(env, &market_tk1),
            &mid_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_index_token_key(env, &market_tk2),
            &w.index_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_long_token_key(env, &market_tk2),
            &mid_tk,
        );
        ds_c.set_address(
            &w.admin,
            &gmx_keys::market_short_token_key(env, &market_tk2),
            &w.short_tk,
        );

        let fp = gmx_math::FLOAT_PRECISION;
        OClient::new(env, &w.oracle).set_prices_simple(
            &w.keeper,
            &Vec::from_array(
                env,
                [
                    TokenPrice {
                        token: w.long_tk.clone(),
                        min: 2000 * fp,
                        max: 2000 * fp,
                    },
                    TokenPrice {
                        token: mid_tk.clone(),
                        min: 1000 * fp,
                        max: 1000 * fp,
                    },
                    TokenPrice {
                        token: w.short_tk.clone(),
                        min: fp,
                        max: fp,
                    },
                    TokenPrice {
                        token: w.index_tk.clone(),
                        min: 2000 * fp,
                        max: 2000 * fp,
                    },
                ],
            ),
        );

        StellarAssetClient::new(env, &w.long_tk).mint(&market_tk1, &100_000_000_i128);
        StellarAssetClient::new(env, &mid_tk).mint(&market_tk1, &50_000_000_i128);
        StellarAssetClient::new(env, &mid_tk).mint(&market_tk2, &100_000_000_i128);
        StellarAssetClient::new(env, &w.short_tk).mint(&market_tk2, &50_000_000_i128);

        ds_c.set_u128(
            &w.admin,
            &gmx_keys::pool_amount_key(env, &market_tk1, &w.long_tk),
            &100_000_000_u128,
        );
        ds_c.set_u128(
            &w.admin,
            &gmx_keys::pool_amount_key(env, &market_tk1, &mid_tk),
            &50_000_000_u128,
        );
        ds_c.set_u128(
            &w.admin,
            &gmx_keys::pool_amount_key(env, &market_tk2, &mid_tk),
            &100_000_000_u128,
        );
        ds_c.set_u128(
            &w.admin,
            &gmx_keys::pool_amount_key(env, &market_tk2, &w.short_tk),
            &50_000_000_u128,
        );

        let amount_in: i128 = 1_000;
        let user = Address::generate(env);
        StellarAssetClient::new(env, &w.long_tk).mint(&user, &amount_in);
        soroban_sdk::token::Client::new(env, &w.long_tk).transfer(&user, &w.ord_vault, &amount_in);

        let hc = OrderHandlerClient::new(env, &w.ord_handler);
        let key = hc.create_order(
            &user,
            &CreateOrderParams {
                receiver: user.clone(),
                market: market_tk1.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::from_array(env, [market_tk1.clone(), market_tk2.clone()]),
                size_delta_usd: 0,
                collateral_delta_amount: amount_in,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketSwap,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        hc.execute_order(&w.keeper, &key);

        let short_received = soroban_sdk::token::Client::new(env, &w.short_tk).balance(&user);
        assert!(
            short_received > 0,
            "user must receive short_tk at end of two-hop swap (long_tk -> mid_tk -> short_tk)"
        );
        assert!(
            hc.get_order(&key).is_none(),
            "order consumed after two-hop swap"
        );
    }

    // ── Issue #109: authorization matrix tests ────────────────────────────────

    /// execute_order must reject a caller that does not hold ORDER_KEEPER.
    #[test]
    #[should_panic]
    fn execute_order_by_non_order_keeper_panics() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        let impostor = Address::generate(&w.env);
        // impostor has no ORDER_KEEPER role — execute_order must panic.
        hc.execute_order(&impostor, &key);
    }

    /// liquidate_position must reject a caller that does not hold LIQUIDATION_KEEPER.
    #[test]
    #[should_panic]
    fn liquidate_position_by_non_liq_keeper_panics() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        // Open a position first.
        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);

        // Crash price so position is liquidatable.
        set_prices(&w, 100 * fp);

        let impostor = Address::generate(&w.env);
        // impostor has no LIQUIDATION_KEEPER role — must panic with Unauthorized.
        OrderHandlerClient::new(&w.env, &w.ord_handler).liquidate_position(
            &impostor,
            &w.user,
            &w.market_tk,
            &w.long_tk,
            &true,
        );
    }

    /// Issue #411: with a nonzero liquidation execution fee configured, the keeper
    /// fee must be paid out of the market pool (via market_token's custodian
    /// withdrawal), not out of order_vault, which holds ~0 of an open position's
    /// collateral by the time it's liquidated.
    #[test]
    fn liquidate_position_pays_keeper_fee_from_market_pool() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);

        let keeper_fee = 1_000i128;
        DsClient::new(&w.env, &w.ds).set_u128(
            &w.admin,
            &gmx_keys::liquidation_execution_fee_key(&w.env, &w.market_tk),
            &(keeper_fee as u128),
        );

        // Crash price so the position is liquidatable.
        set_prices(&w, 100 * fp);

        let keeper_balance_before =
            soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.keeper);

        hc.liquidate_position(&w.keeper, &w.user, &w.market_tk, &w.long_tk, &true);

        let keeper_balance_after =
            soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.keeper);
        assert_eq!(keeper_balance_after - keeper_balance_before, keeper_fee);
    }

    /// Issue #629: withdraw_from_pool moves the keeper's liquidation_execution_fee
    /// out of the market's real token balance, but that alone never touches
    /// data_store's pool_amount ledger. Confirm liquidation with a nonzero keeper
    /// fee leaves pool_amount exactly `keeper_fee` lower than an otherwise
    /// identical liquidation with no keeper fee configured — i.e. the fee
    /// withdrawal is now paired with a matching apply_delta_to_pool_amount call.
    #[test]
    fn liquidate_position_keeper_fee_decrements_pool_amount() {
        let fp = gmx_math::FLOAT_PRECISION;
        let keeper_fee = 1_000i128;

        let pool_amount_after = |configure_fee: bool| -> u128 {
            let w = setup();
            set_prices(&w, 2_000 * fp);
            seed_pool(&w);
            set_prices(&w, 2_000 * fp);

            let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
            hc.execute_order(&w.keeper, &key);

            if configure_fee {
                DsClient::new(&w.env, &w.ds).set_u128(
                    &w.admin,
                    &gmx_keys::liquidation_execution_fee_key(&w.env, &w.market_tk),
                    &(keeper_fee as u128),
                );
            }

            // Crash price so the position is liquidatable.
            set_prices(&w, 100 * fp);

            hc.liquidate_position(&w.keeper, &w.user, &w.market_tk, &w.long_tk, &true);

            DsClient::new(&w.env, &w.ds).get_u128(&gmx_keys::pool_amount_key(
                &w.env,
                &w.market_tk,
                &w.long_tk,
            ))
        };

        let pool_amount_without_fee = pool_amount_after(false);
        let pool_amount_with_fee = pool_amount_after(true);

        assert_eq!(
            pool_amount_with_fee,
            pool_amount_without_fee - keeper_fee as u128,
            "pool_amount must drop by exactly the keeper's liquidation_execution_fee"
        );
    }

    /// A configured keeper execution fee must be deducted from what the account
    /// receives, not paid out of the pool *in addition to* the position's full
    /// collateral value. Before this fix, `liquidate_position` withdrew the
    /// keeper's fee from the pool and then separately called `decrease_position`,
    /// which re-read the position's *pre-fee* collateral from storage and paid
    /// that full amount to the account — double-paying the fee out of the pool.
    /// Forces liquidatability via a steep `min_collateral_factor` instead of a
    /// price crash so realised PnL stays ~0, making the fee's effect on the
    /// account's payout directly observable instead of masked by a clamp-to-zero
    /// loss.
    #[test]
    fn liquidate_position_with_keeper_fee_does_not_double_pay_account() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);

        let keeper_fee = 1_000_000i128; // 0.1 long_tk
        let ds_c = DsClient::new(&w.env, &w.ds);
        ds_c.set_u128(
            &w.admin,
            &gmx_keys::liquidation_execution_fee_key(&w.env, &w.market_tk),
            &(keeper_fee as u128),
        );
        // 150% of size required as collateral — the position (opened at 1x
        // leverage) is now liquidatable purely by configuration, with the price
        // unchanged since entry, so realised PnL on close is ~0.
        ds_c.set_u128(
            &w.admin,
            &gmx_keys::min_collateral_factor_key(&w.env, &w.market_tk),
            &((fp * 3 / 2) as u128),
        );

        let account_balance_before =
            soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.user);

        hc.liquidate_position(&w.keeper, &w.user, &w.market_tk, &w.long_tk, &true);

        let account_balance_after =
            soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.user);
        let account_payout = account_balance_after - account_balance_before;

        assert!(
            account_payout <= COLLATERAL - keeper_fee,
            "account payout ({account_payout}) must not exceed the position's collateral \
             minus the keeper fee already paid out of the pool — got more than \
             collateral - fee ({}), meaning the fee was paid twice",
            COLLATERAL - keeper_fee
        );
        // With ~0 realised PnL and no other fees configured, the payout should
        // land at (or just under, for any residual rounding/borrowing fee)
        // exactly collateral - fee, not merely somewhere under it.
        assert!(
            account_payout >= COLLATERAL - keeper_fee - 10,
            "account payout ({account_payout}) is unexpectedly far below collateral - fee \
             ({}); expected ~= collateral - fee with ~0 realised PnL",
            COLLATERAL - keeper_fee
        );
    }

    /// execute_adl must reject a caller that does not hold ADL_KEEPER.
    #[test]
    #[should_panic]
    fn execute_adl_by_non_adl_keeper_panics() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        // Open a position to have something to ADL.
        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);

        let impostor = Address::generate(&w.env);
        // impostor has no ADL_KEEPER role — must panic with Unauthorized.
        OrderHandlerClient::new(&w.env, &w.ord_handler).execute_adl(
            &impostor,
            &w.user,
            &w.market_tk,
            &w.long_tk,
            &true,
            &0i128,
        );
    }

    // ── Issue #249: keeper heartbeat ──────────────────────────────────────────

    /// Executing an order stamps the ORDER_KEEPER role's last activity at the
    /// current ledger, and the heartbeat reads back as not-stale immediately after.
    #[test]
    fn execute_order_records_keeper_heartbeat() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        w.env.ledger().set_sequence_number(500);
        // Oracle prices live in temporary storage; re-publish after the jump
        // or they expire and execute_order reverts with PriceNotFound.
        set_prices(&w, 2_000 * fp);
        let (hc, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);

        let status = hc.check_keeper_heartbeat(&w.ds, &roles::order_keeper(&w.env));
        assert_eq!(status.last_active_ledger, 500);
        assert_eq!(status.ledgers_since_last_activity, 0);
        assert!(
            !status.is_stale,
            "keeper must be live right after executing"
        );
    }

    /// Full lifecycle: keeper executes, time advances past the timeout, the
    /// heartbeat reports stale, the admin flags it, and the role is revocable
    /// immediately (no timelock).
    #[test]
    fn keeper_goes_stale_after_timeout_and_role_is_revocable() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        let order_keeper_role = roles::order_keeper(&w.env);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);

        // Keeper executes at ledger 1000 → activity recorded.
        w.env.ledger().set_sequence_number(1000);
        // Oracle prices live in temporary storage; re-publish after the jump
        // or they expire and execute_order reverts with PriceNotFound.
        set_prices(&w, 2_000 * fp);
        let (_, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);
        assert!(
            !hc.check_keeper_heartbeat(&w.ds, &order_keeper_role)
                .is_stale
        );

        // Advance past the default 2880-ledger timeout.
        w.env.ledger().set_sequence_number(1000 + 2880 + 1);
        let status = hc.check_keeper_heartbeat(&w.ds, &order_keeper_role);
        assert_eq!(status.last_active_ledger, 1000);
        assert!(status.is_stale, "keeper must be stale past the timeout");

        // Admin flags the stale keeper (emits KeeperHeartbeatMissed).
        hc.flag_stale_keeper(&w.admin, &w.keeper, &order_keeper_role);

        // Role is revocable immediately — no timelock on revoke.
        let rs_c = RsClient::new(&w.env, &w.rs);
        assert!(rs_c.has_role(&w.keeper, &order_keeper_role));
        rs_c.revoke_role(&w.admin, &w.keeper, &order_keeper_role);
        assert!(
            !rs_c.has_role(&w.keeper, &order_keeper_role),
            "stale keeper's role must be revocable without waiting"
        );
    }

    /// Admin-configured timeout overrides the default: a shorter window makes a
    /// keeper stale sooner.
    #[test]
    fn custom_heartbeat_timeout_is_respected() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        let order_keeper_role = roles::order_keeper(&w.env);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);

        // Tighten the timeout to 100 ledgers.
        hc.set_keeper_heartbeat_timeout(&w.admin, &order_keeper_role, &100u64);

        w.env.ledger().set_sequence_number(2000);
        // Oracle prices live in temporary storage; re-publish after the jump
        // or they expire and execute_order reverts with PriceNotFound.
        set_prices(&w, 2_000 * fp);
        let (_, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);

        // 50 ledgers later — within the window.
        w.env.ledger().set_sequence_number(2050);
        assert!(
            !hc.check_keeper_heartbeat(&w.ds, &order_keeper_role)
                .is_stale
        );

        // 101 ledgers later — past the window.
        w.env.ledger().set_sequence_number(2101);
        assert!(
            hc.check_keeper_heartbeat(&w.ds, &order_keeper_role)
                .is_stale
        );
    }

    /// `flag_stale_keeper` must revert if the keeper is still within its window.
    #[test]
    #[should_panic]
    fn flag_stale_keeper_reverts_when_keeper_is_live() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        let order_keeper_role = roles::order_keeper(&w.env);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);

        w.env.ledger().set_sequence_number(3000);
        let (_, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);

        // Still live → flagging must panic with KeeperNotStale.
        hc.flag_stale_keeper(&w.admin, &w.keeper, &order_keeper_role);
    }

    /// Only the admin may flag a stale keeper.
    #[test]
    #[should_panic]
    fn flag_stale_keeper_by_non_admin_panics() {
        let w = setup();
        let order_keeper_role = roles::order_keeper(&w.env);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        // Never recorded activity → stale, but caller is not admin.
        w.env.ledger().set_sequence_number(5000);
        let impostor = Address::generate(&w.env);
        hc.flag_stale_keeper(&impostor, &w.keeper, &order_keeper_role);
    }

    /// Issue #794: `keeper` must actually hold `role`, so the emitted
    /// audit-trail event can never name an arbitrary or unrelated address —
    /// even when the role as a whole has genuinely gone stale.
    #[test]
    #[should_panic]
    fn flag_stale_keeper_rejects_keeper_that_never_held_role() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2_000 * fp);
        seed_pool(&w);
        set_prices(&w, 2_000 * fp);

        let order_keeper_role = roles::order_keeper(&w.env);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);

        // The role as a whole genuinely goes stale.
        w.env.ledger().set_sequence_number(1000);
        let (_, key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        hc.execute_order(&w.keeper, &key);
        w.env.ledger().set_sequence_number(1000 + 2880 + 1);
        assert!(
            hc.check_keeper_heartbeat(&w.ds, &order_keeper_role)
                .is_stale
        );

        // `bystander` never held order_keeper_role — flagging it must panic
        // with KeeperDoesNotHoldRole rather than naming it in the event.
        let bystander = Address::generate(&w.env);
        hc.flag_stale_keeper(&w.admin, &bystander, &order_keeper_role);
    }

    // ── Issue #219: create_orders (batch) ────────────────────────────────────

    /// Batch with more than 5 orders must revert.
    #[test]
    #[should_panic]
    fn create_orders_more_than_5_reverts() {
        let w = setup();
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let mut requests = Vec::new(&w.env);
        // Build MAX_ORDER_BATCH_SIZE + 1 decrease orders (no collateral deposit needed)
        for _ in 0..=MAX_ORDER_BATCH_SIZE {
            requests.push_back(CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 100 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: 0,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketDecrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            });
        }
        hc.create_orders(&w.user, &requests);
    }

    /// Bracket order: 1 MarketIncrease (entry) + 1 StopLossDecrease (SL) + 1 LimitDecrease (TP)
    /// created atomically. Only the increase order requires a vault deposit.
    #[test]
    fn create_orders_bracket_order_created_atomically() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;

        // Pre-fund the vault for the increase leg
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);

        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let ds_c = DsClient::new(&w.env, &w.ds);

        let requests = Vec::from_array(
            &w.env,
            [
                // Entry: MarketIncrease
                CreateOrderParams {
                    receiver: w.user.clone(),
                    market: w.market_tk.clone(),
                    initial_collateral_token: w.long_tk.clone(),
                    swap_path: Vec::new(&w.env),
                    size_delta_usd: 2000 * fp,
                    collateral_delta_amount: COLLATERAL,
                    trigger_price: 0,
                    acceptable_price: 0,
                    execution_fee: 0,
                    min_output_amount: 0,
                    order_type: OrderType::MarketIncrease,
                    is_long: true,
                    expiry_ledger: None,
                    on_behalf_of: None,
                },
                // Stop-loss: StopLossDecrease
                CreateOrderParams {
                    receiver: w.user.clone(),
                    market: w.market_tk.clone(),
                    initial_collateral_token: w.long_tk.clone(),
                    swap_path: Vec::new(&w.env),
                    size_delta_usd: 2000 * fp,
                    collateral_delta_amount: 0,
                    trigger_price: 1800 * fp,
                    acceptable_price: 0,
                    execution_fee: 0,
                    min_output_amount: 0,
                    order_type: OrderType::StopLossDecrease,
                    is_long: true,
                    expiry_ledger: None,
                    on_behalf_of: None,
                },
                // Take-profit: LimitDecrease
                CreateOrderParams {
                    receiver: w.user.clone(),
                    market: w.market_tk.clone(),
                    initial_collateral_token: w.long_tk.clone(),
                    swap_path: Vec::new(&w.env),
                    size_delta_usd: 2000 * fp,
                    collateral_delta_amount: 0,
                    trigger_price: 2500 * fp,
                    acceptable_price: 0,
                    execution_fee: 0,
                    min_output_amount: 0,
                    order_type: OrderType::LimitDecrease,
                    is_long: true,
                    expiry_ledger: None,
                    on_behalf_of: None,
                },
            ],
        );

        let keys = hc.create_orders(&w.user, &requests);

        // All three orders must be created
        assert_eq!(keys.len(), 3);
        assert!(hc.get_order(&keys.get_unchecked(0)).is_some());
        assert!(hc.get_order(&keys.get_unchecked(1)).is_some());
        assert!(hc.get_order(&keys.get_unchecked(2)).is_some());

        // All three keys must appear in the global order list
        let order_list = gmx_keys::order_list_key(&w.env);
        assert!(ds_c.contains_bytes32(&order_list, &keys.get_unchecked(0)));
        assert!(ds_c.contains_bytes32(&order_list, &keys.get_unchecked(1)));
        assert!(ds_c.contains_bytes32(&order_list, &keys.get_unchecked(2)));

        // Verify order types were stored correctly
        let entry = hc.get_order(&keys.get_unchecked(0)).unwrap();
        let sl = hc.get_order(&keys.get_unchecked(1)).unwrap();
        let tp = hc.get_order(&keys.get_unchecked(2)).unwrap();
        assert!(matches!(entry.order_type, OrderType::MarketIncrease));
        assert!(matches!(sl.order_type, OrderType::StopLossDecrease));
        assert!(matches!(tp.order_type, OrderType::LimitDecrease));
        assert_eq!(sl.trigger_price, 1800 * fp);
        assert_eq!(tp.trigger_price, 2500 * fp);
    }

    /// Issue #385/#535/#620: a trader who has registered a manager for
    /// themselves (i.e. delegated to a bot) must still be able to create
    /// orders for themselves directly — registering a manager must never
    /// silently hijack the trader's own direct order-creation calls, in
    /// either create_order or the create_orders batch entrypoint.
    #[test]
    fn trader_with_registered_manager_can_still_create_orders_for_self() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let ds_c = DsClient::new(&w.env, &w.ds);

        let bot = Address::generate(&w.env);
        // w.user delegates to `bot` as their manager...
        ds_c.set_position_manager(&w.user, &w.market_tk, &bot);

        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &(COLLATERAL * 2));

        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let base_params = CreateOrderParams {
            receiver: w.user.clone(),
            market: w.market_tk.clone(),
            initial_collateral_token: w.long_tk.clone(),
            swap_path: Vec::new(&w.env),
            size_delta_usd: 2000 * fp,
            collateral_delta_amount: COLLATERAL,
            trigger_price: 0,
            acceptable_price: 0,
            execution_fee: 0,
            min_output_amount: 0,
            order_type: OrderType::MarketIncrease,
            is_long: true,
            expiry_ledger: None,
            on_behalf_of: None,
        };

        // ...but calling create_order directly (no on_behalf_of) must still
        // open the position for w.user themselves, not `bot`.
        let key = hc.create_order(&w.user, &base_params);
        let order = hc.get_order(&key).unwrap();
        assert_eq!(order.account, w.user);
        assert_eq!(order.receiver, w.user);

        // Same for the batch entrypoint (fresh collateral: record_transfer_in
        // already consumed the first mint's delta above).
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        let keys = hc.create_orders(&w.user, &Vec::from_array(&w.env, [base_params]));
        let batch_order = hc.get_order(&keys.get_unchecked(0)).unwrap();
        assert_eq!(batch_order.account, w.user);
        assert_eq!(batch_order.receiver, w.user);
    }

    /// Issue #385/#535/#620: a registered manager can create an order
    /// on_behalf_of the owner who registered them — the order opens a
    /// position for the owner (not the manager), and the manager must name
    /// the correct owner to succeed.
    #[test]
    fn registered_manager_can_create_order_on_behalf_of_owner() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let ds_c = DsClient::new(&w.env, &w.ds);

        let bot = Address::generate(&w.env);
        ds_c.set_position_manager(&w.user, &w.market_tk, &bot);

        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);

        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let key = hc.create_order(
            &bot,
            &CreateOrderParams {
                receiver: bot.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * fp,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: Some(w.user.clone()),
            },
        );

        let order = hc.get_order(&key).unwrap();
        assert_eq!(
            order.account, w.user,
            "position must open for the owner, not the delegate manager"
        );
        assert_eq!(
            order.receiver, w.user,
            "receiver cannot be redirected to the manager"
        );
    }

    /// Issue #385/#535: naming an owner in on_behalf_of who never registered
    /// the caller as their manager must revert, not silently succeed or fall
    /// back to treating the caller as the owner.
    #[test]
    #[should_panic]
    fn create_order_on_behalf_of_unregistered_owner_panics() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;

        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);

        let stranger = Address::generate(&w.env);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * fp,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: Some(stranger),
            },
        );
    }

    /// Issue #454: two MarketIncrease legs sharing the same collateral token in one
    /// batch must revert up front with DuplicateCollateralTokenInBatch, instead of
    /// the first leg silently consuming the whole pre-funded balance and the second
    /// leg panicking with a confusing ZeroCollateral.
    #[test]
    #[should_panic]
    fn create_orders_two_increase_legs_same_collateral_token_reverts() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;

        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &(COLLATERAL * 2));

        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let leg = CreateOrderParams {
            receiver: w.user.clone(),
            market: w.market_tk.clone(),
            initial_collateral_token: w.long_tk.clone(),
            swap_path: Vec::new(&w.env),
            size_delta_usd: 2000 * fp,
            collateral_delta_amount: COLLATERAL,
            trigger_price: 0,
            acceptable_price: 0,
            execution_fee: 0,
            min_output_amount: 0,
            order_type: OrderType::MarketIncrease,
            is_long: true,
            expiry_ledger: None,
            on_behalf_of: None,
        };
        let requests = Vec::from_array(&w.env, [leg.clone(), leg]);
        hc.create_orders(&w.user, &requests);
    }

    // ── Issue #232: cyclic swap_path rejected at create_order time ────────────

    /// [A, A] — immediate repeat must revert with CyclicSwapPath at creation.
    #[test]
    #[should_panic]
    fn create_order_swap_path_aa_reverts() {
        let w = setup();
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::from_array(&w.env, [w.market_tk.clone(), w.market_tk.clone()]),
                size_delta_usd: 100 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: 0,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketDecrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
    }

    /// [A, B, A] — indirect repeat must revert with CyclicSwapPath at creation.
    #[test]
    #[should_panic]
    fn create_order_swap_path_aba_reverts() {
        let w = setup();
        let env = &w.env;
        let market_tk2 = env.register(MarketToken, ());
        MtClient::new(env, &market_tk2).initialize(
            &w.admin,
            &w.rs,
            &7u32,
            &soroban_sdk::String::from_str(env, "Market2"),
            &soroban_sdk::String::from_str(env, "M2"),
            &w.long_tk,
            &w.short_tk,
        );
        let hc = OrderHandlerClient::new(env, &w.ord_handler);
        hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::from_array(
                    env,
                    [w.market_tk.clone(), market_tk2, w.market_tk.clone()],
                ),
                size_delta_usd: 100 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: 0,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketDecrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
    }

    /// [A, B, C] — three distinct markets must be accepted at creation.
    #[test]
    fn create_order_swap_path_abc_accepted() {
        let w = setup();
        let env = &w.env;
        let market_tk2 = env.register(MarketToken, ());
        MtClient::new(env, &market_tk2).initialize(
            &w.admin,
            &w.rs,
            &7u32,
            &soroban_sdk::String::from_str(env, "Market2"),
            &soroban_sdk::String::from_str(env, "M2"),
            &w.long_tk,
            &w.short_tk,
        );
        let market_tk3 = env.register(MarketToken, ());
        MtClient::new(env, &market_tk3).initialize(
            &w.admin,
            &w.rs,
            &7u32,
            &soroban_sdk::String::from_str(env, "Market3"),
            &soroban_sdk::String::from_str(env, "M3"),
            &w.long_tk,
            &w.short_tk,
        );
        // MarketSwap requires vault collateral (is_increase_or_swap = true)
        StellarAssetClient::new(env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        let hc = OrderHandlerClient::new(env, &w.ord_handler);
        let key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::from_array(env, [w.market_tk.clone(), market_tk2, market_tk3]),
                size_delta_usd: 0,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketSwap,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        assert!(
            hc.get_order(&key).is_some(),
            "order with distinct 3-market path must be stored"
        );
    }

    // ── Issue #234: attacker cannot pre-occupy victim's position slot ─────────

    /// An attacker who opens their own position cannot occupy the victim's slot.
    /// Position keys encode the actual caller (enforced by require_auth), so
    /// attacker's key and victim's key are always distinct.
    #[test]
    fn third_party_cannot_precreate_victim_position() {
        let w = setup();
        set_prices(&w, 2000 * gmx_math::FLOAT_PRECISION);
        seed_pool(&w);

        let attacker = Address::generate(&w.env);
        let victim = w.user.clone();

        // Attacker funds and opens their own long position
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let a_key = hc.create_order(
            &attacker,
            &CreateOrderParams {
                receiver: attacker.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        set_prices(&w, 2000 * gmx_math::FLOAT_PRECISION);
        hc.execute_order(&w.keeper, &a_key);

        let attacker_pos_key = position_key(&w.env, &attacker, &w.market_tk, &w.long_tk, true);
        let victim_pos_key = position_key(&w.env, &victim, &w.market_tk, &w.long_tk, true);

        assert_ne!(
            attacker_pos_key, victim_pos_key,
            "position keys must differ"
        );
        assert!(
            hc.get_position(&attacker_pos_key).is_some(),
            "attacker has their own position"
        );
        assert!(
            hc.get_position(&victim_pos_key).is_none(),
            "victim slot must be untouched"
        );
    }

    // ── Issue #294: minimum execution fee enforcement ─────────────────────────

    /// create_order with fee below the configured minimum must revert.
    #[test]
    #[should_panic]
    fn create_order_below_min_fee_reverts() {
        let w = setup();
        let min_fee: u128 = 1_000_000;
        DsClient::new(&w.env, &w.ds).set_min_execution_fee(&w.admin, &min_fee);

        // execution_fee = 0 < min_fee → must revert with InsufficientExecutionFee
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        OrderHandlerClient::new(&w.env, &w.ord_handler).create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
    }

    /// create_order with fee meeting the configured minimum must succeed.
    #[test]
    fn create_order_at_min_fee_succeeds() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let min_fee: u128 = 1_000_000;
        DsClient::new(&w.env, &w.ds).set_min_execution_fee(&w.admin, &min_fee);

        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        let key = OrderHandlerClient::new(&w.env, &w.ord_handler).create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * fp,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: min_fee as i128,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        assert!(
            OrderHandlerClient::new(&w.env, &w.ord_handler)
                .get_order(&key)
                .is_some(),
            "order must be stored when fee meets the minimum"
        );
    }

    // ── Issue #286: FundingRateSnapshot event emission ────────────────────────

    /// Executing a market increase order must emit a FundingRateSnapshot event
    /// (topic "fund_snap") without panicking.
    #[test]
    fn execute_position_order_emits_funding_snapshot() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        set_prices(&w, 2000 * fp);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * fp,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        set_prices(&w, 2000 * fp);
        hc.execute_order(&w.keeper, &key);

        let pk = position_key(&w.env, &w.user, &w.market_tk, &w.long_tk, true);
        assert!(
            hc.get_position(&pk).is_some(),
            "position must exist; FundingRateSnapshot emission must not have panicked"
        );
    }

    // ── Issue #258: cancel_order must refund execution_fee ───────────────────

    /// When a user cancels their own order, both collateral and execution_fee
    /// must be returned.  The keeper earns execution_fee only when it actually
    /// attempts execution.
    #[test]
    fn cancel_order_refunds_execution_fee_to_user() {
        let w = setup();
        const FEE: i128 = 500_0000; // 0.05 tokens as execution fee
                                    // Mint collateral + fee into vault so the snapshot delta covers both.
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &(COLLATERAL + FEE));
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * gmx_math::FLOAT_PRECISION,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: FEE,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        let before = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.user);
        hc.cancel_order(&w.user, &key);
        let after = soroban_sdk::token::Client::new(&w.env, &w.long_tk).balance(&w.user);
        assert_eq!(
            after - before,
            COLLATERAL + FEE,
            "cancel must refund both collateral and execution_fee"
        );
        assert_eq!(
            OVClient::new(&w.env, &w.ord_vault).get_recorded_balance(&w.long_tk),
            0,
            "vault must be empty after full refund"
        );
    }

    // ── Issue #259: limit order trigger boundary conditions ───────────────────

    /// LimitIncrease must execute when oracle price equals trigger_price exactly
    /// (inclusive lower bound for long entry).
    #[test]
    fn limit_increase_at_trigger_price_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        let trigger = 2000 * fp;
        let (hc, key) = create_increase_order(&w, OrderType::LimitIncrease, trigger);
        set_prices(&w, trigger); // price == trigger → must execute
        hc.execute_order(&w.keeper, &key);
        assert!(
            hc.get_order(&key).is_none(),
            "order must be consumed when price equals trigger_price"
        );
        let pk = position_key(&w.env, &w.user, &w.market_tk, &w.long_tk, true);
        assert!(
            hc.get_position(&pk).is_some(),
            "position must exist after boundary-price execution"
        );
    }

    // ── Issue #601: decrease-type orders for a nonexistent position ───────────

    /// Executing a MarketDecrease for an account/market/collateral/side with no
    /// existing position must revert with the typed PositionNotFound error
    /// (previously this reached decrease_position's raw `.expect()` panic).
    #[test]
    #[should_panic]
    fn market_decrease_for_nonexistent_position_reverts() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        set_prices(&w, 2000 * fp);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 100 * fp,
                collateral_delta_amount: 0,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketDecrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        hc.execute_order(&w.keeper, &key);
    }

    /// LimitDecrease (long take-profit) must execute when oracle price equals
    /// trigger_price exactly (inclusive upper bound for long exit).
    #[test]
    fn limit_decrease_long_at_trigger_price_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);
        let entry_price = 2000 * fp;
        // Open a long position first.
        let (hc, inc_key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        set_prices(&w, entry_price);
        hc.execute_order(&w.keeper, &inc_key);

        let pk = position_key(&w.env, &w.user, &w.market_tk, &w.long_tk, true);
        assert!(hc.get_position(&pk).is_some(), "long position must exist");

        // Create a LimitDecrease (take-profit) with trigger = current oracle price.
        let trigger = entry_price;
        let hc2 = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let dec_key = hc2.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * fp,
                collateral_delta_amount: 0,
                trigger_price: trigger,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::LimitDecrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        set_prices(&w, trigger); // price == trigger → must execute
        hc2.execute_order(&w.keeper, &dec_key);
        assert!(
            hc2.get_order(&dec_key).is_none(),
            "LimitDecrease long must execute when price equals trigger_price"
        );
    }

    /// LimitDecrease (short take-profit) must execute when oracle price equals
    /// trigger_price exactly (inclusive lower bound for short exit).
    #[test]
    fn limit_decrease_short_at_trigger_price_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);
        let entry_price = 2000 * fp;
        // Open a short position first.
        StellarAssetClient::new(&w.env, &w.long_tk).mint(&w.ord_vault, &COLLATERAL);
        set_prices(&w, entry_price);
        let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
        let inc_key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * fp,
                collateral_delta_amount: COLLATERAL,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketIncrease,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        hc.execute_order(&w.keeper, &inc_key);

        // Create LimitDecrease (short take-profit) with trigger = current oracle price.
        let trigger = entry_price;
        let dec_key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * fp,
                collateral_delta_amount: 0,
                trigger_price: trigger,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::LimitDecrease,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        set_prices(&w, trigger); // price == trigger → must execute
        hc.execute_order(&w.keeper, &dec_key);
        assert!(
            hc.get_order(&dec_key).is_none(),
            "LimitDecrease short must execute when price equals trigger_price"
        );
    }

    /// StopLossDecrease (long stop-loss) must execute when oracle price equals
    /// trigger_price exactly (inclusive lower bound).
    #[test]
    fn stop_loss_long_at_trigger_price_executes() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);
        let entry_price = 2000 * fp;
        let (hc, inc_key) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        set_prices(&w, entry_price);
        hc.execute_order(&w.keeper, &inc_key);

        let trigger = entry_price; // stop triggers at exact entry price
        let sl_key = hc.create_order(
            &w.user,
            &CreateOrderParams {
                receiver: w.user.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.long_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 2000 * fp,
                collateral_delta_amount: 0,
                trigger_price: trigger,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::StopLossDecrease,
                is_long: true,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
        set_prices(&w, trigger); // price == trigger → must execute
        hc.execute_order(&w.keeper, &sl_key);
        assert!(
            hc.get_order(&sl_key).is_none(),
            "StopLossDecrease long must execute when price equals trigger_price"
        );
    }

    // ── Issue #260: weighted average entry_price after multiple increases ─────

    /// After two position increases at different prices the avg_entry_price
    /// returned by get_position reflects the weighted average, not the initial price.
    #[test]
    fn position_avg_entry_price_is_weighted_average_after_two_increases() {
        let w = setup();
        let fp = gmx_math::FLOAT_PRECISION;
        seed_pool(&w);

        let price1 = 2000 * fp; // first entry price
        let (hc, key1) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        set_prices(&w, price1);
        hc.execute_order(&w.keeper, &key1);

        let price2 = 2200 * fp; // second entry price
        let (hc2, key2) = create_increase_order(&w, OrderType::MarketIncrease, 0);
        set_prices(&w, price2);
        hc2.execute_order(&w.keeper, &key2);

        let pk = position_key(&w.env, &w.user, &w.market_tk, &w.long_tk, true);
        let pos = hc.get_position(&pk).expect("position must exist");

        // Weighted average = size_in_usd / size_in_tokens × TOKEN_PRECISION
        let tp = gmx_math::TOKEN_PRECISION;
        let avg = gmx_math::mul_div_wide(&w.env, pos.size_in_usd, tp, pos.size_in_tokens);

        // Expected: (2000 + 2200) / 2 = 2100 (in FLOAT_PRECISION units)
        // Allow 1% tolerance for integer-division rounding.
        let expected = 2100 * fp;
        let diff = if avg > expected {
            avg - expected
        } else {
            expected - avg
        };
        assert!(
            diff * 100 / expected < 2,
            "avg_entry_price {} must be within 2% of expected weighted average {}",
            avg,
            expected
        );
        // The computed avg must lie between the two entry prices.
        assert!(
            avg > price1 && avg < price2,
            "avg must be between price1 and price2"
        );
    }

    // ── Issue #261: sequential write ordering in a multicall ─────────────────

    /// Two pool-amount writes executed sequentially in the same multicall must
    /// both be applied (neither overwrites the other).  This validates that
    /// apply_delta_to_u128 is atomic and that Soroban's sequential call model
    /// means the second write sees the updated state from the first.
    #[test]
    fn sequential_pool_amount_writes_both_accumulate() {
        let w = setup();
        let _fp = gmx_math::FLOAT_PRECISION;
        let tp = gmx_math::TOKEN_PRECISION;
        let ds_c = DsClient::new(&w.env, &w.ds);
        let pool_key = gmx_keys::pool_amount_key(&w.env, &w.market_tk, &w.long_tk);

        // Start with a known pool balance.
        ds_c.set_u128(&w.admin, &pool_key, &(1_000 * tp as u128));
        let initial = ds_c.get_u128(&pool_key);

        // Simulate two handler calls that both apply deltas to the same key.
        let delta1: i128 = 500 * tp;
        let delta2: i128 = 300 * tp;
        ds_c.apply_delta_to_u128(&w.admin, &pool_key, &delta1);
        ds_c.apply_delta_to_u128(&w.admin, &pool_key, &delta2);

        let final_amount = ds_c.get_u128(&pool_key);
        assert_eq!(
            final_amount,
            (initial as i128 + delta1 + delta2) as u128,
            "both deltas must be applied; second write must see state from first"
        );
    }
}
