//! `tideseal` CLI Ã¢â‚¬â€ offline, deterministic helpers for TIDESEAL ($TSEA).
//! No network calls, no private keys.

use std::collections::BTreeMap;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use tideseal_core::{
    bootstrap_params, bp1_burn, commitment_claimable, commitment_transferable, commitment_vested,
    format_tokens, month_index, parse_tokens, redeem_claimable, redeem_cost, redeem_eligibility,
    redeem_entitlement, redeem_exercise_allowance, redeem_exercise_window, redeem_expiry_burnable,
    redeem_remaining, redeem_tranche_vest_numerator, redeem_tranche_vested, RedeemExerciseWindow,
    COMMITMENT_CLAIM_START_MONTH, COMMITMENT_FULL_MONTH, REDEEM_FINAL_EXERCISE_MONTH,
    REDEEM_TRANCHE_CLIFF_MONTHS, REDEEM_TRANCHE_VEST_MONTHS,
};

#[derive(Parser, Debug)]
#[command(
    name = "tideseal",
    version,
    about = "TIDESEAL offline toolkit (pure Rust math)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum TokenPosition {
    Token0,
    Token1,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Generate Bootstrap pool/strike parameters from FDV targets and a BNB/USD snapshot.
    BootstrapConfig {
        /// Starting FDV in USD (e.g. 50000 for the launch example at BNB $458).
        #[arg(long)]
        fdv_start_usd: f64,
        /// FDV at the top of the LP range in USD (active v1.5 target is $10B).
        #[arg(long, default_value_t = 10_000_000_000.0)]
        fdv_end_usd: f64,
        /// BNB/USD snapshot used for both pool price and redeem strike.
        #[arg(long)]
        bnb_usd: f64,
        /// Total token supply.
        #[arg(long, default_value_t = 1_000_000_000.0)]
        supply: f64,
        /// Whether TSEA sorts as token0 (TSEA address < WBNB address).
        #[arg(long, value_enum, default_value_t = TokenPosition::Token0)]
        token_position: TokenPosition,
        /// PancakeSwap v3 tick spacing for fee tier 2500.
        #[arg(long, default_value_t = 50)]
        tick_spacing: i64,
    },
    /// Show founder pool month, S5-flex Redeem eligibility/remaining/window, per-tranche Redeem
    /// vesting and Commitment vesting status at a given time.
    Schedule {
        /// Launch timestamp (unix seconds) used at deployment.
        #[arg(long)]
        launch: u64,
        /// Current timestamp (unix seconds); month = floor((now - launch) / 30 days), capped at 120.
        #[arg(long)]
        now: u64,
        /// Initial Redeem bucket in TSEA (human units, up to 18 decimals; S5-flex initial bucket
        /// is 5,000,000 = 0.5% of supply). Eligibility scales linearly with this bucket.
        #[arg(long, default_value = "5000000")]
        redeem_bucket: String,
        /// Cumulative Redeem tokens already exercised (TSEA, human units).
        #[arg(long, default_value = "0")]
        redeem_exercised: String,
        /// Redeem tokens already burned from the bucket by BP1 or expiry (TSEA, human units).
        #[arg(long, default_value = "0")]
        redeem_burned: String,
        /// Already released/claimed Redeem tokens (TSEA, human units).
        #[arg(long, default_value = "0")]
        redeem_released: String,
        /// Exercised Redeem tranche as EXERCISE_MONTH:AMOUNT (TSEA, human units), repeatable.
        /// EXERCISE_MONTH must be 13..=60; same-month entries merge before the floor division.
        #[arg(long = "redeem-tranche", value_name = "MONTH:AMOUNT")]
        redeem_tranches: Vec<String>,
        /// Summary alternative to --redeem-tranche: treat all --redeem-exercised as one tranche
        /// exercised at this month (13..=60). Mutually exclusive with --redeem-tranche.
        #[arg(long)]
        redeem_exercise_month: Option<u64>,
        /// Initial Commitment bucket in TSEA (human units; S5-flex initial bucket is 35,000,000 =
        /// 3.5% of supply).
        #[arg(long, default_value = "35000000")]
        commitment_bucket: String,
        /// Commitment tokens already claimed (TSEA, human units).
        #[arg(long, default_value = "0")]
        commitment_claimed: String,
        /// Optional strike price in BNB wei per 1 whole TSEA (e.g. 108751725172).
        #[arg(long)]
        strike_per_token_wei: Option<u128>,
    },
    /// Simulate a FounderPool BP1 burn: x = pool * B / (S - P), split pro-rata.
    Bp1 {
        /// totalSupply before the BurnEngine burn.
        #[arg(long)]
        supply: String,
        /// FounderPool balance = redeem_remaining + commitment_unvested.
        #[arg(long)]
        pool: String,
        #[arg(long)]
        redeem_remaining: String,
        #[arg(long)]
        commitment_unvested: String,
        /// TSEA amount burned by BurnEngine in this buyback.
        #[arg(long)]
        engine_burned: String,
    },
}

#[derive(Debug, Clone)]
struct ScheduleInputs {
    launch: u64,
    now: u64,
    redeem_bucket: String,
    redeem_exercised: String,
    redeem_burned: String,
    redeem_released: String,
    redeem_tranches: Vec<String>,
    redeem_exercise_month: Option<u64>,
    commitment_bucket: String,
    commitment_claimed: String,
    strike_per_token_wei: Option<u128>,
}

fn parse_tranche_spec(spec: &str) -> Result<(u64, u128), String> {
    let (month_str, amount_str) = spec
        .split_once(':')
        .ok_or_else(|| format!("invalid --redeem-tranche '{spec}': expected MONTH:AMOUNT"))?;
    let month: u64 = month_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid tranche month in '{spec}'"))?;
    let amount = parse_tokens(amount_str.trim())
        .map_err(|e| format!("invalid tranche amount in '{spec}': {e}"))?;
    Ok((month, amount))
}

fn cost_json(tokens_wei: u128, strike: Option<u128>) -> Result<serde_json::Value, String> {
    match strike {
        Some(strike) => {
            let wei = redeem_cost(tokens_wei, strike)?;
            Ok(json!({ "wei": wei.to_string(), "bnb": format_tokens(wei) }))
        }
        None => Ok(json!(null)),
    }
}

fn schedule_report(input: &ScheduleInputs) -> Result<serde_json::Value, String> {
    let bucket = parse_tokens(&input.redeem_bucket)?;
    let exercised = parse_tokens(&input.redeem_exercised)?;
    let burned = parse_tokens(&input.redeem_burned)?;
    let released = parse_tokens(&input.redeem_released)?;
    let commitment_bucket = parse_tokens(&input.commitment_bucket)?;
    let commitment_claimed = parse_tokens(&input.commitment_claimed)?;
    let month = month_index(input.launch, input.now);

    if !input.redeem_tranches.is_empty() && input.redeem_exercise_month.is_some() {
        return Err("--redeem-tranche and --redeem-exercise-month are mutually exclusive".into());
    }
    let mut tranches: Vec<(u64, u128)> = Vec::new();
    if !input.redeem_tranches.is_empty() {
        for spec in &input.redeem_tranches {
            tranches.push(parse_tranche_spec(spec)?);
        }
    } else if let Some(exercise_month) = input.redeem_exercise_month {
        if exercised == 0 {
            return Err("--redeem-exercise-month requires --redeem-exercised > 0".into());
        }
        tranches.push((exercise_month, exercised));
    } else if exercised > 0 {
        return Err(
            "--redeem-exercised > 0 requires --redeem-tranche MONTH:AMOUNT or --redeem-exercise-month"
                .into(),
        );
    }
    // Every exercised token belongs to a tranche, so tranche amounts must sum to cumulative exercised.
    let tranche_total = tranches.iter().try_fold(0u128, |acc, &(_, amount)| {
        acc.checked_add(amount)
            .ok_or_else(|| "tranche total overflow".to_string())
    })?;
    if tranche_total != exercised {
        return Err(format!(
            "--redeem-tranche amounts sum to {tranche_total} wei but --redeem-exercised is {exercised} wei; they must match"
        ));
    }

    // Merge same-month exercises, exactly as redeem_entitlement does for the math.
    let mut merged: BTreeMap<u64, u128> = BTreeMap::new();
    for &(exercise_month, amount) in &tranches {
        let entry = merged.entry(exercise_month).or_insert(0);
        *entry = entry
            .checked_add(amount)
            .ok_or_else(|| "same-month tranche amount overflow".to_string())?;
    }
    // Cumulative exercised through each exercise month cannot exceed that month's eligibility.
    let mut cumulative = 0u128;
    for (&exercise_month, &amount) in &merged {
        cumulative = cumulative
            .checked_add(amount)
            .ok_or_else(|| "cumulative tranche amount overflow".to_string())?;
        let eligible_at_exercise = redeem_eligibility(bucket, exercise_month);
        if cumulative > eligible_at_exercise {
            return Err(format!(
                "cumulative tranches through exercise month {exercise_month} ({cumulative} wei) exceed Redeem eligibility ({eligible_at_exercise} wei) at that month"
            ));
        }
    }

    let window = redeem_exercise_window(month);
    let eligibility = redeem_eligibility(bucket, month);
    let remaining = redeem_remaining(bucket, exercised, burned)?;
    let allowance = redeem_exercise_allowance(bucket, exercised, burned, month)?;
    let expiry_burnable = redeem_expiry_burnable(remaining, month);
    let allowance_cost = cost_json(allowance, input.strike_per_token_wei)?;
    let entitlement = redeem_entitlement(&tranches, month)?;
    let claimable_redeem = redeem_claimable(entitlement, released);

    let mut tranche_views = Vec::with_capacity(merged.len());
    for (exercise_month, amount) in &merged {
        // redeem_entitlement already rejected any exercise month after the current month.
        let since = month - exercise_month;
        let vested = redeem_tranche_vested(*amount, *exercise_month, month)?;
        tranche_views.push(json!({
            "exercise_month": exercise_month,
            "amount_tokens": format_tokens(*amount),
            "amount_wei": amount.to_string(),
            "months_since_exercise": since,
            "vest_numerator_over_48": redeem_tranche_vest_numerator(since),
            "vested_tokens": format_tokens(vested),
            "vested_wei": vested.to_string(),
            "fully_vested": since >= REDEEM_TRANCHE_CLIFF_MONTHS + REDEEM_TRANCHE_VEST_MONTHS,
        }));
    }

    let c_vested = commitment_vested(commitment_bucket, month);
    let c_claimable = commitment_claimable(c_vested, commitment_claimed, month);
    let c_transferable = commitment_transferable(month);

    Ok(json!({
        "month": month,
        "redeem_bucket_tokens": format_tokens(bucket),
        "redeem_bucket_wei": bucket.to_string(),
        "redeem_eligibility_tokens": format_tokens(eligibility),
        "redeem_eligibility_wei": eligibility.to_string(),
        "redeem_exercised_tokens": format_tokens(exercised),
        "redeem_exercised_wei": exercised.to_string(),
        "redeem_burned_tokens": format_tokens(burned),
        "redeem_burned_wei": burned.to_string(),
        "redeem_remaining_tokens": format_tokens(remaining),
        "redeem_remaining_wei": remaining.to_string(),
        "redeem_exercise_window": window,
        "redeem_exercise_open": window == RedeemExerciseWindow::Open,
        "redeem_exercise_closed": window == RedeemExerciseWindow::Closed,
        "redeem_final_exercise_month": REDEEM_FINAL_EXERCISE_MONTH,
        "redeem_exercise_allowance_tokens": format_tokens(allowance),
        "redeem_exercise_allowance_wei": allowance.to_string(),
        "redeem_exercise_allowance_cost": allowance_cost,
        "redeem_expiry_burnable_tokens": format_tokens(expiry_burnable),
        "redeem_expiry_burnable_wei": expiry_burnable.to_string(),
        "redeem_tranches": tranche_views,
        "redeem_tranches_total_tokens": format_tokens(tranche_total),
        "redeem_tranches_total_wei": tranche_total.to_string(),
        "redeem_entitlement_tokens": format_tokens(entitlement),
        "redeem_entitlement_wei": entitlement.to_string(),
        "redeem_released_tokens": format_tokens(released),
        "redeem_released_wei": released.to_string(),
        "redeem_claimable_tokens": format_tokens(claimable_redeem),
        "redeem_claimable_wei": claimable_redeem.to_string(),
        "commitment_bucket_tokens": format_tokens(commitment_bucket),
        "commitment_bucket_wei": commitment_bucket.to_string(),
        "commitment_vested_tokens": format_tokens(c_vested),
        "commitment_vested_wei": c_vested.to_string(),
        "commitment_claimed_tokens": format_tokens(commitment_claimed),
        "commitment_claimed_wei": commitment_claimed.to_string(),
        "commitment_claimable_tokens": format_tokens(c_claimable),
        "commitment_claimable_wei": c_claimable.to_string(),
        "commitment_transferable": c_transferable,
        "commitment_claim_start_month": COMMITMENT_CLAIM_START_MONTH,
        "commitment_full_month": COMMITMENT_FULL_MONTH,
    }))
}

fn bp1_report(
    supply: &str,
    pool: &str,
    redeem_remaining: &str,
    commitment_unvested: &str,
    engine_burned: &str,
) -> Result<serde_json::Value, String> {
    let supply = parse_tokens(supply)?;
    let pool = parse_tokens(pool)?;
    let redeem = parse_tokens(redeem_remaining)?;
    let commitment = parse_tokens(commitment_unvested)?;
    let burned = parse_tokens(engine_burned)?;
    let r = bp1_burn(supply, pool, redeem, commitment, burned)?;
    let parse_wei = |s: &str| s.parse::<u128>().map_err(|e| e.to_string());
    Ok(json!({
        "x_wei": r.x,
        "x_redeem_wei": r.x_redeem,
        "x_commitment_wei": r.x_commitment,
        "x_tokens": format_tokens(parse_wei(&r.x)?),
        "x_redeem_tokens": format_tokens(parse_wei(&r.x_redeem)?),
        "x_commitment_tokens": format_tokens(parse_wei(&r.x_commitment)?),
        "redeem_remaining_after_wei": r.redeem_remaining_after,
        "commitment_unvested_after_wei": r.commitment_unvested_after,
        "pool_after_tokens": format_tokens(parse_wei(&r.pool_after)?),
        "supply_after_tokens": format_tokens(parse_wei(&r.supply_after)?),
    }))
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    match cli.command {
        Commands::BootstrapConfig {
            fdv_start_usd,
            fdv_end_usd,
            bnb_usd,
            supply,
            token_position,
            tick_spacing,
        } => {
            let p = bootstrap_params(
                fdv_start_usd,
                fdv_end_usd,
                bnb_usd,
                supply,
                matches!(token_position, TokenPosition::Token0),
                tick_spacing,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&p).map_err(|e| e.to_string())?
            );
        }
        Commands::Schedule {
            launch,
            now,
            redeem_bucket,
            redeem_exercised,
            redeem_burned,
            redeem_released,
            redeem_tranches,
            redeem_exercise_month,
            commitment_bucket,
            commitment_claimed,
            strike_per_token_wei,
        } => {
            let out = schedule_report(&ScheduleInputs {
                launch,
                now,
                redeem_bucket,
                redeem_exercised,
                redeem_burned,
                redeem_released,
                redeem_tranches,
                redeem_exercise_month,
                commitment_bucket,
                commitment_claimed,
                strike_per_token_wei,
            })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
            );
        }
        Commands::Bp1 {
            supply,
            pool,
            redeem_remaining,
            commitment_unvested,
            engine_burned,
        } => {
            let out = bp1_report(
                &supply,
                &pool,
                &redeem_remaining,
                &commitment_unvested,
                &engine_burned,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
            );
        }
    }
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tideseal_core::MONTH_SECS;

    fn sample_schedule() -> ScheduleInputs {
        ScheduleInputs {
            launch: 1_000_000,
            now: 1_000_000,
            redeem_bucket: "5000000".into(),
            redeem_exercised: "0".into(),
            redeem_burned: "0".into(),
            redeem_released: "0".into(),
            redeem_tranches: vec![],
            redeem_exercise_month: None,
            commitment_bucket: "35000000".into(),
            commitment_claimed: "0".into(),
            strike_per_token_wei: None,
        }
    }

    fn at_month(mut input: ScheduleInputs, month: u64) -> ScheduleInputs {
        input.now = input.launch + month * MONTH_SECS;
        input
    }

    #[test]
    fn schedule_cli_defaults_parse_and_report_month_zero() {
        let cli = Cli::try_parse_from([
            "tideseal", "schedule", "--launch", "1000000", "--now", "1000000",
        ])
        .unwrap();
        let Commands::Schedule {
            launch,
            now,
            redeem_bucket,
            redeem_exercised,
            redeem_burned,
            redeem_released,
            redeem_tranches,
            redeem_exercise_month,
            commitment_bucket,
            commitment_claimed,
            strike_per_token_wei,
        } = cli.command
        else {
            panic!("expected schedule command");
        };
        assert_eq!(redeem_bucket, "5000000");
        assert_eq!(redeem_exercised, "0");
        assert_eq!(redeem_burned, "0");
        assert_eq!(redeem_released, "0");
        assert!(redeem_tranches.is_empty());
        assert_eq!(redeem_exercise_month, None);
        assert_eq!(commitment_bucket, "35000000");
        assert_eq!(commitment_claimed, "0");
        assert_eq!(strike_per_token_wei, None);

        let out = schedule_report(&ScheduleInputs {
            launch,
            now,
            redeem_bucket,
            redeem_exercised,
            redeem_burned,
            redeem_released,
            redeem_tranches,
            redeem_exercise_month,
            commitment_bucket,
            commitment_claimed,
            strike_per_token_wei,
        })
        .unwrap();
        assert_eq!(out["month"], 0);
        assert_eq!(out["redeem_bucket_tokens"], "5000000");
        assert_eq!(out["redeem_eligibility_tokens"], "0");
        assert_eq!(out["redeem_exercised_tokens"], "0");
        assert_eq!(out["redeem_burned_tokens"], "0");
        assert_eq!(out["redeem_remaining_tokens"], "5000000");
        assert_eq!(out["redeem_exercise_window"], "before_cliff");
        assert_eq!(out["redeem_exercise_open"], false);
        assert_eq!(out["redeem_exercise_closed"], false);
        assert_eq!(out["redeem_final_exercise_month"], 60);
        assert_eq!(out["redeem_exercise_allowance_tokens"], "0");
        assert!(out["redeem_exercise_allowance_cost"].is_null());
        assert_eq!(out["redeem_expiry_burnable_tokens"], "0");
        assert!(out["redeem_tranches"].as_array().unwrap().is_empty());
        assert_eq!(out["redeem_entitlement_tokens"], "0");
        assert_eq!(out["redeem_claimable_tokens"], "0");
        assert_eq!(out["commitment_bucket_tokens"], "35000000");
        assert_eq!(out["commitment_vested_tokens"], "0");
        assert_eq!(out["commitment_claimable_tokens"], "0");
        assert_eq!(out["commitment_transferable"], false);
        assert_eq!(out["commitment_claim_start_month"], 37);
        assert_eq!(out["commitment_full_month"], 96);
    }

    #[test]
    fn schedule_boundaries_m12_m13_m26_m60_m61_m120() {
        // m12: still before the cliff.
        let out12 = schedule_report(&at_month(sample_schedule(), 12)).unwrap();
        assert_eq!(out12["month"], 12);
        assert_eq!(out12["redeem_exercise_window"], "before_cliff");
        assert_eq!(out12["redeem_eligibility_tokens"], "0");
        assert_eq!(out12["redeem_exercise_allowance_tokens"], "0");
        assert_eq!(out12["redeem_expiry_burnable_tokens"], "0");
        assert_eq!(out12["commitment_vested_tokens"], "0");
        assert_eq!(out12["commitment_transferable"], false);

        // m13: window opens; cumulative eligibility = 5M / 48 = 104,166.666... TSEA.
        let mut i13 = at_month(sample_schedule(), 13);
        i13.strike_per_token_wei = Some(108_751_725_172);
        let out13 = schedule_report(&i13).unwrap();
        assert_eq!(out13["month"], 13);
        assert_eq!(out13["redeem_exercise_window"], "open");
        assert_eq!(out13["redeem_exercise_open"], true);
        assert_eq!(out13["redeem_exercise_closed"], false);
        assert_eq!(
            out13["redeem_eligibility_tokens"],
            "104166.666666666666666666"
        );
        assert_eq!(out13["redeem_eligibility_wei"], "104166666666666666666666");
        assert_eq!(
            out13["redeem_exercise_allowance_tokens"],
            "104166.666666666666666666"
        );
        assert_eq!(
            out13["redeem_exercise_allowance_wei"],
            "104166666666666666666666"
        );
        assert_eq!(
            out13["redeem_exercise_allowance_cost"]["wei"],
            "11328304705416666"
        );
        assert_eq!(
            out13["redeem_exercise_allowance_cost"]["bnb"],
            "0.011328304705416666"
        );
        assert_eq!(out13["redeem_remaining_tokens"], "5000000");

        // m26: eligibility 5M * 14 / 48; Commitment still locked.
        let out26 = schedule_report(&at_month(sample_schedule(), 26)).unwrap();
        assert_eq!(out26["month"], 26);
        assert_eq!(out26["redeem_exercise_window"], "open");
        assert_eq!(
            out26["redeem_eligibility_tokens"],
            "1458333.333333333333333333"
        );
        assert_eq!(
            out26["redeem_exercise_allowance_tokens"],
            "1458333.333333333333333333"
        );
        assert_eq!(out26["commitment_vested_tokens"], "0");

        // m60: final exercise month, full bucket eligible, nothing burnable yet.
        let out60 = schedule_report(&at_month(sample_schedule(), 60)).unwrap();
        assert_eq!(out60["month"], 60);
        assert_eq!(out60["redeem_exercise_window"], "open");
        assert_eq!(out60["redeem_eligibility_tokens"], "5000000");
        assert_eq!(out60["redeem_exercise_allowance_tokens"], "5000000");
        assert_eq!(out60["redeem_expiry_burnable_tokens"], "0");

        // m61: window closed; unexercised Redeem is burnable; schedule eligibility stays full.
        let out61 = schedule_report(&at_month(sample_schedule(), 61)).unwrap();
        assert_eq!(out61["month"], 61);
        assert_eq!(out61["redeem_exercise_window"], "closed");
        assert_eq!(out61["redeem_exercise_open"], false);
        assert_eq!(out61["redeem_exercise_closed"], true);
        assert_eq!(out61["redeem_eligibility_tokens"], "5000000");
        assert_eq!(out61["redeem_remaining_tokens"], "5000000");
        assert_eq!(out61["redeem_exercise_allowance_tokens"], "0");
        assert_eq!(out61["redeem_expiry_burnable_tokens"], "5000000");
        assert_eq!(
            out61["redeem_expiry_burnable_wei"],
            "5000000000000000000000000"
        );

        // m120: month cap; window closed, Commitment fully vested.
        let out120 = schedule_report(&at_month(sample_schedule(), 120)).unwrap();
        assert_eq!(out120["month"], 120);
        assert_eq!(out120["redeem_exercise_window"], "closed");
        assert_eq!(out120["redeem_exercise_allowance_tokens"], "0");
        assert_eq!(out120["redeem_expiry_burnable_tokens"], "5000000");
        assert_eq!(out120["commitment_vested_tokens"], "35000000");
        assert_eq!(out120["commitment_transferable"], true);
    }

    #[test]
    fn schedule_carry_forward_expiry_and_burn_caps() {
        // 500,000 TSEA exercised at m20 (within m20 eligibility 833,333.333...), nothing else.
        let mut base = sample_schedule();
        base.redeem_exercised = "500000".into();
        base.redeem_exercise_month = Some(20);
        base.strike_per_token_wei = Some(108_751_725_172);

        // Carry-forward: at m25 eligibility is 1,354,166.666...; nothing was forfeited in m21..24.
        let out25 = schedule_report(&at_month(base.clone(), 25)).unwrap();
        assert_eq!(out25["month"], 25);
        assert_eq!(
            out25["redeem_eligibility_tokens"],
            "1354166.666666666666666666"
        );
        assert_eq!(out25["redeem_exercised_tokens"], "500000");
        assert_eq!(out25["redeem_remaining_tokens"], "4500000");
        assert_eq!(
            out25["redeem_exercise_allowance_tokens"],
            "854166.666666666666666666"
        );
        assert_eq!(
            out25["redeem_exercise_allowance_wei"],
            "854166666666666666666666"
        );
        assert_eq!(out25["redeem_tranches"][0]["exercise_month"], 20);
        assert_eq!(out25["redeem_tranches"][0]["months_since_exercise"], 5);
        assert_eq!(out25["redeem_tranches"][0]["vest_numerator_over_48"], 0);
        assert_eq!(out25["redeem_tranches"][0]["vested_tokens"], "0");

        // m26: allowance grows with eligibility, still cumulative minus the 500,000 exercised.
        let out26 = schedule_report(&at_month(base.clone(), 26)).unwrap();
        assert_eq!(
            out26["redeem_eligibility_tokens"],
            "1458333.333333333333333333"
        );
        assert_eq!(
            out26["redeem_exercise_allowance_tokens"],
            "958333.333333333333333333"
        );

        // m59: allowance = 4,895,833.333... - 500,000.
        let out59 = schedule_report(&at_month(base.clone(), 59)).unwrap();
        assert_eq!(
            out59["redeem_eligibility_tokens"],
            "4895833.333333333333333333"
        );
        assert_eq!(
            out59["redeem_exercise_allowance_tokens"],
            "4395833.333333333333333333"
        );

        // m60: final month, remaining 4,500,000 is fully exercisable, nothing burnable yet.
        let out60 = schedule_report(&at_month(base.clone(), 60)).unwrap();
        assert_eq!(out60["redeem_exercise_allowance_tokens"], "4500000");
        assert_eq!(out60["redeem_expiry_burnable_tokens"], "0");

        // m61: window closed, allowance zero, remaining 4,500,000 burnable; vesting continues.
        let out61 = schedule_report(&at_month(base.clone(), 61)).unwrap();
        assert_eq!(out61["redeem_exercise_window"], "closed");
        assert_eq!(out61["redeem_exercise_allowance_tokens"], "0");
        assert_eq!(out61["redeem_expiry_burnable_tokens"], "4500000");
        assert_eq!(out61["redeem_tranches"][0]["months_since_exercise"], 41);
        assert_eq!(out61["redeem_tranches"][0]["vest_numerator_over_48"], 29);
        assert_eq!(
            out61["redeem_entitlement_tokens"],
            "302083.333333333333333333"
        );

        // BP1 burns cap executable allowance at redeem_remaining (5M - 0.5M - 3M = 1.5M at m60).
        let mut capped = at_month(base.clone(), 60);
        capped.redeem_burned = "3000000".into();
        let out_capped = schedule_report(&capped).unwrap();
        assert_eq!(out_capped["redeem_burned_tokens"], "3000000");
        assert_eq!(out_capped["redeem_remaining_tokens"], "1500000");
        assert_eq!(out_capped["redeem_exercise_allowance_tokens"], "1500000");

        // After the expiry burn is applied (4,500,000 burned at m61), nothing remains to burn.
        let mut expired = at_month(base, 61);
        expired.redeem_burned = "4500000".into();
        let out_expired = schedule_report(&expired).unwrap();
        assert_eq!(out_expired["redeem_remaining_tokens"], "0");
        assert_eq!(out_expired["redeem_expiry_burnable_tokens"], "0");
    }

    #[test]
    fn schedule_tranche_vesting_m13_first_claim_m26_full_m73() {
        // Exercise 96,000 TSEA at m13 (within m13 eligibility 104,166.666...):
        // zero through m25, first claim m26, full m73.
        let mut input = sample_schedule();
        input.redeem_exercised = "96000".into();
        input.redeem_tranches = vec!["13:96000".into()];

        let out25 = schedule_report(&at_month(input.clone(), 25)).unwrap();
        assert_eq!(out25["redeem_entitlement_tokens"], "0");
        assert_eq!(out25["redeem_tranches"][0]["exercise_month"], 13);
        assert_eq!(out25["redeem_tranches"][0]["months_since_exercise"], 12);
        assert_eq!(out25["redeem_tranches"][0]["vest_numerator_over_48"], 0);
        assert_eq!(out25["redeem_tranches"][0]["vested_tokens"], "0");
        assert_eq!(out25["redeem_tranches"][0]["fully_vested"], false);

        let out26 = schedule_report(&at_month(input.clone(), 26)).unwrap();
        assert_eq!(out26["month"], 26);
        assert_eq!(out26["redeem_entitlement_tokens"], "2000");
        assert_eq!(out26["redeem_claimable_tokens"], "2000");
        assert_eq!(out26["redeem_tranches"][0]["months_since_exercise"], 13);
        assert_eq!(out26["redeem_tranches"][0]["vest_numerator_over_48"], 1);
        assert_eq!(out26["redeem_tranches"][0]["vested_tokens"], "2000");
        assert_eq!(out26["redeem_tranches"][0]["fully_vested"], false);

        let out72 = schedule_report(&at_month(input.clone(), 72)).unwrap();
        assert_eq!(out72["redeem_entitlement_tokens"], "94000");
        assert_eq!(out72["redeem_tranches"][0]["vest_numerator_over_48"], 47);
        assert_eq!(out72["redeem_tranches"][0]["fully_vested"], false);

        let out73 = schedule_report(&at_month(input, 73)).unwrap();
        assert_eq!(out73["month"], 73);
        assert_eq!(out73["redeem_entitlement_tokens"], "96000");
        assert_eq!(out73["redeem_tranches"][0]["months_since_exercise"], 60);
        assert_eq!(out73["redeem_tranches"][0]["vest_numerator_over_48"], 48);
        assert_eq!(out73["redeem_tranches"][0]["vested_tokens"], "96000");
        assert_eq!(out73["redeem_tranches"][0]["fully_vested"], true);
    }

    #[test]
    fn schedule_tranche_vesting_m60_first_claim_m73_full_m120() {
        // Exercise 1,000,000 TSEA at m60 (final exercise month): zero through m72,
        // first claim m73 (k=13, 1/48), 50% at m96 (k=36, 24/48), full at m120 (k=60).
        let mut input = sample_schedule();
        input.redeem_exercised = "1000000".into();
        input.redeem_exercise_month = Some(60);

        let out60 = schedule_report(&at_month(input.clone(), 60)).unwrap();
        assert_eq!(out60["redeem_exercise_window"], "open");
        assert_eq!(out60["redeem_entitlement_tokens"], "0");
        assert_eq!(out60["redeem_tranches"][0]["months_since_exercise"], 0);

        let out72 = schedule_report(&at_month(input.clone(), 72)).unwrap();
        assert_eq!(out72["redeem_exercise_window"], "closed");
        assert_eq!(out72["redeem_entitlement_tokens"], "0");
        assert_eq!(out72["redeem_tranches"][0]["months_since_exercise"], 12);
        assert_eq!(out72["redeem_tranches"][0]["fully_vested"], false);

        let out73 = schedule_report(&at_month(input.clone(), 73)).unwrap();
        assert_eq!(out73["redeem_tranches"][0]["months_since_exercise"], 13);
        assert_eq!(out73["redeem_tranches"][0]["vest_numerator_over_48"], 1);
        assert_eq!(
            out73["redeem_entitlement_tokens"],
            "20833.333333333333333333"
        );
        assert_eq!(
            out73["redeem_tranches"][0]["vested_wei"],
            "20833333333333333333333"
        );

        let out96 = schedule_report(&at_month(input.clone(), 96)).unwrap();
        assert_eq!(out96["redeem_tranches"][0]["months_since_exercise"], 36);
        assert_eq!(out96["redeem_tranches"][0]["vest_numerator_over_48"], 24);
        assert_eq!(out96["redeem_entitlement_tokens"], "500000");
        assert_eq!(out96["redeem_tranches"][0]["fully_vested"], false);

        let out119 = schedule_report(&at_month(input.clone(), 119)).unwrap();
        assert_eq!(out119["redeem_tranches"][0]["months_since_exercise"], 59);
        assert_eq!(out119["redeem_tranches"][0]["vest_numerator_over_48"], 47);
        assert_eq!(
            out119["redeem_entitlement_tokens"],
            "979166.666666666666666666"
        );

        let out120 = schedule_report(&at_month(input, 120)).unwrap();
        assert_eq!(out120["month"], 120);
        assert_eq!(out120["redeem_tranches"][0]["months_since_exercise"], 60);
        assert_eq!(out120["redeem_tranches"][0]["vest_numerator_over_48"], 48);
        assert_eq!(out120["redeem_tranches"][0]["vested_tokens"], "1000000");
        assert_eq!(out120["redeem_tranches"][0]["fully_vested"], true);
        assert_eq!(out120["redeem_entitlement_tokens"], "1000000");
    }

    #[test]
    fn schedule_sums_tranches_at_m73_and_reports_claimable() {
        let mut input = sample_schedule();
        input.redeem_exercised = "1096000".into();
        input.redeem_tranches = vec!["13:96000".into(), "60:1000000".into()];
        input.redeem_released = "100000".into();

        let out = schedule_report(&at_month(input, 73)).unwrap();
        assert_eq!(out["month"], 73);
        assert_eq!(out["redeem_exercise_window"], "closed");
        assert_eq!(out["redeem_exercise_allowance_tokens"], "0");
        assert_eq!(out["redeem_remaining_tokens"], "3904000");
        assert_eq!(out["redeem_expiry_burnable_tokens"], "3904000");
        assert_eq!(out["redeem_tranches"].as_array().unwrap().len(), 2);

        assert_eq!(out["redeem_tranches"][0]["exercise_month"], 13);
        assert_eq!(out["redeem_tranches"][0]["amount_tokens"], "96000");
        assert_eq!(out["redeem_tranches"][0]["months_since_exercise"], 60);
        assert_eq!(out["redeem_tranches"][0]["vest_numerator_over_48"], 48);
        assert_eq!(out["redeem_tranches"][0]["vested_tokens"], "96000");
        assert_eq!(out["redeem_tranches"][0]["fully_vested"], true);

        assert_eq!(out["redeem_tranches"][1]["exercise_month"], 60);
        assert_eq!(out["redeem_tranches"][1]["amount_tokens"], "1000000");
        assert_eq!(out["redeem_tranches"][1]["months_since_exercise"], 13);
        assert_eq!(out["redeem_tranches"][1]["vest_numerator_over_48"], 1);
        assert_eq!(
            out["redeem_tranches"][1]["vested_tokens"],
            "20833.333333333333333333"
        );
        assert_eq!(out["redeem_tranches"][1]["fully_vested"], false);

        assert_eq!(out["redeem_tranches_total_tokens"], "1096000");
        assert_eq!(
            out["redeem_entitlement_tokens"],
            "116833.333333333333333333"
        );
        assert_eq!(out["redeem_entitlement_wei"], "116833333333333333333333");
        assert_eq!(out["redeem_released_tokens"], "100000");
        assert_eq!(out["redeem_claimable_tokens"], "16833.333333333333333333");
    }

    #[test]
    fn schedule_same_month_tranches_merge_before_floor() {
        let mut single = sample_schedule();
        single.redeem_exercised = "96000".into();
        single.redeem_tranches = vec!["13:96000".into()];

        let mut split = sample_schedule();
        split.redeem_exercised = "96000".into();
        split.redeem_tranches = vec!["13:48000".into(), "13:48000".into()];

        let out_single = schedule_report(&at_month(single, 26)).unwrap();
        let out_split = schedule_report(&at_month(split, 26)).unwrap();
        assert_eq!(out_split, out_single);
        assert_eq!(out_split["redeem_entitlement_tokens"], "2000");
        assert_eq!(out_split["redeem_tranches"].as_array().unwrap().len(), 1);
        assert_eq!(out_split["redeem_tranches"][0]["amount_tokens"], "96000");

        // 29 + 30 wei at k=13: merged floor(59/48) = 1 wei, the same as one 59-wei tranche.
        let mut weird = sample_schedule();
        weird.redeem_exercised = "0.000000000000000059".into();
        weird.redeem_tranches = vec![
            "13:0.000000000000000029".into(),
            "13:0.00000000000000003".into(),
        ];
        let out_weird = schedule_report(&at_month(weird, 26)).unwrap();
        assert_eq!(out_weird["redeem_entitlement_wei"], "1");
        assert_eq!(
            out_weird["redeem_entitlement_tokens"],
            "0.000000000000000001"
        );
        assert_eq!(out_weird["redeem_tranches"][0]["amount_wei"], "59");
    }

    #[test]
    fn schedule_commitment_boundaries_m36_m37_m60_m96_m120() {
        let base = sample_schedule();

        // m36: cliff, nothing vested/claimable/transferable.
        let out36 = schedule_report(&at_month(base.clone(), 36)).unwrap();
        assert_eq!(out36["month"], 36);
        assert_eq!(out36["commitment_vested_tokens"], "0");
        assert_eq!(out36["commitment_claimable_tokens"], "0");
        assert_eq!(out36["commitment_transferable"], false);

        // m37: first tranche = K/60 = 583,333.333... TSEA of the 35,000,000 bucket.
        let mut c37 = at_month(base.clone(), 37);
        c37.commitment_claimed = "100000".into();
        let out37 = schedule_report(&c37).unwrap();
        assert_eq!(
            out37["commitment_vested_tokens"],
            "583333.333333333333333333"
        );
        assert_eq!(out37["commitment_vested_wei"], "583333333333333333333333");
        assert_eq!(
            out37["commitment_claimable_tokens"],
            "483333.333333333333333333"
        );
        assert_eq!(out37["commitment_transferable"], true);

        // m60: 24 monthly tranches vested (iterated floor).
        let out60 = schedule_report(&at_month(base.clone(), 60)).unwrap();
        assert_eq!(
            out60["commitment_vested_tokens"],
            "13999999.999999999999999992"
        );
        assert_eq!(out60["commitment_transferable"], true);

        // m96: fully vested; m120 stays full.
        let out96 = schedule_report(&at_month(base.clone(), 96)).unwrap();
        assert_eq!(out96["commitment_vested_tokens"], "35000000");
        assert_eq!(out96["commitment_claimable_tokens"], "35000000");
        assert_eq!(out96["commitment_transferable"], true);

        let out120 = schedule_report(&at_month(base.clone(), 120)).unwrap();
        assert_eq!(out120["commitment_vested_tokens"], "35000000");
        assert_eq!(out120["commitment_claimable_tokens"], "35000000");

        // Claimed above vested saturates to zero claimable.
        let mut over = at_month(base, 37);
        over.commitment_claimed = "1000000".into();
        let out_over = schedule_report(&over).unwrap();
        assert_eq!(out_over["commitment_claimable_tokens"], "0");
    }

    #[test]
    fn schedule_rejects_invalid_flag_combinations() {
        let base = sample_schedule();

        // Exercised > 0 needs a tranche breakdown or the summary exercise month.
        let mut x = base.clone();
        x.redeem_exercised = "100".into();
        assert!(schedule_report(&at_month(x, 26)).is_err());

        // Both tranche flags are mutually exclusive.
        let mut x = base.clone();
        x.redeem_exercised = "100".into();
        x.redeem_tranches = vec!["13:100".into()];
        x.redeem_exercise_month = Some(13);
        assert!(schedule_report(&at_month(x, 26)).is_err());

        // Summary month requires exercised > 0, and must be in 13..=60.
        let mut x = base.clone();
        x.redeem_exercise_month = Some(13);
        assert!(schedule_report(&at_month(x, 26)).is_err());
        for bad_month in [12, 61] {
            let mut x = base.clone();
            x.redeem_exercised = "100".into();
            x.redeem_exercise_month = Some(bad_month);
            assert!(schedule_report(&at_month(x, 120)).is_err());
        }
        let mut ok = base.clone();
        ok.redeem_exercised = "100".into();
        ok.redeem_exercise_month = Some(13);
        assert!(schedule_report(&at_month(ok, 26)).is_ok());

        // Tranche amounts must sum to cumulative exercised.
        let mut x = base.clone();
        x.redeem_exercised = "100".into();
        x.redeem_tranches = vec!["13:99".into()];
        assert!(schedule_report(&at_month(x, 26)).is_err());

        // Malformed, out-of-window, zero, or negative tranche specs are rejected.
        for spec in [
            "13", "abc:100", "13:abc", "12:100", "61:100", "13:0", "13:-1",
        ] {
            let mut x = base.clone();
            x.redeem_exercised = "100".into();
            x.redeem_tranches = vec![spec.into()];
            assert!(
                schedule_report(&at_month(x, 100)).is_err(),
                "spec {spec} should be rejected"
            );
        }

        // A tranche cannot be exercised in the future relative to the queried month.
        let mut x = base.clone();
        x.redeem_exercised = "100".into();
        x.redeem_tranches = vec!["60:100".into()];
        assert!(schedule_report(&at_month(x, 26)).is_err());

        // Cumulative tranches through an exercise month cannot exceed eligibility at that month:
        // at m13 only 5M/48 = 104,166.666... TSEA is eligible, so 120,000 at m13 is invalid.
        let mut x = base.clone();
        x.redeem_exercised = "120000".into();
        x.redeem_tranches = vec!["13:120000".into()];
        assert!(schedule_report(&at_month(x, 26)).is_err());
        let mut x = base.clone();
        x.redeem_exercised = "1000000".into();
        x.redeem_tranches = vec!["13:100000".into(), "20:900000".into()];
        assert!(schedule_report(&at_month(x, 26)).is_err());

        // exercised + burned cannot exceed the Redeem bucket.
        let mut x = base.clone();
        x.redeem_exercised = "5000000".into();
        x.redeem_exercise_month = Some(60);
        x.redeem_burned = "1".into();
        assert!(schedule_report(&at_month(x, 60)).is_err());
    }

    #[test]
    fn schedule_cli_parses_s5_flex_flags() {
        let cli = Cli::try_parse_from([
            "tideseal",
            "schedule",
            "--launch",
            "1000000",
            "--now",
            "190216000",
            "--redeem-bucket",
            "5000000",
            "--redeem-exercised",
            "1096000",
            "--redeem-burned",
            "500000",
            "--redeem-released",
            "100000",
            "--redeem-tranche",
            "13:96000",
            "--redeem-tranche",
            "60:1000000",
            "--commitment-bucket",
            "35000000",
            "--commitment-claimed",
            "100000",
            "--strike-per-token-wei",
            "108751725172",
        ])
        .unwrap();
        let Commands::Schedule {
            launch,
            now,
            redeem_bucket,
            redeem_exercised,
            redeem_burned,
            redeem_released,
            redeem_tranches,
            redeem_exercise_month,
            commitment_bucket,
            commitment_claimed,
            strike_per_token_wei,
        } = cli.command
        else {
            panic!("expected schedule command");
        };
        assert_eq!(launch, 1_000_000);
        assert_eq!(now, 190_216_000);
        assert_eq!(redeem_bucket, "5000000");
        assert_eq!(redeem_exercised, "1096000");
        assert_eq!(redeem_burned, "500000");
        assert_eq!(redeem_released, "100000");
        assert_eq!(redeem_tranches, vec!["13:96000", "60:1000000"]);
        assert_eq!(redeem_exercise_month, None);
        assert_eq!(commitment_bucket, "35000000");
        assert_eq!(commitment_claimed, "100000");
        assert_eq!(strike_per_token_wei, Some(108_751_725_172));

        let cli = Cli::try_parse_from([
            "tideseal",
            "schedule",
            "--launch",
            "1000000",
            "--now",
            "1000000",
            "--redeem-exercised",
            "1000",
            "--redeem-exercise-month",
            "13",
        ])
        .unwrap();
        let Commands::Schedule {
            redeem_exercise_month,
            redeem_tranches,
            ..
        } = cli.command
        else {
            panic!("expected schedule command");
        };
        assert_eq!(redeem_exercise_month, Some(13));
        assert!(redeem_tranches.is_empty());

        // Removed pre-S5-flex (v1.4) monthCap flags are no longer accepted.
        for old_flag in ["--month-cap", "--month-cap-month", "--exercised-in-month"] {
            let parsed = Cli::try_parse_from([
                "tideseal", "schedule", "--launch", "1000000", "--now", "1000000", old_flag, "1",
            ]);
            assert!(parsed.is_err(), "{old_flag} should be removed");
        }
    }

    #[test]
    fn bp1_cli_report_accounts_for_engine_burn_with_empty_pool() {
        let out = bp1_report("1000000000", "0", "0", "0", "5000000").unwrap();
        assert_eq!(out["x_tokens"], "0");
        assert_eq!(out["x_redeem_tokens"], "0");
        assert_eq!(out["x_commitment_tokens"], "0");
        assert_eq!(out["pool_after_tokens"], "0");
        assert_eq!(out["supply_after_tokens"], "995000000");
    }
}
