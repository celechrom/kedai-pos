mod auth;
mod backup;
mod db;
mod einvoice;
mod error;
mod i18n;
mod money;
mod routes;
mod sales;
mod state;
mod stock;
mod timeutil;
mod ui;
mod webhooks;

use std::net::SocketAddr;

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("kedai=info,tower_http=warn")))
        .init();

    let db_url = std::env::var("KEDAI_DB").unwrap_or_else(|_| "sqlite://kedai.db".into());
    // KEDAI_ADDR wins; otherwise hosting platforms that set PORT get 0.0.0.0:PORT; locally 127.0.0.1:3000.
    let addr: SocketAddr = match (std::env::var("KEDAI_ADDR"), std::env::var("PORT")) {
        (Ok(a), _) => a,
        (Err(_), Ok(p)) => format!("0.0.0.0:{p}"),
        _ => "127.0.0.1:3000".into(),
    }
    .parse()?;

    let db = db::connect(&db_url).await?;
    backup::start_daily(db.clone(), &db_url);
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build()?;
    let st = state::AppState { db, http };

    let app = routes::router(st);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("Kedai listening on http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}
