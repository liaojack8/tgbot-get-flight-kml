mod aero;
mod archive;
mod bot;
mod config;
mod export;
mod opensky;
mod request;
mod routes;
mod service;
mod watch;
mod web;

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    bot::run(config::Config::from_env()?).await
}
