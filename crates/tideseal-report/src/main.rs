//! `tideseal-report` — read-only Tide Report JSON generator.
//!
//! Reads on-chain state for a deployed TIDESEAL system and writes a static JSON file that can be
//! served by Cloudflare Pages / GitHub Pages / committed to a `data.json` file. No private keys.

use alloy::{
    eips::BlockNumberOrTag,
    network::TransactionBuilder,
    primitives::{Address, I256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::TransactionRequest,
    sol,
    sol_types::SolCall,
};
use anyhow::{anyhow, Context, Result};
use clap::Parser;
use serde::Serialize;

sol! {
    // Outputs widened to uint256/int256 for decoding; selector only depends on the inputs.
    function slot0() external view returns (uint256 sqrtPriceX96, int256 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, uint32 feeProtocol, bool unlocked);
    function totalSupply() external view returns (uint256);
    function balanceOf(address owner) external view returns (uint256);
    function pool() external view returns (address);
    function WBNB() external view returns (address);
    function TSEA() external view returns (address);
    function founderPool() external view returns (address);
    function startTime() external view returns (uint256);
    function epochDuration() external view returns (uint256);
    function maxSettleDelay() external view returns (uint256);
    function lastFinalizedEpoch() external view returns (uint256);
    function lastTwapSet() external view returns (bool);
    function lastTseaTick() external view returns (int256);
    function redeemRemaining() external view returns (uint256);
    function commitmentUnvested() external view returns (uint256);
    function lastVestMonth() external view returns (uint256);
    function founderLock() external view returns (address);
    function redeemTotal() external view returns (uint256);
    function redeemReleased() external view returns (uint256);
    function commitmentVested() external view returns (uint256);
    function commitmentClaimed() external view returns (uint256);
}

#[derive(Parser, Debug)]
#[command(
    name = "tideseal-report",
    version,
    about = "Read-only Tide Report JSON generator"
)]
struct Cli {
    #[arg(
        long,
        env = "TIDESEAL_RPC_URL",
        default_value = "https://bsc-rpc.publicnode.com"
    )]
    rpc_url: String,
    #[arg(long, env = "TIDESEAL_ENGINE")]
    engine: Address,
    #[arg(long, env = "TIDESEAL_REPORT_OUT", default_value = "tide-report.json")]
    out: String,
}

#[derive(Serialize)]
struct SupplyReport {
    total_supply_wei: String,
    total_supply_tokens: String,
    burned_wei: String,
}

#[derive(Serialize)]
struct EngineReport {
    address: String,
    reservoir_wbnb_wei: String,
    start_time: u64,
    epoch_duration: u64,
    last_finalized_epoch: u64,
    last_twap_set: bool,
    last_tsea_tick: i64,
    status: String,
}

#[derive(Serialize)]
struct FounderReport {
    founder_pool: String,
    founder_lock: String,
    redeem_remaining_wei: String,
    commitment_unvested_wei: String,
    last_vest_month: u64,
    redeem_total_wei: String,
    redeem_released_wei: String,
    commitment_vested_wei: String,
    commitment_claimed_wei: String,
    founder_pool_tsea_wei: String,
}

#[derive(Serialize)]
struct PoolReport {
    address: String,
    tick: i64,
    observation_index: u16,
    observation_cardinality: u16,
    observation_cardinality_next: u16,
}

#[derive(Serialize)]
struct TideReport {
    schema_version: u32,
    chain_id: u64,
    block_number: u64,
    block_timestamp: u64,
    engine: EngineReport,
    supply: SupplyReport,
    founder: FounderReport,
    pool: PoolReport,
    disclaimer: String,
}

fn u256_str(v: U256) -> String {
    v.to_string()
}

fn u64_of(v: U256) -> Result<u64> {
    v.try_into()
        .map_err(|_| anyhow!("uint256 does not fit u64"))
}

fn i64_of(v: I256) -> Result<i64> {
    v.to_string()
        .parse::<i64>()
        .map_err(|_| anyhow!("int256 does not fit i64"))
}

async fn call<P: Provider>(provider: &P, to: Address, data: Vec<u8>) -> Result<Vec<u8>> {
    let tx = TransactionRequest::default().with_to(to).with_input(data);
    let out = provider
        .call(tx)
        .await
        .with_context(|| format!("eth_call {to} failed"))?;
    Ok(out.to_vec())
}

macro_rules! read {
    ($p:expr, $to:expr, $call:ident) => {{
        let raw = call($p, $to, $call {}.abi_encode()).await?;
        $call::abi_decode_returns(&raw).with_context(|| format!("decode {}", stringify!($call)))?
    }};
}

async fn balance_of<P: Provider>(provider: &P, token: Address, owner: Address) -> Result<U256> {
    let raw = call(provider, token, balanceOfCall { owner }.abi_encode()).await?;
    Ok(balanceOfCall::abi_decode_returns(&raw).context("decode balanceOf")?)
}

fn tokens(wei: U256) -> String {
    // 18-decimal fixed format without floating point.
    let s = wei.to_string();
    let (i, f) = if s.len() > 18 {
        (&s[..s.len() - 18], &s[s.len() - 18..])
    } else {
        ("0", &s[..])
    };
    let frac = if s.len() > 18 {
        f.trim_end_matches('0').to_string()
    } else {
        let padded = format!("{}{}", "0".repeat(18 - s.len()), s);
        padded.trim_end_matches('0').to_string()
    };
    if frac.is_empty() {
        i.to_string()
    } else {
        format!("{i}.{frac}")
    }
}

fn epoch_status(
    now: u64,
    start: u64,
    duration: u64,
    max_delay: u64,
    last_finalized: u64,
) -> &'static str {
    if duration == 0 {
        return "unknown";
    }
    if now < start.saturating_add(duration) {
        return "too_early";
    }
    let k = now.saturating_sub(start) / duration;
    if k <= last_finalized {
        return "nothing_to_settle";
    }
    let boundary = start.saturating_add(k.saturating_mul(duration));
    if now.saturating_sub(boundary) > max_delay {
        return "expired_or_window_closed";
    }
    "window_open"
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let provider =
        ProviderBuilder::new().connect_http(cli.rpc_url.parse().context("invalid RPC URL")?);
    let chain_id = provider.get_chain_id().await.context("get_chain_id")?;
    let block = provider
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .context("get_block_by_number")?
        .ok_or_else(|| anyhow!("latest block not found"))?;
    let now = block.header.timestamp;

    let engine = cli.engine;
    let tsea: Address = read!(&provider, engine, TSEACall);
    let wbnb: Address = read!(&provider, engine, WBNBCall);
    let pool: Address = read!(&provider, engine, poolCall);
    let founder_pool: Address = read!(&provider, engine, founderPoolCall);
    let founder_lock: Address = read!(&provider, founder_pool, founderLockCall);

    let supply = read!(&provider, tsea, totalSupplyCall);
    let burned = U256::from(1_000_000_000u64) * U256::from(10u64).pow(U256::from(18)) - supply;
    let reservoir = balance_of(&provider, wbnb, engine).await?;
    let start_time = u64_of(read!(&provider, engine, startTimeCall))?;
    let epoch_duration = u64_of(read!(&provider, engine, epochDurationCall))?;
    let max_delay = u64_of(read!(&provider, engine, maxSettleDelayCall))?;
    let last_finalized = u64_of(read!(&provider, engine, lastFinalizedEpochCall))?;
    let status =
        epoch_status(now, start_time, epoch_duration, max_delay, last_finalized).to_string();

    let pool_tsea = balance_of(&provider, tsea, founder_pool).await?;
    let slot = read!(&provider, pool, slot0Call);

    let report = TideReport {
        schema_version: 1,
        chain_id,
        block_number: block.header.number,
        block_timestamp: now,
        engine: EngineReport {
            address: engine.to_string(),
            reservoir_wbnb_wei: u256_str(reservoir),
            start_time,
            epoch_duration,
            last_finalized_epoch: last_finalized,
            last_twap_set: read!(&provider, engine, lastTwapSetCall),
            last_tsea_tick: i64_of(read!(&provider, engine, lastTseaTickCall))?,
            status,
        },
        supply: SupplyReport {
            total_supply_tokens: tokens(supply),
            total_supply_wei: u256_str(supply),
            burned_wei: u256_str(burned),
        },
        founder: FounderReport {
            founder_pool: founder_pool.to_string(),
            founder_lock: founder_lock.to_string(),
            redeem_remaining_wei: u256_str(read!(&provider, founder_pool, redeemRemainingCall)),
            commitment_unvested_wei: u256_str(read!(&provider, founder_pool, commitmentUnvestedCall)),
            last_vest_month: u64_of(read!(&provider, founder_pool, lastVestMonthCall))?,
            redeem_total_wei: u256_str(read!(&provider, founder_lock, redeemTotalCall)),
            redeem_released_wei: u256_str(read!(&provider, founder_lock, redeemReleasedCall)),
            commitment_vested_wei: u256_str(read!(&provider, founder_lock, commitmentVestedCall)),
            commitment_claimed_wei: u256_str(read!(&provider, founder_lock, commitmentClaimedCall)),
            founder_pool_tsea_wei: u256_str(pool_tsea),
        },
        pool: PoolReport {
            address: pool.to_string(),
            tick: i64_of(slot.tick)?,
            observation_index: slot.observationIndex,
            observation_cardinality: slot.observationCardinality,
            observation_cardinality_next: slot.observationCardinalityNext,
        },
        disclaimer: "TSEA is a meme coin with no intrinsic value. No promise of price, listing, or return. Verify the audit report and deployment record before interacting. Not financial advice.".into(),
    };

    let json = serde_json::to_string_pretty(&report)?;
    std::fs::write(&cli.out, &json).with_context(|| format!("writing {}", cli.out))?;
    println!("{json}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_formatting() {
        assert_eq!(
            tokens(U256::from(1_000_000_000u64) * U256::from(10u64).pow(U256::from(18))),
            "1000000000"
        );
        assert_eq!(
            tokens(U256::from(1500u64) * U256::from(10u64).pow(U256::from(15))),
            "1.5"
        );
        assert_eq!(tokens(U256::from(1u64)), "0.000000000000000001");
    }

    #[test]
    fn epoch_phase_basics() {
        assert_eq!(epoch_status(100, 100, 10, 3, 0), "too_early");
        assert_eq!(epoch_status(112, 100, 10, 3, 0), "window_open");
        assert_eq!(epoch_status(114, 100, 10, 3, 0), "expired_or_window_closed");
        assert_eq!(epoch_status(112, 100, 10, 3, 1), "nothing_to_settle");
    }
}
