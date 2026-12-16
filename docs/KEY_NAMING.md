# Data-Store Key Naming Conventions

All persistent ledger entries in SO4-Markets use the `gmx_keys` crate
(`libs/keys/src/lib.rs`) as the single source of truth for key derivation.
This document explains how keys are built, what namespaces exist, and how
to add new keys safely.

---

## How keys are built

Every key is a **SHA-256 hash** of a length-prefixed byte buffer.

```
key = SHA-256( len(tag) ‖ tag ‖ len(component₁) ‖ component₁ ‖ … )
```

The internal builder functions are:

| Helper | Encoding |
|---|---|
| `push_str(buf, env, s)` | 2-byte BE length + UTF-8 bytes of `s` |
| `push_addr(buf, env, addr)` | 2-byte BE length + strkey bytes (`G…` or `C…`, max 56 chars) |
| `push_bool(buf, env, v)` | 1 byte: `0x00` (false) or `0x01` (true) |
| `push_u64(buf, env, v)` | 8 bytes big-endian |

### Why length-prefixing?

Without it, `keys("A", "BC")` and `keys("AB", "C")` would hash to the same
bytes, silently aliasing two distinct storage slots. The 2-byte prefix before
each string/address component makes every distinct arity and component split
unambiguous.

### Why SHA-256?

Soroban persistent storage uses `BytesN<32>` as a key type. Hashing collapses
arbitrarily long buffers into a fixed 32-byte slot identifier while keeping
the full semantic content (namespace tag + discriminating parameters) in the
pre-image, which is deterministic and reproducible off-chain.

---

## Naming conventions for string tags

| Convention | Example |
|---|---|
| `SCREAMING_SNAKE_CASE` | `"POOL_AMOUNT"`, `"OPEN_INTEREST"` |
| Noun or noun phrase describing the stored value | `"CUMULATIVE_BORROWING_FACTOR"` |
| Parameterised keys: tag first, then discriminators | `"POOL_AMOUNT" ‖ market ‖ token` |
| Boolean discriminators always last | `"OPEN_INTEREST" ‖ market ‖ collateral ‖ is_long` |
| Global (un-parameterised) keys: tag only | `"MARKET_LIST"`, `"NONCE"` |

---

## Key namespaces

### Role keys (`roles` module)

Access-control roles stored as sets of addresses in `data_store`.

| Function | Pre-image |
|---|---|
| `roles::role_admin` | `"ROLE_ADMIN"` |
| `roles::controller` | `"CONTROLLER"` |
| `roles::market_keeper` | `"MARKET_KEEPER"` |
| `roles::order_keeper` | `"ORDER_KEEPER"` |
| `roles::liquidation_keeper` | `"LIQUIDATION_KEEPER"` |
| `roles::adl_keeper` | `"ADL_KEEPER"` |
| `roles::fee_keeper` | `"FEE_KEEPER"` |

### Market keys

| Function | Pre-image |
|---|---|
| `market_key` | `"MARKET" ‖ market` |
| `market_index_token_key` | `"MARKET_INDEX_TOKEN" ‖ market` |
| `market_long_token_key` | `"MARKET_LONG_TOKEN" ‖ market` |
| `market_short_token_key` | `"MARKET_SHORT_TOKEN" ‖ market` |
| `pool_amount_key` | `"POOL_AMOUNT" ‖ market ‖ token` |
| `swap_impact_pool_amount_key` | `"SWAP_IMPACT_POOL_AMOUNT" ‖ market ‖ token` |
| `position_impact_pool_amount_key` | `"POSITION_IMPACT_POOL_AMOUNT" ‖ market` |
| `open_interest_key` | `"OPEN_INTEREST" ‖ market ‖ collateral_token ‖ is_long` |
| `open_interest_in_tokens_key` | `"OPEN_INTEREST_IN_TOKENS" ‖ market ‖ collateral_token ‖ is_long` |
| `collateral_sum_key` | `"COLLATERAL_SUM" ‖ market ‖ collateral_token ‖ is_long` |

### Position keys

| Function | Pre-image |
|---|---|
| `position_key` | `"POSITION" ‖ account ‖ market ‖ collateral_token ‖ is_long` |

### Order / deposit / withdrawal keys

These use a monotonic `nonce` (u64) rather than an address so that multiple
concurrent operations on the same market do not collide.

| Function | Pre-image |
|---|---|
| `order_key` | `"ORDER" ‖ nonce` |
| `deposit_key` | `"DEPOSIT" ‖ nonce` |
| `withdrawal_key` | `"WITHDRAWAL" ‖ nonce` |

The nonce is retrieved and incremented via the `nonce_key` global:

| Function | Pre-image |
|---|---|
| `nonce_key` | `"NONCE"` |

### Borrowing keys

| Function | Pre-image |
|---|---|
| `cumulative_borrowing_factor_key` | `"CUMULATIVE_BORROWING_FACTOR" ‖ market ‖ is_long` |
| `cumulative_borrowing_factor_updated_at_key` | `"CUMULATIVE_BORROWING_FACTOR_UPDATED_AT" ‖ market ‖ is_long` |

### Funding keys

| Function | Pre-image |
|---|---|
| `funding_amount_per_size_key` | `"FUNDING_AMOUNT_PER_SIZE" ‖ market ‖ collateral_token ‖ is_long` |
| `claimable_funding_amount_key` | `"CLAIMABLE_FUNDING_AMOUNT" ‖ market ‖ token ‖ account` |
| `claimable_fee_amount_key` | `"CLAIMABLE_FEE_AMOUNT" ‖ market ‖ token` |
| `total_claimable_fee_amount_key` | `"TOTAL_CLAIMABLE_FEE_AMOUNT" ‖ token` |
| `claimable_ui_fee_amount_key` | `"CLAIMABLE_UI_FEE_AMOUNT" ‖ token ‖ ui_receiver` |
| `funding_updated_at_key` | `"FUNDING_UPDATED_AT" ‖ market` |
| `saved_funding_factor_per_second_key` | `"SAVED_FUNDING_FACTOR_PER_SECOND" ‖ market` |
| `funding_increase_factor_per_second_key` | `"FUNDING_INCREASE_FACTOR_PER_SECOND" ‖ market` |
| `funding_decrease_factor_per_second_key` | `"FUNDING_DECREASE_FACTOR_PER_SECOND" ‖ market` |
| `min_funding_factor_per_second_key` | `"MIN_FUNDING_FACTOR_PER_SECOND" ‖ market` |
| `max_funding_factor_per_second_key` | `"MAX_FUNDING_FACTOR_PER_SECOND" ‖ market` |
| `funding_exponent_factor_key` | `"FUNDING_EXPONENT_FACTOR" ‖ market` |

### List / set keys

Global index sets (unordered lists of keys) used to enumerate active items.

| Function | Pre-image |
|---|---|
| `market_list_key` | `"MARKET_LIST"` |
| `position_list_key` | `"POSITION_LIST"` |
| `account_position_list_key` | `"ACCOUNT_POSITION_LIST" ‖ account` |
| `order_list_key` | `"ORDER_LIST"` |
| `account_order_list_key` | `"ACCOUNT_ORDER_LIST" ‖ account` |
| `deposit_list_key` | `"DEPOSIT_LIST"` |
| `account_deposit_list_key` | `"ACCOUNT_DEPOSIT_LIST" ‖ account` |
| `withdrawal_list_key` | `"WITHDRAWAL_LIST"` |
| `account_withdrawal_list_key` | `"ACCOUNT_WITHDRAWAL_LIST" ‖ account` |

### Configuration parameter keys

Risk/pool parameter keys scoped by market and optionally token.

| Function | Pre-image |
|---|---|
| `max_pool_amount_key` | `"MAX_POOL_AMOUNT" ‖ market ‖ token` |
| `min_deposit_usd_key` | `"MIN_DEPOSIT_USD" ‖ market` |

---

## Collision prevention

Because the builder length-prefixes every variable-length component, two
pre-images with the same bytes in different positions are impossible:

```
"AB" ‖ "C"  →  [0,2]AB[0,1]C   ≠
"A"  ‖ "BC" →  [0,1]A[0,2]BC
```

Adding a new key therefore only requires:

1. Choose a unique `SCREAMING_SNAKE_CASE` tag that does not appear anywhere
   in `libs/keys/src/lib.rs`.
2. Append discriminating parameters in the order: market → token → account →
   boolean — matching the pattern used by existing keys in the same namespace.
3. Add the function to `libs/keys/src/lib.rs` and document its pre-image with
   a `/// sha256(…)` doc comment, following the style of existing entries.
4. Run the full verification gate (`make check lint lint-all test build`) before
   marking the change complete.

---

## TTL policy

Persistent entries written via these keys are governed by two constants also
defined in `libs/keys/src/lib.rs`:

| Constant | Value | Meaning |
|---|---|---|
| `PERSISTENT_BUMP_TARGET` | 518 400 ledgers (~30 days at 5 s/ledger) | Bump TTL to this value on renewal |
| `MIN_BUMP_THRESHOLD` | 259 200 ledgers (~15 days) | Renew once remaining TTL falls below this |

See `docs/ttl-strategy.md` for the full TTL and archival policy.
