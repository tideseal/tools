// SPDX-License-Identifier: GPL-2.0-or-later
//! Pure-Rust math for TIDESEAL ($TSEA).
//!
//! Mirrors the on-chain Solidity logic so deployment parameters and founder-pool
//! numbers can be generated and checked offline without trusting floating point
//! where integer math matters:
//! - [`tick_to_sqrt_x96`]: exact port of Uniswap v3-core `TickMath.getSqrtRatioAtTick`.
//!   The algorithm and constants come from Uniswap v3-core (GPL-2.0-or-later). This crate is
//!   licensed `GPL-2.0-or-later` (see `crates/tideseal-core/LICENSE` and README); keep the
//!   attribution and GPL notice when redistributing the port or binaries linked with it.
//! - [`bootstrap_params`]: tick range, initial `sqrtPriceX96` and redeem strike price
//!   from FDV targets and a BNB/USD snapshot.
//! - [`month_index`], [`redeem_eligibility`], [`redeem_exercise_allowance`], [`redeem_exercise`],
//!   [`redeem_remaining`], [`redeem_expiry_burnable`], [`redeem_tranche_vested`],
//!   [`redeem_entitlement`], [`commitment_tranche`], [`commitment_vested`],
//!   [`commitment_claimable`]: founder pool schedule helpers (tokenomics S5-flex: Redeem
//!   exercise window months 13..=60 with cumulative eligibility and per-exercise 12+48 month
//!   tranche vesting; Commitment 36-month cliff plus 60 monthly tranches in months 37..=96).
//! - [`bp1_burn`]: FounderPool pro-rata burn (BP1) math.
//! - [`mean_tick`], [`quote_at_tick`], [`tide_engine_quote`]: BurnEngine TWAP mean tick and
//!   exact-output quote math.
//!
//! Nothing here performs network calls or handles private keys.

use std::collections::BTreeMap;

use num_bigint::BigUint;
use num_traits::{ToPrimitive, Zero};
use serde::{Deserialize, Serialize};

pub const MAX_TICK: i32 = 887_272;
/// `month_index` caps at 120 months so the latest full-vest point (exercise at m60, k=60 -> m120)
/// is representable; months beyond 120 read as 120 (fully vested, exercise closed).
pub const MAX_MONTHS: u64 = 120;
pub const MONTH_SECS: u64 = 30 * 24 * 60 * 60;
/// Initial Redeem bucket: 5,000,000 TSEA (0.5% of 1,000,000,000 supply).
pub const REDEEM_BUCKET: u128 = 5_000_000 * WAD;
/// Initial Commitment bucket: 35,000,000 TSEA (3.5% of 1,000,000,000 supply).
/// Founder pool = 0.5% Redeem + 3.5% Commitment = 4% (40,000,000 TSEA); LP = 96% (960,000,000).
pub const COMMITMENT_BUCKET: u128 = 35_000_000 * WAD;
/// Full months after launch through which Redeem exercise eligibility is zero (months 0..=12).
pub const REDEEM_CLIFF_MONTHS: u64 = 12;
/// Redeem eligibility accrues linearly over months 13..=60 (48 months) to the full bucket.
pub const REDEEM_ELIGIBILITY_MONTHS: u64 = 48;
/// Last month in which Redeem can be exercised (window is months 13..=60 inclusive).
pub const REDEEM_FINAL_EXERCISE_MONTH: u64 = 60;
/// First month after the Redeem exercise window closes (m >= 61: unexercised Redeem burnable).
pub const REDEEM_EXPIRY_MONTH: u64 = 61;
/// Per-tranche Redeem vesting: zero through k <= 12 months after the exercise month.
pub const REDEEM_TRANCHE_CLIFF_MONTHS: u64 = 12;
/// Per-tranche Redeem vesting: linear over k = 13..=59 and full (48/48) at k >= 60.
pub const REDEEM_TRANCHE_VEST_MONTHS: u64 = 48;
/// Commitment cliff: no vested value and no claims during months 0..=36 (36 full months).
pub const COMMITMENT_LOCK_MONTHS: u64 = 36;
/// First month in which Commitment vests/becomes claimable and transferable (m >= 37).
pub const COMMITMENT_CLAIM_START_MONTH: u64 = 37;
/// Number of monthly Commitment tranches (months 37..=96).
pub const COMMITMENT_TRANCHES: u64 = 60;
/// Month in which Commitment is fully vested; the m96 tranche takes all remaining unvested tokens.
pub const COMMITMENT_FULL_MONTH: u64 = 96;
pub const BPS: u128 = 10_000;
pub const WAD: u128 = 1_000_000_000_000_000_000;
/// PancakeSwap v3 pool fee tier 2500 = 0.25%, expressed in bps.
pub const POOL_FEE_BPS: u128 = 25;
pub const MIN_TICK: i32 = -MAX_TICK;
pub const MIN_TICK_I24: i32 = -8_388_608;
pub const MAX_TICK_I24: i32 = 8_388_607;

/// Multiplicative constants for bits 0x2 .. 0x80000 of Uniswap v3-core TickMath.
const TICK_MATH_MAGIC: [&str; 19] = [
    "fff97272373d413259a46990580e213a",
    "fff2e50f5f656932ef12357cf3c7fdcc",
    "ffe5caca7e10e4e61c3624eaa0941cd0",
    "ffcb9843d60f6159c9db58835c926644",
    "ff973b41fa98c081472e6896dfb254c0",
    "ff2ea16466c96a3843ec78b326b52861",
    "fe5dee046a99a2a811c461f1969c3053",
    "fcbe86c7900a88aedcffc83b479aa3a4",
    "f987a7253ac413176f2b074cf7815e54",
    "f3392b0822b70005940c7a398e4b70f3",
    "e7159475a2c29b7443b29c7fa6e889d9",
    "d097f3bdfd2022b8845ad8f792aa5825",
    "a9f746462d870fdf8a65dc1f90e061e5",
    "70d869a156d2a1b890bb3df62baf32f7",
    "31be135f97d08fd981231505542fcfa6",
    "9aa508b5b7a84e1c677de54f3e99bc9",
    "5d6af8dedb81196699c329225ee604",
    "2216e584f5fa1ea926041bedfe98",
    "48a170391f7dc42444e8fa2",
];

fn magic(i: usize) -> BigUint {
    BigUint::parse_bytes(TICK_MATH_MAGIC[i].as_bytes(), 16).expect("valid hex constant")
}

/// Exact `sqrt(1.0001^tick) * 2^96` (round up if any remainder), matching Solidity TickMath.
pub fn tick_to_sqrt_x96(tick: i32) -> Result<BigUint, String> {
    if !(-MAX_TICK..=MAX_TICK).contains(&tick) {
        return Err(format!("tick out of range: {tick}"));
    }
    let abs = tick.unsigned_abs();
    let mut ratio: BigUint = if abs & 0x1 != 0 {
        BigUint::parse_bytes(b"fffcb933bd6fad37aa2d162d1a594001", 16).unwrap()
    } else {
        BigUint::from(1u8) << 128
    };

    for (i, _) in TICK_MATH_MAGIC.iter().enumerate() {
        let bit = 1u32 << (i + 1); // 0x2, 0x4, ..., 0x80000
        if abs & bit != 0 {
            ratio = (ratio * magic(i)) >> 128;
        }
    }

    if tick > 0 {
        ratio = ((BigUint::from(1u8) << 256) - 1u8) / ratio;
    }

    let mask: BigUint = (BigUint::from(1u8) << 32) - BigUint::from(1u8);
    let low32: BigUint = &ratio & &mask;
    let sqrt: BigUint = (ratio >> 32)
        + if low32.is_zero() {
            BigUint::ZERO
        } else {
            BigUint::from(1u8)
        };
    Ok(sqrt)
}

/// Arithmetic-mean tick of a cumulative tick delta over `window` seconds, rounded toward
/// negative infinity, matching BurnEngine `_meanTick`. The result must fit in int24.
pub fn mean_tick(delta_cum: i128, window: u64) -> Result<i32, String> {
    if window == 0 {
        return Err("window must be > 0".into());
    }
    let w = window as i128;
    let mut t = delta_cum / w;
    if delta_cum < 0 && delta_cum % w != 0 {
        t -= 1;
    }
    if !(i128::from(MIN_TICK_I24)..=i128::from(MAX_TICK_I24)).contains(&t) {
        return Err(format!("mean tick out of int24 range: {t}"));
    }
    Ok(t as i32)
}

/// Exact BurnEngine `_quoteAtTick` quote as a `BigUint`, mirroring Solidity's low- and
/// high-ratio branches and their two-step floor arithmetic.
///
/// Solidity returns `uint256` and `Math.mulDiv` reverts if the result exceeds `uint256`; at
/// extreme ticks an arbitrary `u128` base amount can overflow, so the explicit bound check mirrors
/// that revert. `quote_at_tick` / `tide_engine_quote` saturate or cap for the engine's reachable range.
fn quote_at_tick_exact(
    tick: i32,
    base_amount: u128,
    base_is_token0: bool,
) -> Result<BigUint, String> {
    let s = tick_to_sqrt_x96(tick)?;
    let s2 = &s * &s;
    let one_192 = BigUint::from(1u8) << 192;
    let u128_max = BigUint::from(u128::MAX);
    let base = BigUint::from(base_amount);
    let out: BigUint = if base_is_token0 {
        if s <= u128_max {
            (&s2 * &base) / &one_192
        } else {
            // High-ratio branch (mirrors Uniswap OracleLibrary / BurnEngine `_quoteAtTick`):
            // ratioX128Out = floor(s * s / 2^64), then floor(ratioX128Out * base / 2^128).
            let ratio_x128_out = &s2 >> 64;
            (ratio_x128_out * &base) >> 128
        }
    } else if s <= u128_max {
        (&base * &one_192) / &s2
    } else {
        // High-ratio denominator branch: ratioX128In = floor(s * s / 2^64), then
        // floor(base * 2^128 / ratioX128In).
        let ratio_x128_in = &s2 >> 64;
        (&base << 128) / ratio_x128_in
    };
    if out >= (BigUint::from(1u8) << 256) {
        return Err("quote overflow".to_string());
    }
    Ok(out)
}

/// Quote `base_amount` of base token in quote token at `tick`, matching BurnEngine
/// `_quoteAtTick`. `base_is_token0` is true when the base token address sorts before the
/// quote token address (baseToken < quoteToken in Solidity).
///
/// The Solidity high-ratio branch is used when `sqrtRatioX96 > uint128::MAX` (ticks 443637 and
/// above): `ratioX128 = floor(s * s / 2^64)` with a `2^128` denominator, applying both floors
/// separately. Solidity returns a `uint256`; because this helper returns `u128`, exact quotes
/// above `u128::MAX` saturate to `u128::MAX`. [`tide_engine_quote`] then applies `min(max_buy)`,
/// matching on-chain output for extreme ticks where BurnEngine caps the quote by
/// `maxBuyPerEpoch` (callers should still clamp the tick to `[tickLower, tickUpper]` first, as
/// `settleEpoch` does).
pub fn quote_at_tick(tick: i32, base_amount: u128, base_is_token0: bool) -> Result<u128, String> {
    let out = quote_at_tick_exact(tick, base_amount, base_is_token0)?;
    Ok(out.to_u128().unwrap_or(u128::MAX))
}

/// TSEA output quoted by Tide Engine for a WBNB `spend` at `mean_tick`, after deducting the
/// 0.25% pool fee, holding back `max_slippage_bps` for price impact (the `effectiveIn` headroom),
/// and applying the hard `max_buy` cap. `token_is_token0` tells whether TSEA sorts before WBNB
/// (BurnEngine `tokenIsToken0`). `mean_tick` must already be clamped to `[tickLower, tickUpper]`
/// as `BurnEngine.settleEpoch()` does before normalization, breaker and quote evaluation.
pub fn tide_engine_quote(
    mean_tick: i32,
    spend: u128,
    token_is_token0: bool,
    max_buy: u128,
    max_slippage_bps: u128,
) -> Result<u128, String> {
    if max_slippage_bps > BPS {
        return Err("max_slippage_bps > BPS".into());
    }
    let spend_after_fee = spend
        .checked_mul(BPS - POOL_FEE_BPS)
        .ok_or_else(|| "spend overflow".to_string())?
        / BPS;
    let effective_in = spend_after_fee
        .checked_mul(BPS - max_slippage_bps)
        .ok_or_else(|| "effective input overflow".to_string())?
        / BPS;
    // WBNB is token0 exactly when TSEA is token1.
    let quote = quote_at_tick(mean_tick, effective_in, !token_is_token0)?;
    Ok(quote.min(max_buy))
}

/// Floor `log_1.0001(price)` then floor to a multiple of `spacing`.
pub fn align_tick(price: f64, spacing: i64) -> Result<i32, String> {
    align_tick_impl(price, spacing, false)
}

/// Ceil `log_1.0001(price)` then ceil to a multiple of `spacing`.
pub fn align_tick_ceil(price: f64, spacing: i64) -> Result<i32, String> {
    align_tick_impl(price, spacing, true)
}

fn align_tick_impl(price: f64, spacing: i64, ceil: bool) -> Result<i32, String> {
    if !(price.is_finite() && price > 0.0) {
        return Err(format!("invalid price: {price}"));
    }
    if spacing <= 0 {
        return Err("tick spacing must be > 0".into());
    }
    let raw_f = price.ln() / 1.0001_f64.ln();
    let aligned = if ceil {
        let raw = raw_f.ceil() as i64;
        ((raw + spacing - 1).div_euclid(spacing)) * spacing
    } else {
        let raw = raw_f.floor() as i64;
        raw.div_euclid(spacing) * spacing
    };
    if aligned < -(MAX_TICK as i64) || aligned > MAX_TICK as i64 {
        return Err(format!("aligned tick out of range: {aligned}"));
    }
    Ok(aligned as i32)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapParams {
    pub fdv_start_usd: f64,
    pub fdv_end_usd: f64,
    pub bnb_usd: f64,
    pub supply_tokens: f64,
    pub token_is_token0: bool,
    pub tick_spacing: i64,
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub expected_tick: i32,
    pub sqrt_price_x96: String,
    /// Effective strike in BNB wei per 1 whole TSEA at `expected_tick` (exact integer quote).
    pub strike_per_token_wei: String,
    pub start_price_usd: f64,
    pub start_price_wbnb: f64,
    /// Actual initial FDV after tick alignment (≤ target; token1 is ceil-aligned so it cannot exceed target).
    pub effective_fdv_start_usd: f64,
    /// Actual upper-bound FDV after tick alignment (≤ target for both token orientations).
    pub effective_fdv_end_usd: f64,
}

/// Generate Bootstrap deployment parameters.
///
/// `token_is_token0` must match the on-chain address ordering (TSEA address < WBNB address).
/// For TSEA = token0 the single-sided position starts at `tick_lower`; for TSEA = token1 it starts at `tick_upper`.
/// Both orientations round FDV **down** (≤ target): token0 floors the WBNB-per-TSEA tick, token1 ceils the
/// inverted TSEA-per-WBNB tick. `strike_per_token_wei` is derived from the effective launch tick, not the target.
pub fn bootstrap_params(
    fdv_start_usd: f64,
    fdv_end_usd: f64,
    bnb_usd: f64,
    supply_tokens: f64,
    token_is_token0: bool,
    tick_spacing: i64,
) -> Result<BootstrapParams, String> {
    if !(fdv_start_usd > 0.0 && fdv_end_usd > fdv_start_usd) {
        return Err("need 0 < fdv_start_usd < fdv_end_usd".into());
    }
    if !(bnb_usd > 0.0 && supply_tokens > 0.0) {
        return Err("bnb_usd and supply_tokens must be > 0".into());
    }

    let start_price_usd = fdv_start_usd / supply_tokens;
    let end_price_usd = fdv_end_usd / supply_tokens;
    let start_price_wbnb = start_price_usd / bnb_usd;
    let end_price_wbnb = end_price_usd / bnb_usd;

    let (tick_lower, tick_upper, expected_tick) = if token_is_token0 {
        let lower = align_tick(start_price_wbnb, tick_spacing)?;
        let upper = align_tick(end_price_wbnb, tick_spacing)?;
        (lower, upper, lower)
    } else {
        // For TSEA = token1 the pool price is TSEA per WBNB, so rounding FDV down means ceiling the tick.
        let upper = align_tick_ceil(1.0 / start_price_wbnb, tick_spacing)?;
        let lower = align_tick_ceil(1.0 / end_price_wbnb, tick_spacing)?;
        (lower, upper, upper)
    };
    if tick_upper <= tick_lower {
        return Err("tick_upper <= tick_lower; widen the FDV range".into());
    }

    let sqrt = tick_to_sqrt_x96(expected_tick)?;
    // Base = 1 TSEA; quote = WBNB. If TSEA is token0 then base is token0.
    let strike_wei = quote_at_tick(expected_tick, WAD, token_is_token0)?;

    let end_price_wbnb_effective = if token_is_token0 {
        let t = tick_upper;
        // price = token1/token0 = WBNB per TSEA = 1.0001^tick
        (1.0001_f64).powi(t)
    } else {
        let t = tick_lower;
        // price = token1/token0 = TSEA per WBNB; WBNB per TSEA = 1 / 1.0001^tick
        (1.0001_f64).powi(-t)
    };
    let effective_start_price_wbnb = strike_wei as f64 / WAD as f64;
    let effective_fdv_start_usd = effective_start_price_wbnb * bnb_usd * supply_tokens;
    let effective_fdv_end_usd = end_price_wbnb_effective * bnb_usd * supply_tokens;

    Ok(BootstrapParams {
        fdv_start_usd,
        fdv_end_usd,
        bnb_usd,
        supply_tokens,
        token_is_token0,
        tick_spacing,
        tick_lower,
        tick_upper,
        expected_tick,
        sqrt_price_x96: sqrt.to_string(),
        strike_per_token_wei: strike_wei.to_string(),
        start_price_usd,
        start_price_wbnb,
        effective_fdv_start_usd,
        effective_fdv_end_usd,
    })
}

/// Completed 30-day months since `launch_ts`, capped at 120.
pub fn month_index(launch_ts: u64, now_ts: u64) -> u64 {
    if now_ts <= launch_ts {
        0
    } else {
        ((now_ts - launch_ts) / MONTH_SECS).min(MAX_MONTHS)
    }
}

/// Redeem exercise window status for a month (S5-flex):
/// - months 0..=12: `BeforeCliff` (no eligibility, no exercise);
/// - months 13..=60: `Open` (m60 is the final exercise month);
/// - months 61+: `Closed` (unexercised Redeem is burnable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedeemExerciseWindow {
    BeforeCliff,
    Open,
    Closed,
}

/// Classify `month` against the S5-flex Redeem exercise window.
pub fn redeem_exercise_window(month: u64) -> RedeemExerciseWindow {
    if month <= REDEEM_CLIFF_MONTHS {
        RedeemExerciseWindow::BeforeCliff
    } else if month <= REDEEM_FINAL_EXERCISE_MONTH {
        RedeemExerciseWindow::Open
    } else {
        RedeemExerciseWindow::Closed
    }
}

/// Cumulative Redeem eligibility in token wei for `month` (S5-flex, no per-month expiry):
/// - `0` for `month <= 12`;
/// - `floor(redeem_bucket * (month - 12) / 48)` for `month` in `13..=59`;
/// - `redeem_bucket` for `month >= 60`.
///
/// `redeem_bucket` is 5,000,000 TSEA ([`REDEEM_BUCKET`]) at deployment. Unused eligibility
/// carries forward: cumulative exercised can never exceed this value.
pub fn redeem_eligibility(redeem_bucket: u128, month: u64) -> u128 {
    if month <= REDEEM_CLIFF_MONTHS {
        0
    } else if month >= REDEEM_FINAL_EXERCISE_MONTH {
        redeem_bucket
    } else {
        (BigUint::from(redeem_bucket) * BigUint::from(month - REDEEM_CLIFF_MONTHS)
            / BigUint::from(REDEEM_ELIGIBILITY_MONTHS))
        .to_u128()
        .unwrap_or(0)
    }
}

/// Remaining Redeem bucket in token wei: `redeem_bucket - cumulative_exercised - burns`, where
/// `burns` covers BP1 and any expiry burns already applied. Errors if the sum exceeds the bucket.
pub fn redeem_remaining(
    redeem_bucket: u128,
    cumulative_exercised: u128,
    burns: u128,
) -> Result<u128, String> {
    let used = cumulative_exercised
        .checked_add(burns)
        .ok_or_else(|| "exercised + burns overflow".to_string())?;
    redeem_bucket.checked_sub(used).ok_or_else(|| {
        format!("exercised + burns ({used}) exceeds redeem bucket ({redeem_bucket})")
    })
}

/// Redeem exercise allowance still available at `month`, in token wei:
/// `min(cumulative eligibility - cumulative exercised, redeem_remaining)` (saturating), and zero
/// whenever the exercise window is not open (`month <= 12` or `month >= 61`). `burns` is the
/// Redeem already burned by BP1 / expiry (see [`redeem_remaining`]).
pub fn redeem_exercise_allowance(
    redeem_bucket: u128,
    cumulative_exercised: u128,
    burns: u128,
    month: u64,
) -> Result<u128, String> {
    let remaining = redeem_remaining(redeem_bucket, cumulative_exercised, burns)?;
    if redeem_exercise_window(month) != RedeemExerciseWindow::Open {
        return Ok(0);
    }
    let schedule_allowance =
        redeem_eligibility(redeem_bucket, month).saturating_sub(cumulative_exercised);
    Ok(schedule_allowance.min(remaining))
}

/// Validate a Redeem exercise of `amount` at `month` and return the new cumulative exercised
/// amount. The window is months 13..=60 inclusive; `amount` must be > 0, the resulting cumulative
/// exercised must not exceed [`redeem_eligibility`] for `month`, and `amount` cannot exceed the
/// current [`redeem_remaining`] after `burns`.
pub fn redeem_exercise(
    redeem_bucket: u128,
    cumulative_exercised: u128,
    burns: u128,
    month: u64,
    amount: u128,
) -> Result<u128, String> {
    let remaining = redeem_remaining(redeem_bucket, cumulative_exercised, burns)?;
    match redeem_exercise_window(month) {
        RedeemExerciseWindow::BeforeCliff => {
            return Err(format!(
                "redeem exercise window is not open before month 13 (month {month})"
            ))
        }
        RedeemExerciseWindow::Closed => {
            return Err(format!(
                "redeem exercise window closed after month 60 (month {month})"
            ))
        }
        RedeemExerciseWindow::Open => {}
    }
    if amount == 0 {
        return Err("redeem exercise amount must be > 0".into());
    }
    let eligible = redeem_eligibility(redeem_bucket, month);
    let after = cumulative_exercised
        .checked_add(amount)
        .ok_or_else(|| "cumulative exercised overflow".to_string())?;
    if after > eligible {
        return Err(format!(
            "exercise of {amount} would make cumulative exercised {after} exceed eligibility {eligible} at month {month}"
        ));
    }
    if amount > remaining {
        return Err(format!(
            "exercise of {amount} exceeds redeem remaining {remaining} at month {month}"
        ));
    }
    Ok(after)
}

/// Unexercised Redeem that becomes burnable after the exercise window: all `redeem_remaining`
/// from month 61 onward, zero through month 60. Commitment is unaffected.
pub fn redeem_expiry_burnable(redeem_remaining: u128, month: u64) -> u128 {
    if month >= REDEEM_EXPIRY_MONTH {
        redeem_remaining
    } else {
        0
    }
}

/// Cost in BNB wei = tokensWei * strikePerTokenWei / 1e18.
pub fn redeem_cost(tokens_wei: u128, strike_per_token_wei: u128) -> Result<u128, String> {
    let prod = BigUint::from(tokens_wei) * BigUint::from(strike_per_token_wei);
    let cost = prod / BigUint::from(WAD);
    cost.to_u128()
        .ok_or_else(|| "redeem cost overflow".to_string())
}

/// Per-tranche Redeem vesting numerator over 48 for `k = months since exercise` (S5-flex):
/// - `0` for `k <= 12`;
/// - `k - 12` for `k` in `13..=59`;
/// - `48` for `k >= 60`.
///
/// An exercise at month 13 first has a non-zero value at month 26 (k=13) and is fully vested at
/// month 73 (k=60); an exercise at month 60 first has value at month 73 and is full at month 120.
pub fn redeem_tranche_vest_numerator(months_since_exercise: u64) -> u64 {
    if months_since_exercise <= REDEEM_TRANCHE_CLIFF_MONTHS {
        0
    } else if months_since_exercise >= REDEEM_TRANCHE_CLIFF_MONTHS + REDEEM_TRANCHE_VEST_MONTHS {
        REDEEM_TRANCHE_VEST_MONTHS
    } else {
        months_since_exercise - REDEEM_TRANCHE_CLIFF_MONTHS
    }
}

/// Vested entitlement in token wei of one Redeem exercise tranche:
/// `floor(tranche_amount * V(month - exercise_month) / 48)`. `exercise_month` must be in
/// `13..=60` and `month` cannot precede it.
pub fn redeem_tranche_vested(
    tranche_amount: u128,
    exercise_month: u64,
    month: u64,
) -> Result<u128, String> {
    if !(REDEEM_CLIFF_MONTHS + 1..=REDEEM_FINAL_EXERCISE_MONTH).contains(&exercise_month) {
        return Err(format!(
            "tranche exercise month must be in 13..=60, got {exercise_month}"
        ));
    }
    if month < exercise_month {
        return Err(format!(
            "current month {month} is before tranche exercise month {exercise_month}"
        ));
    }
    let numerator = redeem_tranche_vest_numerator(month - exercise_month) as u128;
    Ok((BigUint::from(tranche_amount) * BigUint::from(numerator)
        / BigUint::from(REDEEM_TRANCHE_VEST_MONTHS))
    .to_u128()
    .unwrap_or(0))
}

/// Total Redeem entitlement in token wei at `month`: `sum floor(tranche_amount * V(k) / 48)`
/// over exercised tranches `(exercise_month, amount)`.
///
/// Same-month exercises are merged (amounts summed) before the floor division, mirroring on-chain
/// storage where same-month exercises share one tranche; passing duplicates therefore yields the
/// same result as passing the merged tranche. Each `exercise_month` must be in `13..=60`, each
/// amount must be > 0, and `month` cannot precede any exercise month.
pub fn redeem_entitlement(tranches: &[(u64, u128)], month: u64) -> Result<u128, String> {
    let mut merged: BTreeMap<u64, u128> = BTreeMap::new();
    for &(exercise_month, amount) in tranches {
        if !(REDEEM_CLIFF_MONTHS + 1..=REDEEM_FINAL_EXERCISE_MONTH).contains(&exercise_month) {
            return Err(format!(
                "tranche exercise month must be in 13..=60, got {exercise_month}"
            ));
        }
        if amount == 0 {
            return Err("tranche amount must be > 0".into());
        }
        if month < exercise_month {
            return Err(format!(
                "current month {month} is before tranche exercise month {exercise_month}"
            ));
        }
        let entry = merged.entry(exercise_month).or_insert(0);
        *entry = entry
            .checked_add(amount)
            .ok_or_else(|| "same-month tranche amount overflow".to_string())?;
    }
    let mut total: u128 = 0;
    for (exercise_month, amount) in merged {
        let vested = redeem_tranche_vested(amount, exercise_month, month)?;
        total = total
            .checked_add(vested)
            .ok_or_else(|| "redeem entitlement overflow".to_string())?;
    }
    Ok(total)
}

/// Redeem tokens claimable now: total entitlement minus already released tokens (saturating).
pub fn redeem_claimable(entitlement: u128, released: u128) -> u128 {
    entitlement.saturating_sub(released)
}

/// Commitment tranche vested in `month` (S5-flex): `floor(commitment_remaining / (97 - month))`
/// for `month` in `37..=96`. The final tranche at month 96 divides by 1 and takes all remaining
/// unvested Commitment, so Commitment is fully vested at month 96. Errors outside 37..=96.
pub fn commitment_tranche(commitment_remaining: u128, month: u64) -> Result<u128, String> {
    if !(COMMITMENT_CLAIM_START_MONTH..=COMMITMENT_FULL_MONTH).contains(&month) {
        return Err(format!(
            "commitment tranche month must be in 37..=96, got {month}"
        ));
    }
    Ok(commitment_remaining / (COMMITMENT_FULL_MONTH + 1 - month) as u128)
}

/// Cumulative Commitment vested in token wei at `month` (S5-flex, untouched bucket):
/// zero for `month <= 36`; then monthly tranches for months 37..=min(month, 96), each
/// `floor(remaining / (97 - m))`, full at month 96. This mirrors a month-by-month on-chain
/// vesting loop, including floor rounding; BP1 burns reduce the on-chain unvested bucket but do
/// not change this schedule projection.
pub fn commitment_vested(commitment_total: u128, month: u64) -> u128 {
    if month < COMMITMENT_CLAIM_START_MONTH {
        return 0;
    }
    let end = month.min(COMMITMENT_FULL_MONTH);
    let mut remaining = commitment_total;
    let mut vested: u128 = 0;
    for m in COMMITMENT_CLAIM_START_MONTH..=end {
        let tranche = remaining / (COMMITMENT_FULL_MONTH + 1 - m) as u128;
        remaining -= tranche;
        vested += tranche;
    }
    vested
}

/// Commitment claimable: zero before month 37 (cliff), then `commitment_vested - claimed`
/// (saturating).
pub fn commitment_claimable(commitment_vested: u128, commitment_claimed: u128, month: u64) -> u128 {
    if month < COMMITMENT_CLAIM_START_MONTH {
        0
    } else {
        commitment_vested.saturating_sub(commitment_claimed)
    }
}

/// Commitment is claimable and transferable from month 37 onward (S5-flex).
pub fn commitment_transferable(month: u64) -> bool {
    month >= COMMITMENT_CLAIM_START_MONTH
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Bp1Result {
    pub x: String,
    pub x_redeem: String,
    pub x_commitment: String,
    pub redeem_remaining_after: String,
    pub commitment_unvested_after: String,
    pub pool_after: String,
    pub supply_after: String,
}

fn to_u128_big(v: BigUint) -> Result<u128, String> {
    v.to_u128()
        .ok_or_else(|| "value does not fit u128".to_string())
}

/// FounderPool BP1: x = pool * engineBurned / (supplyBefore - pool), split pro-rata over current
/// redeemRemaining and commitmentUnvested balances.
///
/// `pool` must equal `redeem_remaining + commitment_unvested`. `supply_before` is totalSupply before
/// BurnEngine's own burn; after BurnEngine burns `engine_burned`, BurnEngine calls FounderPool.
pub fn bp1_burn(
    supply_before: u128,
    pool: u128,
    redeem_remaining: u128,
    commitment_unvested: u128,
    engine_burned: u128,
) -> Result<Bp1Result, String> {
    if pool != redeem_remaining.saturating_add(commitment_unvested) {
        return Err("pool != redeem_remaining + commitment_unvested".into());
    }
    if engine_burned == 0 || pool == 0 {
        // FounderPool.onProtocolBurn returns early here, but BurnEngine has already burned
        // `engine_burned` TSEA, so total supply still drops by that amount.
        return Ok(Bp1Result {
            x: "0".into(),
            x_redeem: "0".into(),
            x_commitment: "0".into(),
            redeem_remaining_after: redeem_remaining.to_string(),
            commitment_unvested_after: commitment_unvested.to_string(),
            pool_after: pool.to_string(),
            supply_after: supply_before.saturating_sub(engine_burned).to_string(),
        });
    }
    if supply_before <= pool || engine_burned >= supply_before {
        return Err("invalid supply/burn values".into());
    }

    let big = |v: u128| BigUint::from(v);
    let supply_after_engine = big(supply_before) - big(engine_burned);
    if supply_after_engine < big(pool) {
        return Err("supply after engine burn is below pool".into());
    }

    let x_big = (big(pool) * big(engine_burned)) / (big(supply_before) - big(pool));
    let x = if x_big > big(pool) {
        pool
    } else {
        to_u128_big(x_big)?
    };

    let xt_big = (big(x) * big(redeem_remaining)) / big(pool);
    let x_redeem = if xt_big > big(redeem_remaining) {
        redeem_remaining
    } else {
        to_u128_big(xt_big)?
    };
    let mut x_commitment = x - x_redeem;
    let mut x_redeem = x_redeem;
    if x_commitment > commitment_unvested {
        x_commitment = commitment_unvested;
        x_redeem = x - x_commitment;
    }

    let redeem_remaining_after = redeem_remaining - x_redeem;
    let commitment_unvested_after = commitment_unvested - x_commitment;
    let pool_after = pool - x;
    let supply_after = supply_before - engine_burned - x;

    Ok(Bp1Result {
        x: x.to_string(),
        x_redeem: x_redeem.to_string(),
        x_commitment: x_commitment.to_string(),
        redeem_remaining_after: redeem_remaining_after.to_string(),
        commitment_unvested_after: commitment_unvested_after.to_string(),
        pool_after: pool_after.to_string(),
        supply_after: supply_after.to_string(),
    })
}

/// Parse a human TSEA amount (up to 18 decimals) into token wei.
pub fn parse_tokens(s: &str) -> Result<u128, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty amount".into());
    }
    let (int_part, frac_part) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    if frac_part.len() > 18 {
        return Err("more than 18 decimals".into());
    }
    let int: u128 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().map_err(|_| "bad integer part")?
    };
    let mut frac: u128 = if frac_part.is_empty() {
        0
    } else {
        frac_part.parse().map_err(|_| "bad fraction")?
    };
    for _ in frac_part.len()..18 {
        frac = frac.checked_mul(10).ok_or("overflow")?;
    }
    int.checked_mul(WAD)
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| "amount overflow".into())
}

/// Format token wei as a decimal TSEA amount (no thousands separators, trailing zeros trimmed).
pub fn format_tokens(wei: u128) -> String {
    let int = wei / WAD;
    let frac = wei % WAD;
    if frac == 0 {
        return int.to_string();
    }
    let frac_str = format!("{frac:018}");
    format!("{int}.{}", frac_str.trim_end_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_math_matches_bsc_fork_values() {
        // sqrtPriceX96 observed on a real BSC fork for the initial tick in the Bootstrap fork test.
        assert_eq!(
            tick_to_sqrt_x96(-137300).unwrap().to_string(),
            "82717428958085900124796475"
        );
        assert_eq!(
            tick_to_sqrt_x96(0).unwrap().to_string(),
            "79228162514264337593543950336"
        );
        assert!(tick_to_sqrt_x96(MAX_TICK + 1).is_err());
    }

    #[test]
    fn bootstrap_params_token0_match_contract_fork() {
        // Bootstrap deployment example: FDV $50k at BNB $458, TSEA = token0, active v1.5 LP
        // upper range ~$10B (tick_upper -38250; launch sqrt/strike unchanged).
        let p =
            bootstrap_params(50_000.0, 10_000_000_000.0, 458.0, 1_000_000_000.0, true, 50).unwrap();
        assert_eq!(p.tick_lower, -160350);
        assert_eq!(p.tick_upper, -38250);
        assert_eq!(p.expected_tick, -160350);
        assert_eq!(p.sqrt_price_x96, "26127488260606905400530315");
        // Effective tick -160350 gives FDV $49,808.29 and strike 0.000000108751725172 BNB.
        assert_eq!(p.strike_per_token_wei, "108751725172");
        assert!((p.effective_fdv_start_usd - 49_808.29).abs() < 0.1);
        // Effective upper FDV at tick -38250 is ~$9.99475B (<= $10B target).
        assert!((p.effective_fdv_end_usd - 9_994_754_659.88).abs() < 1.0);
        assert!(p.effective_fdv_end_usd <= p.fdv_end_usd);
    }

    #[test]
    fn bootstrap_params_token1_rounds_fdv_down() {
        // Token1 is ceil-aligned so effective FDV never exceeds the $50k / $10B targets.
        let p = bootstrap_params(
            50_000.0,
            10_000_000_000.0,
            458.0,
            1_000_000_000.0,
            false,
            50,
        )
        .unwrap();
        assert_eq!(p.tick_lower, 38250);
        assert_eq!(p.tick_upper, 160350);
        assert_eq!(p.expected_tick, 160350);
        assert_eq!(p.sqrt_price_x96, "240248954387660391812425877369667");
        assert_eq!(p.strike_per_token_wei, "108751725172");
        assert!((p.effective_fdv_start_usd - 49_808.29).abs() < 0.1);
        assert!((p.effective_fdv_end_usd - 9_994_754_659.88).abs() < 1.0);
        assert!(p.effective_fdv_start_usd <= p.fdv_start_usd);
        assert!(p.effective_fdv_end_usd <= p.fdv_end_usd);
    }

    #[test]
    fn align_tick_ceil_checks() {
        // TSEA-per-WBNB target for a $50k FDV; ceil to 160350 so FDV stays below target.
        let raw = 1.0 / (0.00005 / 458.0);
        let ceil = align_tick_ceil(raw, 50).unwrap();
        assert_eq!(ceil, 160350);
        assert_eq!(
            align_tick_ceil(1.0001_f64.powi(160300), 50).unwrap(),
            160300
        );
        // Token0 floors the WBNB-per-TSEA tick; a price just above 1.0001^-160350 floors to -160350.
        let price_token0 = 1.0001_f64.powf(-160349.5);
        assert_eq!(align_tick(price_token0, 50).unwrap(), -160350);
    }

    #[test]
    fn mean_tick_floor_division() {
        assert_eq!(mean_tick(3_600 * 123, 3_600).unwrap(), 123);
        assert_eq!(mean_tick(7_199, 3_600).unwrap(), 1);
        assert_eq!(mean_tick(-1, 3_600).unwrap(), -1);
        assert_eq!(mean_tick(-3_600, 3_600).unwrap(), -1);
        assert_eq!(mean_tick(-3_601, 3_600).unwrap(), -2);
        assert!(mean_tick(0, 0).is_err());
        assert!(mean_tick(i128::from(i32::MAX) * 3_600, 3_600).is_err());
    }

    #[test]
    fn quote_matches_burn_engine_solidity_vector() {
        // BurnEngine.t.sol test_SettleEpochBuysBurnsAndNotifies: TSEA = token1, WBNB = token0,
        // meanTick = 138155, spend = 0.25 WBNB -> 249375000000000000 after the 0.25% fee.
        let spend_after_fee = 249_375_000_000_000_000u128;
        let out = quote_at_tick(138_155, spend_after_fee, true).unwrap();
        assert_eq!(out, 249_200_177_882_703_869_728_427);
        let back = quote_at_tick(138_155, out, false).unwrap();
        assert!(back.abs_diff(spend_after_fee) <= 2, "back={back}");

        assert_eq!(quote_at_tick(0, 123_456, true).unwrap(), 123_456);
        assert_eq!(quote_at_tick(0, 123_456, false).unwrap(), 123_456);

        let max_buy = 5_000_000 * WAD;
        // max_slippage_bps = 0 reproduces the pre-headroom quote.
        assert_eq!(
            tide_engine_quote(138_155, 250_000_000_000_000_000, false, max_buy, 0).unwrap(),
            249_200_177_882_703_869_728_427
        );
        // v1.3 BurnEngine holds back maxSlippageBps (150) from the post-fee input before quoting:
        // effectiveIn = 0.25 * 0.9975 * 0.985 = 0.245634375 WBNB.
        assert_eq!(
            tide_engine_quote(138_155, 250_000_000_000_000_000, false, max_buy, 150).unwrap(),
            245_462_175_214_463_311_682_501
        );
        // Same result from the opposite token ordering (TSEA = token0, normalized mean tick -138155).
        assert_eq!(
            tide_engine_quote(-138_155, 250_000_000_000_000_000, true, max_buy, 150).unwrap(),
            245_462_175_214_463_311_682_501
        );
        assert_eq!(
            tide_engine_quote(138_155, 250_000_000_000_000_000, false, 1_000 * WAD, 150).unwrap(),
            1_000 * WAD
        );
        assert!(tide_engine_quote(138_155, 1, false, max_buy, 10_001).is_err());
    }

    #[test]
    fn quote_high_ratio_branch_matches_burn_engine_vectors() {
        // Tick 443636 is the last tick with sqrtRatioX96 <= uint128::MAX (low branch); tick
        // 443637 is the first tick with sqrtRatioX96 > uint128::MAX (high-ratio branch).
        let one = 1_000_000_000_000_000_000u128; // 1 WBNB
        assert_eq!(
            quote_at_tick(443_636, one, true).unwrap(),
            18_446_050_711_097_703_529_776_342_895_654_370_894
        );
        assert_eq!(
            quote_at_tick(443_637, one, true).unwrap(),
            18_447_895_316_168_813_300_129_320_530_133_980_662
        );
        // Opposite direction (base token1 -> quote token0) uses the high-ratio denominator
        // branch floor(base * 2^128 / floor(s^2 / 2^64)); 1e18 gives 0 at these ticks.
        assert_eq!(quote_at_tick(443_636, one, false).unwrap(), 0);
        assert_eq!(quote_at_tick(443_637, one, false).unwrap(), 0);
        assert_eq!(
            quote_at_tick(443_636, u128::MAX, false).unwrap(),
            18_447_437_462_383_981_825
        );
        assert_eq!(
            quote_at_tick(443_637, u128::MAX, false).unwrap(),
            18_445_592_903_093_672_458
        );

        // Two-step floor semantics: ratioX128Out = floor(s^2 / 2^64), then
        // floor(ratioX128Out * base / 2^128). At tick 443637 with base = u128::MAX - 7 the
        // two-step result ends in ...047, one wei below the single-floor s^2*base/2^192 (...048).
        let base = u128::MAX - 7;
        let exact = quote_at_tick_exact(443_637, base, true).unwrap();
        assert_eq!(
            exact.to_string(),
            "6277493482895618211785965515193498761374356418662395435047"
        );
        let s = tick_to_sqrt_x96(443_637).unwrap();
        let one_step = (&s * &s * BigUint::from(base)) / (BigUint::from(1u8) << 192);
        assert_eq!(&exact + BigUint::from(1u8), one_step);
        assert!(exact < (BigUint::from(1u8) << 256));
        // The public u128 helper saturates above u128::MAX; the engine caps by maxBuy later.
        assert_eq!(quote_at_tick(443_637, base, true).unwrap(), u128::MAX);
    }

    #[test]
    fn quote_extreme_ticks_saturate_and_engine_cap_matches_solidity() {
        // 1 WBNB base amount.
        let one = 1_000_000_000_000_000_000u128;
        // Extreme low tick: WBNB (token1) -> TSEA (token0) is a huge uint256 in Solidity.
        let exact_low = quote_at_tick_exact(-887_272, one, false).unwrap();
        assert_eq!(
            exact_low.to_string(),
            "340256786698763678858396856460488307819979090561464864775"
        );
        assert!(exact_low > BigUint::from(u128::MAX));
        assert_eq!(quote_at_tick(-887_272, one, false).unwrap(), u128::MAX);
        // Extreme high tick: TSEA (token1) -> WBNB (token0) is the mirror huge uint256.
        let exact_high = quote_at_tick_exact(887_272, one, true).unwrap();
        assert_eq!(
            exact_high.to_string(),
            "340256786836388094070642339899681172762184831912720469415"
        );
        assert!(exact_high > BigUint::from(u128::MAX));
        assert_eq!(quote_at_tick(887_272, one, true).unwrap(), u128::MAX);
        // Small direction at the extremes rounds to zero as Solidity does.
        assert_eq!(quote_at_tick(-887_272, one, true).unwrap(), 0);
        assert_eq!(quote_at_tick(887_272, one, false).unwrap(), 0);

        let max_buy = 5_000_000 * WAD;
        // 1 WBNB spend.
        let spend = 1_000_000_000_000_000_000u128;
        // tide_engine_quote returns min(quoteOut, maxBuyPerEpoch) like settleEpoch() instead of
        // failing with "quote overflow" at extreme ticks.
        assert_eq!(
            tide_engine_quote(-887_272, spend, true, max_buy, 150).unwrap(),
            max_buy
        );
        assert_eq!(
            tide_engine_quote(887_272, spend, false, max_buy, 150).unwrap(),
            max_buy
        );
        assert_eq!(
            tide_engine_quote(-887_272, spend, false, max_buy, 150).unwrap(),
            0
        );

        // Active v1.5 upper edge: both token orientations agree exactly on the TSEA quote and
        // both cap at maxBuyPerEpoch for a large spend.
        assert_eq!(
            tide_engine_quote(-38_250, spend, true, max_buy, 150).unwrap(),
            45_023_834_032_337_265_515
        );
        assert_eq!(
            tide_engine_quote(38_250, spend, false, max_buy, 150).unwrap(),
            45_023_834_032_337_265_515
        );
        let big_spend = 1_000_000 * WAD;
        assert_eq!(
            tide_engine_quote(-38_250, big_spend, true, max_buy, 150).unwrap(),
            max_buy
        );
        assert_eq!(
            tide_engine_quote(38_250, big_spend, false, max_buy, 150).unwrap(),
            max_buy
        );
    }

    #[test]
    fn month_index_and_redeem_eligibility() {
        assert_eq!(month_index(1000, 1000), 0);
        assert_eq!(month_index(1000, 1000 + MONTH_SECS - 1), 0);
        assert_eq!(month_index(1000, 1000 + MONTH_SECS), 1);
        assert_eq!(month_index(1000, 1000 + 60 * MONTH_SECS), 60);
        assert_eq!(month_index(1000, 1000 + 61 * MONTH_SECS), 61);
        assert_eq!(month_index(1000, 1000 + 120 * MONTH_SECS), 120);
        assert_eq!(month_index(1000, 1000 + 200 * MONTH_SECS), 120);

        // S5-flex founder buckets: founder pool 4% = 0.5% Redeem (5,000,000) + 3.5% Commitment
        // (35,000,000) = 40,000,000 TSEA out of 1,000,000,000 total supply (96% LP = 960,000,000).
        let full = REDEEM_BUCKET;
        assert_eq!(full, parse_tokens("5000000").unwrap());
        assert_eq!(COMMITMENT_BUCKET, parse_tokens("35000000").unwrap());
        assert_eq!(full + COMMITMENT_BUCKET, parse_tokens("40000000").unwrap());
        assert_eq!(
            parse_tokens("1000000000").unwrap() - (full + COMMITMENT_BUCKET),
            parse_tokens("960000000").unwrap()
        );

        // Cumulative Redeem eligibility: 0 through m12, linear over m13..59, full at m60+.
        for m in [0, 1, 11, 12] {
            assert_eq!(redeem_eligibility(full, m), 0);
        }
        assert_eq!(
            redeem_eligibility(full, 13),
            104_166_666_666_666_666_666_666
        );
        assert_eq!(
            redeem_eligibility(full, 25),
            1_354_166_666_666_666_666_666_666
        );
        assert_eq!(
            redeem_eligibility(full, 26),
            1_458_333_333_333_333_333_333_333
        );
        assert_eq!(
            redeem_eligibility(full, 59),
            4_895_833_333_333_333_333_333_333
        );
        assert_eq!(redeem_eligibility(full, 60), full);
        assert_eq!(redeem_eligibility(full, 61), full);
        assert_eq!(redeem_eligibility(full, 73), full);
        assert_eq!(redeem_eligibility(full, 96), full);
        assert_eq!(redeem_eligibility(full, 120), full);
        // Floor rounding matches integer division.
        assert_eq!(redeem_eligibility(47, 13), 0);
        assert_eq!(redeem_eligibility(48, 13), 1);

        // Window: months 13..=60 inclusive; m60 is the final exercise month, m61+ closed.
        assert_eq!(
            redeem_exercise_window(12),
            RedeemExerciseWindow::BeforeCliff
        );
        assert_eq!(redeem_exercise_window(13), RedeemExerciseWindow::Open);
        assert_eq!(redeem_exercise_window(26), RedeemExerciseWindow::Open);
        assert_eq!(redeem_exercise_window(60), RedeemExerciseWindow::Open);
        assert_eq!(redeem_exercise_window(61), RedeemExerciseWindow::Closed);
        assert_eq!(redeem_exercise_window(120), RedeemExerciseWindow::Closed);
    }

    #[test]
    fn redeem_cost_unchanged() {
        // Strike example (FDV $50k at BNB $458, effective tick -160350): 108,751,725,172 wei/TSEA.
        let strike = 108_751_725_172u128;
        let full = REDEEM_BUCKET;
        // Buying the whole 5,000,000 Redeem bucket costs 0.54375862586 BNB.
        assert_eq!(
            format_tokens(redeem_cost(full, strike).unwrap()),
            "0.54375862586"
        );
        assert_eq!(redeem_cost(full, strike).unwrap(), 543_758_625_860_000_000);
        // Month-13 cumulative eligibility (104,166.666... TSEA) cost.
        let e13 = redeem_eligibility(full, 13);
        assert_eq!(
            format_tokens(redeem_cost(e13, strike).unwrap()),
            "0.011328304705416666"
        );
    }

    #[test]
    fn redeem_allowance_carries_forward_and_closes() {
        let full = REDEEM_BUCKET;
        let one_m = parse_tokens("1000000").unwrap();

        // Before the cliff no allowance and no exercise.
        assert_eq!(redeem_exercise_allowance(full, 0, 0, 12).unwrap(), 0);
        assert!(redeem_exercise(full, 0, 0, 12, 1).is_err());
        assert_eq!(
            redeem_exercise(full, 0, 0, 13, 0),
            Err("redeem exercise amount must be > 0".into())
        );

        // m13: cumulative eligibility is 5M / 48 = 104,166.666...; full amount can be exercised.
        let e13 = redeem_eligibility(full, 13);
        assert_eq!(redeem_exercise_allowance(full, 0, 0, 13).unwrap(), e13);
        assert_eq!(redeem_exercise(full, 0, 0, 13, e13).unwrap(), e13);
        // Trying 1 wei more than eligibility fails.
        assert!(redeem_exercise(full, 0, 0, 13, e13 + 1).is_err());

        // Carry-forward: no exercise during m14..24, then 1,000,000 TSEA at m25.
        // Eligibility at m25 is 5M * 13 / 48 = 1,354,166.666...; it was not forfeited monthly.
        assert_eq!(redeem_exercise(full, 0, 0, 25, one_m).unwrap(), one_m);
        let e25 = redeem_eligibility(full, 25);
        assert_eq!(
            redeem_exercise_allowance(full, one_m, 0, 25).unwrap(),
            e25 - one_m
        );
        assert_eq!(format_tokens(e25 - one_m), "354166.666666666666666666");
        // Cumulative exercised can never exceed cumulative eligibility.
        assert!(redeem_exercise(full, one_m, 0, 25, e25 - one_m + 1).is_err());
        assert!(redeem_exercise(full, one_m, 0, 25, e25).is_err());
        assert_eq!(
            redeem_exercise(full, one_m, 0, 25, e25 - one_m).unwrap(),
            e25
        );

        // Someone who skips months 13..58 can exercise the whole m59 eligibility in one go.
        let e59 = redeem_eligibility(full, 59);
        assert_eq!(redeem_exercise_allowance(full, 0, 0, 59).unwrap(), e59);
        assert_eq!(redeem_exercise(full, 0, 0, 59, e59).unwrap(), e59);
        assert!(redeem_exercise(full, 0, 0, 59, e59 + 1).is_err());

        // m60 is the final exercise month: remaining eligibility = full bucket - exercised.
        assert_eq!(
            redeem_exercise_allowance(full, one_m, 0, 60).unwrap(),
            full - one_m
        );
        assert!(redeem_exercise(full, one_m, 0, 60, full - one_m + 1).is_err());
        let all = redeem_exercise(full, one_m, 0, 60, full - one_m).unwrap();
        assert_eq!(all, full);
        assert_eq!(redeem_exercise_allowance(full, all, 0, 60).unwrap(), 0);

        // m61+: window closed, no allowance, no exercise even with unused eligibility.
        for m in [61, 73, 96, 120] {
            assert_eq!(redeem_exercise_allowance(full, one_m, 0, m).unwrap(), 0);
            assert!(redeem_exercise(full, one_m, 0, m, 1).is_err());
        }

        // Remaining Redeem = bucket - cumulative exercised - BP1/expiry burns.
        assert_eq!(redeem_remaining(full, one_m, 0).unwrap(), full - one_m);
        let burned = parse_tokens("500000").unwrap();
        assert_eq!(
            redeem_remaining(full, one_m, burned).unwrap(),
            parse_tokens("3500000").unwrap()
        );
        assert!(redeem_remaining(full, full, 1).is_err());
        assert!(redeem_remaining(full, u128::MAX, 1).is_err());

        // BP1 burns cap the executable amount at redeem_remaining even when schedule eligibility
        // is higher: at m60 with 1M exercised and 3M burned, eligibility leaves 4M but only 1M
        // remains in the bucket.
        let burned_3m = parse_tokens("3000000").unwrap();
        assert_eq!(
            redeem_exercise_allowance(full, one_m, burned_3m, 60).unwrap(),
            one_m
        );
        assert!(redeem_exercise(full, one_m, burned_3m, 60, one_m + 1).is_err());
        assert_eq!(
            redeem_exercise(full, one_m, burned_3m, 60, one_m).unwrap(),
            parse_tokens("2000000").unwrap()
        );
        // Inconsistent bucket inputs are rejected by allowance/exercise as well.
        assert!(redeem_exercise_allowance(full, full, 1, 60).is_err());
        assert!(redeem_exercise(full, full, 1, 60, 1).is_err());

        // Expiry burn: nothing burnable through m60; from m61 all remaining Redeem is burnable.
        let remaining = redeem_remaining(full, one_m, burned).unwrap();
        assert_eq!(redeem_expiry_burnable(remaining, 0), 0);
        assert_eq!(redeem_expiry_burnable(remaining, 60), 0);
        assert_eq!(redeem_expiry_burnable(remaining, 61), remaining);
        assert_eq!(redeem_expiry_burnable(remaining, 73), remaining);
        assert_eq!(redeem_expiry_burnable(remaining, 120), remaining);
        // Never exercised: the whole 5,000,000 Redeem bucket burns after m60.
        assert_eq!(redeem_expiry_burnable(full, 60), 0);
        assert_eq!(redeem_expiry_burnable(full, 61), full);
    }

    #[test]
    fn redeem_tranche_vesting_boundaries() {
        // V(k): 0 for k<=12, k-12 for k=13..59, 48 for k>=60 (denominator 48).
        assert_eq!(redeem_tranche_vest_numerator(0), 0);
        assert_eq!(redeem_tranche_vest_numerator(12), 0);
        assert_eq!(redeem_tranche_vest_numerator(13), 1);
        assert_eq!(redeem_tranche_vest_numerator(24), 12);
        assert_eq!(redeem_tranche_vest_numerator(36), 24);
        assert_eq!(redeem_tranche_vest_numerator(48), 36);
        assert_eq!(redeem_tranche_vest_numerator(59), 47);
        assert_eq!(redeem_tranche_vest_numerator(60), 48);
        assert_eq!(redeem_tranche_vest_numerator(61), 48);
        assert_eq!(redeem_tranche_vest_numerator(120), 48);

        // Exercise at m13 (96,000 TSEA; within the 104,166.666... m13 eligibility):
        // zero through m25, first non-zero at m26 (k=13, 1/48), 35/48 at m60 (k=47),
        // 47/48 at m72 (k=59), fully vested at m73 (k=60) and thereafter.
        let t13 = parse_tokens("96000").unwrap();
        assert_eq!(redeem_tranche_vested(t13, 13, 13).unwrap(), 0);
        assert_eq!(redeem_tranche_vested(t13, 13, 25).unwrap(), 0);
        assert_eq!(
            redeem_tranche_vested(t13, 13, 26).unwrap(),
            parse_tokens("2000").unwrap()
        );
        assert_eq!(
            redeem_tranche_vested(t13, 13, 36).unwrap(),
            parse_tokens("22000").unwrap()
        );
        assert_eq!(
            redeem_tranche_vested(t13, 13, 60).unwrap(),
            parse_tokens("70000").unwrap()
        );
        assert_eq!(
            redeem_tranche_vested(t13, 13, 72).unwrap(),
            parse_tokens("94000").unwrap()
        );
        assert_eq!(redeem_tranche_vested(t13, 13, 73).unwrap(), t13);
        assert_eq!(redeem_tranche_vested(t13, 13, 120).unwrap(), t13);

        // Exercise at m60 (1,000,000 TSEA): zero through m72, first non-zero at m73 (k=13,
        // 1/48), 24/48 (50%) at m96 (k=36), 47/48 at m119 (k=59), fully vested at m120 (k=60).
        let t60 = parse_tokens("1000000").unwrap();
        assert_eq!(redeem_tranche_vested(t60, 60, 60).unwrap(), 0);
        assert_eq!(redeem_tranche_vested(t60, 60, 72).unwrap(), 0);
        assert_eq!(
            redeem_tranche_vested(t60, 60, 73).unwrap(),
            parse_tokens("20833.333333333333333333").unwrap()
        );
        assert_eq!(
            redeem_tranche_vested(t60, 60, 96).unwrap(),
            parse_tokens("500000").unwrap()
        );
        assert_eq!(
            redeem_tranche_vested(t60, 60, 119).unwrap(),
            parse_tokens("979166.666666666666666666").unwrap()
        );
        assert_eq!(redeem_tranche_vested(t60, 60, 120).unwrap(), t60);
        assert_eq!(redeem_tranche_vested(t60, 60, 121).unwrap(), t60);

        // Floor rounding matches integer division.
        assert_eq!(redeem_tranche_vested(48, 13, 26).unwrap(), 1);
        assert_eq!(redeem_tranche_vested(47, 13, 26).unwrap(), 0);
        assert_eq!(redeem_tranche_vested(1, 13, 25).unwrap(), 0);
        assert_eq!(redeem_tranche_vested(1, 13, 73).unwrap(), 1);

        // Exercise months outside 13..=60 and months before the exercise are rejected.
        assert!(redeem_tranche_vested(t13, 12, 30).is_err());
        assert!(redeem_tranche_vested(t13, 61, 120).is_err());
        assert!(redeem_tranche_vested(t13, 13, 12).is_err());
    }

    #[test]
    fn redeem_entitlement_sums_tranches_and_merges_same_month() {
        let t13 = parse_tokens("96000").unwrap();
        let t60 = parse_tokens("1000000").unwrap();

        // Sum of two tranches at m73: m13 tranche is full (96,000); m60 tranche is at k=13.
        let entitlement = redeem_entitlement(&[(13, t13), (60, t60)], 73).unwrap();
        assert_eq!(
            entitlement,
            parse_tokens("116833.333333333333333333").unwrap()
        );
        // At m120 both are fully vested.
        assert_eq!(
            redeem_entitlement(&[(13, t13), (60, t60)], 120).unwrap(),
            t13 + t60
        );
        // Claimable subtracts released tokens (saturating).
        assert_eq!(
            redeem_claimable(entitlement, parse_tokens("100000").unwrap()),
            parse_tokens("16833.333333333333333333").unwrap()
        );
        assert_eq!(redeem_claimable(entitlement, entitlement + 1), 0);

        // Same-month exercises merge (amounts summed) before floor division, so duplicates give
        // exactly the same result as one merged tranche.
        let whole = parse_tokens("96000").unwrap();
        let half = parse_tokens("48000").unwrap();
        for m in [13, 25, 26, 36, 59, 60, 72, 73, 120] {
            assert_eq!(
                redeem_entitlement(&[(13, half), (13, half)], m).unwrap(),
                redeem_entitlement(&[(13, whole)], m).unwrap(),
                "duplicate m13 tranches at month {m}"
            );
        }
        // 29 + 30 wei at k=13: merged floor(59/48) = 1, whereas unmerged floors would be 0.
        assert_eq!(redeem_entitlement(&[(13, 29), (13, 30)], 26).unwrap(), 1);
        assert_eq!(redeem_entitlement(&[(13, 59)], 26).unwrap(), 1);
        // Different exercise months are not merged: at m27, 23 wei at m13 (k=14, V=2 ->
        // floor(46/48)=0) plus 24 wei at m14 (k=13, V=1 -> floor(24/48)=0) stays 0.
        assert_eq!(redeem_entitlement(&[(13, 23), (14, 24)], 27).unwrap(), 0);
        assert_eq!(redeem_entitlement(&[], 73).unwrap(), 0);
        // A month before an exercise, bad exercise months, and zero amounts are rejected.
        assert!(redeem_entitlement(&[(13, t13)], 12).is_err());
        assert!(redeem_entitlement(&[(13, t13), (60, t60)], 59).is_err());
        assert!(redeem_entitlement(&[(12, t13)], 73).is_err());
        assert!(redeem_entitlement(&[(61, t60)], 120).is_err());
        assert!(redeem_entitlement(&[(13, 0)], 73).is_err());
    }

    #[test]
    fn commitment_s5_cliff_tranches_and_full_month() {
        let total = COMMITMENT_BUCKET;
        // 36-month cliff: no vested value, claimable or transferable through m36.
        for m in [0, 12, 24, 35, 36] {
            assert_eq!(commitment_vested(total, m), 0);
            assert_eq!(commitment_claimable(commitment_vested(total, m), 0, m), 0);
            assert!(!commitment_transferable(m));
        }

        // Monthly tranches m37..m96, each floor(remaining / (97 - m)); full at m96.
        // With the 35,000,000 bucket, 35M/60 = 583,333.333... TSEA, so iterated floors leave
        // tiny wei dust vs a direct K*n/60 formula until the m96 tranche takes all remaining.
        assert_eq!(
            commitment_vested(total, 37),
            583_333_333_333_333_333_333_333
        );
        assert_eq!(
            commitment_vested(total, 38),
            1_166_666_666_666_666_666_666_666
        );
        assert_eq!(
            commitment_vested(total, 39),
            1_749_999_999_999_999_999_999_999
        );
        assert_eq!(
            commitment_vested(total, 60),
            13_999_999_999_999_999_999_999_992
        );
        assert_eq!(
            commitment_vested(total, 72),
            20_999_999_999_999_999_999_999_988
        );
        assert_eq!(
            commitment_vested(total, 95),
            34_416_666_666_666_666_666_666_666
        );
        assert_eq!(commitment_vested(total, 96), total);
        assert_eq!(commitment_vested(total, 120), total);

        // Claimable from m37, not m36.
        let claimed = parse_tokens("100000").unwrap();
        assert_eq!(commitment_claimable(total, 0, 36), 0);
        assert_eq!(
            commitment_claimable(commitment_vested(total, 37), 0, 37),
            commitment_vested(total, 37)
        );
        assert_eq!(
            commitment_claimable(commitment_vested(total, 37), claimed, 37),
            parse_tokens("483333.333333333333333333").unwrap()
        );
        assert_eq!(
            commitment_claimable(commitment_vested(total, 96), claimed, 96),
            total - claimed
        );
        // Defensive saturation: claimed above vested yields zero rather than underflowing.
        assert_eq!(
            commitment_claimable(commitment_vested(total, 37), total, 37),
            0
        );
        assert!(commitment_transferable(37));
        assert!(commitment_transferable(96));

        // Tranche helper: remaining / (97 - m); m96 takes all remaining; invalid months rejected.
        assert_eq!(
            commitment_tranche(total, 37).unwrap(),
            583_333_333_333_333_333_333_333
        );
        assert_eq!(commitment_tranche(total, 96).unwrap(), total);
        assert_eq!(commitment_tranche(1, 96).unwrap(), 1);
        assert!(commitment_tranche(total, 36).is_err());
        assert!(commitment_tranche(total, 97).is_err());

        // Non-divisible bucket: the month-by-month loop floors each tranche against remaining,
        // e.g. K=100 vests 1 wei/month early, jumps to 2 wei when rounding allows, and is 28 wei
        // vested at m60 (not 40 as a direct K*(m-36)/60 formula would give); full at m96.
        assert_eq!(commitment_vested(100, 37), 1);
        assert_eq!(commitment_vested(100, 60), 28);
        assert_eq!(commitment_vested(100, 96), 100);

        // Full vesting at m96 is exact for arbitrary bucket sizes (final tranche divides by 1).
        for k in [0u128, 1, 7, 59, 60, 61, 100, 1_000, WAD] {
            assert_eq!(commitment_vested(k, 96), k);
            assert_eq!(commitment_vested(k, 120), k);
            assert!(commitment_vested(k, 37) <= k);
            assert!(commitment_vested(k, 60) <= k);
            assert!(commitment_vested(k, 95) <= k);
        }
    }

    #[test]
    fn bp1_matches_initial_pool_example() {
        // BP1 formula unchanged, evaluated on the full 4% founder pool (40,000,000 TSEA):
        // S = 1,000,000,000; T = 5,000,000; K = 35,000,000; P = 40,000,000; B = 5,000,000
        // -> x = P*B/(S-P), split pro-rata over T and K.
        let supply = parse_tokens("1000000000").unwrap();
        let pool = parse_tokens("40000000").unwrap();
        let redeem = parse_tokens("5000000").unwrap();
        let commitment = parse_tokens("35000000").unwrap();
        let burned = parse_tokens("5000000").unwrap();

        let r = bp1_burn(supply, pool, redeem, commitment, burned).unwrap();
        assert_eq!(r.x, "208333333333333333333333");
        assert_eq!(r.x_redeem, "26041666666666666666666");
        assert_eq!(r.x_commitment, "182291666666666666666667");
        assert_eq!(r.redeem_remaining_after, "4973958333333333333333334");
        assert_eq!(r.commitment_unvested_after, "34817708333333333333333333");
        assert_eq!(r.pool_after, "39791666666666666666666667");
        assert_eq!(r.supply_after, "994791666666666666666666667");
        // Bp1Result fields are raw wei strings (not human token amounts).
        assert_eq!(
            r.redeem_remaining_after.parse::<u128>().unwrap(),
            redeem - r.x_redeem.parse::<u128>().unwrap()
        );
    }

    #[test]
    fn bp1_early_return_still_accounts_for_engine_burn() {
        // FounderPool.onProtocolBurn returns early when pool == 0, but BurnEngine already burned
        // engineBurned TSEA before calling it. The pool burn x is zero and supply still drops.
        let supply = 1_000_000_000 * WAD;
        let burned = 5_000_000 * WAD;
        let r = bp1_burn(supply, 0, 0, 0, burned).unwrap();
        assert_eq!(r.x, "0");
        assert_eq!(r.x_redeem, "0");
        assert_eq!(r.x_commitment, "0");
        assert_eq!(r.pool_after, "0");
        assert_eq!(r.supply_after, (995_000_000 * WAD).to_string());
        assert_eq!(
            r.supply_after.parse::<u128>().unwrap(),
            supply.saturating_sub(burned)
        );

        // No engine burn: supply is unchanged and the pool is untouched.
        let pool = 40_000_000 * WAD;
        let r = bp1_burn(supply, pool, 5_000_000 * WAD, 35_000_000 * WAD, 0).unwrap();
        assert_eq!(r.x, "0");
        assert_eq!(r.pool_after, pool.to_string());
        assert_eq!(r.supply_after, supply.to_string());

        // Defensive saturation if a caller passes a burn larger than supply with an empty pool.
        let r = bp1_burn(1_000, 0, 0, 0, 5_000).unwrap();
        assert_eq!(r.supply_after, "0");

        // Pool accounting is still validated on the early-return path.
        assert!(bp1_burn(supply, 1, 1, 1, burned).is_err());
    }

    #[test]
    fn tokens_roundtrip() {
        assert_eq!(format_tokens(parse_tokens("10000000").unwrap()), "10000000");
        assert_eq!(
            format_tokens(parse_tokens("0.000000000000000001").unwrap()),
            "0.000000000000000001"
        );
        assert!(parse_tokens("1.1234567890123456789").is_err());
    }
}
