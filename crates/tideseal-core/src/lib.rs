//! Pure-Rust math for TIDESEAL ($TSEA).
//!
//! Mirrors the on-chain Solidity logic so deployment parameters and founder-pool
//! numbers can be generated and checked offline without trusting floating point
//! where integer math matters:
//! - [`tick_to_sqrt_x96`]: exact port of Uniswap v3-core `TickMath.getSqrtRatioAtTick`.
//!   The algorithm and constants come from Uniswap v3-core (GPL-2.0-or-later); keep that
//!   attribution/notice if you redistribute the port, or replace it with an independently
//!   licensed implementation. Legal characterization of this Rust port is tracked in the HQ
//!   spec-to-code review (D-09); the rest of the crate is plain MIT math.
//! - [`bootstrap_params`]: tick range, initial `sqrtPriceX96` and redeem strike price
//!   from FDV targets and a BNB/USD snapshot.
//! - [`month_index`], [`redeem_quota`], [`redeem_quota_effective`], [`redeem_cost`],
//!   [`redeem_entitlement`], [`commitment_claimable`]: founder pool schedule helpers (spec v1.4 / E1: Redeem cliff 12 +
//!   linear 60 months, fully vested at month 72; Commitment claimable from month 36).
//! - [`bp1_burn`]: FounderPool pro-rata burn (BP1) math.
//! - [`mean_tick`], [`quote_at_tick`], [`tide_engine_quote`]: BurnEngine TWAP mean tick and
//!   exact-output quote math.
//!
//! Nothing here performs network calls or handles private keys.

use num_bigint::BigUint;
use num_traits::{ToPrimitive, Zero};
use serde::{Deserialize, Serialize};

pub const MAX_TICK: i32 = 887_272;
pub const MAX_MONTHS: u64 = 120;
pub const MONTH_SECS: u64 = 30 * 24 * 60 * 60;
/// Full months after launch through which Redeem vesting is still zero (FounderLock.CLIFF_MONTHS).
pub const REDEEM_CLIFF_MONTHS: u64 = 12;
/// Linear Redeem vesting length after the cliff (FounderLock.VEST_MONTHS): fully vested at month 72.
pub const REDEEM_VEST_MONTHS: u64 = 60;
/// Commitment tranches become claimable and transferable from this month (FounderLock.COMMITMENT_LOCK_MONTHS).
pub const COMMITMENT_LOCK_MONTHS: u64 = 36;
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

/// Quote `base_amount` of base token in quote token at `tick`, matching BurnEngine
/// `_quoteAtTick`. `base_is_token0` is true when the base token address sorts before the
/// quote token address (baseToken < quoteToken in Solidity).
pub fn quote_at_tick(tick: i32, base_amount: u128, base_is_token0: bool) -> Result<u128, String> {
    let s = tick_to_sqrt_x96(tick)?;
    let s2 = &s * &s;
    let two_192 = BigUint::from(1u8) << 192;
    let out: BigUint = if base_is_token0 {
        (s2 * BigUint::from(base_amount)) / two_192
    } else {
        (BigUint::from(base_amount) * two_192) / s2
    };
    out.to_u128().ok_or_else(|| "quote overflow".to_string())
}

/// TSEA output quoted by Tide Engine for a WBNB `spend` at `mean_tick`, after deducting the
/// 0.25% pool fee, holding back `max_slippage_bps` for price impact (the v1.3 `effectiveIn`
/// headroom), and applying the hard `max_buy` cap. `token_is_token0` tells whether TSEA
/// sorts before WBNB (BurnEngine `tokenIsToken0`).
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

/// Redeem monthly quota in token wei: remaining / (120 - month). Zero once the window is closed.
pub fn redeem_quota(redeem_remaining: u128, month: u64) -> u128 {
    if month >= MAX_MONTHS {
        0
    } else {
        redeem_remaining / (MAX_MONTHS - month) as u128
    }
}

/// Remaining Redeem exercise allowance for `month`, honoring `FounderPool`'s month-cap snapshot.
///
/// On-chain, the first `exerciseRedeem` in a month snapshots `monthCap = redeemRemaining /
/// (120 - month)`, sets `monthCapMonth = month` and resets `exercisedInMonth = 0`. Further
/// exercises in the same month are capped by `exercisedInMonth + amount <= monthCap`, so a partial
/// exercise or a BP1 burn after the snapshot does not shrink the rest of that month's allowance.
/// A new month re-snapshots from the then-current `redeemRemaining`.
///
/// - `month_cap == 0` means no snapshot is supplied (fresh quota; `month_cap_month` must be `None`
///   and `exercised_in_month` must be 0).
/// - `month_cap > 0` requires `month_cap_month` (month 0 is valid and is not "unset").
/// - When `month_cap_month == month`, the allowance is `min(month_cap - exercised_in_month,
///   redeem_remaining)` (saturating, matching the on-chain `OverQuota` checks).
/// - Otherwise (snapshot from an earlier month, or no snapshot) the fresh `redeem_quota` applies.
/// - Once the window is closed (`month >= 120`) the allowance is always zero.
pub fn redeem_quota_effective(
    redeem_remaining: u128,
    month: u64,
    month_cap: u128,
    month_cap_month: Option<u64>,
    exercised_in_month: u128,
) -> Result<u128, String> {
    if month_cap == 0 {
        if month_cap_month.is_some() || exercised_in_month > 0 {
            return Err(
                "month_cap_month/exercised_in_month require month_cap > 0 (0 means unset)".into(),
            );
        }
    } else {
        let cap_month =
            month_cap_month.ok_or_else(|| "month_cap > 0 requires month_cap_month".to_string())?;
        if cap_month > month {
            return Err(format!(
                "month_cap_month {cap_month} is after current month {month}"
            ));
        }
    }
    if month >= MAX_MONTHS {
        return Ok(0);
    }
    if month_cap > 0 && month_cap_month == Some(month) {
        Ok(month_cap
            .saturating_sub(exercised_in_month)
            .min(redeem_remaining))
    } else {
        Ok(redeem_quota(redeem_remaining, month))
    }
}

/// Cost in BNB wei = tokensWei * strikePerTokenWei / 1e18.
pub fn redeem_cost(tokens_wei: u128, strike_per_token_wei: u128) -> Result<u128, String> {
    let prod = BigUint::from(tokens_wei) * BigUint::from(strike_per_token_wei);
    let cost = prod / BigUint::from(WAD);
    cost.to_u128()
        .ok_or_else(|| "redeem cost overflow".to_string())
}

/// Redeem unlock numerator over 60, matching `FounderLock.redeemUnlockNumerator`: 0 through month
/// 12 inclusive, 1..59 for months 13..71, and 60 from month 72 onward (fully vested).
pub fn redeem_unlock_numerator(month: u64) -> u64 {
    if month <= REDEEM_CLIFF_MONTHS {
        0
    } else if month >= REDEEM_CLIFF_MONTHS + REDEEM_VEST_MONTHS {
        REDEEM_VEST_MONTHS
    } else {
        month - REDEEM_CLIFF_MONTHS
    }
}

/// Redeem entitlement in token wei: `floor(total * numerator / 60)`, matching
/// `FounderLock.redeemEntitlement`.
pub fn redeem_entitlement(redeem_total: u128, month: u64) -> u128 {
    let num = redeem_unlock_numerator(month) as u128;
    (BigUint::from(redeem_total) * BigUint::from(num) / BigUint::from(REDEEM_VEST_MONTHS))
        .to_u128()
        .unwrap_or(0)
}

/// Commitment claimable: zero before month 36, then `vested - claimed`, matching
/// `FounderLock.claimableCommitment`.
pub fn commitment_claimable(commitment_vested: u128, commitment_claimed: u128, month: u64) -> u128 {
    if month < COMMITMENT_LOCK_MONTHS {
        0
    } else {
        commitment_vested.saturating_sub(commitment_claimed)
    }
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
        // Spec v1.4 deployment example: FDV $50k at BNB $458, TSEA = token0.
        let p =
            bootstrap_params(50_000.0, 250_000_000.0, 458.0, 1_000_000_000.0, true, 50).unwrap();
        assert_eq!(p.tick_lower, -160350);
        assert_eq!(p.tick_upper, -75150);
        assert_eq!(p.expected_tick, -160350);
        assert_eq!(p.sqrt_price_x96, "26127488260606905400530315");
        // Effective tick -160350 gives FDV $49,808.29 and strike 0.000000108751725172 BNB.
        assert_eq!(p.strike_per_token_wei, "108751725172");
        assert!((p.effective_fdv_start_usd - 49_808.29).abs() < 0.1);
        assert!((p.effective_fdv_end_usd - 249_635_084.13).abs() < 1.0);
    }

    #[test]
    fn bootstrap_params_token1_rounds_fdv_down() {
        // Token1 is ceil-aligned so effective FDV never exceeds the $50k / $250M targets.
        let p =
            bootstrap_params(50_000.0, 250_000_000.0, 458.0, 1_000_000_000.0, false, 50).unwrap();
        assert_eq!(p.tick_lower, 75150);
        assert_eq!(p.tick_upper, 160350);
        assert_eq!(p.expected_tick, 160350);
        assert_eq!(p.sqrt_price_x96, "240248954387660391812425877369667");
        assert_eq!(p.strike_per_token_wei, "108751725172");
        assert!((p.effective_fdv_start_usd - 49_808.29).abs() < 0.1);
        assert!((p.effective_fdv_end_usd - 249_635_084.13).abs() < 1.0);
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
    fn month_and_quota() {
        assert_eq!(month_index(1000, 1000), 0);
        assert_eq!(month_index(1000, 1000 + MONTH_SECS - 1), 0);
        assert_eq!(month_index(1000, 1000 + MONTH_SECS), 1);
        assert_eq!(month_index(1000, 1000 + 200 * MONTH_SECS), 120);

        // v1.4 Opsi B: the initial Redeem bucket is 10,000,000 TSEA.
        let t0 = parse_tokens("10000000").unwrap();
        assert_eq!(
            redeem_quota(t0, 0),
            parse_tokens("83333.333333333333333333").unwrap()
        );
        assert_eq!(redeem_quota(t0, 119), t0);
        assert_eq!(redeem_quota(t0, 120), 0);
    }

    #[test]
    fn redeem_cost_and_vesting() {
        // Spec v1.4 strike example (FDV $50k at BNB $458, effective tick -160350): 108,751,725,172 wei/TSEA.
        let strike = 108_751_725_172u128;
        let full = parse_tokens("10000000").unwrap();
        // Buying the whole 10,000,000 Redeem bucket costs 1.08751725172 BNB.
        assert_eq!(
            format_tokens(redeem_cost(full, strike).unwrap()),
            "1.08751725172"
        );

        // Month-0 quota (10,000,000 / 120) costs about 0.00906 BNB at the same strike.
        let q = redeem_quota(full, 0);
        let cost = redeem_cost(q, strike).unwrap();
        assert_eq!(cost, 9_062_643_764_333_333);
        assert_eq!(format_tokens(cost), "0.009062643764333333");

        // Redeem vesting mirrors FounderLock.redeemUnlockNumerator: 0 through the month-12 cliff,
        // linear over months 13..71, and fully vested (60/60) from month 72 onward.
        assert_eq!(redeem_unlock_numerator(0), 0);
        assert_eq!(redeem_unlock_numerator(12), 0);
        assert_eq!(redeem_unlock_numerator(13), 1);
        assert_eq!(redeem_unlock_numerator(24), 12);
        assert_eq!(redeem_unlock_numerator(36), 24);
        assert_eq!(redeem_unlock_numerator(60), 48);
        assert_eq!(redeem_unlock_numerator(71), 59);
        assert_eq!(redeem_unlock_numerator(72), 60);
        assert_eq!(redeem_unlock_numerator(73), 60);
        assert_eq!(redeem_unlock_numerator(120), 60);

        assert_eq!(redeem_entitlement(full, 12), 0);
        assert_eq!(
            redeem_entitlement(full, 13),
            parse_tokens("166666.666666666666666666").unwrap()
        );
        // Month 24 = 12/60 = 20%; the old month-60 full-vest point is 48/60 = 80% under v1.4.
        assert_eq!(
            redeem_entitlement(full, 24),
            parse_tokens("2000000").unwrap()
        );
        assert_eq!(
            redeem_entitlement(full, 60),
            parse_tokens("8000000").unwrap()
        );
        assert_eq!(
            redeem_entitlement(full, 71),
            parse_tokens("9833333.333333333333333333").unwrap()
        );
        assert_eq!(redeem_entitlement(full, 72), full);
        assert_eq!(redeem_entitlement(full, 120), full);
        // Floor rounding matches Solidity integer division.
        assert_eq!(redeem_entitlement(1, 13), 0);
        assert_eq!(redeem_entitlement(61, 13), 1);
        assert_eq!(redeem_entitlement(1, 72), 1);

        // Commitment is claimable/transferable only from month 36 (FounderLock.COMMITMENT_LOCK_MONTHS).
        let vested = parse_tokens("4000000").unwrap();
        let claimed = parse_tokens("1000000").unwrap();
        assert_eq!(commitment_claimable(vested, claimed, 0), 0);
        assert_eq!(commitment_claimable(vested, claimed, 24), 0);
        assert_eq!(commitment_claimable(vested, claimed, 35), 0);
        assert_eq!(
            commitment_claimable(vested, claimed, 36),
            parse_tokens("3000000").unwrap()
        );
        assert_eq!(
            commitment_claimable(vested, claimed, 120),
            parse_tokens("3000000").unwrap()
        );
        // Defensive saturation: claimed above vested yields zero rather than underflowing.
        assert_eq!(commitment_claimable(claimed, vested, 36), 0);
    }

    #[test]
    fn bp1_matches_v14_spec_example() {
        // Spec v1.4 section 7.3 valid example: m = 12, no exercise, 12 Commitment tranches vested.
        // S = 1,000,000,000; T = 10,000,000; K = 18,000,000; P = 28,000,000; B = 5,000,000.
        let supply = parse_tokens("1000000000").unwrap();
        let pool = parse_tokens("28000000").unwrap();
        let redeem = parse_tokens("10000000").unwrap();
        let commitment = parse_tokens("18000000").unwrap();
        let burned = parse_tokens("5000000").unwrap();

        let r = bp1_burn(supply, pool, redeem, commitment, burned).unwrap();
        assert_eq!(r.x, "144032921810699588477366");
        assert_eq!(r.x_redeem, "51440329218106995884773");
        assert_eq!(r.x_commitment, "92592592592592592592593");
        assert_eq!(r.redeem_remaining_after, "9948559670781893004115227");
        assert_eq!(r.commitment_unvested_after, "17907407407407407407407407");
        assert_eq!(r.pool_after, "27855967078189300411522634");
        assert_eq!(r.supply_after, "994855967078189300411522634");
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
        let pool = 28_000_000 * WAD;
        let r = bp1_burn(supply, pool, 10_000_000 * WAD, 18_000_000 * WAD, 0).unwrap();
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
    fn redeem_quota_effective_honors_month_cap_snapshot() {
        let t0 = parse_tokens("10000000").unwrap();
        let cap0 = redeem_quota(t0, 0);
        assert_eq!(cap0, 83_333_333_333_333_333_333_333);

        // No snapshot supplied: fresh quota from current remaining.
        assert_eq!(
            redeem_quota_effective(t0, 0, 0, None, 0).unwrap(),
            redeem_quota(t0, 0)
        );
        assert_eq!(redeem_quota_effective(t0, 120, 0, None, 0).unwrap(), 0);

        // First exercise of month 0: 50,000 TSEA. Snapshot cap stays 83,333.333...; the remaining
        // allowance this month is cap - exercisedInMonth = 33,333.333..., NOT remaining / 120.
        let exercised = parse_tokens("50000").unwrap();
        let remaining = t0 - exercised;
        let allowance = redeem_quota_effective(remaining, 0, cap0, Some(0), exercised).unwrap();
        assert_eq!(allowance, cap0 - exercised);
        assert_eq!(format_tokens(allowance), "33333.333333333333333333");
        assert_ne!(allowance, redeem_quota(remaining, 0));
        let cost = redeem_cost(allowance, 108_751_725_172).unwrap();
        assert_eq!(
            cost,
            redeem_cost(cap0 - exercised, 108_751_725_172).unwrap()
        );

        // Same month after a BP1 burn: remaining shrinks further, snapshot cap and exercised are
        // unchanged, so the allowance is still cap - exercised (and never exceeds remaining).
        let remaining_after_bp1 = parse_tokens("9000000").unwrap();
        assert_eq!(
            redeem_quota_effective(remaining_after_bp1, 0, cap0, Some(0), exercised).unwrap(),
            cap0 - exercised
        );
        assert_eq!(
            redeem_quota_effective(parse_tokens("1000").unwrap(), 0, cap0, Some(0), exercised)
                .unwrap(),
            parse_tokens("1000").unwrap()
        );

        // Next month: the old snapshot no longer applies; a fresh quota is computed from the
        // current remaining (9,950,000 / 119), not from the stale month-0 cap.
        let next_month = redeem_quota_effective(remaining, 1, cap0, Some(0), exercised).unwrap();
        assert_eq!(next_month, redeem_quota(remaining, 1));
        assert_ne!(next_month, cap0 - exercised);

        // Exhausted snapshot saturates to zero.
        assert_eq!(
            redeem_quota_effective(remaining, 0, cap0, Some(0), cap0).unwrap(),
            0
        );
        assert_eq!(
            redeem_quota_effective(remaining, 0, cap0, Some(0), cap0 + WAD).unwrap(),
            0
        );

        // Window closed always yields zero, even with a stale snapshot.
        assert_eq!(
            redeem_quota_effective(remaining, 120, cap0, Some(0), exercised).unwrap(),
            0
        );
    }

    #[test]
    fn redeem_quota_effective_rejects_inconsistent_snapshots() {
        let remaining = parse_tokens("10000000").unwrap();
        // month_cap > 0 requires month_cap_month (month 0 is a valid value once supplied).
        assert!(redeem_quota_effective(remaining, 0, remaining, None, 0).is_err());
        assert!(redeem_quota_effective(remaining, 0, remaining, Some(0), 0).is_ok());
        // Future snapshot month is invalid.
        assert!(redeem_quota_effective(remaining, 1, remaining, Some(2), 0).is_err());
        // 0 means unset, so dependent fields without month_cap are rejected rather than ignored.
        assert!(redeem_quota_effective(remaining, 0, 0, Some(0), 0).is_err());
        assert!(redeem_quota_effective(remaining, 0, 0, None, 1).is_err());
        // Rejected even after the window closes.
        assert!(redeem_quota_effective(remaining, 120, 0, None, 1).is_err());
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
