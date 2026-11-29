//! Route wiring. Each section module exposes `pub fn router() -> Router<AppState>` with absolute paths.

use axum::{
    extract::{Request, State},
    http::header,
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Router,
};
use axum_extra::extract::CookieJar;
use tower_http::services::ServeDir;

use crate::{auth::Ctx, i18n, state::AppState, timeutil};

pub mod api;
pub mod customers;
pub mod einvoice;
pub mod employees;
pub mod integrations;
pub mod inventory;
pub mod items;
pub mod pos;
pub mod reports;
pub mod settings;

pub fn router(st: AppState) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/health", get(health))
        .merge(crate::auth::router())
        .merge(settings::router())
        .merge(items::router())
        .merge(inventory::router())
        .merge(employees::router())
        .merge(customers::router())
        .merge(reports::router())
        .merge(integrations::router())
        .merge(pos::router())
        .merge(api::router())
        .merge(einvoice::router())
        .nest_service("/static", ServeDir::new(concat!(env!("CARGO_MANIFEST_DIR"), "/static")))
        .layer(middleware::from_fn_with_state(st.clone(), language))
        .with_state(st)
}

/// Runs each request with its language available to helpers through `i18n::t` (the signed-in business's
/// language; before sign-in, Malay when the browser prefers it).
async fn language(State(st): State<AppState>, jar: CookieJar, req: Request, next: Next) -> Response {
    let mut lang: Option<String> = None;
    if let Some(c) = jar.get(crate::auth::SESSION_COOKIE) {
        lang = sqlx::query_scalar(
            "SELECT b.language FROM sessions s JOIN businesses b ON b.id = s.business_id WHERE s.token = ? AND s.expires_at > ?",
        )
        .bind(c.value())
        .bind(timeutil::now())
        .fetch_optional(&st.db)
        .await
        .ok()
        .flatten();
    }
    let lang = lang.unwrap_or_else(|| {
        let prefers_ms = req
            .headers()
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim_start().to_ascii_lowercase().starts_with("ms"))
            .unwrap_or(false);
        if prefers_ms { "ms".into() } else { "en".into() }
    });
    i18n::LANG.scope(lang, next.run(req)).await
}

/// For the host's health checks: 200 when the database answers.
async fn health(State(st): State<AppState>) -> Response {
    match sqlx::query_scalar::<_, i64>("SELECT 1").fetch_one(&st.db).await {
        Ok(_) => axum::Json(serde_json::json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") })).into_response(),
        Err(_) => (axum::http::StatusCode::SERVICE_UNAVAILABLE, axum::Json(serde_json::json!({ "status": "database unavailable" }))).into_response(),
    }
}

/// Land on the first section the signed-in user can use.
async fn home(ctx: Ctx) -> Response {
    let target = if ctx.can("reports") {
        "/reports/sales"
    } else if ctx.can("items") {
        "/items"
    } else if ctx.can("inventory") {
        "/inventory/purchase-orders"
    } else if ctx.can("customers") {
        "/customers"
    } else if ctx.pos {
        "/pos"
    } else {
        "/settings/account"
    };
    Redirect::to(target).into_response()
}
