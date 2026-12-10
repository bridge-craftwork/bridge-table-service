use anyhow::{Context, Result};

pub struct Config {
    pub port: u16,
    pub log_level: String,
    pub log_format: String,
    pub database_path: String,
    /// Where the stage keeps uploaded PDFs and pictures (by content hash).
    pub stage_dir: String,
    pub dashboard_secret: String,
    pub ticket_secret: String,
    /// BEN cardplay engine. On the droplet set `BEN_URL=http://ben:8085`
    /// (same bridge-net docker network) instead of the public hostname.
    pub ben_url: String,
    /// BBA bidding engine (Windows-VM-hosted, public URL only). Used only
    /// with `BID_BOT=bba`.
    pub bba_url: String,
    /// rusty-seat-service (Rusty bidding, BEN-compatible `/bid`). On the
    /// droplet set `RUSTY_URL=http://rusty-seat-service:8006` (same
    /// bridge-net docker network).
    pub rusty_url: String,
    /// The stock convention card Rusty bids with (`RUSTY_CARD`).
    pub rusty_card: String,
    /// Which engine bids for bot seats: `rusty` (default) or `bba`.
    pub bid_bot: crate::bots::BidBot,
    /// Per-call budget for BEN cardplay requests, in milliseconds. Leads
    /// and early plays routinely need >8s even on a warm BEN; the
    /// RandomLegal fallback still catches anything slower than this.
    pub bot_timeout_ms: u64,
    /// bridge-dealer-service (dealer3 wrapper) for script-generated deals.
    /// On the droplet: internal `http://bridge-dealer-service:8001`.
    pub dealer_url: String,
    /// Bearer token for the dealer service. Absent → the "script" deal
    /// source politely reports itself unavailable.
    pub dealer_token: Option<String>,
    /// Re-check players' claims with bridge-solver before applying them
    /// (`VERIFY_CLAIMS`, default on; `0`/`false` trusts the client's check).
    /// Teacher rulings are never checked.
    pub verify_claims: bool,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            port: env_or("PORT", "8004").parse().context("PORT")?,
            log_level: env_or("LOG_LEVEL", "info"),
            log_format: env_or("LOG_FORMAT", "json"),
            database_path: env_or("DATABASE_PATH", "./data/bridge-table-service.db"),
            stage_dir: env_or("STAGE_DIR", "./data/stage"),
            dashboard_secret: std::env::var("DASHBOARD_SECRET")
                .context("DASHBOARD_SECRET is required")?,
            ticket_secret: std::env::var("TICKET_SECRET").context("TICKET_SECRET is required")?,
            ben_url: env_or("BEN_URL", "https://ben.bridge-craftwork.com"),
            bba_url: env_or("BBA_URL", "https://bba.harmonicsystems.com"),
            rusty_url: env_or("RUSTY_URL", "https://rusty-seat.bridge-craftwork.com"),
            rusty_card: env_or("RUSTY_CARD", "21GF-DEFAULT"),
            bid_bot: {
                let v = env_or("BID_BOT", "rusty");
                crate::bots::BidBot::parse(&v)
                    .with_context(|| format!("BID_BOT={v:?} (expected rusty or bba)"))?
            },
            bot_timeout_ms: env_or("BOT_TIMEOUT_MS", "20000")
                .parse()
                .context("BOT_TIMEOUT_MS")?,
            dealer_url: env_or("DEALER_URL", "http://bridge-dealer-service:8001"),
            dealer_token: std::env::var("DEALER_TOKEN").ok().filter(|s| !s.is_empty()),
            verify_claims: !matches!(
                env_or("VERIFY_CLAIMS", "true")
                    .to_ascii_lowercase()
                    .as_str(),
                "0" | "false" | "off" | "no"
            ),
        })
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}
