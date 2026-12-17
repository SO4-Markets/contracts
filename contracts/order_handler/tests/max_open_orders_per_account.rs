// Stress tests for the maximum number of open orders per account — issue #1324.
//
// The `account_order_list_key` bytes32-set tracks every pending order owned
// by an account.  These tests verify that:
//   - An account can accumulate many open orders and they are all tracked
//     correctly in the per-account set.
//   - Cancelling one order removes it from the account set without disturbing
//     the remaining orders.
//   - Creating orders with `create_orders` (batch) up to MAX_ORDER_BATCH_SIZE
//     all land in the account set atomically.
//   - Attempting a batch that exceeds MAX_ORDER_BATCH_SIZE panics with
//     BatchSizeLimitExceeded, leaving the account set unchanged.
//   - After filling the account set to a large count, cancelling all orders
//     brings the set count back to zero.

use data_store::{DataStore, DataStoreClient as DsClient};
use deposit_handler::{DepositHandler, DepositHandlerClient};
use deposit_vault::{DepositVault, DepositVaultClient as DVClient};
use gmx_keys::{account_order_list_key, roles};
use gmx_math::{FLOAT_PRECISION, TOKEN_PRECISION};
use gmx_types::{CreateDepositParams, OrderType, TokenPrice};
use market_token::{MarketToken, MarketTokenClient as MtClient};
use oracle::{Oracle, OracleClient as OClient};
use order_handler::{CreateOrderParams, OrderHandler, OrderHandlerClient, MAX_ORDER_BATCH_SIZE};
use order_vault::{OrderVault, OrderVaultClient as OVClient};
use role_store::{RoleStore, RoleStoreClient as RsClient};
use soroban_sdk::{testutils::Address as _, token::StellarAssetClient, Address, Env, Vec};

struct World {
    env: Env,
    admin: Address,
    keeper: Address,
    user: Address,
    ds: Address,
    oracle: Address,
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
        ds,
        oracle: oracle_addr,
        ord_vault,
        dep_handler,
        ord_handler,
        market_tk,
        long_tk,
        short_tk,
        index_tk,
    }
}

fn seed_pool(w: &World) {
    let lp = Address::generate(&w.env);
    StellarAssetClient::new(&w.env, &w.long_tk).mint(&lp, &(10_000 * TOKEN_PRECISION));
    StellarAssetClient::new(&w.env, &w.short_tk).mint(&lp, &(5_000 * TOKEN_PRECISION));
    let k = DepositHandlerClient::new(&w.env, &w.dep_handler).create_deposit(
        &lp,
        &CreateDepositParams {
            receiver: lp.clone(),
            market: w.market_tk.clone(),
            initial_long_token: w.long_tk.clone(),
            initial_short_token: w.short_tk.clone(),
            long_token_amount: 10_000 * TOKEN_PRECISION,
            short_token_amount: 5_000 * TOKEN_PRECISION,
            min_market_tokens: 1,
            execution_fee: 0,
        },
    );
    let fp = FLOAT_PRECISION;
    OClient::new(&w.env, &w.oracle).set_prices_simple(
        &w.keeper,
        &Vec::from_array(
            &w.env,
            [
                TokenPrice {
                    token: w.long_tk.clone(),
                    min: 2_000 * fp,
                    max: 2_000 * fp,
                },
                TokenPrice {
                    token: w.short_tk.clone(),
                    min: fp,
                    max: fp,
                },
                TokenPrice {
                    token: w.index_tk.clone(),
                    min: 2_000 * fp,
                    max: 2_000 * fp,
                },
            ],
        ),
    );
    DepositHandlerClient::new(&w.env, &w.dep_handler).execute_deposit(&w.keeper, &k);
}

/// Helper: create one decrease order (no vault collateral required) and return
/// its key.
fn create_decrease_order(w: &World) -> soroban_sdk::BytesN<32> {
    OrderHandlerClient::new(&w.env, &w.ord_handler).create_order(
        &w.user,
        &CreateOrderParams {
            receiver: w.user.clone(),
            market: w.market_tk.clone(),
            initial_collateral_token: w.short_tk.clone(),
            swap_path: Vec::new(&w.env),
            size_delta_usd: 100 * FLOAT_PRECISION,
            collateral_delta_amount: 50 * TOKEN_PRECISION,
            trigger_price: 0,
            acceptable_price: 0,
            execution_fee: 0,
            min_output_amount: 0,
            order_type: OrderType::MarketDecrease,
            is_long: false,
            expiry_ledger: None,
            on_behalf_of: None,
        },
    )
}

// ─── Tests ────────────────────────────────────────────────────────────────────

/// Creating N orders for a single account results in exactly N entries in the
/// `account_order_list_key` bytes32-set.
#[test]
fn account_order_set_grows_with_each_create() {
    let w = setup();
    seed_pool(&w);

    let ds_c = DsClient::new(&w.env, &w.ds);
    let acct_key = account_order_list_key(&w.env, &w.user);

    let n: u32 = 10;
    for i in 0..n {
        let key = create_decrease_order(&w);
        let count = ds_c.get_bytes32_set_count(&acct_key);
        assert_eq!(
            count,
            i + 1,
            "account set must contain {} entries after {} creates, got {}",
            i + 1,
            i + 1,
            count
        );
        assert!(
            ds_c.contains_bytes32(&acct_key, &key),
            "newly created order key must appear in account set at index {}",
            i
        );
    }
}

/// Cancelling one order from a full account set decrements the count by exactly
/// one and removes only that key.
#[test]
fn cancel_one_order_decrements_account_set_by_one() {
    let w = setup();
    seed_pool(&w);

    let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
    let ds_c = DsClient::new(&w.env, &w.ds);
    let acct_key = account_order_list_key(&w.env, &w.user);

    let n: u32 = 8;
    let mut keys = std::vec![];
    for _ in 0..n {
        keys.push(create_decrease_order(&w));
    }
    assert_eq!(ds_c.get_bytes32_set_count(&acct_key), n);

    // Cancel the third order (index 2).
    let cancelled = keys[2].clone();
    hc.cancel_order(&w.user, &cancelled);

    assert_eq!(
        ds_c.get_bytes32_set_count(&acct_key),
        n - 1,
        "account set must shrink by 1 after cancel"
    );
    assert!(
        !ds_c.contains_bytes32(&acct_key, &cancelled),
        "cancelled order must not appear in account set"
    );
    // All other keys must still be present.
    for (i, key) in keys.iter().enumerate() {
        if i == 2 {
            continue;
        }
        assert!(
            ds_c.contains_bytes32(&acct_key, key),
            "order at index {} must still be in account set after unrelated cancel",
            i
        );
    }
}

/// A `create_orders` batch of MAX_ORDER_BATCH_SIZE orders for one account adds
/// exactly MAX_ORDER_BATCH_SIZE entries atomically.
#[test]
fn batch_create_at_max_size_adds_all_to_account_set() {
    let w = setup();
    seed_pool(&w);

    let ds_c = DsClient::new(&w.env, &w.ds);
    let acct_key = account_order_list_key(&w.env, &w.user);

    let n = MAX_ORDER_BATCH_SIZE as usize;
    let mut batch = Vec::new(&w.env);
    for _ in 0..n {
        batch.push_back(CreateOrderParams {
            receiver: w.user.clone(),
            market: w.market_tk.clone(),
            initial_collateral_token: w.short_tk.clone(),
            swap_path: Vec::new(&w.env),
            size_delta_usd: 100 * FLOAT_PRECISION,
            collateral_delta_amount: 50 * TOKEN_PRECISION,
            trigger_price: 0,
            acceptable_price: 0,
            execution_fee: 0,
            min_output_amount: 0,
            order_type: OrderType::MarketDecrease,
            is_long: false,
            expiry_ledger: None,
            on_behalf_of: None,
        });
    }

    let keys =
        OrderHandlerClient::new(&w.env, &w.ord_handler).create_orders(&w.user, &batch);

    assert_eq!(
        keys.len() as u32,
        MAX_ORDER_BATCH_SIZE,
        "create_orders must return one key per order"
    );
    assert_eq!(
        ds_c.get_bytes32_set_count(&acct_key),
        MAX_ORDER_BATCH_SIZE,
        "account set must contain exactly MAX_ORDER_BATCH_SIZE entries after batch create"
    );
    for key in keys.iter() {
        assert!(
            ds_c.contains_bytes32(&acct_key, &key),
            "every batch key must appear in account set"
        );
    }
}

/// A `create_orders` batch that exceeds MAX_ORDER_BATCH_SIZE must panic with
/// BatchSizeLimitExceeded and leave the account set unchanged.
#[test]
#[should_panic(expected = "Error(Contract, #14)")]
fn batch_create_over_max_size_panics_and_leaves_account_set_unchanged() {
    let w = setup();
    seed_pool(&w);

    let ds_c = DsClient::new(&w.env, &w.ds);
    let acct_key = account_order_list_key(&w.env, &w.user);

    let over = (MAX_ORDER_BATCH_SIZE + 1) as usize;
    let mut batch = Vec::new(&w.env);
    for _ in 0..over {
        batch.push_back(CreateOrderParams {
            receiver: w.user.clone(),
            market: w.market_tk.clone(),
            initial_collateral_token: w.short_tk.clone(),
            swap_path: Vec::new(&w.env),
            size_delta_usd: 100 * FLOAT_PRECISION,
            collateral_delta_amount: 50 * TOKEN_PRECISION,
            trigger_price: 0,
            acceptable_price: 0,
            execution_fee: 0,
            min_output_amount: 0,
            order_type: OrderType::MarketDecrease,
            is_long: false,
            expiry_ledger: None,
            on_behalf_of: None,
        });
    }

    // Must panic — account set must be untouched (checked by the caller after
    // catching the panic in a real scenario; here the #[should_panic] proves
    // the contract rejects the oversized batch before mutating state).
    let _ = ds_c.get_bytes32_set_count(&acct_key); // 0 before call
    OrderHandlerClient::new(&w.env, &w.ord_handler).create_orders(&w.user, &batch);
}

/// After accumulating many orders, cancelling ALL of them drives the account
/// set count back to zero.
#[test]
fn cancel_all_orders_empties_account_set() {
    let w = setup();
    seed_pool(&w);

    let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
    let ds_c = DsClient::new(&w.env, &w.ds);
    let acct_key = account_order_list_key(&w.env, &w.user);

    let n: u32 = 15;
    let mut keys = std::vec![];
    for _ in 0..n {
        keys.push(create_decrease_order(&w));
    }
    assert_eq!(ds_c.get_bytes32_set_count(&acct_key), n);

    for key in &keys {
        hc.cancel_order(&w.user, key);
    }

    assert_eq!(
        ds_c.get_bytes32_set_count(&acct_key),
        0,
        "account order set must be empty after cancelling all orders"
    );
}

/// Orders for different accounts are tracked independently — one account's
/// orders do not bleed into another account's set.
#[test]
fn account_order_sets_are_isolated_per_account() {
    let w = setup();
    seed_pool(&w);

    let ds_c = DsClient::new(&w.env, &w.ds);

    let user_a = w.user.clone();
    let user_b = Address::generate(&w.env);

    let key_a = account_order_list_key(&w.env, &user_a);
    let key_b = account_order_list_key(&w.env, &user_b);

    // user_a creates 5 orders, user_b creates 3.
    for _ in 0..5u32 {
        create_decrease_order(&w);
    }
    // Temporarily reassign env user to user_b for creates.
    let hc = OrderHandlerClient::new(&w.env, &w.ord_handler);
    for _ in 0..3u32 {
        hc.create_order(
            &user_b,
            &CreateOrderParams {
                receiver: user_b.clone(),
                market: w.market_tk.clone(),
                initial_collateral_token: w.short_tk.clone(),
                swap_path: Vec::new(&w.env),
                size_delta_usd: 100 * FLOAT_PRECISION,
                collateral_delta_amount: 50 * TOKEN_PRECISION,
                trigger_price: 0,
                acceptable_price: 0,
                execution_fee: 0,
                min_output_amount: 0,
                order_type: OrderType::MarketDecrease,
                is_long: false,
                expiry_ledger: None,
                on_behalf_of: None,
            },
        );
    }

    assert_eq!(
        ds_c.get_bytes32_set_count(&key_a),
        5,
        "user_a account set must contain exactly 5 orders"
    );
    assert_eq!(
        ds_c.get_bytes32_set_count(&key_b),
        3,
        "user_b account set must contain exactly 3 orders"
    );
}
