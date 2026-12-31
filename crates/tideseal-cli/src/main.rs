//! `tideseal` CLI — offline, deterministic helpers for TIDESEAL ($TSEA).
//! No network calls, no private keys.

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use tideseal_core::{
    bootstrap_params, bp1_burn, commitment_claimable, format_tokens, month_index, parse_tokens,
    redeem_cost, redeem_entitlement, redeem_quota_effective, redeem_unlock_numerator,
    COMMITMENT_LOCK_MONTHS, MAX_MONTHS,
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
        /// Starting FDV in USD (e.g. 50000 for the v1.4 launch example at BNB $458).
        #[arg(long)]
        fdv_start_usd: f64,
        /// FDV at the top of the LP range in USD.
        #[arg(long, default_value_t = 250_000_000.0)]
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
    /// Show founder pool month, redeem quota/cost and vesting status at a given time.
    Schedule {
        /// Launch timestamp (unix seconds) used at deployment.
        #[arg(long)]
        launch: u64,
        /// Current timestamp (unix seconds).
        #[arg(long)]
        now: u64,
        /// Remaining Redeem bucket in TSEA (human units, up to 18 decimals; v1.4 initial bucket is 10,000,000).
        #[arg(long, default_value = "10000000")]
        redeem_remaining: String,
        /// Cumulative Redeem tokens exercised (for vesting entitlement).
        #[arg(long, default_value = "0")]
        redeem_total: String,
        /// Already released Redeem tokens.
        #[arg(long, default_value = "0")]
        redeem_released: String,
        /// Commitment tokens vested so far.
        #[arg(long, default_value = "0")]
        commitment_vested: String,
        /// Commitment tokens already claimed.
        #[arg(long, default_value = "0")]
        commitment_claimed: String,
        /// Optional strike price in BNB wei per 1 whole TSEA (e.g. 108751725172).
        #[arg(long)]
        strike_per_token_wei: Option<u128>,
        /// On-chain FounderPool `monthCap` snapshot in TSEA (human units). 0 (default) means no
        /// snapshot is supplied and a fresh quota is computed from `--redeem-remaining`.
        #[arg(long, default_value = "0")]
        month_cap: String,
        /// On-chain FounderPool `monthCapMonth` for `--month-cap` (0 is a valid month; required
        /// whenever `--month-cap` is non-zero).
        #[arg(long)]
        month_cap_month: Option<u64>,
        /// On-chain FounderPool `exercisedInMonth` already exercised against the snapshot (TSEA,
        /// human units). Only reduces the quota when `--month-cap-month` equals the current month.
        #[arg(long, default_value = "0")]
        exercised_in_month: String,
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

struct ScheduleInputs {
    launch: u64,
    now: u64,
    redeem_remaining: String,
    redeem_total: String,
    redeem_released: String,
    commitment_vested: String,
    commitment_claimed: String,
    strike_per_token_wei: Option<u128>,
    month_cap: String,
    month_cap_month: Option<u64>,
    exercised_in_month: String,
}

fn schedule_report(input: &ScheduleInputs) -> Result<serde_json::Value, String> {
    let remaining = parse_tokens(&input.redeem_remaining)?;
    let total = parse_tokens(&input.redeem_total)?;
    let released = parse_tokens(&input.redeem_released)?;
    let vested = parse_tokens(&input.commitment_vested)?;
    let claimed = parse_tokens(&input.commitment_claimed)?;
    let month_cap = parse_tokens(&input.month_cap)?;
    let exercised = parse_tokens(&input.exercised_in_month)?;
    let month = month_index(input.launch, input.now);
    // FounderPool snapshots monthCap on the first exercise of a month; honour that snapshot
    // instead of recomputing from the current remaining balance.
    let quota = redeem_quota_effective(
        remaining,
        month,
        month_cap,
        input.month_cap_month,
        exercised,
    )?;
    let cost = match input.strike_per_token_wei {
        Some(strike) => {
            let wei = redeem_cost(quota, strike)?;
            json!({ "wei": wei.to_string(), "bnb": format_tokens(wei) })
        }
        None => json!(null),
    };
    let entitlement = redeem_entitlement(total, month);
    let claimable_redeem = entitlement.saturating_sub(released);
    let claimable_commitment = commitment_claimable(vested, claimed, month);

    let closed = month >= MAX_MONTHS;
    let active_snapshot = month_cap > 0 && input.month_cap_month == Some(month);
    let quota_source = if closed {
        "window_closed"
    } else if active_snapshot {
        "month_cap_snapshot"
    } else {
        "fresh"
    };
    let month_cap_month = if active_snapshot {
        json!(input.month_cap_month)
    } else {
        json!(null)
    };
    let month_cap_tokens = if active_snapshot {
        json!(format_tokens(month_cap))
    } else {
        json!(null)
    };
    let month_cap_wei = if active_snapshot {
        json!(month_cap.to_string())
    } else {
        json!(null)
    };

    Ok(json!({
        "month": month,
        "window_closed": closed,
        "redeem_quota_source": quota_source,
        "redeem_quota_tokens": format_tokens(quota),
        "redeem_quota_wei": quota.to_string(),
        "redeem_quota_cost": cost,
        "month_cap_month": month_cap_month,
        "month_cap_tokens": month_cap_tokens,
        "month_cap_wei": month_cap_wei,
        "exercised_in_month_tokens": format_tokens(exercised),
        "exercised_in_month_wei": exercised.to_string(),
        "redeem_unlock_numerator_over_60": redeem_unlock_numerator(month),
        "redeem_entitlement_tokens": format_tokens(entitlement),
        "redeem_claimable_tokens": format_tokens(claimable_redeem),
        "commitment_claimable_tokens": format_tokens(claimable_commitment),
        "commitment_transferable": month >= COMMITMENT_LOCK_MONTHS,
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
            redeem_remaining,
            redeem_total,
            redeem_released,
            commitment_vested,
            commitment_claimed,
            strike_per_token_wei,
            month_cap,
            month_cap_month,
            exercised_in_month,
        } => {
            let out = schedule_report(&ScheduleInputs {
                launch,
                now,
                redeem_remaining,
                redeem_total,
                redeem_released,
                commitment_vested,
                commitment_claimed,
                strike_per_token_wei,
                month_cap,
                month_cap_month,
                exercised_in_month,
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

    fn sample_schedule() -> ScheduleInputs {
        ScheduleInputs {
            launch: 1_000_000,
            now: 1_000_000,
            redeem_remaining: "10000000".into(),
            redeem_total: "0".into(),
            redeem_released: "0".into(),
            commitment_vested: "0".into(),
            commitment_claimed: "0".into(),
            strike_per_token_wei: None,
            month_cap: "0".into(),
            month_cap_month: None,
            exercised_in_month: "0".into(),
        }
    }

    #[test]
    fn schedule_cli_defaults_parse_and_report_fresh_quota() {
        let cli = Cli::try_parse_from([
            "tideseal", "schedule", "--launch", "1000000", "--now", "1000000",
        ])
        .unwrap();
        let Commands::Schedule {
            launch,
            now,
            redeem_remaining,
            redeem_total,
            redeem_released,
            commitment_vested,
            commitment_claimed,
            strike_per_token_wei,
            month_cap,
            month_cap_month,
            exercised_in_month,
        } = cli.command
        else {
            panic!("expected schedule command");
        };
        assert_eq!(month_cap, "0");
        assert_eq!(month_cap_month, None);
        assert_eq!(exercised_in_month, "0");

        let out = schedule_report(&ScheduleInputs {
            launch,
            now,
            redeem_remaining,
            redeem_total,
            redeem_released,
            commitment_vested,
            commitment_claimed,
            strike_per_token_wei,
            month_cap,
            month_cap_month,
            exercised_in_month,
        })
        .unwrap();
        assert_eq!(out["month"], 0);
        assert_eq!(out["window_closed"], false);
        assert_eq!(out["redeem_quota_source"], "fresh");
        assert_eq!(out["redeem_quota_tokens"], "83333.333333333333333333");
        assert_eq!(out["redeem_quota_wei"], "83333333333333333333333");
        assert!(out["month_cap_month"].is_null());
        assert!(out["month_cap_tokens"].is_null());
        assert!(out["redeem_quota_cost"].is_null());
    }

    #[test]
    fn schedule_same_month_snapshot_uses_cap_minus_exercised() {
        // Month 0: first exercise of 50,000 TSEA snapshotted monthCap = 10,000,000 / 120.
        // Remaining is 9,950,000; further exercises this month are capped by
        // monthCap - exercisedInMonth = 33,333.333333333333333333 TSEA, not remaining / 120.
        let mut input = sample_schedule();
        input.redeem_remaining = "9950000".into();
        input.redeem_total = "50000".into();
        input.month_cap = "83333.333333333333333333".into();
        input.month_cap_month = Some(0);
        input.exercised_in_month = "50000".into();
        input.strike_per_token_wei = Some(108_751_725_172);

        let out = schedule_report(&input).unwrap();
        assert_eq!(out["month"], 0);
        assert_eq!(out["redeem_quota_source"], "month_cap_snapshot");
        assert_eq!(out["redeem_quota_tokens"], "33333.333333333333333333");
        assert_eq!(out["redeem_quota_wei"], "33333333333333333333333");
        assert_eq!(out["month_cap_month"], 0);
        assert_eq!(out["month_cap_tokens"], "83333.333333333333333333");
        assert_eq!(out["month_cap_wei"], "83333333333333333333333");
        assert_eq!(out["exercised_in_month_tokens"], "50000");
        // Cost follows the remaining allowance: 33,333.333333333333333333 TSEA * strike / 1e18.
        let expected_cost = redeem_cost(33_333_333_333_333_333_333_333, 108_751_725_172).unwrap();
        assert_eq!(out["redeem_quota_cost"]["wei"], expected_cost.to_string());
        assert_eq!(
            out["redeem_quota_cost"]["bnb"],
            format_tokens(expected_cost)
        );
    }

    #[test]
    fn schedule_snapshot_from_previous_month_recomputes_fresh_quota() {
        // Month 1: the month-0 snapshot no longer applies; fresh quota = remaining / 119.
        let mut input = sample_schedule();
        input.now = 1_000_000 + tideseal_core::MONTH_SECS;
        input.redeem_remaining = "9950000".into();
        input.redeem_total = "50000".into();
        input.month_cap = "83333.333333333333333333".into();
        input.month_cap_month = Some(0);
        input.exercised_in_month = "50000".into();

        let out = schedule_report(&input).unwrap();
        assert_eq!(out["month"], 1);
        assert_eq!(out["redeem_quota_source"], "fresh");
        let expected = parse_tokens("9950000").unwrap() / 119;
        assert_eq!(out["redeem_quota_wei"], expected.to_string());
        assert!(out["month_cap_month"].is_null());
        assert!(out["month_cap_tokens"].is_null());
        assert_eq!(out["exercised_in_month_tokens"], "50000");
    }

    #[test]
    fn schedule_rejects_inconsistent_snapshot_flags() {
        let mut input = sample_schedule();
        input.month_cap = "83333.333333333333333333".into();
        // Snapshot without its month.
        assert!(schedule_report(&input).is_err());
        // Snapshot month 0 supplied explicitly is valid.
        input.month_cap_month = Some(0);
        assert!(schedule_report(&input).is_ok());
        // Snapshot from the future.
        input.month_cap_month = Some(1);
        assert!(schedule_report(&input).is_err());

        // Dependent fields without a snapshot are rejected.
        let mut input = sample_schedule();
        input.exercised_in_month = "100".into();
        assert!(schedule_report(&input).is_err());
        let mut input = sample_schedule();
        input.month_cap_month = Some(0);
        assert!(schedule_report(&input).is_err());
    }

    #[test]
    fn schedule_cli_parses_snapshot_flags() {
        let cli = Cli::try_parse_from([
            "tideseal",
            "schedule",
            "--launch",
            "1000000",
            "--now",
            "1000000",
            "--month-cap",
            "83333.333333333333333333",
            "--month-cap-month",
            "0",
            "--exercised-in-month",
            "50000",
        ])
        .unwrap();
        let Commands::Schedule {
            month_cap,
            month_cap_month,
            exercised_in_month,
            ..
        } = cli.command
        else {
            panic!("expected schedule command");
        };
        assert_eq!(month_cap, "83333.333333333333333333");
        assert_eq!(month_cap_month, Some(0));
        assert_eq!(exercised_in_month, "50000");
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
