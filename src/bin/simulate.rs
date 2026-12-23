//! Concurrency simulator CLI (`simulate`) for stress-testing Tomato Live.

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "simulate",
    version,
    about = "Tomato Live concurrency simulator"
)]
struct Args {
    /// Target API base URL.
    #[arg(long, default_value = "http://localhost:8080")]
    base_url: String,
    /// Number of simulated riders.
    #[arg(long, default_value_t = 100)]
    riders: usize,
    /// Number of simulated orders.
    #[arg(long, default_value_t = 300)]
    orders: usize,
    /// Simulation duration in seconds.
    #[arg(long, default_value_t = 120)]
    duration_secs: u64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt().with_target(false).init();
    let args = Args::parse();
    tracing::info!(
        base_url = %args.base_url,
        riders = args.riders,
        orders = args.orders,
        duration_secs = args.duration_secs,
        "simulator scaffold ready (full load workflow implemented in phase 5)"
    );
    Ok(())
}
