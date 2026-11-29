use sqlx::SqlitePool;

#[derive(Clone)]
pub struct AppState {
    pub db: SqlitePool,
    /// Outbound HTTP client (webhooks).
    pub http: reqwest::Client,
}
