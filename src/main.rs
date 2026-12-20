use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use axum::{middleware, Router};
use tower_http::trace::TraceLayer;

mod auth;
mod bots;
mod claims;
mod config;
mod db;
mod dealer;
mod display;
mod engine;
mod hot_seat;
mod observability;
mod rooms;
mod routes;
mod sessions;
mod stage;
mod table;

pub struct AppState {
    pub started_at: Instant,
    pub version: &'static str,
    pub dashboard_secret: String,
    pub ticket_secret: String,
    pub db: sqlx::SqlitePool,
    pub rooms: rooms::Registry,
    pub stage: stage::Stage,
}

pub type SharedState = Arc<AppState>;

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = config::Config::from_env()?;
    claims::set_verify(cfg.verify_claims);

    observability::logging::init(&cfg.log_level, &cfg.log_format);
    observability::metrics::init();
    bots::init(bots::BotConfig {
        ben_url: &cfg.ben_url,
        bba_url: &cfg.bba_url,
        rusty_url: &cfg.rusty_url,
        rusty_card: &cfg.rusty_card,
        bid_bot: cfg.bid_bot,
        ben_timeout: std::time::Duration::from_millis(cfg.bot_timeout_ms),
    })?;
    dealer::init(&cfg.dealer_url, cfg.dealer_token.clone());

    let db = db::open(&cfg.database_path).await?;

    let state: SharedState = Arc::new(AppState {
        started_at: Instant::now(),
        version: env!("CARGO_PKG_VERSION"),
        dashboard_secret: cfg.dashboard_secret.clone(),
        ticket_secret: cfg.ticket_secret.clone(),
        db,
        rooms: rooms::Registry::new(),
        stage: stage::Stage::new(std::path::PathBuf::from(&cfg.stage_dir)),
    });

    let app = Router::new()
        .merge(routes::health::router())
        .merge(routes::metrics::router())
        .merge(routes::dashboard::router())
        .merge(routes::admin::router())
        .merge(routes::ws::router())
        .merge(routes::stage::router())
        .layer(middleware::from_fn(observability::metrics::track))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let addr = format!("0.0.0.0:{}", cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(event = "listening", address = %addr, "service started");

    axum::serve(listener, app).await?;
    Ok(())
}
