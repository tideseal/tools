<p align="center">
  <img src="assets/banner.png" alt="TIDESEAL — $TSEA on BNB Chain" width="100%">
</p>

# TIDESEAL Tools (Rust)

<p>
  <a href="https://github.com/tideseal/tools/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/tideseal/tools/ci.yml?branch=main&label=CI"></a>
  <img alt="status" src="https://img.shields.io/badge/status-pre--launch%20%C2%B7%20Gate%200-orange">
  <img alt="audit" src="https://img.shields.io/badge/independent%20audit-not%20yet%20done-red">
</p>

Off-chain tooling for **TIDESEAL ($TSEA)**. The on-chain contracts are Solidity on BNB Chain (EVM); this workspace holds Rust code for deterministic math, chain automation, and Tide Report generation.

> **Status: Gate 0 — pre-launch, pre-audit, not deployed; no TSEA token exists on mainnet yet.** Nothing here is financial advice. License: `tideseal-core` is GPL-2.0-or-later (TickMath port); other crates are MIT unless noted — see [License](#license).

## Workspace architecture

```mermaid
flowchart LR
    A[tideseal-core<br/>pure math + config + schedule + BP1<br/>GPL-2.0-or-later] --> B[tideseal-cli<br/>bootstrap-config / schedule / bp1]
    A --> C[tideseal-keeper<br/>oracle growth + settle + status]
    A --> D[tideseal-report<br/>Tide Report JSON]
    C -->|public BSC RPC / read-only| P[Pancake v3 pool + TIDESEAL contracts]
    C -->|TIDESEAL_KEEPER_KEY env only| P
    D -->|read-only JSON| S[Static Tide Report site]
```

Design rules: deterministic BigInt/wei math, no private key in flags/files/logs (keeper reads `TIDESEAL_KEEPER_KEY` from env), read-only paths need no key, JSON output for machines, and deliberate mirroring of Solidity rounding/branches (see tests and kernel comments). Keeper mirrors the on-chain TWAP clamp (`tickLower`/`tickUpper`), breaker ordering, and quote high-ratio branch; it is liveness tooling only — anyone can call the contracts directly.

## Why Rust here

BNB Chain smart contracts must be EVM bytecode (Solidity/Vyper); Rust does not compile to the BSC EVM. Rust is used for the off-chain parts where it fits: deterministic configuration/math, keeper bots, oracle setup, reporting, and (later) ZK/PQC provers.

## Crates

| Crate | What it does |
|---|---|
| `tideseal-core` | Pure-Rust math mirroring the contracts: TickMath port (`sqrt(1.0001^tick)*2^96`), Bootstrap config generator (ticks + sqrtPriceX96 + strike from FDV targets and a BNB/USD snapshot), S5-flex founder pool schedule math (month index, cumulative Redeem eligibility/window/expiry, per-exercise tranche vesting, Commitment 37..96 tranches, redeem cost), BP1 pro-rata burn math, and BurnEngine mean-tick + quote math. Licensed GPL-2.0-or-later (see License). |
| `tideseal-cli` | `tideseal` command-line front end: `bootstrap-config`, `schedule`, `bp1`. Outputs JSON. |
| `tideseal-keeper` | Permissionless `alloy` keeper for `BurnEngine.settleEpoch()` and chunked Pancake v3 oracle growth, plus a read-only Tide Report (`status`). |
| `tideseal-report` | Read-only `alloy` Tide Report JSON generator for a deployed system; outputs `tide-report.json` for a static Cloudflare Pages site (`crates/tideseal-report/site/`). |

Tests: 17 in `tideseal-core`, 11 in `tideseal-cli`, 15 in `tideseal-keeper`, and 2 in `tideseal-report` (`cargo test --workspace`, 45 total).

Founder schedule (tokenomics **v1.5 final, S5-flex**, mirrors `FounderPool` and `FounderLock`): the founder pool is 4% of the 1,000,000,000 supply = 40,000,000 TSEA, split **0.5% Redeem (5,000,000 TSEA)** and **3.5% Commitment (35,000,000 TSEA)**; LP is 96% (960,000,000 TSEA). Months are `floor((now - launch) / 30 days)` capped at 120.

- **Redeem exercise window**: months 13..=60 inclusive (m60 is the final exercise month; m<=12 before the cliff, m>=61 closed). Cumulative eligibility is `0` for `m <= 12`, `floor(5,000,000e18 * (m - 12) / 48)` for `m = 13..59`, and `5,000,000e18` for `m >= 60`. There is no per-month expiry: unused eligibility carries forward, cumulative exercised can never exceed eligibility, and `remaining = 5,000,000 - exercised - BP1/expiry burns`. Executable allowance is `min(eligibility - exercised, remaining)` while the window is open.
- **Expiry**: from month 61 onward all remaining unexercised Redeem is burnable (if never exercised, the full 5,000,000 burns after m60). Commitment is unaffected.
- **Redeem per-tranche vesting**: each exercise at month `e` records a tranche. With `k = m - e`, `V(k) = 0` for `k <= 12`, `k - 12` for `k = 13..59`, `48` for `k >= 60`, and entitlement is `sum floor(tranche_amount * V(k) / 48)`. First non-zero value is 13 months after exercise and full vesting is 60 months after exercise (m13 exercise: first claim m26, full m73; m60 exercise: first claim m73, full m120). Same-month exercises merge into one tranche (amounts summed) before the floor division.
- **Commitment (S5)**: 36-month cliff with no vested value before month 37, then 60 monthly tranches at months 37..=96; each month `m` vests `floor(remaining / (97 - m))` and the m96 tranche takes all remaining, so Commitment is fully vested at m96. Claimable/transferable from month 37 (claimable is vested minus claimed).
- **Strike/cost/BP1 unchanged**: 108,751,725,172 wei per whole TSEA at the example tick, **0.54375862586 BNB for the 5,000,000 TSEA Redeem bucket**, and `x = pool * engineBurned / (supplyBefore - pool)` split pro-rata.

`tideseal-cli schedule` exposes the S5-flex schedule. Inputs: `--launch`, `--now`, `--redeem-bucket` (default `5000000`), `--redeem-exercised` (cumulative, default `0`), `--redeem-burned` (BP1/expiry burns already applied, default `0`), `--redeem-released` (default `0`), repeatable `--redeem-tranche MONTH:AMOUNT` (e.g. `--redeem-tranche 13:96000 --redeem-tranche 60:1000000`), or the summary flag `--redeem-exercise-month MONTH` that treats all cumulative exercised as one tranche (mutually exclusive with `--redeem-tranche`), `--commitment-bucket` (default `35000000`), `--commitment-claimed` (default `0`) and optional `--strike-per-token-wei`.

- Output JSON includes `month`, `redeem_eligibility_*`, `redeem_remaining_*`, `redeem_exercise_window` (`before_cliff`, `open`, `closed`), `redeem_exercise_open`/`redeem_exercise_closed`, `redeem_exercise_allowance_*` and its cost, `redeem_expiry_burnable_*`, per-tranche `redeem_tranches[]` (`exercise_month`, `amount_*`, `months_since_exercise`, `vest_numerator_over_48`, `vested_*`, `fully_vested`), `redeem_entitlement_*`, `redeem_claimable_*`, `commitment_vested_*`, `commitment_claimable_*`, `commitment_transferable`, `commitment_claim_start_month` (37) and `commitment_full_month` (96). `*_tokens` fields are human TSEA; `*_wei` fields are raw wei.
- Tranche amounts must sum to `--redeem-exercised`; a positive `--redeem-exercised` without either `--redeem-tranche` or `--redeem-exercise-month` is rejected. Tranche months must be 13..=60, cannot be later than the queried month, and cumulative tranches through any exercise month cannot exceed that month's cumulative eligibility (for example, more than 104,166.666... TSEA at m13 is rejected). `exercised + burned` cannot exceed the bucket.
- The pre-S5-flex v1.4 `--redeem-remaining`, `--redeem-total`, `--commitment-vested`, `--month-cap`, `--month-cap-month` and `--exercised-in-month` flags were removed in v1.5: S5-flex replaces the monthly cap snapshot with cumulative eligibility and computes Commitment vesting from the bucket and month. Use git history for the old v1.4 CLI.
- `bp1` with an empty pool (`--pool 0`) still reports post-burn supply `supply - engine_burned` even though FounderPool's own burn `x` is zero, matching on-chain `FounderPool.onProtocolBurn` early return after `BurnEngine` has already burned.

## Usage

```bash
cargo test --workspace
cargo run -p tideseal-cli -- bootstrap-config --fdv-start-usd 50000 --fdv-end-usd 10000000000 --bnb-usd 458 --token-position token0
cargo run -p tideseal-cli -- schedule --launch 1000000 --now 1000000
# m13 (now = launch + 13 * 30 days = 34696000): window open, eligibility 104,166.666... TSEA, Commitment still locked
cargo run -p tideseal-cli -- schedule --launch 1000000 --now 34696000 --strike-per-token-wei 108751725172
# m73 (now = 190216000) with 96,000 exercised at m13 and 1,000,000 at m60: entitlement 96,000 + 20,833.333... TSEA
cargo run -p tideseal-cli -- schedule --launch 1000000 --now 190216000 --redeem-exercised 1096000 --redeem-tranche 13:96000 --redeem-tranche 60:1000000 --redeem-released 100000
cargo run -p tideseal-cli -- bp1 --supply 1000000000 --pool 40000000 --redeem-remaining 5000000 --commitment-unvested 35000000 --engine-burned 5000000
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
- The keeper mirrors `BurnEngine._clampTick`: it reads `tickLower()`/`tickUpper()` from the engine and clamps the raw TWAP mean tick (`twap.raw_mean_tick`) to `[tickLower, tickUpper]` before normalizing `tsea_tick`, evaluating the breaker, quoting TSEA output (`tide_engine_quote`), and reporting `twap.mean_tick`/`twap.tsea_tick`/`params.tick_lower`/`params.tick_upper`. A clamped breaker skip still takes precedence over `below_min_spend`, so it remains an actionable settle (`Attempt { breaker_skip: true }`, reason `circuit_breaker_skip`).
- Known limitation (founder-accepted, not fixed in v1.5): a spot push above TWAP can still make exact-output `settleEpoch()` fail closed during the grace window; the epoch then expires without spending and the WBNB reservoir is kept for a later epoch.
- `run` is resilient to transient RPC problems: every `build_status`, gas estimate, gas-price/chain-id fetch and transaction send is scoped to one iteration. Without `--once`, a failed iteration is logged as `{"event":"iteration_error","consecutive_failures":N,"retry_in_seconds":S,"error":"..."}` and retried after bounded exponential backoff (`poll_seconds * 2^(N-1)`, capped by `--max-backoff-seconds`, default 300s); the failure counter resets after a successful cycle. With `--once`, the first error is returned and the process exits non-zero.
- Transaction receipts are awaited with a hard timeout (`--receipt-timeout-seconds`, env `TIDESEAL_RECEIPT_TIMEOUT_SECS`, default 120s). A timeout returns an error naming the transaction hash instead of waiting forever; the transaction may still be mined, so `run` re-reads chain state on the next cycle (a later cycle resends only if state still shows work to do).
- The keeper has no privileges. Any address can run it; a leaked keeper key only wastes that key's gas.

### Example: Bootstrap config (FDV $50k–$10B at BNB $458, TSEA = token0)

```json
{
  "tick_lower": -160350,
  "tick_upper": -38250,
  "expected_tick": -160350,
  "sqrt_price_x96": "26127488260606905400530315",
  "strike_per_token_wei": "108751725172",
  "effective_fdv_start_usd": 49808.29,
  "effective_fdv_end_usd": 9994754659.88
}
```

For TSEA = token1 the same inputs produce `tick_lower = 38250`, `tick_upper = 160350`, `expected_tick = 160350`, `sqrt_price_x96 = 240248954387660391812425877369667`; the strike and effective FDVs are identical. Both orientations round FDV **down** (≤ target) and derive the strike from the effective launch tick, not the raw target price. The active v1.5 LP range targets FDV $50k–$10B (token0 `-160350..-38250`, token1 `38250..160350`); launch tick/sqrt/strike and launch FDV $49,808.29 are unchanged, the effective upper FDV is ≈ $9.99475B, and max WBNB at the top is ≈ 46,767 WBNB (≈ $21.42M at BNB $458). The deployment allocation at 31 Dec 2026 keeps the 4% founder pool under S5-flex: 96% LP (960M), 0.5% Redeem (5M), 3.5% Commitment (35M).

### Tide Report static

```bash
# Reads on-chain state and writes JSON (no key needed)
cargo run -p tideseal-report -- --rpc-url https://bsc-rpc.publicnode.com --engine 0xENGINE --out tide-report.json

# Static dashboard: copy site/index.html + tide-report.json into a Cloudflare Pages / GitHub Pages folder
```

The site folder is `crates/tideseal-report/site/` (`index.html` + `data.example.json`). Rename/copy the generated JSON to `data.json` next to `index.html`. The example file is illustrative only; the running site must never claim audited/deployed status unless true.

## How to review / contribute

This workspace is pre-launch tooling. It is not independently audited, and nothing here is deployed.

- Contributors: read [CONTRIBUTING.md](CONTRIBUTING.md) for the toolchain, `cargo fmt` / Clippy / test commands, style, and pull-request conventions. CI runs those checks on every pull request.
- Security reports: do not open a public issue. Use GitHub private vulnerability reporting on this repository and follow [SECURITY.md](SECURITY.md).
- Auditors and reviewers of the **Solidity contracts** should use the public review call at https://github.com/tideseal/contracts/issues/9. That review is voluntary community feedback, not an independent audit.

## Other crates (next)

- Future: ZK/PQC off-chain provers (SP1/RISC Zero, SLH-DSA signer) for the PQ roadmap only — no PQ claims for the token.

## License

Workspace default is **MIT** — see root `LICENSE`. Exception: `crates/tideseal-core` is **GPL-2.0-or-later** (`crates/tideseal-core/Cargo.toml`, `crates/tideseal-core/LICENSE`, SPDX header in `src/lib.rs`) because its `tick_to_sqrt_x96` is a Rust port of Uniswap v3-core `TickMath` (GPL-2.0-or-later). This resolves D-09 with the founder-approved option 3A (license the crate GPL-2.0-or-later, keep the workspace MIT default for the other crates, and keep attribution explicit).

Redistribution notes (not legal advice):

- Source redistribution of `tideseal-core` must keep GPL-2.0-or-later, the Uniswap v3-core attribution and corresponding source, and must not add restrictions on GPL rights.
- Binaries that statically link `tideseal-core` — the `tideseal` CLI and `tideseal-keeper` — are combined works: distributing those binaries triggers GPL-2.0-or-later obligations for the combined binary (corresponding source and license notices for the GPL-covered parts), even though those crates' own source is listed as MIT.
- Internal/private use or deployment without distribution does not trigger GPL distribution duties.
- If GPL-2.0-or-later is not acceptable for a planned redistribution, replace the TickMath port with an independently licensed implementation and re-evaluate the crate license.

See `crates/tideseal-core/README.md` for the full notice.
