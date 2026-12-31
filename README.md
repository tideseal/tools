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

Tests: 10 in `tideseal-core`, 2 in `tideseal-keeper`, and 2 in `tideseal-report` (`cargo test --workspace`).

Known gap (31 Dec 2026): the founder-schedule helpers in `tideseal-core` (`redeem_unlock_numerator`, `redeem_entitlement`, `commitment_claimable`) and the `tideseal-cli schedule` output still encode the pre-v1.4 locks: 48-month Redeem vesting after the 12-month cliff (fully vested at month 60) and a month-24 Commitment claim. Spec v1.4 E1 and the contracts use 60-month vesting (fully vested at month 72) and a month-36 Commitment claim, and the CLI `--redeem-remaining` default is still 30,000,000 instead of 10,000,000. Ticks, Bootstrap parameters, BP1, and BurnEngine quote math match the v1.4 contracts. The schedule helpers need a code fix before the audit freeze.

## Usage

```bash
cargo test --workspace
cargo run -p tideseal-cli -- bootstrap-config --fdv-start-usd 50000 --fdv-end-usd 250000000 --bnb-usd 458 --token-position token0
cargo run -p tideseal-cli -- schedule --launch 1000000 --now 1000000 --redeem-remaining 10000000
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

# Environment defaults: TIDESEAL_RPC_URL, TIDESEAL_ENGINE, TIDESEAL_POOL, TIDESEAL_ORACLE_TARGET
```

Keeper notes:
- `increaseObservationCardinalityNext` in PancakeSwap v3 writes every new observation slot upfront. Growing to 16,000 cannot fit in one BNB Chain transaction, so the keeper calls it in chunks and auto-shrinks a chunk when `estimate_gas` exceeds `--max-gas` (default 20M).
- `settleEpoch()` is only sent inside the 30-minute window and only when the WBNB reservoir clears `minSpend`; `status`/`settle --dry-run` simulate the call first and report `oracle_not_ready` instead of sending a reverting transaction.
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
