//! `tideseal-keeper` — permissionless automation for TIDESEAL ($TSEA).
//!
//! Two jobs, no privileges:
//! 1. Grow PancakeSwap v3 oracle cardinality in gas-bounded chunks
//!    (`increaseObservationCardinalityNext` writes every slot upfront).
//! 2. Simulate and call `BurnEngine.settleEpoch()` inside the 30-minute settlement window.
//!
//! The keeper key is read only from `TIDESEAL_KEEPER_KEY`. Commands with `--dry-run` never
//! need a key and never send a transaction.

use std::time::Duration;

use alloy::{
    eips::BlockNumberOrTag,
    network::TransactionBuilder,
    primitives::{Address, I256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
    sol,
    sol_types::SolCall,
};
use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;
use tideseal_core::{mean_tick, tide_engine_quote, BPS, POOL_FEE_BPS};

sol! {
    function slot0() external view returns (
        uint256 sqrtPriceX96,
        int256 tick,
        uint16 observationIndex,
        uint16 observationCardinality,
        uint16 observationCardinalityNext,
        uint32 feeProtocol,
        bool unlocked
    );
    function increaseObservationCardinalityNext(uint16 observationCardinalityNext) external;
    function observe(uint32[] calldata secondsAgos) external view returns (
        int256[] memory tickCumulatives,
        uint256[] memory secondsPerLiquidityCumulativeX128s
    );
    function startTime() external view returns (uint256);
    function epochDuration() external view returns (uint256);
    function twapWindow() external view returns (uint256);
    function maxSettleDelay() external view returns (uint256);
    function minSpend() external view returns (uint256);
    function spendBps() external view returns (uint256);
    function maxSpendPerEpoch() external view returns (uint256);
    function maxBuyPerEpoch() external view returns (uint256);
    function maxSlippageBps() external view returns (uint256);
    function maxTwapRiseTicks() external view returns (int256);
    function tickLower() external view returns (int256);
    function tickUpper() external view returns (int256);
    function tokenIsToken0() external view returns (bool);
    function lastFinalizedEpoch() external view returns (uint256);
    function lastTwapSet() external view returns (bool);
    function lastTseaTick() external view returns (int256);
    function pool() external view returns (address);
    function WBNB() external view returns (address);
    function balanceOf(address owner) external view returns (uint256);
    function settleEpoch() external;
}

const KEY_ENV: &str = "TIDESEAL_KEEPER_KEY";
const DEFAULT_RPC: &str = "https://bsc-rpc.publicnode.com";

#[derive(Parser, Debug)]
#[command(
    name = "tideseal-keeper",
    version,
    about = "Permissionless keeper for TIDESEAL BurnEngine and Pancake v3 oracle growth"
)]
struct Cli {
    /// BNB Chain RPC endpoint (read-only or with archive history for TWAP).
    #[arg(long, env = "TIDESEAL_RPC_URL", global = true, default_value = DEFAULT_RPC)]
    rpc_url: String,
    /// BurnEngine address.
    #[arg(long, env = "TIDESEAL_ENGINE", global = true)]
    engine: Option<Address>,
    /// Pool address (only needed for `grow-oracle` when --engine is omitted).
    #[arg(long, env = "TIDESEAL_POOL", global = true)]
    pool: Option<Address>,
    /// Maximum seconds to wait for a transaction receipt before the action fails with a timeout
    /// error. A timed-out transaction may still be mined; `run` re-reads chain state next cycle.
    #[arg(
        long,
        env = "TIDESEAL_RECEIPT_TIMEOUT_SECS",
        global = true,
        default_value_t = 120
    )]
    receipt_timeout_seconds: u64,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Print a Tide Report JSON for the engine and pool.
    Status {
        #[arg(long, env = "TIDESEAL_ORACLE_TARGET", default_value_t = 16_000)]
        target_cardinality: u16,
    },
    /// Grow observationCardinalityNext to the target in chunks. Never requires a key with --dry-run.
    GrowOracle {
        #[arg(long, env = "TIDESEAL_ORACLE_TARGET", default_value_t = 16_000)]
        target_cardinality: u16,
        #[arg(long, default_value_t = 500)]
        chunk: u16,
        /// Maximum gas limit accepted for one transaction.
        #[arg(long, default_value_t = 20_000_000)]
        max_gas: u64,
        #[arg(long, default_value_t = 64)]
        max_chunks: u32,
        #[arg(long)]
        dry_run: bool,
    },
    /// Simulate and call settleEpoch() if the current epoch is inside its settlement window.
    Settle {
        #[arg(long)]
        dry_run: bool,
    },
    /// Run settlement and oracle growth in a polling loop.
    Run {
        #[arg(long, env = "TIDESEAL_ORACLE_TARGET", default_value_t = 16_000)]
        target_cardinality: u16,
        #[arg(long, default_value_t = 500)]
        chunk: u16,
        #[arg(long, default_value_t = 20_000_000)]
        max_gas: u64,
        #[arg(long, default_value_t = 10)]
        poll_seconds: u64,
        /// Upper bound in seconds for the exponential retry backoff after a failed iteration.
        #[arg(long, default_value_t = 300)]
        max_backoff_seconds: u64,
        /// Run one cycle and exit.
        #[arg(long)]
        once: bool,
        /// Do not grow oracle cardinality in this loop.
        #[arg(long)]
        no_oracle: bool,
    },
}

#[derive(Debug, Clone)]
struct PoolState {
    sqrt_price_x96: String,
    tick: i64,
    observation_index: u16,
    observation_cardinality: u16,
    observation_cardinality_next: u16,
}

#[derive(Debug, Clone)]
struct EngineSnapshot {
    pool: Address,
    wbnb: Address,
    start_time: u64,
    epoch_duration: u64,
    twap_window: u64,
    max_settle_delay: u64,
    min_spend: u128,
    spend_bps: u64,
    max_spend_per_epoch: u128,
    max_buy_per_epoch: u128,
    max_slippage_bps: u64,
    max_twap_rise_ticks: i64,
    tick_lower: i64,
    tick_upper: i64,
    token_is_token0: bool,
    last_finalized_epoch: u64,
    last_twap_set: bool,
    last_tsea_tick: i64,
}

#[derive(Debug, Clone, Serialize)]
struct EngineParamsReport {
    start_time: u64,
    epoch_duration: u64,
    twap_window: u64,
    max_settle_delay: u64,
    min_spend_wei: String,
    spend_bps: u64,
    max_spend_per_epoch_wei: String,
    max_buy_per_epoch_wei: String,
    max_slippage_bps: u64,
    max_twap_rise_ticks: i64,
    tick_lower: i64,
    tick_upper: i64,
    token_is_token0: bool,
}

#[derive(Debug, Clone, Serialize)]
struct EngineStateReport {
    last_finalized_epoch: u64,
    last_twap_set: bool,
    last_tsea_tick: i64,
    reservoir_wbnb_wei: String,
}

#[derive(Debug, Clone, Serialize)]
struct EpochInfo {
    /// "too_early" | "nothing_to_settle" | "expired" | "window_open"
    phase: String,
    epoch: Option<u64>,
    boundary_timestamp: Option<u64>,
    delta_seconds: Option<u64>,
    settle_deadline_timestamp: Option<u64>,
    next_boundary_timestamp: Option<u64>,
    seconds_to_next_boundary: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct SpendReport {
    planned_spend_wei: String,
    spend_after_fee_wei: String,
    effective_in_wei: String,
    below_min_spend: bool,
    quote_tsea_out_wei: Option<String>,
    desired_tsea_out_wei: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct OracleReport {
    observation_index: u16,
    observation_cardinality: u16,
    observation_cardinality_next: u16,
    target_cardinality: u16,
    below_target: bool,
    sqrt_price_x96: String,
    tick: i64,
}

#[derive(Debug, Clone, Serialize)]
struct TwapReport {
    oracle_ready: bool,
    /// Arithmetic mean tick straight from `observe()` before LP-range clamping.
    raw_mean_tick: Option<i64>,
    /// TWAP mean tick after clamping to `[tickLower, tickUpper]` (the on-chain `meanTick`).
    mean_tick: Option<i64>,
    tsea_tick: Option<i64>,
    breaker_would_skip: Option<bool>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct StatusReport {
    chain_id: u64,
    block_number: u64,
    block_timestamp: u64,
    engine: String,
    pool: String,
    wbnb: String,
    params: EngineParamsReport,
    state: EngineStateReport,
    epoch: EpochInfo,
    spend: SpendReport,
    oracle: OracleReport,
    twap: TwapReport,
    recommended_action: String,
}

#[derive(Debug, Clone, Serialize)]
struct SettleOutcome {
    action: String,
    reason: Option<String>,
    tx_hash: Option<String>,
    block_number: Option<u64>,
    gas_used: Option<String>,
    gas_estimate: Option<u64>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct TxOutcome {
    tx_hash: String,
    block_number: Option<u64>,
    gas_used: u128,
    success: bool,
}

fn as_u64(v: U256) -> Result<u64> {
    v.try_into()
        .map_err(|_| anyhow!("uint256 does not fit u64"))
}

fn as_u128(v: U256) -> Result<u128> {
    v.try_into()
        .map_err(|_| anyhow!("uint256 does not fit u128"))
}

fn i256_to_i128(v: I256) -> Result<i128> {
    v.to_string()
        .parse::<i128>()
        .map_err(|_| anyhow!("int256 does not fit i128: {v}"))
}

fn i256_to_i64(v: I256) -> Result<i64> {
    v.to_string()
        .parse::<i64>()
        .map_err(|_| anyhow!("int256 does not fit i64: {v}"))
}

fn short_err(err: &anyhow::Error) -> String {
    let s = format!("{err:#}");
    if s.chars().count() > 220 {
        let cut: String = s.chars().take(220).collect();
        format!("{cut}...")
    } else {
        s
    }
}

async fn eth_call<P: Provider>(provider: &P, to: Address, data: Vec<u8>) -> Result<Vec<u8>> {
    let tx = TransactionRequest::default().with_to(to).with_input(data);
    let out = provider
        .call(tx)
        .await
        .with_context(|| format!("eth_call to {to} failed"))?;
    Ok(out.to_vec())
}

macro_rules! read_no_arg {
    ($provider:expr, $to:expr, $call:ident) => {{
        let raw = eth_call($provider, $to, $call {}.abi_encode()).await?;
        $call::abi_decode_returns(&raw)
            .with_context(|| format!("failed to decode {}", stringify!($call)))?
    }};
}

async fn read_slot0<P: Provider>(provider: &P, pool: Address) -> Result<PoolState> {
    let raw = eth_call(provider, pool, slot0Call {}.abi_encode()).await?;
    let r = slot0Call::abi_decode_returns(&raw).context("failed to decode slot0")?;
    Ok(PoolState {
        sqrt_price_x96: r.sqrtPriceX96.to_string(),
        tick: i256_to_i64(r.tick)?,
        observation_index: r.observationIndex,
        observation_cardinality: r.observationCardinality,
        observation_cardinality_next: r.observationCardinalityNext,
    })
}

async fn read_engine<P: Provider>(provider: &P, engine: Address) -> Result<EngineSnapshot> {
    let start_time = as_u64(read_no_arg!(provider, engine, startTimeCall))?;
    let epoch_duration = as_u64(read_no_arg!(provider, engine, epochDurationCall))?;
    let twap_window = as_u64(read_no_arg!(provider, engine, twapWindowCall))?;
    let max_settle_delay = as_u64(read_no_arg!(provider, engine, maxSettleDelayCall))?;
    let min_spend = as_u128(read_no_arg!(provider, engine, minSpendCall))?;
    let spend_bps = as_u64(read_no_arg!(provider, engine, spendBpsCall))?;
    let max_spend_per_epoch = as_u128(read_no_arg!(provider, engine, maxSpendPerEpochCall))?;
    let max_buy_per_epoch = as_u128(read_no_arg!(provider, engine, maxBuyPerEpochCall))?;
    let max_slippage_bps = as_u64(read_no_arg!(provider, engine, maxSlippageBpsCall))?;
    let max_twap_rise_ticks = i256_to_i64(read_no_arg!(provider, engine, maxTwapRiseTicksCall))?;
    let tick_lower = i256_to_i64(read_no_arg!(provider, engine, tickLowerCall))?;
    let tick_upper = i256_to_i64(read_no_arg!(provider, engine, tickUpperCall))?;
    let token_is_token0 = read_no_arg!(provider, engine, tokenIsToken0Call);
    let last_finalized_epoch = as_u64(read_no_arg!(provider, engine, lastFinalizedEpochCall))?;
    let last_twap_set = read_no_arg!(provider, engine, lastTwapSetCall);
    let last_tsea_tick = i256_to_i64(read_no_arg!(provider, engine, lastTseaTickCall))?;
    let pool = read_no_arg!(provider, engine, poolCall);
    let wbnb = read_no_arg!(provider, engine, WBNBCall);

    Ok(EngineSnapshot {
        pool,
        wbnb,
        start_time,
        epoch_duration,
        twap_window,
        max_settle_delay,
        min_spend,
        spend_bps,
        max_spend_per_epoch,
        max_buy_per_epoch,
        max_slippage_bps,
        max_twap_rise_ticks,
        tick_lower,
        tick_upper,
        token_is_token0,
        last_finalized_epoch,
        last_twap_set,
        last_tsea_tick,
    })
}

async fn read_erc20_balance<P: Provider>(
    provider: &P,
    token: Address,
    owner: Address,
) -> Result<u128> {
    let raw = eth_call(provider, token, balanceOfCall { owner }.abi_encode()).await?;
    let v = balanceOfCall::abi_decode_returns(&raw).context("failed to decode balanceOf")?;
    as_u128(v)
}

fn evaluate_epoch(
    now: u64,
    start: u64,
    duration: u64,
    max_delay: u64,
    last_finalized: u64,
) -> Result<EpochInfo> {
    if duration == 0 {
        bail!("epochDuration is zero");
    }
    let first_boundary = start
        .checked_add(duration)
        .context("startTime + epochDuration overflow")?;
    if now < first_boundary {
        return Ok(EpochInfo {
            phase: "too_early".into(),
            epoch: None,
            boundary_timestamp: None,
            delta_seconds: None,
            settle_deadline_timestamp: None,
            next_boundary_timestamp: Some(first_boundary),
            seconds_to_next_boundary: Some(first_boundary - now),
        });
    }

    let k = (now - start) / duration;
    let boundary = k
        .checked_mul(duration)
        .and_then(|d| start.checked_add(d))
        .context("epoch boundary overflow")?;
    let delta = now - boundary;
    let next_boundary = k
        .checked_add(1)
        .and_then(|n| n.checked_mul(duration))
        .and_then(|n| start.checked_add(n));

    let phase = if k <= last_finalized {
        "nothing_to_settle"
    } else if delta > max_delay {
        "expired"
    } else {
        "window_open"
    };

    Ok(EpochInfo {
        phase: phase.into(),
        epoch: Some(k),
        boundary_timestamp: Some(boundary),
        delta_seconds: Some(delta),
        settle_deadline_timestamp: boundary.checked_add(max_delay),
        next_boundary_timestamp: next_boundary,
        seconds_to_next_boundary: next_boundary.map(|n| n.saturating_sub(now)),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettleGate {
    /// Send settleEpoch(). `breaker_skip` is true when the circuit breaker makes this epoch a
    /// terminal skip that still has to be finalized on-chain.
    Attempt {
        breaker_skip: bool,
    },
    SkipPhase,
    SkipOracleNotReady,
    SkipBelowMinSpend,
}

/// Mirrors BurnEngine.settleEpoch() ordering: settlement-window checks first, then the TWAP read
/// (needed for the circuit breaker), then the terminal breaker skip, and only afterwards the
/// retryable `spend < minSpend` guard. A terminal breaker skip must still be sent even when the
/// reservoir is below minSpend, because settleEpoch() finalizes the epoch and updates the TWAP
/// baseline in that branch. When the breaker is not triggered, below-minSpend keeps retrying.
fn evaluate_settle_gate(
    phase: &str,
    oracle_ready: bool,
    breaker_would_skip: Option<bool>,
    below_min_spend: bool,
) -> SettleGate {
    if phase != "window_open" {
        return SettleGate::SkipPhase;
    }
    if !oracle_ready {
        return SettleGate::SkipOracleNotReady;
    }
    if breaker_would_skip == Some(true) {
        return SettleGate::Attempt { breaker_skip: true };
    }
    if below_min_spend {
        return SettleGate::SkipBelowMinSpend;
    }
    SettleGate::Attempt {
        breaker_skip: false,
    }
}

fn recommended_action(
    phase: &str,
    oracle_ready: bool,
    breaker_would_skip: Option<bool>,
    below_min_spend: bool,
    oracle_below_target: bool,
) -> &'static str {
    match evaluate_settle_gate(phase, oracle_ready, breaker_would_skip, below_min_spend) {
        SettleGate::Attempt { .. } => "settle",
        _ if oracle_below_target => "grow_oracle",
        _ => "wait",
    }
}

/// Mirrors BurnEngine `_clampTick`: clamp a TWAP tick to the single-sided LP range used for
/// pricing and breaker baselines. Kept as explicit branches to mirror Solidity's ordering.
#[allow(clippy::manual_clamp)]
fn clamp_tick(tick: i64, tick_lower: i64, tick_upper: i64) -> i64 {
    if tick < tick_lower {
        tick_lower
    } else if tick > tick_upper {
        tick_upper
    } else {
        tick
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TwapEvaluation {
    raw_mean_tick: i64,
    mean_tick: i64,
    tsea_tick: i64,
    breaker_would_skip: bool,
    quote_tsea_out: Option<u128>,
}

/// Mirrors BurnEngine.settleEpoch() TWAP handling after `_meanTick`: clamp the raw mean tick to
/// `[tickLower, tickUpper]`, normalize the clamped tick to the TSEA-in-WBNB tick, evaluate the
/// circuit breaker against the clamped tick, and quote TSEA output at the clamped tick. The
/// on-chain breaker runs before the `minSpend` check, so a clamped breaker skip stays actionable
/// even when spend is below `minSpend`.
fn evaluate_twap(raw_mean_tick: i64, snap: &EngineSnapshot, planned_spend: u128) -> TwapEvaluation {
    let mean_tick = clamp_tick(raw_mean_tick, snap.tick_lower, snap.tick_upper);
    let tsea_tick = if snap.token_is_token0 {
        mean_tick
    } else {
        -mean_tick
    };
    let breaker_would_skip = snap.last_twap_set
        && i128::from(tsea_tick) - i128::from(snap.last_tsea_tick)
            > i128::from(snap.max_twap_rise_ticks);
    let quote_tsea_out = i32::try_from(mean_tick).ok().and_then(|tick| {
        tide_engine_quote(
            tick,
            planned_spend,
            snap.token_is_token0,
            snap.max_buy_per_epoch,
            u128::from(snap.max_slippage_bps),
        )
        .ok()
    });
    TwapEvaluation {
        raw_mean_tick,
        mean_tick,
        tsea_tick,
        breaker_would_skip,
        quote_tsea_out,
    }
}

async fn build_status<P: Provider>(
    provider: &P,
    engine: Address,
    target_cardinality: u16,
) -> Result<StatusReport> {
    let chain_id = provider
        .get_chain_id()
        .await
        .context("get_chain_id failed")?;
    let block = provider
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .context("get_block_by_number failed")?
        .ok_or_else(|| anyhow!("latest block not found"))?;
    let block_number = block.header.number;
    let block_timestamp = block.header.timestamp;

    let snap = read_engine(provider, engine).await?;
    let slot = read_slot0(provider, snap.pool).await?;
    let reservoir = read_erc20_balance(provider, snap.wbnb, engine).await?;
    let epoch = evaluate_epoch(
        block_timestamp,
        snap.start_time,
        snap.epoch_duration,
        snap.max_settle_delay,
        snap.last_finalized_epoch,
    )?;

    let planned_spend = reservoir.saturating_mul(snap.spend_bps as u128) / BPS;
    let planned_spend = planned_spend.min(snap.max_spend_per_epoch);
    let spend_after_fee = planned_spend.saturating_mul(BPS - POOL_FEE_BPS) / BPS;
    let effective_in =
        spend_after_fee.saturating_mul(BPS.saturating_sub(u128::from(snap.max_slippage_bps))) / BPS;
    let below_min_spend = planned_spend < snap.min_spend;

    let mut twap = TwapReport {
        oracle_ready: false,
        raw_mean_tick: None,
        mean_tick: None,
        tsea_tick: None,
        breaker_would_skip: None,
        error: None,
    };
    let mut quote_tsea_out: Option<u128> = None;

    if let (Some(delta), Some(_)) = (epoch.delta_seconds, epoch.epoch) {
        if delta <= snap.max_settle_delay {
            let seconds_ago_old = delta.checked_add(snap.twap_window);
            match seconds_ago_old {
                Some(old) if old <= u64::from(u32::MAX) && snap.twap_window > 0 => {
                    let seconds_agos = vec![old as u32, delta as u32];
                    match eth_call(
                        provider,
                        snap.pool,
                        observeCall {
                            secondsAgos: seconds_agos,
                        }
                        .abi_encode(),
                    )
                    .await
                    {
                        Ok(raw) => match observeCall::abi_decode_returns(&raw) {
                            Ok(r) if r.tickCumulatives.len() == 2 => {
                                let (Some(older), Some(newer)) =
                                    (r.tickCumulatives.first(), r.tickCumulatives.get(1))
                                else {
                                    unreachable!()
                                };
                                match (i256_to_i128(*older), i256_to_i128(*newer)) {
                                    (Ok(older), Ok(newer)) => match newer.checked_sub(older) {
                                        Some(delta_cum) => {
                                            match mean_tick(delta_cum, snap.twap_window) {
                                                Ok(mean) => {
                                                    let eval = evaluate_twap(
                                                        i64::from(mean),
                                                        &snap,
                                                        planned_spend,
                                                    );
                                                    twap.raw_mean_tick = Some(eval.raw_mean_tick);
                                                    twap.mean_tick = Some(eval.mean_tick);
                                                    twap.tsea_tick = Some(eval.tsea_tick);
                                                    twap.breaker_would_skip =
                                                        Some(eval.breaker_would_skip);
                                                    quote_tsea_out = eval.quote_tsea_out;
                                                    twap.oracle_ready = true;
                                                }
                                                Err(e) => twap.error = Some(e),
                                            }
                                        }
                                        None => {
                                            twap.error = Some("tick cumulative overflow".into())
                                        }
                                    },
                                    (Err(e), _) | (_, Err(e)) => twap.error = Some(short_err(&e)),
                                }
                            }
                            Ok(_) => twap.error = Some("unexpected observe() return length".into()),
                            Err(e) => twap.error = Some(format!("decode observe: {e}")),
                        },
                        Err(e) => twap.error = Some(short_err(&e)),
                    }
                }
                _ => twap.error = Some("delta + twapWindow does not fit uint32".into()),
            }
        }
    }

    let desired = quote_tsea_out;
    let recommended = recommended_action(
        &epoch.phase,
        twap.oracle_ready,
        twap.breaker_would_skip,
        below_min_spend,
        slot.observation_cardinality_next < target_cardinality,
    );

    Ok(StatusReport {
        chain_id,
        block_number,
        block_timestamp,
        engine: engine.to_string(),
        pool: snap.pool.to_string(),
        wbnb: snap.wbnb.to_string(),
        params: EngineParamsReport {
            start_time: snap.start_time,
            epoch_duration: snap.epoch_duration,
            twap_window: snap.twap_window,
            max_settle_delay: snap.max_settle_delay,
            min_spend_wei: snap.min_spend.to_string(),
            spend_bps: snap.spend_bps,
            max_spend_per_epoch_wei: snap.max_spend_per_epoch.to_string(),
            max_buy_per_epoch_wei: snap.max_buy_per_epoch.to_string(),
            max_slippage_bps: snap.max_slippage_bps,
            max_twap_rise_ticks: snap.max_twap_rise_ticks,
            tick_lower: snap.tick_lower,
            tick_upper: snap.tick_upper,
            token_is_token0: snap.token_is_token0,
        },
        state: EngineStateReport {
            last_finalized_epoch: snap.last_finalized_epoch,
            last_twap_set: snap.last_twap_set,
            last_tsea_tick: snap.last_tsea_tick,
            reservoir_wbnb_wei: reservoir.to_string(),
        },
        epoch,
        spend: SpendReport {
            planned_spend_wei: planned_spend.to_string(),
            spend_after_fee_wei: spend_after_fee.to_string(),
            effective_in_wei: effective_in.to_string(),
            below_min_spend,
            quote_tsea_out_wei: quote_tsea_out.map(|v| v.to_string()),
            desired_tsea_out_wei: desired.map(|v| v.to_string()),
        },
        oracle: OracleReport {
            observation_index: slot.observation_index,
            observation_cardinality: slot.observation_cardinality,
            observation_cardinality_next: slot.observation_cardinality_next,
            target_cardinality,
            below_target: slot.observation_cardinality_next < target_cardinality,
            sqrt_price_x96: slot.sqrt_price_x96,
            tick: slot.tick,
        },
        twap,
        recommended_action: recommended.into(),
    })
}

fn load_signer() -> Result<PrivateKeySigner> {
    let raw = std::env::var(KEY_ENV)
        .with_context(|| format!("{KEY_ENV} is not set; export it or use --dry-run"))?;
    raw.trim()
        .parse::<PrivateKeySigner>()
        .with_context(|| format!("{KEY_ENV} is not a valid private key"))
}

async fn gas_price_with_buffer<P: Provider>(provider: &P) -> Result<u128> {
    let gas_price = provider
        .get_gas_price()
        .await
        .context("get_gas_price failed")?;
    Ok(gas_price.saturating_mul(12) / 10)
}

fn receipt_timeout(seconds: u64) -> Duration {
    Duration::from_secs(seconds.max(1))
}

/// Await a receipt future with a hard timeout. Transport errors and timeouts become `anyhow`
/// errors that callers can log and retry without waiting forever.
async fn await_receipt<F, T, E>(fut: F, timeout: Duration, tx_hash: &str) -> Result<T>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(receipt)) => Ok(receipt),
        Ok(Err(err)) => Err(anyhow!("waiting for receipt failed: {err}")),
        Err(_) => bail!(
            "timed out after {timeout:?} waiting for receipt of {tx_hash}; the transaction may still be mined"
        ),
    }
}

async fn send_and_wait<P: Provider>(
    provider: &P,
    tx: TransactionRequest,
    timeout: Duration,
) -> Result<TxOutcome> {
    let pending = provider
        .send_transaction(tx)
        .await
        .context("send_transaction failed")?;
    let sent_hash = format!("{:#x}", pending.tx_hash());
    let receipt = await_receipt(pending.get_receipt(), timeout, &sent_hash)
        .await
        .with_context(|| format!("transaction {sent_hash}"))?;
    let gas_used = receipt
        .gas_used
        .to_string()
        .parse::<u128>()
        .unwrap_or_default();
    Ok(TxOutcome {
        tx_hash: format!("{:#x}", receipt.transaction_hash),
        block_number: receipt.block_number,
        gas_used,
        success: receipt.status(),
    })
}

fn settle_tx(engine: Address, from: Option<Address>) -> TransactionRequest {
    let mut tx = TransactionRequest::default()
        .with_to(engine)
        .with_input(settleEpochCall {}.abi_encode());
    if let Some(from) = from {
        tx = tx.with_from(from);
    }
    tx
}

fn empty_settle_outcome(
    action: &str,
    reason: Option<String>,
    error: Option<String>,
) -> SettleOutcome {
    SettleOutcome {
        action: action.into(),
        reason,
        tx_hash: None,
        block_number: None,
        gas_used: None,
        gas_estimate: None,
        error,
    }
}

async fn try_settle<P: Provider>(
    provider: &P,
    engine: Address,
    target_cardinality: u16,
    dry_run: bool,
    from: Option<Address>,
    receipt_timeout: Duration,
) -> Result<SettleOutcome> {
    let report = build_status(provider, engine, target_cardinality).await?;
    let breaker_skip = match evaluate_settle_gate(
        &report.epoch.phase,
        report.twap.oracle_ready,
        report.twap.breaker_would_skip,
        report.spend.below_min_spend,
    ) {
        SettleGate::SkipPhase => {
            return Ok(empty_settle_outcome("skip", Some(report.epoch.phase), None));
        }
        SettleGate::SkipOracleNotReady => {
            return Ok(empty_settle_outcome(
                "skip",
                Some("oracle_not_ready".into()),
                report.twap.error,
            ));
        }
        SettleGate::SkipBelowMinSpend => {
            return Ok(empty_settle_outcome(
                "skip",
                Some("below_min_spend".into()),
                None,
            ));
        }
        SettleGate::Attempt { breaker_skip } => breaker_skip,
    };
    // A terminal breaker skip is sent even below minSpend; tag the outcome so operators can tell
    // this settleEpoch() only finalizes the epoch and refreshes the TWAP baseline.
    let breaker_reason = if breaker_skip {
        Some("circuit_breaker_skip".to_string())
    } else {
        None
    };

    let mut tx = settle_tx(engine, from);
    if let Err(err) = provider.call(tx.clone()).await {
        return Ok(SettleOutcome {
            action: "simulation_failed".into(),
            reason: Some("settleEpoch reverted in eth_call".into()),
            tx_hash: None,
            block_number: None,
            gas_used: None,
            gas_estimate: None,
            error: Some(short_err(&anyhow::Error::new(err))),
        });
    }

    let estimate = match provider.estimate_gas(tx.clone()).await {
        Ok(g) => g,
        Err(err) => {
            return Ok(SettleOutcome {
                action: "estimate_failed".into(),
                reason: Some("estimate_gas failed".into()),
                tx_hash: None,
                block_number: None,
                gas_used: None,
                gas_estimate: None,
                error: Some(short_err(&anyhow::Error::new(err))),
            });
        }
    };
    if estimate > 30_000_000 {
        return Ok(SettleOutcome {
            action: "estimate_too_high".into(),
            reason: Some(format!("estimate_gas returned {estimate}")),
            tx_hash: None,
            block_number: None,
            gas_used: None,
            gas_estimate: Some(estimate),
            error: None,
        });
    }

    if dry_run {
        return Ok(SettleOutcome {
            action: "would_settle".into(),
            reason: breaker_reason,
            tx_hash: None,
            block_number: None,
            gas_used: None,
            gas_estimate: Some(estimate),
            error: None,
        });
    }

    let gas_price = gas_price_with_buffer(provider).await?;
    let chain_id = provider
        .get_chain_id()
        .await
        .context("get_chain_id failed")?;
    tx = tx
        .with_gas_limit(estimate + estimate / 5)
        .with_gas_price(gas_price)
        .with_chain_id(chain_id);
    let outcome = send_and_wait(provider, tx, receipt_timeout).await?;
    Ok(SettleOutcome {
        action: if outcome.success {
            "settled"
        } else {
            "reverted"
        }
        .into(),
        reason: breaker_reason,
        tx_hash: Some(outcome.tx_hash),
        block_number: outcome.block_number,
        gas_used: Some(outcome.gas_used.to_string()),
        gas_estimate: Some(estimate),
        error: None,
    })
}

fn grow_tx(pool: Address, next_cardinality: u16, from: Option<Address>) -> TransactionRequest {
    let mut tx = TransactionRequest::default().with_to(pool).with_input(
        increaseObservationCardinalityNextCall {
            observationCardinalityNext: next_cardinality,
        }
        .abi_encode(),
    );
    if let Some(from) = from {
        tx = tx.with_from(from);
    }
    tx
}

/// Estimate gas for a chunk, shrinking the chunk until the buffered gas limit fits `max_gas`.
/// Returns (chunk_size, gas_estimate, next_cardinality).
async fn estimate_grow_chunk<P: Provider>(
    provider: &P,
    pool: Address,
    current_next: u16,
    target: u16,
    chunk: u16,
    max_gas: u64,
    from: Option<Address>,
) -> Result<(u16, u64, u16)> {
    if chunk == 0 {
        bail!("chunk must be >= 1");
    }
    let remaining = target.saturating_sub(current_next);
    if remaining == 0 {
        bail!("already at target");
    }
    let mut c = chunk.min(remaining);
    loop {
        let desired = current_next
            .checked_add(c)
            .ok_or_else(|| anyhow!("cardinality overflow"))?;
        let tx = grow_tx(pool, desired, from);
        match provider.estimate_gas(tx).await {
            Ok(est) => {
                let limit = est + est / 5;
                if limit <= max_gas {
                    return Ok((c, est, desired));
                }
                if c == 1 {
                    bail!("gas estimate {est} for one slot exceeds max_gas {max_gas}");
                }
                c = (c / 2).max(1);
            }
            Err(err) => {
                if c == 1 {
                    return Err(anyhow::Error::new(err))
                        .context("estimate_gas failed even for a one-slot chunk");
                }
                c = (c / 2).max(1);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct GrowPlan {
    target: u16,
    chunk: u16,
    max_gas: u64,
    max_chunks: u32,
}

async fn grow_oracle_to_target<P: Provider>(
    provider: &P,
    pool: Address,
    plan: &GrowPlan,
    dry_run: bool,
    from: Option<Address>,
    receipt_timeout: Duration,
) -> Result<()> {
    let GrowPlan {
        target,
        chunk,
        max_gas,
        max_chunks,
    } = *plan;
    let slot = read_slot0(provider, pool).await?;
    let start_next = slot.observation_cardinality_next;
    if start_next >= target {
        println!(
            "{}",
            serde_json::json!({
                "action": "already_at_target",
                "pool": pool.to_string(),
                "observation_cardinality_next": start_next,
                "target_cardinality": target,
            })
        );
        return Ok(());
    }

    if dry_run {
        let (c, est, desired) =
            estimate_grow_chunk(provider, pool, start_next, target, chunk, max_gas, from).await?;
        let remaining = u64::from(target - start_next);
        let chunks = remaining.div_ceil(u64::from(c));
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "action": "dry_run",
                "pool": pool.to_string(),
                "current_cardinality_next": start_next,
                "target_cardinality": target,
                "chunk_slots": c,
                "chunks_planned": chunks,
                "first_next_cardinality": desired,
                "gas_estimate_per_chunk": est,
                "buffered_gas_limit_per_chunk": est + est / 5,
                "max_gas_per_tx": max_gas,
                "total_gas_estimate": (est as u128) * (chunks as u128),
            }))?
        );
        return Ok(());
    }

    let mut current = start_next;
    let mut sent: u32 = 0;
    let mut total_gas_used: u128 = 0;
    while current < target && sent < max_chunks {
        let (c, est, desired) =
            estimate_grow_chunk(provider, pool, current, target, chunk, max_gas, from).await?;
        let gas_price = gas_price_with_buffer(provider).await?;
        let chain_id = provider
            .get_chain_id()
            .await
            .context("get_chain_id failed")?;
        let tx = grow_tx(pool, desired, from)
            .with_gas_limit(est + est / 5)
            .with_gas_price(gas_price)
            .with_chain_id(chain_id);
        let outcome = send_and_wait(provider, tx, receipt_timeout).await?;
        sent += 1;
        println!(
            "{}",
            serde_json::json!({
                "event": "grow_chunk",
                "chunk_index": sent,
                "chunk_slots": c,
                "from_cardinality_next": current,
                "to_cardinality_next": desired,
                "gas_estimate": est,
                "tx_hash": outcome.tx_hash,
                "block_number": outcome.block_number,
                "gas_used": outcome.gas_used.to_string(),
                "success": outcome.success,
            })
        );
        if !outcome.success {
            bail!(
                "increaseObservationCardinalityNext reverted: {}",
                outcome.tx_hash
            );
        }
        total_gas_used = total_gas_used.saturating_add(outcome.gas_used);
        current = desired;
    }

    let slot_after = read_slot0(provider, pool).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "action": if slot_after.observation_cardinality_next >= target { "done" } else { "partial" },
            "pool": pool.to_string(),
            "start_cardinality_next": start_next,
            "final_cardinality_next": slot_after.observation_cardinality_next,
            "target_cardinality": target,
            "chunks_sent": sent,
            "total_gas_used": total_gas_used.to_string(),
        }))?
    );
    Ok(())
}

async fn resolve_pool<P: Provider>(provider: &P, cli: &Cli) -> Result<Address> {
    if let Some(pool) = cli.pool {
        return Ok(pool);
    }
    let engine = cli.engine.ok_or_else(|| {
        anyhow!("provide --engine (or --pool for grow-oracle), or set TIDESEAL_ENGINE")
    })?;
    Ok(read_no_arg!(provider, engine, poolCall))
}

async fn resolve_engine(cli: &Cli) -> Result<Address> {
    cli.engine
        .ok_or_else(|| anyhow!("provide --engine or set TIDESEAL_ENGINE"))
}

async fn cmd_status(cli: &Cli, target_cardinality: u16) -> Result<()> {
    let provider =
        ProviderBuilder::new().connect_http(cli.rpc_url.parse().context("invalid --rpc-url")?);
    let engine = resolve_engine(cli).await?;
    let report = build_status(&provider, engine, target_cardinality).await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn cmd_grow_oracle(cli: &Cli, args: &GrowArgs) -> Result<()> {
    if args.target_cardinality == 0 {
        bail!("--target-cardinality must be >= 1");
    }
    if args.chunk == 0 {
        bail!("--chunk must be >= 1");
    }
    let plan = GrowPlan {
        target: args.target_cardinality,
        chunk: args.chunk,
        max_gas: args.max_gas,
        max_chunks: args.max_chunks,
    };
    let timeout = receipt_timeout(cli.receipt_timeout_seconds);
    if args.dry_run {
        let provider =
            ProviderBuilder::new().connect_http(cli.rpc_url.parse().context("invalid --rpc-url")?);
        let pool = resolve_pool(&provider, cli).await?;
        grow_oracle_to_target(&provider, pool, &plan, true, None, timeout).await
    } else {
        let signer = load_signer()?;
        let from = signer.address();
        let provider = ProviderBuilder::new()
            .wallet(signer)
            .connect_http(cli.rpc_url.parse().context("invalid --rpc-url")?);
        let pool = resolve_pool(&provider, cli).await?;
        grow_oracle_to_target(&provider, pool, &plan, false, Some(from), timeout).await
    }
}

#[derive(Debug, Clone)]
struct GrowArgs {
    target_cardinality: u16,
    chunk: u16,
    max_gas: u64,
    max_chunks: u32,
    dry_run: bool,
}

async fn cmd_settle(cli: &Cli, dry_run: bool) -> Result<()> {
    let engine = resolve_engine(cli).await?;
    let timeout = receipt_timeout(cli.receipt_timeout_seconds);
    let outcome = if dry_run {
        let provider =
            ProviderBuilder::new().connect_http(cli.rpc_url.parse().context("invalid --rpc-url")?);
        try_settle(&provider, engine, 16_000, true, None, timeout).await?
    } else {
        let signer = load_signer()?;
        let from = signer.address();
        let provider = ProviderBuilder::new()
            .wallet(signer)
            .connect_http(cli.rpc_url.parse().context("invalid --rpc-url")?);
        try_settle(&provider, engine, 16_000, false, Some(from), timeout).await?
    };
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    if outcome.action == "reverted" {
        bail!(
            "settleEpoch transaction reverted: {}",
            outcome.tx_hash.unwrap_or_default()
        );
    }
    Ok(())
}

/// Poll/retry timing for `run`: normal cycles wait `poll_seconds`; consecutive failed iterations
/// wait `poll_seconds * 2^(failures-1)`, capped at `max_backoff_seconds`.
#[derive(Debug, Clone, Copy)]
struct BackoffPolicy {
    base_seconds: u64,
    max_seconds: u64,
}

impl BackoffPolicy {
    fn new(base_seconds: u64, max_seconds: u64) -> Self {
        let base = base_seconds.max(1);
        Self {
            base_seconds: base,
            max_seconds: max_seconds.max(base),
        }
    }

    fn poll_delay(&self) -> Duration {
        Duration::from_secs(self.base_seconds)
    }

    fn failure_delay(&self, consecutive_failures: u32) -> Duration {
        let shift = consecutive_failures.saturating_sub(1).min(16);
        let factor = 1u64 << shift;
        Duration::from_secs(
            self.base_seconds
                .saturating_mul(factor)
                .min(self.max_seconds),
        )
    }
}

/// Run `cycle` until it returns `Ok(true)` (stop requested), or `--once` completes one successful
/// cycle (or, with `--once`, returns the first error). Without `--once`, iteration errors are
/// logged as JSON and retried with bounded exponential backoff instead of terminating the process;
/// the failure counter resets after any successful cycle.
async fn run_resilient_loop<F, Fut>(args: &RunArgs, mut cycle: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    let policy = BackoffPolicy::new(args.poll_seconds, args.max_backoff_seconds);
    let mut consecutive_failures: u32 = 0;
    loop {
        match cycle().await {
            Ok(true) => break,
            Ok(false) => {
                consecutive_failures = 0;
                if args.once {
                    break;
                }
                tokio::time::sleep(policy.poll_delay()).await;
            }
            Err(err) => {
                if args.once {
                    return Err(err);
                }
                consecutive_failures = consecutive_failures.saturating_add(1);
                let delay = policy.failure_delay(consecutive_failures);
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "iteration_error",
                        "consecutive_failures": consecutive_failures,
                        "retry_in_seconds": delay.as_secs(),
                        "error": short_err(&err),
                    })
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
    Ok(())
}

/// One `run` iteration: read status, attempt settlement when the gate allows it, otherwise grow
/// one oracle chunk when needed. Any error propagates to `run_resilient_loop`, which logs it and
/// retries on the next cycle; every iteration starts from fresh chain state.
async fn run_cycle<P: Provider>(
    provider: &P,
    engine: Address,
    args: &RunArgs,
    from: Address,
) -> Result<bool> {
    let report = build_status(provider, engine, args.target_cardinality).await?;
    println!("{}", serde_json::to_string(&report)?);
    let pool: Address = report
        .pool
        .parse()
        .context("invalid pool address in report")?;

    let gate = evaluate_settle_gate(
        &report.epoch.phase,
        report.twap.oracle_ready,
        report.twap.breaker_would_skip,
        report.spend.below_min_spend,
    );
    if matches!(gate, SettleGate::Attempt { .. }) {
        let outcome = try_settle(
            provider,
            engine,
            args.target_cardinality,
            false,
            Some(from),
            receipt_timeout(args.receipt_timeout_seconds),
        )
        .await?;
        println!("{}", serde_json::to_string(&outcome)?);
        if outcome.action == "settled" || outcome.action == "reverted" {
            // Settlement did terminal work for this cycle; re-read state on the next poll.
            return Ok(false);
        }
    }

    if !args.no_oracle && report.oracle.below_target {
        let (_c, est, desired) = estimate_grow_chunk(
            provider,
            pool,
            report.oracle.observation_cardinality_next,
            args.target_cardinality,
            args.chunk,
            args.max_gas,
            Some(from),
        )
        .await?;
        let gas_price = gas_price_with_buffer(provider).await?;
        let chain_id = provider
            .get_chain_id()
            .await
            .context("get_chain_id failed")?;
        let tx = grow_tx(pool, desired, Some(from))
            .with_gas_limit(est + est / 5)
            .with_gas_price(gas_price)
            .with_chain_id(chain_id);
        let outcome =
            send_and_wait(provider, tx, receipt_timeout(args.receipt_timeout_seconds)).await?;
        println!(
            "{}",
            serde_json::json!({
                "event": "grow_chunk",
                "from_cardinality_next": report.oracle.observation_cardinality_next,
                "to_cardinality_next": desired,
                "gas_estimate": est,
                "tx_hash": outcome.tx_hash,
                "block_number": outcome.block_number,
                "gas_used": outcome.gas_used.to_string(),
                "success": outcome.success,
            })
        );
        if !outcome.success {
            bail!(
                "increaseObservationCardinalityNext reverted: {}",
                outcome.tx_hash
            );
        }
    }

    Ok(false)
}

async fn cmd_run(cli: &Cli, args: &RunArgs) -> Result<()> {
    let engine = resolve_engine(cli).await?;
    if args.target_cardinality == 0 || args.chunk == 0 {
        bail!("target cardinality and chunk must be >= 1");
    }
    let signer = load_signer()?;
    let from = signer.address();
    let provider = ProviderBuilder::new()
        .wallet(signer)
        .connect_http(cli.rpc_url.parse().context("invalid --rpc-url")?);
    let provider_ref = &provider;
    run_resilient_loop(args, move || {
        let provider = provider_ref;
        async move { run_cycle(provider, engine, args, from).await }
    })
    .await
}

#[derive(Debug, Clone)]
struct RunArgs {
    target_cardinality: u16,
    chunk: u16,
    max_gas: u64,
    poll_seconds: u64,
    max_backoff_seconds: u64,
    once: bool,
    no_oracle: bool,
    receipt_timeout_seconds: u64,
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    match &cli.command {
        Commands::Status { target_cardinality } => cmd_status(&cli, *target_cardinality).await,
        Commands::GrowOracle {
            target_cardinality,
            chunk,
            max_gas,
            max_chunks,
            dry_run,
        } => {
            cmd_grow_oracle(
                &cli,
                &GrowArgs {
                    target_cardinality: *target_cardinality,
                    chunk: *chunk,
                    max_gas: *max_gas,
                    max_chunks: *max_chunks,
                    dry_run: *dry_run,
                },
            )
            .await
        }
        Commands::Settle { dry_run } => cmd_settle(&cli, *dry_run).await,
        Commands::Run {
            target_cardinality,
            chunk,
            max_gas,
            poll_seconds,
            max_backoff_seconds,
            once,
            no_oracle,
        } => {
            cmd_run(
                &cli,
                &RunArgs {
                    target_cardinality: *target_cardinality,
                    chunk: *chunk,
                    max_gas: *max_gas,
                    poll_seconds: *poll_seconds,
                    max_backoff_seconds: *max_backoff_seconds,
                    once: *once,
                    no_oracle: *no_oracle,
                    receipt_timeout_seconds: cli.receipt_timeout_seconds,
                },
            )
            .await
        }
    }
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn test_run_args(once: bool) -> RunArgs {
        RunArgs {
            target_cardinality: 16_000,
            chunk: 500,
            max_gas: 20_000_000,
            poll_seconds: 10,
            max_backoff_seconds: 300,
            once,
            no_oracle: true,
            receipt_timeout_seconds: 120,
        }
    }

    fn test_snapshot(
        token_is_token0: bool,
        tick_lower: i64,
        tick_upper: i64,
        last_twap_set: bool,
        last_tsea_tick: i64,
        max_twap_rise_ticks: i64,
    ) -> EngineSnapshot {
        EngineSnapshot {
            pool: Address::ZERO,
            wbnb: Address::ZERO,
            start_time: 1_000_000,
            epoch_duration: 604_800,
            twap_window: 3_600,
            max_settle_delay: 1_800,
            min_spend: 1_000_000_000_000_000_000,
            spend_bps: 2_500,
            max_spend_per_epoch: 10_000_000_000_000_000_000,
            max_buy_per_epoch: 5_000_000u128 * 1_000_000_000_000_000_000u128,
            max_slippage_bps: 150,
            max_twap_rise_ticks,
            tick_lower,
            tick_upper,
            token_is_token0,
            last_finalized_epoch: 0,
            last_twap_set,
            last_tsea_tick,
        }
    }

    #[test]
    fn clamp_tick_mirrors_burn_engine_bounds() {
        // Active v1.5 ranges: token0 [-160350, -38250], token1 [38250, 160350].
        assert_eq!(clamp_tick(-8_000_000, -160_350, -38_250), -160_350);
        assert_eq!(clamp_tick(-160_350, -160_350, -38_250), -160_350);
        assert_eq!(clamp_tick(-100_000, -160_350, -38_250), -100_000);
        assert_eq!(clamp_tick(-38_250, -160_350, -38_250), -38_250);
        assert_eq!(clamp_tick(8_000_000, -160_350, -38_250), -38_250);

        assert_eq!(clamp_tick(-8_000_000, 38_250, 160_350), 38_250);
        assert_eq!(clamp_tick(38_250, 38_250, 160_350), 38_250);
        assert_eq!(clamp_tick(100_000, 38_250, 160_350), 100_000);
        assert_eq!(clamp_tick(160_350, 38_250, 160_350), 160_350);
        assert_eq!(clamp_tick(8_000_000, 38_250, 160_350), 160_350);
    }

    #[test]
    fn extreme_raw_ticks_clamp_for_both_token_orientations() {
        let one = 1_000_000_000_000_000_000u128;
        let max_buy = 5_000_000u128 * one;
        let big_spend = 1_000_000u128 * one;

        // TSEA = token0: pool range [-160350, -38250].
        let snap0 = test_snapshot(true, -160_350, -38_250, true, -100_000, 100_000);
        let high0 = evaluate_twap(8_000_000, &snap0, big_spend);
        let low0 = evaluate_twap(-8_000_000, &snap0, big_spend);
        assert_eq!(high0.raw_mean_tick, 8_000_000);
        assert_eq!(high0.mean_tick, -38_250);
        assert_eq!(high0.tsea_tick, -38_250);
        assert_eq!(high0.quote_tsea_out, Some(max_buy));
        assert_eq!(low0.mean_tick, -160_350);
        assert_eq!(low0.tsea_tick, -160_350);
        assert_eq!(low0.quote_tsea_out, Some(max_buy));
        // Clamping happens before the breaker: raw +8M would look like a huge rise over
        // -100000 and skip, but clamped -38250 is only +61750 <= maxTwapRiseTicks (100000).
        assert!(!high0.breaker_would_skip);
        assert!(!low0.breaker_would_skip);
        // The clamped edge does trigger when the rise strictly exceeds maxTwapRiseTicks.
        let trigger0 = test_snapshot(true, -160_350, -38_250, true, -160_350, 100_000);
        let e0 = evaluate_twap(8_000_000, &trigger0, big_spend);
        assert_eq!(e0.tsea_tick, -38_250);
        assert!(e0.breaker_would_skip); // -38250 - (-160350) = 122100 > 100000
                                        // Exactly at the limit is not a skip (strict >).
        let edge0 = test_snapshot(true, -160_350, -38_250, true, -138_250, 100_000);
        assert!(!evaluate_twap(8_000_000, &edge0, big_spend).breaker_would_skip);

        // TSEA = token1: pool range [38250, 160350]; normalization negates the clamped tick.
        let snap1 = test_snapshot(false, 38_250, 160_350, true, -100_000, 100_000);
        let high1 = evaluate_twap(8_000_000, &snap1, big_spend);
        let low1 = evaluate_twap(-8_000_000, &snap1, big_spend);
        assert_eq!(high1.raw_mean_tick, 8_000_000);
        assert_eq!(high1.mean_tick, 160_350);
        assert_eq!(high1.tsea_tick, -160_350);
        assert_eq!(high1.quote_tsea_out, Some(max_buy));
        assert_eq!(low1.mean_tick, 38_250);
        assert_eq!(low1.tsea_tick, -38_250);
        assert_eq!(low1.quote_tsea_out, Some(max_buy));
        // Raw -8M would normalize to +8M (rise +8.1M) and skip; clamped -38250 rises only 61750.
        assert!(!high1.breaker_would_skip);
        assert!(!low1.breaker_would_skip);
        let trigger1 = test_snapshot(false, 38_250, 160_350, true, -160_350, 100_000);
        let e1 = evaluate_twap(-8_000_000, &trigger1, big_spend);
        assert_eq!(e1.mean_tick, 38_250);
        assert_eq!(e1.tsea_tick, -38_250);
        assert!(e1.breaker_would_skip); // 122100 > 100000
        let edge1 = test_snapshot(false, 38_250, 160_350, true, -138_250, 100_000);
        assert!(!evaluate_twap(-8_000_000, &edge1, big_spend).breaker_would_skip);

        // Both orientations at the upper edge -38250 / 38250 quote the same TSEA amount.
        let token0_upper = evaluate_twap(-38_250, &snap0, big_spend);
        let token1_upper = evaluate_twap(38_250, &snap1, big_spend);
        assert_eq!(token0_upper.tsea_tick, -38_250);
        assert_eq!(token1_upper.tsea_tick, -38_250);
        assert_eq!(token0_upper.quote_tsea_out, token1_upper.quote_tsea_out);
        assert_eq!(token0_upper.quote_tsea_out, Some(max_buy));
    }

    #[test]
    fn clamped_breaker_skip_with_below_min_spend_is_actionable() {
        // Planned spend 0.5 WBNB is below the 1 WBNB minSpend in the test snapshot.
        let below_min_spend = 500_000_000_000_000_000u128;
        // Token0: raw +8M clamps to -38250 and breaks above lastTseaTick -160350.
        let snap0 = test_snapshot(true, -160_350, -38_250, true, -160_350, 100_000);
        let eval0 = evaluate_twap(8_000_000, &snap0, below_min_spend);
        assert_eq!(eval0.mean_tick, -38_250);
        assert!(eval0.breaker_would_skip);
        assert!(below_min_spend < snap0.min_spend);
        assert_eq!(
            evaluate_settle_gate("window_open", true, Some(eval0.breaker_would_skip), true),
            SettleGate::Attempt { breaker_skip: true }
        );
        assert_eq!(
            recommended_action(
                "window_open",
                true,
                Some(eval0.breaker_would_skip),
                true,
                true
            ),
            "settle"
        );

        // Token1: raw -8M clamps to +38250 -> TSEA tick -38250, same breaker trigger.
        let snap1 = test_snapshot(false, 38_250, 160_350, true, -160_350, 100_000);
        let eval1 = evaluate_twap(-8_000_000, &snap1, below_min_spend);
        assert_eq!(eval1.tsea_tick, -38_250);
        assert!(eval1.breaker_would_skip);
        assert_eq!(
            evaluate_settle_gate("window_open", true, Some(eval1.breaker_would_skip), true),
            SettleGate::Attempt { breaker_skip: true }
        );

        // Without a clamped breaker trigger, below-minSpend remains a retryable skip.
        let calm0 = test_snapshot(true, -160_350, -38_250, true, -100_000, 100_000);
        let calm_eval0 = evaluate_twap(8_000_000, &calm0, below_min_spend);
        assert!(!calm_eval0.breaker_would_skip);
        assert_eq!(
            evaluate_settle_gate(
                "window_open",
                true,
                Some(calm_eval0.breaker_would_skip),
                true
            ),
            SettleGate::SkipBelowMinSpend
        );
        assert_eq!(
            recommended_action(
                "window_open",
                true,
                Some(calm_eval0.breaker_would_skip),
                true,
                false
            ),
            "wait"
        );
        let calm1 = test_snapshot(false, 38_250, 160_350, true, -100_000, 100_000);
        let calm_eval1 = evaluate_twap(-8_000_000, &calm1, below_min_spend);
        assert!(!calm_eval1.breaker_would_skip);
        assert_eq!(
            evaluate_settle_gate(
                "window_open",
                true,
                Some(calm_eval1.breaker_would_skip),
                true
            ),
            SettleGate::SkipBelowMinSpend
        );
    }

    #[test]
    fn settle_gate_breaker_skip_precedes_below_min_spend() {
        // Terminal breaker skip must be sent even when the reservoir is below minSpend.
        assert_eq!(
            evaluate_settle_gate("window_open", true, Some(true), true),
            SettleGate::Attempt { breaker_skip: true }
        );
        assert_eq!(
            evaluate_settle_gate("window_open", true, Some(true), false),
            SettleGate::Attempt { breaker_skip: true }
        );
        // Without a breaker trigger, below-minSpend stays retryable and is skipped.
        assert_eq!(
            evaluate_settle_gate("window_open", true, Some(false), true),
            SettleGate::SkipBelowMinSpend
        );
        assert_eq!(
            evaluate_settle_gate("window_open", true, None, true),
            SettleGate::SkipBelowMinSpend
        );
        assert_eq!(
            evaluate_settle_gate("window_open", true, Some(false), false),
            SettleGate::Attempt {
                breaker_skip: false
            }
        );
        // TWAP is required to evaluate the breaker at all.
        assert_eq!(
            evaluate_settle_gate("window_open", false, Some(true), true),
            SettleGate::SkipOracleNotReady
        );
        // Non-open phases are never settled, even if a breaker flag were somehow set.
        assert_eq!(
            evaluate_settle_gate("expired", true, Some(true), true),
            SettleGate::SkipPhase
        );
        assert_eq!(
            evaluate_settle_gate("nothing_to_settle", true, Some(true), false),
            SettleGate::SkipPhase
        );
    }

    #[test]
    fn recommended_action_follows_settle_gate() {
        // Breaker skip + below minSpend + oracle still below target: settle wins (terminal).
        assert_eq!(
            recommended_action("window_open", true, Some(true), true, true),
            "settle"
        );
        // Below minSpend without breaker: do not settle; grow oracle if below target, else wait.
        assert_eq!(
            recommended_action("window_open", true, Some(false), true, true),
            "grow_oracle"
        );
        assert_eq!(
            recommended_action("window_open", true, Some(false), true, false),
            "wait"
        );
        // Normal settle conditions.
        assert_eq!(
            recommended_action("window_open", true, Some(false), false, true),
            "settle"
        );
        // Oracle not ready and outside the window: only oracle growth remains actionable.
        assert_eq!(
            recommended_action("window_open", false, None, false, true),
            "grow_oracle"
        );
        assert_eq!(
            recommended_action("too_early", false, None, false, false),
            "wait"
        );
    }

    #[test]
    fn backoff_policy_is_exponential_and_bounded() {
        let p = BackoffPolicy::new(10, 300);
        assert_eq!(p.poll_delay(), Duration::from_secs(10));
        assert_eq!(p.failure_delay(1), Duration::from_secs(10));
        assert_eq!(p.failure_delay(2), Duration::from_secs(20));
        assert_eq!(p.failure_delay(3), Duration::from_secs(40));
        assert_eq!(p.failure_delay(4), Duration::from_secs(80));
        assert_eq!(p.failure_delay(5), Duration::from_secs(160));
        assert_eq!(p.failure_delay(6), Duration::from_secs(300));
        assert_eq!(p.failure_delay(u32::MAX), Duration::from_secs(300));

        // Zero/invalid inputs fall back to a 1s base and never drop below it.
        let p = BackoffPolicy::new(0, 0);
        assert_eq!(p.poll_delay(), Duration::from_secs(1));
        assert_eq!(p.failure_delay(1), Duration::from_secs(1));
        assert_eq!(p.failure_delay(9), Duration::from_secs(1));

        // A cap below the base is raised to the base.
        let p = BackoffPolicy::new(500, 60);
        assert_eq!(p.failure_delay(1), Duration::from_secs(500));
        assert_eq!(p.failure_delay(4), Duration::from_secs(500));
    }

    #[tokio::test]
    async fn await_receipt_times_out_with_tx_hash() {
        let pending = std::future::pending::<std::result::Result<u64, String>>();
        let err = await_receipt(pending, Duration::from_millis(20), "0xabc")
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("timed out after 20ms"), "{msg}");
        assert!(msg.contains("0xabc"), "{msg}");
        assert!(msg.contains("may still be mined"), "{msg}");
    }

    #[tokio::test]
    async fn await_receipt_returns_value_or_transport_error() {
        let ok = await_receipt(
            async { Ok::<u64, String>(7) },
            Duration::from_secs(1),
            "0x1",
        )
        .await
        .unwrap();
        assert_eq!(ok, 7);

        let err = await_receipt(
            async { Err::<u64, String>("rpc down".into()) },
            Duration::from_secs(1),
            "0x2",
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("waiting for receipt failed: rpc down"));
    }

    #[test]
    fn receipt_timeout_clamps_to_one_second() {
        assert_eq!(receipt_timeout(0), Duration::from_secs(1));
        assert_eq!(receipt_timeout(1), Duration::from_secs(1));
        assert_eq!(receipt_timeout(120), Duration::from_secs(120));
    }

    #[tokio::test(start_paused = true)]
    async fn resilient_loop_retries_transient_errors_then_recovers() {
        let args = test_run_args(false);
        let attempts = Arc::new(AtomicUsize::new(0));
        let started = tokio::time::Instant::now();
        let counter = attempts.clone();
        run_resilient_loop(&args, move || {
            let counter = counter.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                if n <= 2 {
                    Err(anyhow!("transient rpc error {n}"))
                } else {
                    Ok(true)
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        // Failure 1 waits poll (10s), failure 2 waits 20s; the third cycle stops without sleeping.
        assert_eq!(started.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn resilient_loop_caps_backoff_and_resets_after_success() {
        let mut args = test_run_args(false);
        args.poll_seconds = 10;
        args.max_backoff_seconds = 25;
        let attempts = Arc::new(AtomicUsize::new(0));
        let started = tokio::time::Instant::now();
        let counter = attempts.clone();
        // fail, fail, fail, succeed (wait poll), fail, succeed -> stop.
        let script = [false, false, false, true, false, true];
        run_resilient_loop(&args, move || {
            let counter = counter.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                if script[n] {
                    Ok(n == script.len() - 1)
                } else {
                    Err(anyhow!("rpc error at attempt {}", n + 1))
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 6);
        // Delays: 10 + 20 + 25 (capped from 40) + 10 (success poll) + 10 (failures reset) = 75s.
        assert_eq!(started.elapsed(), Duration::from_secs(75));
    }

    #[tokio::test]
    async fn resilient_loop_once_success_stops_and_once_error_returns() {
        let ok_args = test_run_args(true);
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        run_resilient_loop(&ok_args, move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(false)
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        let err_args = test_run_args(true);
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let err = run_resilient_loop(&err_args, move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Err::<bool, _>(anyhow!("rpc unavailable"))
            }
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("rpc unavailable"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cli_parses_receipt_timeout_and_backoff_flags() {
        let cli = Cli::try_parse_from([
            "tideseal-keeper",
            "--engine",
            "0x0000000000000000000000000000000000000001",
            "--receipt-timeout-seconds",
            "45",
            "run",
            "--poll-seconds",
            "5",
            "--max-backoff-seconds",
            "90",
        ])
        .unwrap();
        assert_eq!(cli.receipt_timeout_seconds, 45);
        let Commands::Run {
            poll_seconds,
            max_backoff_seconds,
            ..
        } = cli.command
        else {
            panic!("expected run command");
        };
        assert_eq!(poll_seconds, 5);
        assert_eq!(max_backoff_seconds, 90);
        assert_eq!(test_run_args(false).receipt_timeout_seconds, 120);
    }

    #[test]
    fn epoch_phases() {
        let start = 1_000_000u64;
        let week = 7 * 24 * 60 * 60u64;
        let delay = 1_800u64;

        let early = evaluate_epoch(start + week - 1, start, week, delay, 0).unwrap();
        assert_eq!(early.phase, "too_early");
        assert_eq!(early.seconds_to_next_boundary, Some(1));

        let open = evaluate_epoch(start + week + 10, start, week, delay, 0).unwrap();
        assert_eq!(open.phase, "window_open");
        assert_eq!(open.epoch, Some(1));
        assert_eq!(open.delta_seconds, Some(10));
        assert_eq!(open.next_boundary_timestamp, Some(start + 2 * week));

        let finalized = evaluate_epoch(start + week + 10, start, week, delay, 1).unwrap();
        assert_eq!(finalized.phase, "nothing_to_settle");

        let expired = evaluate_epoch(start + week + delay + 1, start, week, delay, 0).unwrap();
        assert_eq!(expired.phase, "expired");
        assert_eq!(expired.epoch, Some(1));
    }

    #[test]
    fn epoch_second_boundary_jumps_to_latest() {
        let start = 1_000u64;
        let week = 100u64;
        // After three full epochs with nothing finalized, only the latest boundary is settleable.
        let e = evaluate_epoch(start + 3 * week + 5, start, week, 10, 0).unwrap();
        assert_eq!(e.phase, "window_open");
        assert_eq!(e.epoch, Some(3));
        assert_eq!(e.boundary_timestamp, Some(start + 3 * week));
    }
}
