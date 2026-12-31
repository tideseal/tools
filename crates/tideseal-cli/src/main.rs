//! `tideseal` CLI — offline, deterministic helpers for TIDESEAL ($TSEA).
//! No network calls, no private keys.

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use tideseal_core::{
    bootstrap_params, bp1_burn, commitment_claimable, format_tokens, month_index, parse_tokens,
    redeem_cost, redeem_entitlement, redeem_quota, redeem_unlock_numerator, COMMITMENT_LOCK_MONTHS,
    MAX_MONTHS,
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
        /// Starting FDV in USD (e.g. 500000).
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
        } => {
            let remaining = parse_tokens(&redeem_remaining)?;
            let total = parse_tokens(&redeem_total)?;
            let released = parse_tokens(&redeem_released)?;
            let vested = parse_tokens(&commitment_vested)?;
            let claimed = parse_tokens(&commitment_claimed)?;
            let month = month_index(launch, now);
            let quota = redeem_quota(remaining, month);
            let cost = match strike_per_token_wei {
                Some(strike) => {
                    let wei = redeem_cost(quota, strike)?;
                    json!({ "wei": wei.to_string(), "bnb": format_tokens(wei) })
                }
                None => json!(null),
            };
            let entitlement = redeem_entitlement(total, month);
            let claimable_redeem = entitlement.saturating_sub(released);
            let claimable_commitment = commitment_claimable(vested, claimed, month);

            let out = json!({
                "month": month,
                "window_closed": month >= MAX_MONTHS,
                "redeem_quota_tokens": format_tokens(quota),
                "redeem_quota_wei": quota.to_string(),
                "redeem_quota_cost": cost,
                "redeem_unlock_numerator_over_60": redeem_unlock_numerator(month),
                "redeem_entitlement_tokens": format_tokens(entitlement),
                "redeem_claimable_tokens": format_tokens(claimable_redeem),
                "commitment_claimable_tokens": format_tokens(claimable_commitment),
                "commitment_transferable": month >= COMMITMENT_LOCK_MONTHS,
            });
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
            let supply = parse_tokens(&supply)?;
            let pool = parse_tokens(&pool)?;
            let redeem = parse_tokens(&redeem_remaining)?;
            let commitment = parse_tokens(&commitment_unvested)?;
            let burned = parse_tokens(&engine_burned)?;
            let r = bp1_burn(supply, pool, redeem, commitment, burned)?;
            let out = json!({
                "x_wei": r.x,
                "x_redeem_wei": r.x_redeem,
                "x_commitment_wei": r.x_commitment,
                "x_tokens": format_tokens(r.x.parse::<u128>().map_err(|e| e.to_string())?),
                "x_redeem_tokens": format_tokens(r.x_redeem.parse::<u128>().map_err(|e| e.to_string())?),
                "x_commitment_tokens": format_tokens(r.x_commitment.parse::<u128>().map_err(|e| e.to_string())?),
                "redeem_remaining_after_wei": r.redeem_remaining_after,
                "commitment_unvested_after_wei": r.commitment_unvested_after,
                "pool_after_tokens": format_tokens(r.pool_after.parse::<u128>().map_err(|e| e.to_string())?),
                "supply_after_tokens": format_tokens(r.supply_after.parse::<u128>().map_err(|e| e.to_string())?),
            });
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
