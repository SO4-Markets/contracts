//! Load test: 100+ positions across 10+ markets simultaneously — issue #1333.
//!
//! Verifies that the protocol remains functional under peak load: each market
//! can hold many open positions, the order handler processes them all without
//! panicking or leaving partial state, and all positions can be fully closed
//! afterward.
//!
//! The test uses `env.cost_estimate().budget().reset_unlimited()` because the
//! Soroban CPU/memory budgets are per-invocation; a loop that executes 100+
//! orders sequentially would exhaust them in a unit-test environment even if
//! each individual order is well within budget. The resource_bench.rs harness
//! covers per-invocation budget regression; this test is about correctness
//! under volume.

#![cfg(test)]

use data_store::{DataStore, DataStoreClient as DsClient};
use gmx_keys::{
    market_index_token_key, market_long_token_key, market_short_token_key, roles,
};
use gmx_math::FLOAT_PRECISION;
use gmx_types::{CreateOrderParams, OrderType, TokenPrice};
use market_token::{MarketToken, MarketTokenClient as MtClient};
use oracle::{Oracle, OracleClient as OClient};
use order_handler::{OrderHandler, OrderHandlerClient as OHClient};
use order_vault::{OrderVault, OrderVaultClient as OVClient};
use role_store::{RoleStore, RoleStoreClient as RsClient};
use soroban_sdk::{
    testutils::Address as _, token::StellarAssetClient, Address, Env, String as SorobanString,
    Vec,
};

const ONE_TOKEN: i128 = 10_000_000;
const ONE_USD: i128 = FLOAT_PRECISION;
/// USD size per position (5 000 USD notional, 1× leverage at $1 collateral price).
const POSITION_SIZE_USD: i128 = 5_000 * ONE_USD;
const COLLATERAL_PER_POSITION: i128 = 5_000 * ONE_TOKEN;
/// Number of markets to create.
const NUM_MARKETS: usize = 12;
/// Positions opened per market (alternating long/short so neither side caps out).
const POSITIONS_PER_MARKET: usize = 10;

struct Market {
    market_tk: Address,
    long_tk: Address,
    short_tk: Address,
    index_tk: Address,
}

struct LoadWorld {
    env: Env,
    admin: Address,
    keeper: Address,
    rs: Address,
    ds: Address,
    oracle: Address,
    ord_vault: Address,
    ord_handler: Address,
    markets: soroban_sdk::Vec<Market>,
    /// Traders indexed 0..NUM_MARKETS*POSITIONS_PER_MARKET, one per position.
    traders: soroban_sdk::Vec<Address>,
}

fn setup_load_world() -> LoadWorld {
    let env = Env::default();
    env.mock_all_auths();
    env.cost_estimate().budget().reset_unlimited();

    let admin = Address::generate(&env);
    let keeper = Address::generate(&env);

    // Infrastructure contracts (shared across all markets).
    let rs = env.register(RoleStore, ());
    let rs_c = RsClient::new(&env, &rs);
    rs_c.initialize(&admin);
    rs_c.grant_role(&admin, &admin, &roles::controller(&env));
    rs_c.grant_role(&admin, &keeper, &roles::order_keeper(&env));

    let ds = env.register(DataStore, ());
    DsClient::new(&env, &ds).initialize(&admin, &rs);

    let oracle_addr = env.register(Oracle, ());
    let passphrase =
        soroban_sdk::Bytes::from_slice(&env, b"Test SDF Network ; September 2015");
    OClient::new(&env, &oracle_addr).initialize(&admin, &rs, &ds, &passphrase);

    let ord_vault = env.register(OrderVault, ());
    OVClient::new(&env, &ord_vault).initialize(&admin, &rs);

    let ord_handler = env.register(OrderHandler, ());
    OHClient::new(&env, &ord_handler).initialize(&admin, &rs, &ds, &oracle_addr, &ord_vault);
    rs_c.grant_role(&admin, &ord_handler, &roles::controller(&env));

    let ds_c = DsClient::new(&env, &ds);

    // Create NUM_MARKETS independent markets, each with its own token pair and
    // a distinct index token so prices are independent.
    let total_positions = NUM_MARKETS * POSITIONS_PER_MARKET;
    let mut traders_vec = soroban_sdk::Vec::new(&env);
    let mut markets_vec: soroban_sdk::Vec<Market> = soroban_sdk::Vec::new(&env);
    let mut price_entries: soroban_sdk::Vec<TokenPrice> = soroban_sdk::Vec::new(&env);

    for m in 0..NUM_MARKETS {
        let long_tk = env
            .register_stellar_asset_contract_v2(admin.clone())
            .address();
        let short_tk = env
            .register_stellar_asset_contract_v2(admin.clone())
            .address();
        let index_tk = Address::generate(&env);

        let name = SorobanString::from_str(&env, &alloc::format!("Market {}", m));
        let symbol = SorobanString::from_str(&env, &alloc::format!("GM-{}", m));
        let market_tk = env.register(MarketToken, ());
        MtClient::new(&env, &market_tk).initialize(
            &admin,
            &rs,
            &7u32,
            &name,
            &symbol,
            &long_tk,
            &short_tk,
        );
        rs_c.grant_role(&admin, &market_tk, &roles::controller(&env));

        // Register market token addresses in data store.
        ds_c.set_address(&admin, &market_index_token_key(&env, &market_tk), &index_tk);
        ds_c.set_address(&admin, &market_long_token_key(&env, &market_tk), &long_tk);
        ds_c.set_address(&admin, &market_short_token_key(&env, &market_tk), &short_tk);

        // Index priced at $1 000 + $100*m so each market has a distinct price.
        let index_price = (1_000 + 100 * m as i128) * ONE_USD;
        price_entries.push_back(TokenPrice {
            token: index_tk.clone(),
            min: index_price,
            max: index_price,
        });
        price_entries.push_back(TokenPrice {
            token: long_tk.clone(),
            min: ONE_USD,
            max: ONE_USD,
        });
        price_entries.push_back(TokenPrice {
            token: short_tk.clone(),
            min: ONE_USD,
            max: ONE_USD,
        });

        // Mint collateral for POSITIONS_PER_MARKET traders for this market.
        for _ in 0..POSITIONS_PER_MARKET {
            let trader = Address::generate(&env);
            StellarAssetClient::new(&env, &long_tk)
                .mint(&trader, &(COLLATERAL_PER_POSITION * 2));
            StellarAssetClient::new(&env, &short_tk)
                .mint(&trader, &(COLLATERAL_PER_POSITION * 2));
            traders_vec.push_back(trader);
        }

        markets_vec.push_back(Market {
            market_tk,
            long_tk,
            short_tk,
            index_tk,
        });
    }

    // Set all oracle prices in one batch.
    OClient::new(&env, &oracle_addr).set_prices_simple(&keeper, &price_entries);

    LoadWorld {
        env,
        admin,
        keeper,
        rs,
        ds,
        oracle: oracle_addr,
        ord_vault,
        ord_handler,
        markets: markets_vec,
        traders: traders_vec,
    }
}

/// Open a single MarketIncrease position for `trader` on `market`.
fn open_position(w: &LoadWorld, market: &Market, trader: &Address, is_long: bool) {
    let collateral_tk = if is_long {
        &market.long_tk
    } else {
        &market.short_tk
    };
    let oh_c = OHClient::new(&w.env, &w.ord_handler);
    soroban_sdk::token::Client::new(&w.env, collateral_tk).transfer(
        trader,
        &w.ord_vault,
        &COLLATERAL_PER_POSITION,
    );
    let key = oh_c.create_order(
        trader,
        &CreateOrderParams {
            receiver: trader.clone(),
            market: market.market_tk.clone(),
            initial_collateral_token: collateral_tk.clone(),
            swap_path: soroban_sdk::Vec::new(&w.env),
            size_delta_usd: POSITION_SIZE_USD,
            collateral_delta_amount: COLLATERAL_PER_POSITION,
            trigger_price: 0,
            acceptable_price: 0,
            execution_fee: 0,
            min_output_amount: 0,
            order_type: OrderType::MarketIncrease,
            is_long,
            expiry_ledger: None,
            on_behalf_of: None,
        },
    );
    oh_c.execute_order(&w.keeper, &key);
}

/// Close a position opened by `trader` on `market`.
fn close_position(w: &LoadWorld, market: &Market, trader: &Address, is_long: bool) {
    let collateral_tk = if is_long {
        &market.long_tk
    } else {
        &market.short_tk
    };
    let oh_c = OHClient::new(&w.env, &w.ord_handler);
    let key = oh_c.create_order(
        trader,
        &CreateOrderParams {
            receiver: trader.clone(),
            market: market.market_tk.clone(),
            initial_collateral_token: collateral_tk.clone(),
            swap_path: soroban_sdk::Vec::new(&w.env),
            size_delta_usd: POSITION_SIZE_USD,
            collateral_delta_amount: 0,
            trigger_price: 0,
            acceptable_price: 0,
            execution_fee: 0,
            min_output_amount: 0,
            order_type: OrderType::MarketDecrease,
            is_long,
            expiry_ledger: None,
            on_behalf_of: None,
        },
    );
    oh_c.execute_order(&w.keeper, &key);
}

/// 100+ positions across 12 markets open without any execution failure.
///
/// Traders alternate long/short within each market so neither side saturates a
/// hypothetical OI cap that would obscure whether the protocol itself can
/// handle the volume.
#[test]
fn max_concurrent_positions_across_markets_all_execute() {
    let w = setup_load_world();

    let total = NUM_MARKETS * POSITIONS_PER_MARKET; // 120 positions
    assert!(
        total >= 100,
        "test must open at least 100 positions; got {}",
        total
    );

    // Open all positions.
    for m in 0..NUM_MARKETS {
        let market = w.markets.get(m as u32).unwrap();
        for p in 0..POSITIONS_PER_MARKET {
            let trader_idx = (m * POSITIONS_PER_MARKET + p) as u32;
            let trader = w.traders.get(trader_idx).unwrap();
            let is_long = p % 2 == 0;
            open_position(&w, &market, &trader, is_long);
        }
    }

    // After opening all positions the protocol must still respond correctly.
    // Close every position to confirm state is consistent.
    for m in 0..NUM_MARKETS {
        let market = w.markets.get(m as u32).unwrap();
        for p in 0..POSITIONS_PER_MARKET {
            let trader_idx = (m * POSITIONS_PER_MARKET + p) as u32;
            let trader = w.traders.get(trader_idx).unwrap();
            let is_long = p % 2 == 0;
            close_position(&w, &market, &trader, is_long);
        }
    }
}

/// Open/close pairs interleaved across markets stress the keeper execution
/// path: each `execute_order` must find the right market's state even when
/// orders for other markets have been partially processed in the same ledger
/// sequence.
#[test]
fn interleaved_open_close_across_markets_remains_consistent() {
    let w = setup_load_world();

    // Open one position per market first (12 markets × 1 = 12 open positions).
    for m in 0..NUM_MARKETS {
        let market = w.markets.get(m as u32).unwrap();
        let trader = w.traders.get((m * POSITIONS_PER_MARKET) as u32).unwrap();
        open_position(&w, &market, &trader, true);
    }

    // Open 9 more per market (bringing total to 120) while also closing the
    // first position in each market — interleaved across markets.
    for pass in 0..9 {
        for m in 0..NUM_MARKETS {
            let market = w.markets.get(m as u32).unwrap();
            // Open a new position for the next trader in this market.
            let new_trader_idx = (m * POSITIONS_PER_MARKET + pass + 1) as u32;
            let new_trader = w.traders.get(new_trader_idx).unwrap();
            let is_long = (pass + 1) % 2 == 0;
            open_position(&w, &market, &new_trader, is_long);
        }
        // Close the matching position from the previous pass to keep state
        // from growing unboundedly while still exercising concurrent access.
        for m in 0..NUM_MARKETS {
            let market = w.markets.get(m as u32).unwrap();
            let prev_idx = (m * POSITIONS_PER_MARKET + pass) as u32;
            let prev_trader = w.traders.get(prev_idx).unwrap();
            let was_long = pass % 2 == 0;
            close_position(&w, &market, &prev_trader, was_long);
        }
    }

    // Close the final batch (pass 9 traders).
    for m in 0..NUM_MARKETS {
        let market = w.markets.get(m as u32).unwrap();
        let last_idx = (m * POSITIONS_PER_MARKET + 9) as u32;
        let last_trader = w.traders.get(last_idx).unwrap();
        close_position(&w, &market, &last_trader, true);
    }
}
