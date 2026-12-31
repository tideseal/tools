<p align="center">
  <img src="assets/banner.png" alt="TIDESEAL — $TSEA on BNB Chain" width="100%">
</p>

# TIDESEAL Tools (Rust)

Off-chain tooling for **TIDESEAL ($TSEA)**. The on-chain contracts are Solidity on BNB Chain (EVM); this workspace holds Rust code for deterministic math, chain automation, and Tide Report generation.

> Status: pre-audit, not deployed; no TSEA token exists on mainnet yet. Nothing here is financial advice.

## Why Rust here

BNB Chain smart contracts must be EVM bytecode (Solidity/Vyper); Rust does not compile to the BSC EVM. Rust is used for the off-chain parts where it fits: deterministic configuration/math, keeper bots, oracle setup, reporting, and (later) ZK/PQC provers.

## Crates

| Crate | What it does |
|---|---|
| `tideseal-core` | Pure-Rust math mirroring the contracts: TickMath port (`sqrt(1.0001^tick)*2^96`), Bootstrap config generator (ticks + sqrtPriceX96 + strike from FDV targets and a BNB/USD snapshot), founder pool schedule math (month index, redeem quota/cost, vesting numerator), BP1 pro-rata burn math, and BurnEngine mean-tick + quote math. |
| `tideseal-cli` | `tideseal` command-line front end: `bootstrap-config`, `schedule`, `bp1`. Outputs JSON. |
| `tideseal-keeper` | Permissionless `alloy` keeper for `BurnEngine.settleEpoch()` and chunked Pancake v3 oracle growth, plus a read-only Tide Report (`status`). |
| `tideseal-report` | Read-only `alloy` Tide Report JSON generator for a deployed system; outputs `tide-report.json` for a static Cloudflare Pages site (`crates/tideseal-report/site/`). |

Tests: 13 in `tideseal-core`, 6 in `tideseal-cli`, 12 in `tideseal-keeper`, and 2 in `tideseal-report` (`cargo test --workspace`).

Founder schedule (spec v1.4 / E1, mirrors `FounderPool` and `FounderLock`): Redeem vests with a 12-month cliff plus 60 linear months, `V(m) = 0` for `m <= 12`, `(m - 12) / 60` for `12 < m < 72`, and `1` for `m >= 72` (fully vested at month 72). Commitment is claimable and transferable only from month 36. Initial buckets are 10,000,000 Redeem and 20,000,000 Commitment. `tideseal-cli schedule` defaults `--redeem-remaining` to `10000000`, reports `redeem_unlock_numerator_over_60`, and marks `commitment_transferable` true only from month 36.

`tideseal-cli schedule` also mirrors `FounderPool`'s monthly cap snapshot. On-chain, the first `exerciseRedeem` in a month snapshots `monthCap = redeemRemaining / (120 - month)` and further exercises that month are limited by `monthCap - exercisedInMonth`; a new month recomputes the cap from the then-current `redeemRemaining` (after partial exercises or BP1 burns). Pass the on-chain public values with `--month-cap <TSEA>`, `--month-cap-month <m>` and `--exercised-in-month <TSEA>`:

- `--month-cap` defaults to `0`, which means "no snapshot supplied" and returns the fresh quota from `--redeem-remaining`.
- A non-zero `--month-cap` requires `--month-cap-month`; month `0` is a valid snapshot month (do not omit it). `--exercised-in-month` and `--month-cap-month` without a non-zero `--month-cap` are rejected rather than silently ignored.
- When `--month-cap-month` equals the current month, `redeem_quota_*` (and its cost) is the remaining allowance `min(monthCap - exercisedInMonth, redeemRemaining)`. Otherwise the snapshot is stale and a fresh quota is computed.
- Output keeps `redeem_quota_tokens`, `redeem_quota_wei` and `redeem_quota_cost` (now the remaining allowance for the month) and adds `redeem_quota_source` (`fresh`, `month_cap_snapshot` or `window_closed`), `month_cap_month`, `month_cap_tokens`, `month_cap_wei`, `exercised_in_month_tokens` and `exercised_in_month_wei`. Snapshot fields are `null` unless the snapshot applies to the current month.
- `bp1` with an empty pool (`--pool 0`) now reports the post-burn supply `supply - engine_burned` even though FounderPool's own burn `x` is zero, matching on-chain `FounderPool.onProtocolBurn` early return after `BurnEngine` has already burned.

## Usage

```bash
cargo test --workspace
cargo run -p tideseal-cli -- bootstrap-config --fdv-start-usd 50000 --fdv-end-usd 250000000 --bnb-usd 458 --token-position token0
cargo run -p tideseal-cli -- schedule --launch 1000000 --now 1000000 --redeem-remaining 10000000
# Same month after a 50,000 TSEA exercise: quota is the snapshot cap (83,333.333...) minus 50,000 = 33,333.333...
cargo run -p tideseal-cli -- schedule --launch 1000000 --now 1000000 --redeem-remaining 9950000 --redeem-total 50000 --month-cap 83333.333333333333333333 --month-cap-month 0 --exercised-in-month 50000
cargo run -p tideseal-cli -- bp1 --supply 1000000000 --pool 28000000 --redeem-remaining 10000000 --commitment-unvested 18000000 --engine-burned 5000000
```

### Keeper

```bash
# Read-only Tide Report (no key needed)
cargo run -p tideseal-keeper -- --rpc-url https://bsc-rpc.publicnode.com --engine 0xENGINE status

# Plan oracle growth to 16,000 observations without sending (no key needed)
cargo run -p tideseal-keeper -- --pool 0xPOOL grow-oracle --target-cardinality 16000 --chunk 500 --dry-run

# Simulate settlement (no key needed)
cargo run -p tideseal-keeper -- --engine 0xENGINE settle --dry-run

# Real transactions: key comes only from the environment, never from flags or files
export TIDESEAL_KEEPER_KEY=0x...   # use a low-balance keeper key, not a multisig signer
cargo run -p tideseal-keeper -- --engine 0xENGINE grow-oracle --target-cardinality 16000 --chunk 500 --max-gas 20000000
cargo run -p tideseal-keeper -- --engine 0xENGINE run --target-cardinality 16000 --poll-seconds 10

# Run-loop resilience knobs (all optional; defaults shown)
#   --receipt-timeout-seconds 120   (env TIDESEAL_RECEIPT_TIMEOUT_SECS; applies to grow-oracle, settle and run)
#   --max-backoff-seconds 300       (run only; caps exponential retry backoff after failed iterations)

# Environment defaults: TIDESEAL_RPC_URL, TIDESEAL_ENGINE, TIDESEAL_POOL, TIDESEAL_ORACLE_TARGET,
# TIDESEAL_RECEIPT_TIMEOUT_SECS
```

Keeper notes:
- `increaseObservationCardinalityNext` in PancakeSwap v3 writes every new observation slot upfront. Growing to 16,000 cannot fit in one BSC transaction, so the keeper calls it in chunks and auto-shrinks a chunk when `estimate_gas` exceeds `--max-gas` (default 20M).
- `settleEpoch()` is only sent inside the 30-minute window and only when TWAP is readable. The keeper's settle gate mirrors `BurnEngine.settleEpoch()` ordering: the TWAP circuit breaker is evaluated before the `minSpend` guard. A terminal breaker skip (`breaker_would_skip == true`, i.e. TSEA TWAP rose more than `maxTwapRiseTicks` vs the last finalized tick) is sent even when the WBNB reservoir is below `minSpend`, because on-chain that call finalizes the epoch and updates the TWAP baseline (`lastTseaTick`/`lastTwapSet`). When the breaker is not triggered and spend is below `minSpend`, the keeper reports `skip`/`below_min_spend` and retries later in the same window instead of sending. `status`, `recommended_action` and `run` use the same precedence. `status`/`settle --dry-run` simulate the call first and report `oracle_not_ready` instead of sending a reverting transaction. Settle outcomes triggered by the breaker carry `"reason": "circuit_breaker_skip"`.
- `run` is resilient to transient RPC problems: every `build_status`, gas estimate, gas-price/chain-id fetch and transaction send is scoped to one iteration. Without `--once`, a failed iteration is logged as `{"event":"iteration_error","consecutive_failures":N,"retry_in_seconds":S,"error":"..."}` and retried after bounded exponential backoff (`poll_seconds * 2^(N-1)`, capped by `--max-backoff-seconds`, default 300s); the failure counter resets after a successful cycle. With `--once`, the first error is returned and the process exits non-zero.
- Transaction receipts are awaited with a hard timeout (`--receipt-timeout-seconds`, env `TIDESEAL_RECEIPT_TIMEOUT_SECS`, default 120s). A timeout returns an error naming the transaction hash instead of waiting forever; the transaction may still be mined, so `run` re-reads chain state on the next cycle (a later cycle resends only if state still shows work to do).
- The keeper has no privileges. Any address can run it; a leaked keeper key only wastes that key's gas.

### Example: Bootstrap config (FDV $50k at BNB $458, TSEA = token0)

```json
{
  "tick_lower": -160350,
  "tick_upper": -75150,
  "expected_tick": -160350,
  "sqrt_price_x96": "26127488260606905400530315",
  "strike_per_token_wei": "108751725172",
  "effective_fdv_start_usd": 49808.29,
  "effective_fdv_end_usd": 249635084.13
}
```

For TSEA = token1 the same inputs produce `tick_lower = 75150`, `tick_upper = 160350`, `expected_tick = 160350`, `sqrt_price_x96 = 240248954387660391812425877369667`; the strike and effective FDVs are identical. Both orientations round FDV **down** (≤ target) and derive the strike from the effective launch tick, not the raw target price. The deployment snapshot at 31 Dec 2026 uses the v1.4 allocation: 97% LP (970M), 1% Redeem (10M), 2% Commitment (20M).

### Tide Report static

```bash
# Reads on-chain state and writes JSON (no key needed)
cargo run -p tideseal-report -- --rpc-url https://bsc-rpc.publicnode.com --engine 0xENGINE --out tide-report.json

# Static dashboard: copy site/index.html + tide-report.json into a Cloudflare Pages / GitHub Pages folder
```

The site folder is `crates/tideseal-report/site/` (`index.html` + `data.example.json`). Rename/copy the generated JSON to `data.json` next to `index.html`. The example file is illustrative only; the running site must never claim audited/deployed status unless true.

## Other crates (next)

- Future: ZK/PQC off-chain provers (SP1/RISC Zero, SLH-DSA signer) for the PQ roadmap only — no PQ claims for the token.

## License

MIT — see `LICENSE`. The TickMath port in `tideseal-core` (algorithm and constants) originates from Uniswap v3-core, which is GPL-2.0-or-later; keep that attribution/notice when redistributing the port, or replace it with an independently licensed implementation. Legal characterization of the Rust port is noted as open in the HQ spec-to-code review (D-09).
