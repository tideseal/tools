# TIDESEAL Tools (Rust)

Off-chain tooling for **TIDESEAL ($TSEA)**. The on-chain contracts are Solidity on BNB Chain (EVM); this workspace holds Rust code for deterministic math and (next) chain automation.

> Status: early. Not audited, not deployed. Nothing here is financial advice.

## Why Rust here

BNB Chain smart contracts must be EVM bytecode (Solidity/Vyper); Rust does not compile to the BSC EVM. Rust is used for the off-chain parts where it fits: deterministic configuration/math, keeper bots, oracle setup, reporting, and (later) ZK/PQC provers.

## Crates

| Crate | What it does |
|---|---|
| `tideseal-core` | Pure-Rust math mirroring the contracts: TickMath port (`sqrt(1.0001^tick)*2^96`), Bootstrap config generator (ticks + sqrtPriceX96 + strike from FDV targets and a BNB/USD snapshot), founder pool schedule math (month index, redeem quota/cost, vesting numerator), and BP1 pro-rata burn math. |
| `tideseal-cli` | `tideseal` command-line front end: `bootstrap-config`, `schedule`, `bp1`. Outputs JSON or human-readable text. |

## Usage

```bash
cargo test --workspace
cargo run -p tideseal-cli -- bootstrap-config --fdv-start-usd 500000 --fdv-end-usd 250000000 --bnb-usd 458 --token-position token0
cargo run -p tideseal-cli -- schedule --launch 1000000 --now 1000000 --redeem-remaining 30000000
cargo run -p tideseal-cli -- bp1 --supply 1000000000 --pool 48000000 --redeem-remaining 30000000 --commitment-unvested 18000000 --engine-burned 5000000
```

### Example: Bootstrap config (BNB $458, TSEA = token0)

```json
{
  "tick_lower": -137300,
  "tick_upper": -75150,
  "expected_tick": -137300,
  "sqrt_price_x96": "82717428958085900124796475",
  "strike_per_token_wei": "1091703056768"
}
```

For TSEA = token1 the same inputs produce `tick_lower = 75100`, `tick_upper = 137250`, `expected_tick = 137250`.

## Planned Rust crates (next)

- `tideseal-keeper` — RPC automation with `alloy`: watch the epoch boundary, call `settleEpoch()` (keeper), grow `observationCardinalityNext` in safe chunks, and emit Tide Report JSON.
- `tideseal-report` — indexer/reporter for the static dashboard (Cloudflare Pages).
- Future: ZK/PQC off-chain provers (SP1/RISC Zero, SLH-DSA signer) for the PQ roadmap only — no PQ claims for the token.

## License

MIT — see `LICENSE`. Ported TickMath constants originate from Uniswap v3-core (GPL-2.0-or-later); see `crates/tideseal-core/src/lib.rs`.
